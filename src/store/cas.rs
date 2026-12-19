//! `CasStore`：通用内容寻址对象存储，在 [`BlobStore`] 之上实现 [`ObjectStore`]。
//!
//! 这里承接原 `BdpanStore` 的全部状态机：上传先校验 sha256、同 oid 单飞、幂等探测、
//! `tmp/<oid>` 残留清理、上传后回读确认、失败清理，以及下载后的 sha256 复核。
//! 后端差异（子进程/HTTP、超时重试与错误分类）留在 [`BlobStore`] 实现里。

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, Weak};

use tokio::sync::Mutex as AsyncMutex;
use tracing::{Instrument, Span};

use crate::store::{
    BlobError, BlobStore, DurationTimer, ObjectMeta, ObjectStore, Oid, Overwrite, Quota,
    StoreError, StoreFuture, hash_file, object_path,
};

/// 通用内容寻址对象存储。
///
/// 对象布局沿用直接布局 `<objects_root>/objects/<aa>/<bb>/<oid>`，上传中转在
/// `<tmp_root>/<oid>`；两个根都由构造时去掉尾斜杠，避免拼出 `//`。[`BlobStore`]
/// 只看到拼好的完整后端路径，不理解 oid。
///
/// 两个根（尤其是 `tmp_root`）假定已由部署创建；对象分片目录在 `put` 时由
/// [`BlobStore::mkdir_all`] 创建。
///
/// 构造时不做任何 IO：后端只在第一次操作时才会被调用。
#[derive(Debug)]
pub struct CasStore<B> {
    blob: B,
    /// 对象根，如 `/apps/bdpan/lfs`。
    objects_root: String,
    /// 上传中转根，如 `/apps/bdpan/lfs/tmp`。
    tmp_root: String,
    /// 每个 oid 一把锁：同一对象的 `put` 在进程内全程串行。
    ///
    /// 并发 put 共享 `tmp/<oid>` 这一条非独占中转路径，没有锁时「先清残留再上传」
    /// 会把对方的在途文件删掉，或触发 CLI 同名自动改名。map 只保存 `Weak`：持有锁的
    /// put 结束后强引用释放，失效条目在下次取锁时清理，避免长期多小对象场景下单调
    /// 增长，同时不改变同 oid 并发串行语义。跨进程/多实例竞态由 `move_file` 的
    /// `AlreadyExists` + 回读复核兜底。
    put_locks: AsyncMutex<HashMap<Oid, Weak<AsyncMutex<()>>>>,
}

impl<B> CasStore<B> {
    /// 用后端与两个远端根构造。
    ///
    /// 两个根是**后端路径**（bdpan 以 `/apps/bdpan/` 开头），不是本地目录；尾部斜杠会
    /// 被去掉。构造不触发任何 IO。
    pub fn new(blob: B, objects_root: impl Into<String>, tmp_root: impl Into<String>) -> Self {
        Self {
            blob,
            objects_root: objects_root.into().trim_end_matches('/').to_owned(),
            tmp_root: tmp_root.into().trim_end_matches('/').to_owned(),
            put_locks: AsyncMutex::new(HashMap::new()),
        }
    }

    /// 最终对象的远端绝对路径：`<objects_root>/objects/<aa>/<bb>/<oid>`。
    fn remote_object(&self, oid: &Oid) -> String {
        // 布局只有一个实现（`crate::store::object_path`），这里只负责接上根部前缀。
        format!("{}/{}", self.objects_root, object_path(oid))
    }

    /// 对象所在的分片目录；`move` 的目标目录由它拼出。
    fn remote_object_dir(&self, oid: &Oid) -> String {
        let path = object_path(oid);
        let dir = path.rsplit_once('/').map_or(path.as_str(), |(dir, _)| dir);
        format!("{}/{dir}", self.objects_root)
    }

    /// 上传中转文件的远端绝对路径：`<tmp_root>/<oid>`。
    fn remote_tmp(&self, oid: &Oid) -> String {
        format!("{}/{}", self.tmp_root, oid)
    }

    /// 取（或创建）某个 oid 的进程内互斥锁。
    ///
    /// map 只保存 `Weak`：持有锁的 put 完成后强引用释放，条目在下次取锁时被清理，
    /// 不会随处理过的 oid 数量单调增长；同一个 oid 的并发 put 仍共享同一把锁。
    async fn oid_lock(&self, oid: &Oid) -> Arc<AsyncMutex<()>> {
        let mut locks = self.put_locks.lock().await;
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(oid).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(oid.clone(), Arc::downgrade(&lock));
        lock
    }
}

impl<B: BlobStore> CasStore<B> {
    async fn exists_inner(&self, oid: &Oid) -> Result<Option<ObjectMeta>, StoreError> {
        let remote = self.remote_object(oid);
        let size = self.blob.stat(&remote).await.map_err(map_blob_error)?;
        Ok(size.map(ObjectMeta::new))
    }

    async fn put_inner(&self, oid: &Oid, local_source: &Path) -> Result<(), StoreError> {
        // 内容寻址第一条：先校验来源文件的哈希，不符就根本不碰后端。
        let digest =
            hash_file(local_source).await.map_err(|err| StoreError::io(local_source, err))?;
        if digest != oid.as_str() {
            return Err(StoreError::hash_mismatch(oid, &digest));
        }

        // 同一 oid 的 put 全程串行：共享 tmp/<oid> 的并发上传必须排队，
        // 否则「清残留」会删掉对方的在途文件，或触发后端同名自动改名。
        let lock = self.oid_lock(oid).await;
        let _guard = lock.lock().await;

        // 幂等：同 oid 的内容必然相同，已有对象不值得再花一次 4 GiB 的上行带宽。
        if self.exists(oid).await?.is_some() {
            return Ok(());
        }

        let tmp = self.remote_tmp(oid);
        let dir = self.remote_object_dir(oid);
        let object = self.remote_object(oid);

        // 前次崩溃可能留下 `tmp/<oid>`：不清掉的话 upload 会触发 CLI 的同名自动重命名，
        // 随后的 `mv tmp/<oid>` 就会搬走旧文件（内容可能不完整）。
        // future 被取消（超时/断连/关机）时子进程随 Drop 被杀，也会留下残留：本进程没有
        // 周期 GC，靠下次同 oid put 的这段清理兜底；长期不再上传的 oid 由后续启动扫描
        // 回收（取舍见 specs/storage.md「进程崩溃恢复」）。
        self.remove_remote_quietly(&tmp, "上传前清理残留中转文件").await;

        let outcome = async {
            self.blob.put_file(&tmp, local_source).await.map_err(map_blob_error)?;
            // mkdir 幂等且可建多级；放在 upload 之后，上传失败就不留空目录。
            self.blob.mkdir_all(&dir).await.map_err(map_blob_error)?;
            match self.blob.move_file(&tmp, &object, Overwrite::Forbid).await {
                Ok(()) => {},
                Err(err @ BlobError::AlreadyExists { .. }) => {
                    // 目标已有同名文件 = 另一个进程（或列表上限）已经把同一 oid 落好了。
                    // move 不覆盖，这里按幂等成功处理，顺手清掉自己的中转文件。
                    if self.exists(oid).await?.is_some() {
                        tracing::debug!(object = %object, error = %err, "move 目标已存在，按幂等上传处理");
                        self.remove_remote_quietly(&tmp, "move 冲突后清理中转文件").await;
                        return Ok(());
                    }
                    return Err(map_blob_error(err));
                },
                Err(err) => return Err(map_blob_error(err)),
            }
            // 回读确认：后端说成功不等于对象真的在最终路径上。
            match self.exists(oid).await? {
                Some(_) => Ok(()),
                None => Err(StoreError::Backend {
                    message: format!("上传后回读 {object} 不存在"),
                    source: None,
                }),
            }
        }
        .await;

        if outcome.is_err() {
            self.remove_remote_quietly(&tmp, "上传失败后清理中转文件").await;
        }
        outcome
    }

    async fn fetch_inner(&self, oid: &Oid, dest: &Path) -> Result<(), StoreError> {
        let Some(meta) = self.exists(oid).await? else {
            return Err(StoreError::NotFound { oid: oid.clone() });
        };
        // 在 fetch 的 span 上补一个对象大小，便于事后核对「下载了多少字节」。
        Span::current().record("bytes", meta.size);

        if let Some(parent) = dest.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await.map_err(|err| StoreError::io(parent, err))?;
        }

        let remote = self.remote_object(oid);
        let outcome = async {
            match self.blob.get_file(&remote, dest, meta.size).await {
                Ok(()) => {},
                // 探测与下载之间对象被删：按对象不存在返回，而不是伪装成后端故障。
                Err(BlobError::NotFound { .. }) => {
                    return Err(StoreError::NotFound { oid: oid.clone() });
                },
                Err(err) => return Err(map_blob_error(err)),
            }
            // 后端已知缺陷：进度 100% 后可能报错却仍提示成功。判定标准是哈希，
            // 不是退出码，也不是后端的 JSON——这里是坏对象进入缓存的唯一防线。
            let digest = hash_file(dest).await.map_err(|err| StoreError::io(dest, err))?;
            if digest != oid.as_str() {
                return Err(StoreError::hash_mismatch(oid, &digest));
            }
            Ok(())
        }
        .await;

        if outcome.is_err() {
            // 与 FakeStore 一致：dest 要么没被写、要么是校验通过的完整对象。
            remove_file_quietly(dest).await;
        }
        outcome
    }

    async fn delete_inner(&self, oid: &Oid) -> Result<(), StoreError> {
        let remote = self.remote_object(oid);
        // 契约要求后端把「本来就不存在」折成成功；这里再兜一层，避免实现疏漏变成 502。
        match self.blob.delete(&remote).await {
            Ok(()) | Err(BlobError::NotFound { .. }) => Ok(()),
            Err(err) => Err(map_blob_error(err)),
        }
    }

    /// 删除远端临时文件；失败只告警——此时调用方多半已经在返回另一个错误了。
    async fn remove_remote_quietly(&self, remote: &str, why: &str) {
        match self.blob.delete(remote).await {
            Ok(()) => tracing::debug!(remote, why, "已清理远端文件或它本来就不存在"),
            Err(err) => tracing::warn!(remote, why, error = %err, "清理远端文件失败"),
        }
    }
}

impl<B: BlobStore> ObjectStore for CasStore<B> {
    fn exists<'a>(&'a self, oid: &'a Oid) -> StoreFuture<'a, Option<ObjectMeta>> {
        Box::pin(async move {
            let span = operation_span("exists");
            span.record("oid", oid.as_str());
            let _timer = DurationTimer::new(span.clone());
            self.exists_inner(oid).instrument(span).await
        })
    }

    fn put<'a>(&'a self, oid: &'a Oid, local_source: &'a Path) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let span = operation_span("put");
            span.record("oid", oid.as_str());
            let _timer = DurationTimer::new(span.clone());
            // 先 stat 拿 bytes 字段；顺带让「本地源不存在」立刻报错，不必等一次后端往返。
            match tokio::fs::metadata(local_source).await {
                Ok(meta) => {
                    span.record("bytes", meta.len());
                },
                Err(err) => return Err(StoreError::io(local_source, err)),
            }
            self.put_inner(oid, local_source).instrument(span).await
        })
    }

    fn fetch<'a>(&'a self, oid: &'a Oid, dest: &'a Path) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let span = operation_span("fetch");
            span.record("oid", oid.as_str());
            let _timer = DurationTimer::new(span.clone());
            self.fetch_inner(oid, dest).instrument(span).await
        })
    }

    fn delete<'a>(&'a self, oid: &'a Oid) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let span = operation_span("delete");
            span.record("oid", oid.as_str());
            let _timer = DurationTimer::new(span.clone());
            self.delete_inner(oid).instrument(span).await
        })
    }

    fn quota(&self) -> StoreFuture<'_, Quota> {
        Box::pin(async move {
            let span = operation_span("quota");
            let _timer = DurationTimer::new(span.clone());
            self.blob.quota().instrument(span).await.map_err(map_blob_error)
        })
    }
}

/// 建一个带 `op`/`oid`/`bytes`/`duration_ms` 字段的存储层 span。
///
/// 字段声明成 `Empty`：`exists` 不知道字节数、`quota` 没有 oid，缺的字段宁可不出现，
/// 也不要填 0 让日志看起来像「零字节对象」。
fn operation_span(operation: &'static str) -> Span {
    tracing::info_span!(
        "store",
        op = operation,
        oid = tracing::field::Empty,
        bytes = tracing::field::Empty,
        duration_ms = tracing::field::Empty,
    )
}

/// 原始文件层错误 → 存储层错误。
///
/// 对象级语义（对象不存在、move 冲突且回读不到）由调用点先处理；走到这里的
/// `NotFound`/`AlreadyExists` 是调用点没有专门处理的路径错误，折成带 source 链的
/// 后端失败，避免丢失原始信息。
fn map_blob_error(err: BlobError) -> StoreError {
    match err {
        BlobError::Backend { message, source } => StoreError::Backend { message, source },
        BlobError::Io { path, source } => StoreError::Io { path, source },
        BlobError::Unimplemented { operation } => StoreError::Unimplemented { operation },
        err @ (BlobError::NotFound { .. } | BlobError::AlreadyExists { .. }) => {
            let message = err.to_string();
            StoreError::Backend { message, source: Some(Box::new(err)) }
        },
    }
}

/// 删掉校验失败的本地下载结果；失败只告警，别盖住真正的哈希错误。
async fn remove_file_quietly(path: &Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {},
        Err(err) if err.kind() == ErrorKind::NotFound => {},
        Err(err) => tracing::warn!(path = %path.display(), error = %err, "清理本地下载结果失败"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use super::CasStore;
    use crate::store::{
        BlobError, BlobFuture, BlobStore, ObjectStore, Oid, Overwrite, StoreError, hash_file,
    };
    use crate::test_support::TempDir;

    /// 下一次 `move_file` 的冲突形态。
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    enum MoveConflict {
        /// 正常移动。
        #[default]
        None,
        /// 模拟另一个写入者已把目标落好：返回 `AlreadyExists`，但目标可见。
        CreateDestination,
        /// 模拟目标其实不存在：返回 `AlreadyExists`，回读也找不到。
        Empty,
    }

    /// 内存 [`BlobStore`]：供 `CasStore` 状态机单测使用，可注入 move 冲突与下载缺失。
    ///
    /// 用 `Arc` 包一层状态，测试可以在把副本交给 `CasStore` 后继续检查文件内容与调用记录。
    #[derive(Debug, Default, Clone)]
    struct MemoryBlob {
        inner: Arc<MemoryBlobInner>,
    }

    #[derive(Debug, Default)]
    struct MemoryBlobInner {
        files: Mutex<HashMap<String, Vec<u8>>>,
        calls: Mutex<Vec<String>>,
        move_conflict: Mutex<MoveConflict>,
        missing_next_get: AtomicBool,
    }

    impl MemoryBlob {
        fn file(&self, path: &str) -> Option<Vec<u8>> {
            self.inner.files.lock().expect("锁内存文件表").get(path).cloned()
        }

        fn calls(&self) -> Vec<String> {
            self.inner.calls.lock().expect("锁调用记录").clone()
        }

        fn set_move_conflict(&self, conflict: MoveConflict) {
            *self.inner.move_conflict.lock().expect("锁冲突注入") = conflict;
        }
    }

    impl BlobStore for MemoryBlob {
        fn stat<'a>(&'a self, path: &'a str) -> BlobFuture<'a, Option<u64>> {
            Box::pin(async move { Ok(self.file(path).map(|contents| contents.len() as u64)) })
        }

        fn put_file<'a>(&'a self, path: &'a str, local_file: &'a Path) -> BlobFuture<'a, ()> {
            Box::pin(async move {
                self.inner.calls.lock().expect("锁调用记录").push(format!("put_file {path}"));
                let contents = tokio::fs::read(local_file)
                    .await
                    .map_err(|source| BlobError::Io { path: local_file.to_path_buf(), source })?;
                self.inner.files.lock().expect("锁内存文件表").insert(path.to_owned(), contents);
                Ok(())
            })
        }

        fn get_file<'a>(
            &'a self,
            path: &'a str,
            dest: &'a Path,
            _expected_size: u64,
        ) -> BlobFuture<'a, ()> {
            Box::pin(async move {
                if self.inner.missing_next_get.swap(false, Ordering::SeqCst) {
                    return Err(BlobError::NotFound { path: path.to_owned() });
                }
                let contents =
                    self.file(path).ok_or_else(|| BlobError::NotFound { path: path.to_owned() })?;
                tokio::fs::write(dest, contents)
                    .await
                    .map_err(|source| BlobError::Io { path: dest.to_path_buf(), source })
            })
        }

        fn move_file<'a>(
            &'a self,
            src: &'a str,
            dst: &'a str,
            overwrite: Overwrite,
        ) -> BlobFuture<'a, ()> {
            Box::pin(async move {
                self.inner
                    .calls
                    .lock()
                    .expect("锁调用记录")
                    .push(format!("move_file {src} -> {dst}"));
                let conflict =
                    std::mem::take(&mut *self.inner.move_conflict.lock().expect("锁冲突注入"));
                match conflict {
                    MoveConflict::CreateDestination => {
                        let contents = self
                            .file(src)
                            .ok_or_else(|| BlobError::NotFound { path: src.to_owned() })?;
                        self.inner
                            .files
                            .lock()
                            .expect("锁内存文件表")
                            .insert(dst.to_owned(), contents);
                        return Err(BlobError::AlreadyExists { path: dst.to_owned() });
                    },
                    MoveConflict::Empty => {
                        return Err(BlobError::AlreadyExists { path: dst.to_owned() });
                    },
                    MoveConflict::None => {},
                }
                let mut files = self.inner.files.lock().expect("锁内存文件表");
                if files.contains_key(dst) {
                    if overwrite == Overwrite::Forbid {
                        return Err(BlobError::AlreadyExists { path: dst.to_owned() });
                    }
                    files.remove(dst);
                }
                let contents = files
                    .remove(src)
                    .ok_or_else(|| BlobError::NotFound { path: src.to_owned() })?;
                files.insert(dst.to_owned(), contents);
                Ok(())
            })
        }

        fn delete<'a>(&'a self, path: &'a str) -> BlobFuture<'a, ()> {
            Box::pin(async move {
                self.inner.calls.lock().expect("锁调用记录").push(format!("delete {path}"));
                self.inner.files.lock().expect("锁内存文件表").remove(path);
                Ok(())
            })
        }

        fn mkdir_all<'a>(&'a self, path: &'a str) -> BlobFuture<'a, ()> {
            Box::pin(async move {
                self.inner.calls.lock().expect("锁调用记录").push(format!("mkdir_all {path}"));
                Ok(())
            })
        }
    }

    /// 写一个内容寻址夹具并返回 `(oid, 路径)`。
    async fn fixture(dir: &TempDir, contents: &[u8]) -> (Oid, PathBuf) {
        let path = dir.path().join("source.bin");
        tokio::fs::write(&path, contents).await.expect("写入夹具");
        let digest = hash_file(&path).await.expect("计算夹具哈希");
        (Oid::parse(&digest).expect("合法 oid"), path)
    }

    #[test]
    fn given_oid_when_remote_paths_then_reuse_object_path_and_trim_root() {
        let oid = Oid::parse(&format!("{}{}", "aabbccdd", "0".repeat(56))).expect("合法 oid");
        let store = CasStore::<()>::new((), "/apps/bdpan/lfs/", "/apps/bdpan/lfs/tmp/");

        assert_eq!(store.remote_object(&oid), format!("/apps/bdpan/lfs/objects/aa/bb/{oid}"));
        assert_eq!(store.remote_object_dir(&oid), "/apps/bdpan/lfs/objects/aa/bb");
        assert_eq!(store.remote_tmp(&oid), format!("/apps/bdpan/lfs/tmp/{oid}"));
    }

    #[tokio::test]
    async fn given_oid_locks_when_released_then_same_oid_shared_and_stale_entries_cleaned() {
        let first_oid = Oid::parse(&"a".repeat(64)).expect("合法 oid");
        let other_oid = Oid::parse(&"b".repeat(64)).expect("合法 oid");
        let third_oid = Oid::parse(&"c".repeat(64)).expect("合法 oid");
        let store = CasStore::<()>::new((), "/apps/bdpan/lfs", "/apps/bdpan/lfs/tmp");

        let held = store.oid_lock(&first_oid).await;
        let same = store.oid_lock(&first_oid).await;
        assert!(Arc::ptr_eq(&held, &same), "同 oid 应复用同一把锁");
        let _guard = held.lock().await;
        assert!(same.try_lock().is_err(), "同一 oid 的锁必须互斥");
        drop(_guard);
        assert_eq!(store.put_locks.lock().await.len(), 1);

        let other = store.oid_lock(&other_oid).await;
        assert_eq!(store.put_locks.lock().await.len(), 2);
        drop(other);

        // first_oid 仍被 held/same 强引用，只有 other_oid 的条目失效并应在下次取锁时清理。
        let third = store.oid_lock(&third_oid).await;
        let locks = store.put_locks.lock().await;
        assert_eq!(locks.len(), 2, "失效条目应在取锁时清理");
        assert!(locks.contains_key(&first_oid));
        assert!(locks.contains_key(&third_oid));
        assert!(!locks.contains_key(&other_oid));
        drop(locks);
        drop(third);
        drop(same);
        drop(held);

        // 全部释放后，再取新锁会清掉旧条目。
        let fresh = store.oid_lock(&other_oid).await;
        let locks = store.put_locks.lock().await;
        assert_eq!(locks.len(), 1, "全部释放后的旧条目应被清理");
        assert!(locks.contains_key(&other_oid));
        drop(locks);
        drop(fresh);
    }

    #[tokio::test]
    async fn given_move_conflict_with_object_visible_when_put_then_idempotent_and_tmp_removed() {
        let dir = TempDir::new("netdisk-lfs-cas");
        let contents = b"conflict with winner".to_vec();
        let (oid, source) = fixture(&dir, &contents).await;
        let blob = MemoryBlob::default();
        blob.set_move_conflict(MoveConflict::CreateDestination);
        let store = CasStore::new(blob.clone(), "/apps/bdpan/lfs", "/apps/bdpan/lfs/tmp");

        store.put(&oid, &source).await.expect("move 冲突但目标已存在应当幂等成功");

        assert_eq!(blob.file(&store.remote_object(&oid)), Some(contents));
        assert_eq!(blob.file(&store.remote_tmp(&oid)), None, "冲突后应清理中转文件");
        assert!(
            blob.calls().iter().any(|call| call.starts_with("move_file")),
            "应走过 move：{:?}",
            blob.calls()
        );
    }

    #[tokio::test]
    async fn given_move_conflict_without_object_when_put_then_backend_error_and_tmp_removed() {
        let dir = TempDir::new("netdisk-lfs-cas");
        let contents = b"conflict without winner".to_vec();
        let (oid, source) = fixture(&dir, &contents).await;
        let blob = MemoryBlob::default();
        blob.set_move_conflict(MoveConflict::Empty);
        let store = CasStore::new(blob.clone(), "/apps/bdpan/lfs", "/apps/bdpan/lfs/tmp");

        let err = store.put(&oid, &source).await.expect_err("冲突且回读不到对象应报错");

        assert!(matches!(err, StoreError::Backend { .. }), "实际错误：{err}");
        assert_eq!(blob.file(&store.remote_object(&oid)), None);
        assert_eq!(blob.file(&store.remote_tmp(&oid)), None, "失败后应清理中转文件");
    }

    #[tokio::test]
    async fn given_object_vanishes_after_stat_when_fetch_then_not_found_and_dest_removed() {
        let dir = TempDir::new("netdisk-lfs-cas");
        let contents = b"vanishing object".to_vec();
        let (oid, source) = fixture(&dir, &contents).await;
        let blob = MemoryBlob::default();
        let store = CasStore::new(blob.clone(), "/apps/bdpan/lfs", "/apps/bdpan/lfs/tmp");
        store.put(&oid, &source).await.expect("先写入对象");
        blob.inner.missing_next_get.store(true, Ordering::SeqCst);
        let dest = dir.path().join("out.bin");

        let err = store.fetch(&oid, &dest).await.expect_err("下载阶段对象消失应报 NotFound");

        assert!(matches!(err, StoreError::NotFound { .. }), "实际错误：{err}");
        assert!(!dest.exists(), "失败不得留下本地文件");
    }

    #[tokio::test]
    async fn given_blob_without_quota_when_quota_then_unimplemented() {
        let blob = MemoryBlob::default();
        let store = CasStore::<MemoryBlob>::new(blob, "/apps/bdpan/lfs", "/apps/bdpan/lfs/tmp");

        let err = store.quota().await.expect_err("默认配额能力应报未实现");

        assert!(matches!(err, StoreError::Unimplemented { .. }), "实际错误：{err}");
    }
}
