//! `CasStore`：通用内容寻址对象存储，在 [`BlobStore`] 之上实现 [`ObjectStore`]。
//!
//! 这里承接原 `BdpanStore` 的全部状态机：上传先校验 sha256、同 oid 单飞、幂等探测、
//! `tmp/<oid>` 残留清理、上传后回读确认、失败清理，以及下载后的 sha256 复核。
//! 大于分片阈值的逻辑对象改走「分片 + 清单」布局：分片按内容寻址可跨对象复用，
//! 清单最后提交，下载时逐片校验后拼接并复核整对象哈希。后端差异（子进程/HTTP、
//! 超时重试与错误分类）留在 [`BlobStore`] 实现里。

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{Instrument, Span};

use crate::store::manifest::{Manifest, ManifestChunk};
use crate::store::{
    BlobError, BlobStore, DEFAULT_CHUNK_SIZE_BYTES, DurationTimer, HASH_BUFFER_BYTES, ObjectMeta,
    ObjectStore, Oid, Overwrite, Quota, Sha256Writer, StoreError, StoreFuture, chunk_path,
    hash_file, manifest_path, object_path,
};

/// 上传中转里分片子目录名：`<tmp_root>/chunks/<chunk_oid>`。
const TMP_CHUNKS_DIR: &str = "chunks";

/// 上传中转里清单子目录名：`<tmp_root>/manifests/<oid>`。
const TMP_MANIFESTS_DIR: &str = "manifests";

/// 单个清单允许的最大字节数（1 MiB）。
///
/// 清单只在内存里解析，必须设上界避免损坏/恶意远端文件把进程内存吃满；默认 2 GiB
/// 分片时 1 MiB 足以容纳上万个分片（对应 20 TiB 级对象）。
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// 预估清单大小：头部 JSON 的保守上界（字节）。
const MANIFEST_ESTIMATED_HEADER_BYTES: u64 = 256;

/// 预估清单大小：每个分片条目（含逗号与最大长度 u64）的保守上界（字节）。
const MANIFEST_ESTIMATED_CHUNK_BYTES: u64 = 128;

/// 在开始上传分片前按对象大小与分片阈值预估清单体积，超限就拒绝。
fn ensure_manifest_fits(size: u64, chunk_size: u64) -> Result<(), StoreError> {
    if chunk_size == 0 {
        return Err(StoreError::Backend {
            message: "分片大小必须大于 0".to_owned(), source: None
        });
    }
    let chunk_count = size.div_ceil(chunk_size);
    let estimated = chunk_count
        .checked_mul(MANIFEST_ESTIMATED_CHUNK_BYTES)
        .and_then(|bytes| bytes.checked_add(MANIFEST_ESTIMATED_HEADER_BYTES));
    let limit = u64::try_from(MAX_MANIFEST_BYTES).unwrap_or(u64::MAX);
    match estimated {
        Some(estimated) if estimated <= limit => Ok(()),
        _ => Err(StoreError::Backend {
            message: format!(
                "对象大小 {size}、分片大小 {chunk_size} 需要 {chunk_count} 个分片，预计清单超过上限 {MAX_MANIFEST_BYTES} 字节"
            ),
            source: None,
        }),
    }
}

/// `CasStore::with_chunk_size` 的失败原因：分片阈值必须大于 0。
///
/// 0 会让分片数量计算出现除零；这里在构造期直接拒绝，而不是定义「0 = 不分片」之类
/// 容易误用的语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("chunk 大小必须大于 0")]
pub struct ChunkSizeError;

/// 通用内容寻址对象存储。
///
/// 对象布局：
///
/// - 直接对象（`size <= chunk_size`）：`<objects_root>/objects/<aa>/<bb>/<oid>`；
/// - 分片清单：`<objects_root>/manifests/<aa>/<bb>/<oid>`；
/// - 分片数据：`<objects_root>/chunks/<aa>/<bb>/<chunk_oid>`，`chunk_oid = sha256(分片)`；
/// - 上传中转：直接对象 `<tmp_root>/<oid>`、分片 `<tmp_root>/chunks/<chunk_oid>`、
///   清单 `<tmp_root>/manifests/<oid>`。
///
/// 两个根都由构造时去掉尾斜杠，避免拼出 `//`。[`BlobStore`] 只看到拼好的完整后端
/// 路径，不理解 oid。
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
    /// 分片阈值（字节）：逻辑对象大小超过该值才进入分片布局。
    chunk_size_bytes: u64,
    /// 每个 oid 一把锁：同一对象的 `put` 在进程内全程串行。
    ///
    /// 并发 put 共享 `tmp/<oid>` 这一条非独占中转路径，没有锁时「先清残留再上传」
    /// 会把对方的在途文件删掉，或触发 CLI 同名自动改名。map 只保存 `Weak`：持有锁的
    /// put 结束后强引用释放，失效条目在下次取锁时清理，避免长期多小对象场景下单调
    /// 增长，同时不改变同 oid 并发串行语义。跨进程/多实例竞态由 `move_file` 的
    /// `AlreadyExists` + 回读复核兜底。
    put_locks: AsyncMutex<HashMap<Oid, Weak<AsyncMutex<()>>>>,
    /// 每个分片 oid 一把锁：不同逻辑对象可能共享同一条 `tmp/chunks/<chunk_oid>`，
    /// 并发的分片上传必须串行，避免「清残留」删掉对方的在途分片。
    chunk_locks: AsyncMutex<HashMap<Oid, Weak<AsyncMutex<()>>>>,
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
            chunk_size_bytes: DEFAULT_CHUNK_SIZE_BYTES,
            put_locks: AsyncMutex::new(HashMap::new()),
            chunk_locks: AsyncMutex::new(HashMap::new()),
        }
    }

    /// 覆盖默认的分片阈值（2 GiB）。
    ///
    /// 供后续配置层与测试注入小分片；构造本身仍不触发 IO。
    ///
    /// # Errors
    /// `chunk_size_bytes` 为 0 时返回 [`ChunkSizeError`]，避免分片计算除零。
    pub fn with_chunk_size(mut self, chunk_size_bytes: u64) -> Result<Self, ChunkSizeError> {
        if chunk_size_bytes == 0 {
            return Err(ChunkSizeError);
        }
        self.chunk_size_bytes = chunk_size_bytes;
        Ok(self)
    }

    /// 当前分片阈值（字节）。
    pub fn chunk_size_bytes(&self) -> u64 {
        self.chunk_size_bytes
    }

    /// 最终对象的远端绝对路径：`<objects_root>/objects/<aa>/<bb>/<oid>`。
    fn remote_object(&self, oid: &Oid) -> String {
        // 布局只有一个实现（`crate::store::object_path`），这里只负责接上根部前缀。
        format!("{}/{}", self.objects_root, object_path(oid))
    }

    /// 分片清单的远端绝对路径：`<objects_root>/manifests/<aa>/<bb>/<oid>`。
    fn remote_manifest(&self, oid: &Oid) -> String {
        format!("{}/{}", self.objects_root, manifest_path(oid))
    }

    /// 分片数据的远端绝对路径：`<objects_root>/chunks/<aa>/<bb>/<chunk_oid>`。
    fn remote_chunk(&self, chunk_oid: &Oid) -> String {
        format!("{}/{}", self.objects_root, chunk_path(chunk_oid))
    }

    /// 由内容寻址相对路径推出它所在目录的远端绝对路径。
    fn remote_dir_for(&self, relative: &str) -> String {
        let dir = relative.rsplit_once('/').map_or(relative, |(dir, _)| dir);
        format!("{}/{dir}", self.objects_root)
    }

    /// 对象所在的分片目录；`move` 的目标目录由它拼出。
    fn remote_object_dir(&self, oid: &Oid) -> String {
        self.remote_dir_for(&object_path(oid))
    }

    /// 清单所在的分片目录。
    fn remote_manifest_dir(&self, oid: &Oid) -> String {
        self.remote_dir_for(&manifest_path(oid))
    }

    /// 分片所在的分片目录。
    fn remote_chunk_dir(&self, chunk_oid: &Oid) -> String {
        self.remote_dir_for(&chunk_path(chunk_oid))
    }

    /// 上传中转文件的远端绝对路径：`<tmp_root>/<oid>`。
    fn remote_tmp(&self, oid: &Oid) -> String {
        format!("{}/{}", self.tmp_root, oid)
    }

    /// 分片上传中转文件的远端绝对路径：`<tmp_root>/chunks/<chunk_oid>`。
    fn remote_tmp_chunk(&self, chunk_oid: &Oid) -> String {
        format!("{}/{TMP_CHUNKS_DIR}/{}", self.tmp_root, chunk_oid)
    }

    /// 清单上传中转文件的远端绝对路径：`<tmp_root>/manifests/<oid>`。
    fn remote_tmp_manifest(&self, oid: &Oid) -> String {
        format!("{}/{TMP_MANIFESTS_DIR}/{}", self.tmp_root, oid)
    }

    /// 分片上传中转目录。
    fn remote_tmp_chunks_dir(&self) -> String {
        format!("{}/{TMP_CHUNKS_DIR}", self.tmp_root)
    }

    /// 清单上传中转目录。
    fn remote_tmp_manifests_dir(&self) -> String {
        format!("{}/{TMP_MANIFESTS_DIR}", self.tmp_root)
    }

    /// 取（或创建）某个 oid 的进程内互斥锁。
    ///
    /// map 只保存 `Weak`：持有锁的 put 完成后强引用释放，条目在下次取锁时被清理，
    /// 不会随处理过的 oid 数量单调增长；同一个 oid 的并发 put 仍共享同一把锁。
    async fn oid_lock(&self, oid: &Oid) -> Arc<AsyncMutex<()>> {
        Self::lock_from(&self.put_locks, oid).await
    }

    /// 取（或创建）某个分片 oid 的进程内互斥锁。
    async fn chunk_lock(&self, chunk_oid: &Oid) -> Arc<AsyncMutex<()>> {
        Self::lock_from(&self.chunk_locks, chunk_oid).await
    }

    /// 从弱引用锁表里取锁或新建；清理已释放的条目。
    async fn lock_from(
        locks: &AsyncMutex<HashMap<Oid, Weak<AsyncMutex<()>>>>,
        oid: &Oid,
    ) -> Arc<AsyncMutex<()>> {
        let mut locks = locks.lock().await;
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
        // 直接对象优先：绝大多数对象仍是直接布局，先一次 stat 命中，避免给所有
        // exists/batch 探测都多付一次清单 stat（bdpan 是一次 `ls` 子进程）。内容寻址下
        // 同一 oid 的直接对象与清单内容等价，并存时直接用直接对象。
        let remote = self.remote_object(oid);
        if let Some(size) = self.blob.stat(&remote).await.map_err(map_blob_error)? {
            return Ok(Some(ObjectMeta::new(size)));
        }
        match self.load_manifest(oid).await? {
            Some(manifest) => Ok(Some(ObjectMeta::new(manifest.size))),
            None => Ok(None),
        }
    }

    /// 读取并校验清单；`Ok(None)` 只表示清单文件确实不存在。
    ///
    /// 文件存在但无法下载、超过大小上限或 JSON/结构校验失败都返回错误，避免损坏的
    /// 清单被当成「没有分片对象」而悄悄退回直接对象或误报对象不存在。
    async fn load_manifest(&self, oid: &Oid) -> Result<Option<Manifest>, StoreError> {
        let remote = self.remote_manifest(oid);
        let Some(size) = self.blob.stat(&remote).await.map_err(map_blob_error)? else {
            return Ok(None);
        };
        if size > u64::try_from(MAX_MANIFEST_BYTES).unwrap_or(u64::MAX) {
            return Err(StoreError::Backend {
                message: format!("清单 {remote} 大小 {size} 超过上限 {MAX_MANIFEST_BYTES} 字节"),
                source: None,
            });
        }
        let temp = LocalTempFile::create("manifest-read").await?;
        match self.blob.get_file(&remote, temp.path(), size).await {
            Ok(()) => {},
            Err(BlobError::NotFound { .. }) => {
                // stat 之后消失：若退回直接对象/NotFound，已提交对象可能被误报成未上传。
                return Err(StoreError::Backend {
                    message: format!("清单 {remote} 在读取期间消失"),
                    source: None,
                });
            },
            Err(err) => return Err(map_blob_error(err)),
        }
        let bytes = read_limited(temp.path(), MAX_MANIFEST_BYTES)
            .await
            .map_err(|err| StoreError::io(temp.path(), err))?;
        if bytes.len() as u64 != size {
            return Err(StoreError::Backend {
                message: format!(
                    "清单 {remote} 实际读取 {} 字节，与探测大小 {size} 不符",
                    bytes.len()
                ),
                source: None,
            });
        }
        let manifest = Manifest::from_bytes(&bytes, oid).map_err(|err| StoreError::Backend {
            message: format!("清单 {remote} 无效：{err}"),
            source: Some(Box::new(err)),
        })?;
        Ok(Some(manifest))
    }

    async fn put_inner(&self, oid: &Oid, local_source: &Path, size: u64) -> Result<(), StoreError> {
        // 直接对象路径保持原契约：先校验来源文件的哈希，不符就根本不碰后端。
        // 分片路径没有整趟预读：逐片上传时会同步累计整对象 sha256，并在提交清单前
        // 与 oid 比对；任何最终路径（分片按片内容哈希、清单按整对象哈希）都不会在
        // 校验通过前落盘。
        if size <= self.chunk_size_bytes {
            let digest =
                hash_file(local_source).await.map_err(|err| StoreError::io(local_source, err))?;
            if digest != oid.as_str() {
                return Err(StoreError::hash_mismatch(oid, &digest));
            }
        }

        // 同一 oid 的 put 全程串行：共享 tmp/<oid> 的并发上传必须排队，
        // 否则「清残留」会删掉对方的在途文件，或触发后端同名自动改名。
        let lock = self.oid_lock(oid).await;
        let _guard = lock.lock().await;

        // 幂等：同 oid 的内容必然相同，已有对象不值得再花一次 4 GiB 的上行带宽。
        if self.exists_inner(oid).await?.is_some() {
            return Ok(());
        }

        if size <= self.chunk_size_bytes {
            return self.put_direct_locked(oid, local_source).await;
        }
        self.put_chunked_locked(oid, local_source, size).await
    }

    /// 直接对象上传状态机：`tmp/<oid>` → `objects/.../<oid>`。
    ///
    /// 调用方已持有同 oid 锁、完成哈希校验与幂等探测。
    async fn put_direct_locked(&self, oid: &Oid, local_source: &Path) -> Result<(), StoreError> {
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
                    if self.exists_inner(oid).await?.is_some() {
                        tracing::debug!(object = %object, error = %err, "move 目标已存在，按幂等上传处理");
                        self.remove_remote_quietly(&tmp, "move 冲突后清理中转文件").await;
                        return Ok(());
                    }
                    return Err(map_blob_error(err));
                },
                Err(err) => return Err(map_blob_error(err)),
            }
            // 回读确认：后端说成功不等于对象真的在最终路径上。
            match self.exists_inner(oid).await? {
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

    /// 大对象分片上传：逐片生成临时文件 → 按内容寻址复用/上传分片 → 最后提交清单。
    ///
    /// 分片先于清单落最终路径；清单的 `move_file` 成功是唯一提交点，任何中途失败
    /// 都不会留下可见的半截对象。本次创建的本地临时文件由 [`LocalTempFile`] 在成功、
    /// 失败、future 取消时清理；远端 `tmp/chunks`、`tmp/manifests` 残留由下次同内容
    /// 上传前的清理兜底（与直接对象 `tmp/<oid>` 的崩溃恢复策略一致）。
    async fn put_chunked_locked(
        &self,
        oid: &Oid,
        local_source: &Path,
        size: u64,
    ) -> Result<(), StoreError> {
        // 先按分片数预估清单体积，避免传完上百 GiB 分片才在序列化时发现清单超限。
        ensure_manifest_fits(size, self.chunk_size_bytes)?;
        let tmp_chunks_dir = self.remote_tmp_chunks_dir();
        self.blob.mkdir_all(&tmp_chunks_dir).await.map_err(map_blob_error)?;

        let mut source = tokio::fs::File::open(local_source)
            .await
            .map_err(|err| StoreError::io(local_source, err))?;
        let mut buffer = vec![0_u8; HASH_BUFFER_BYTES];
        let mut chunks = Vec::new();
        let mut whole_hasher = Sha256Writer::new();
        let mut remaining = size;
        while remaining > 0 {
            let chunk_len = remaining.min(self.chunk_size_bytes);
            let (temp, mut out) = LocalTempFile::create_file("chunk-upload").await?;
            let chunk_digest = {
                let mut hasher = Sha256Writer::new();
                let mut left = chunk_len;
                while left > 0 {
                    let want =
                        if left < buffer.len() as u64 { left as usize } else { buffer.len() };
                    let read = source
                        .read(&mut buffer[..want])
                        .await
                        .map_err(|err| StoreError::io(local_source, err))?;
                    if read == 0 {
                        return Err(StoreError::io(
                            local_source,
                            std::io::Error::new(
                                ErrorKind::UnexpectedEof,
                                "本地源文件在分片读取时提前结束",
                            ),
                        ));
                    }
                    hasher.update(&buffer[..read]);
                    whole_hasher.update(&buffer[..read]);
                    out.write_all(&buffer[..read])
                        .await
                        .map_err(|err| StoreError::io(temp.path(), err))?;
                    left = left.saturating_sub(read as u64);
                }
                out.flush().await.map_err(|err| StoreError::io(temp.path(), err))?;
                drop(out);
                hasher.finish()
            };
            let chunk_oid = Oid::parse(&chunk_digest).map_err(|err| StoreError::Backend {
                message: format!("计算分片哈希得到非法 oid：{err}"),
                source: Some(Box::new(err)),
            })?;
            self.ensure_chunk(&chunk_oid, temp.path(), chunk_len).await?;
            chunks.push(ManifestChunk { oid: chunk_oid, size: chunk_len });
            remaining -= chunk_len;
        }
        // 源文件在 metadata 之后变长时，清单只覆盖旧大小且与 oid 不符；多读一字节
        // 把这种竞态变成明确错误，而不是提交一个必然校验失败的对象。
        let mut extra = [0_u8; 1];
        let extra_read =
            source.read(&mut extra).await.map_err(|err| StoreError::io(local_source, err))?;
        if extra_read != 0 {
            return Err(StoreError::io(
                local_source,
                std::io::Error::other("本地源文件在分片读取期间变长"),
            ));
        }
        drop(source);

        // 分片上传期间源文件可能被同长度改写（TOCTOU）：每片各自合法不代表拼接后
        // 等于目标 oid。整对象哈希与 oid 不符时必须在提交清单前失败。
        let whole_digest = whole_hasher.finish();
        if whole_digest != oid.as_str() {
            return Err(StoreError::hash_mismatch(oid, &whole_digest));
        }

        let manifest = Manifest::new(oid, size, self.chunk_size_bytes, chunks).map_err(|err| {
            StoreError::Backend {
                message: format!("构造清单失败：{err}"),
                source: Some(Box::new(err)),
            }
        })?;
        self.commit_manifest(oid, &manifest).await
    }

    /// 确保一片分片已在最终路径。
    ///
    /// 同内容分片（同 `chunk_oid`）已存在且大小一致时直接复用；不同逻辑对象的并发
    /// 上传靠分片锁串行化共享的 `tmp/chunks/<chunk_oid>`。
    async fn ensure_chunk(
        &self,
        chunk_oid: &Oid,
        local_chunk: &Path,
        chunk_len: u64,
    ) -> Result<(), StoreError> {
        let lock = self.chunk_lock(chunk_oid).await;
        let _guard = lock.lock().await;

        let remote_chunk = self.remote_chunk(chunk_oid);
        match self.blob.stat(&remote_chunk).await.map_err(map_blob_error)? {
            Some(existing) if existing == chunk_len => {
                tracing::debug!(chunk = %chunk_oid, size = chunk_len, "分片已存在且大小一致，复用");
                return Ok(());
            },
            Some(existing) => {
                // 路径由内容哈希唯一确定，同名但大小不符说明旧分片已损坏；删掉后按
                // 正确内容重传，让引用它的清单都能恢复可读。
                tracing::warn!(
                    chunk = %chunk_oid,
                    expected = chunk_len,
                    actual = existing,
                    "已有分片大小不符，删除后重传"
                );
                match self.blob.delete(&remote_chunk).await {
                    Ok(()) | Err(BlobError::NotFound { .. }) => {},
                    Err(err) => return Err(map_blob_error(err)),
                }
            },
            None => {},
        }

        let tmp = self.remote_tmp_chunk(chunk_oid);
        self.remove_remote_quietly(&tmp, "上传前清理分片中转文件").await;
        let dir = self.remote_chunk_dir(chunk_oid);
        let outcome = async {
            self.blob.put_file(&tmp, local_chunk).await.map_err(map_blob_error)?;
            self.blob.mkdir_all(&dir).await.map_err(map_blob_error)?;
            match self.blob.move_file(&tmp, &remote_chunk, Overwrite::Forbid).await {
                Ok(()) => {},
                Err(err @ BlobError::AlreadyExists { .. }) => {
                    let existing =
                        self.blob.stat(&remote_chunk).await.map_err(map_blob_error)?;
                    if existing == Some(chunk_len) {
                        tracing::debug!(chunk = %chunk_oid, error = %err, "分片 move 目标已存在，按幂等上传处理");
                        self.remove_remote_quietly(&tmp, "分片 move 冲突后清理中转文件").await;
                        return Ok(());
                    }
                    return Err(StoreError::Backend {
                        message: format!(
                            "分片 {chunk_oid} move 冲突但目标大小不符：{existing:?}"
                        ),
                        source: None,
                    });
                },
                Err(err) => return Err(map_blob_error(err)),
            }
            let existing = self.blob.stat(&remote_chunk).await.map_err(map_blob_error)?;
            if existing != Some(chunk_len) {
                return Err(StoreError::Backend {
                    message: format!(
                        "分片 {chunk_oid} 上传后回读大小不符：期望 {chunk_len}，实际 {existing:?}"
                    ),
                    source: None,
                });
            }
            Ok(())
        }
        .await;
        if outcome.is_err() {
            self.remove_remote_quietly(&tmp, "分片上传失败后清理中转文件").await;
        }
        outcome
    }

    /// 把清单写到 `tmp/manifests/<oid>` 再 `move` 到最终路径；成功是对象提交点。
    async fn commit_manifest(&self, oid: &Oid, manifest: &Manifest) -> Result<(), StoreError> {
        let bytes = manifest.to_bytes().map_err(|err| StoreError::Backend {
            message: format!("序列化清单失败：{err}"),
            source: Some(Box::new(err)),
        })?;
        if bytes.len() > MAX_MANIFEST_BYTES {
            // 超过读取上限的清单写出去就再也读不回来，必须在提交前拦住。
            return Err(StoreError::Backend {
                message: format!("清单大小 {} 超过上限 {MAX_MANIFEST_BYTES} 字节", bytes.len()),
                source: None,
            });
        }
        let (temp, mut file) = LocalTempFile::create_file("manifest-upload").await?;
        file.write_all(&bytes).await.map_err(|err| StoreError::io(temp.path(), err))?;
        file.flush().await.map_err(|err| StoreError::io(temp.path(), err))?;
        drop(file);

        let tmp_dir = self.remote_tmp_manifests_dir();
        self.blob.mkdir_all(&tmp_dir).await.map_err(map_blob_error)?;
        let tmp = self.remote_tmp_manifest(oid);
        let remote = self.remote_manifest(oid);
        let dir = self.remote_manifest_dir(oid);
        self.remove_remote_quietly(&tmp, "上传前清理清单中转文件").await;

        let outcome = async {
            self.blob.put_file(&tmp, temp.path()).await.map_err(map_blob_error)?;
            self.blob.mkdir_all(&dir).await.map_err(map_blob_error)?;
            match self.blob.move_file(&tmp, &remote, Overwrite::Forbid).await {
                Ok(()) => {},
                Err(err @ BlobError::AlreadyExists { .. }) => {
                    // 另一个写入者已提交同 oid 清单：必须读回校验通过才算幂等成功。
                    match self.load_manifest(oid).await? {
                        Some(_) => {
                            tracing::debug!(manifest = %remote, error = %err, "清单 move 目标已存在，按幂等提交处理");
                            self.remove_remote_quietly(&tmp, "清单 move 冲突后清理中转文件").await;
                            return Ok(());
                        },
                        None => {
                            return Err(StoreError::Backend {
                                message: format!("清单 move 冲突但回读 {remote} 不存在"),
                                source: None,
                            });
                        },
                    }
                },
                Err(err) => return Err(map_blob_error(err)),
            }
            match self.load_manifest(oid).await? {
                Some(_) => Ok(()),
                None => Err(StoreError::Backend {
                    message: format!("清单上传后回读 {remote} 不存在"),
                    source: None,
                }),
            }
        }
        .await;
        if outcome.is_err() {
            self.remove_remote_quietly(&tmp, "清单上传失败后清理中转文件").await;
        }
        outcome
    }

    /// 按对象布局分发下载：直接对象优先，其次分片清单。
    ///
    /// 成功时清理可能残留的分片 sidecar；失败时统一处理本地文件：可续传失败保留
    /// `dest`（直接对象前缀或已校验分片）与分片 sidecar 供下次继续，其它失败删除
    /// `dest` 与 sidecar，避免半截对象被误当成完整对象。
    async fn fetch_inner(&self, oid: &Oid, dest: &Path) -> Result<(), StoreError> {
        let sidecar = chunk_sidecar_path(dest);
        let outcome = async {
            // 直接对象优先，理由同 exists_inner：直接对象布局是常态，避免无谓的清单读取。
            let remote = self.remote_object(oid);
            if let Some(size) = self.blob.stat(&remote).await.map_err(map_blob_error)? {
                Span::current().record("bytes", size);
                return self.fetch_direct(oid, size, dest).await;
            }
            if let Some(manifest) = self.load_manifest(oid).await? {
                // 在 fetch 的 span 上补逻辑对象总大小，便于核对「下载了多少字节」。
                Span::current().record("bytes", manifest.size);
                return self.fetch_chunked(oid, &manifest, dest).await;
            }
            Err(StoreError::NotFound { oid: oid.clone() })
        }
        .await;

        match &outcome {
            Ok(()) => {
                // 直接对象成功时也可能残留上一次分片下载留下的 sidecar，一并清理。
                remove_file_quietly(&sidecar).await;
            },
            Err(err) if !err.is_resumable() => {
                // 不可续传的失败不能留下可能被误认为完整对象的本地文件；可续传失败则
                // 保留 dest（直接对象前缀或已校验分片）和分片 sidecar，下次从这里继续。
                remove_file_quietly(dest).await;
                remove_file_quietly(&sidecar).await;
            },
            Err(_) => {},
        }
        outcome
    }

    /// 直接对象下载：后端按 dest 已有长度做 Range 续传，成功后整对象 sha256 复核。
    ///
    /// 失败清理统一在 [`Self::fetch_inner`]：可续传的 [`StoreError::Interrupted`]
    /// 保留 dest，其余错误删除。
    async fn fetch_direct(&self, oid: &Oid, size: u64, dest: &Path) -> Result<(), StoreError> {
        ensure_parent_dir(dest).await?;
        let remote = self.remote_object(oid);
        match self.blob.get_file(&remote, dest, size).await {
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

    /// 分片对象下载入口：确保父目录并安装 sidecar 生命周期守卫，再把实际下载交给
    /// [`Self::fetch_chunked_inner`]。
    ///
    /// 守卫在 future 被取消或不可续传失败时删除当前 sidecar；可续传失败时解除守卫
    /// 保留 sidecar，与上层保留 `dest` 的语义一致。
    async fn fetch_chunked(
        &self,
        oid: &Oid,
        manifest: &Manifest,
        dest: &Path,
    ) -> Result<(), StoreError> {
        ensure_parent_dir(dest).await?;
        let sidecar = chunk_sidecar_path(dest);
        let mut guard = SidecarGuard::new(sidecar.clone());
        let outcome = self.fetch_chunked_inner(oid, manifest, dest, &sidecar).await;
        if let Err(err) = &outcome
            && err.is_resumable()
        {
            guard.keep();
        }
        outcome
    }

    /// 分片对象下载：dest 追加完整分片，当前分片先写入确定性 sidecar 再单遍校验
    /// 并追加；最后校验总大小与整对象 sha256。
    ///
    /// sidecar 位于 dest 同目录、文件名 `dest + ".chunks.part"`（后缀仍是 `.part`，
    /// 启动清理的 `Cache::sweep` 会回收超龄残留）。已有 dest 前缀先按分片边界截断并
    /// 逐片校验，只有校验通过的前缀才保留；当前分片在 sidecar 中续传，追加时边写边
    /// 算分片哈希，不符则截断回分片起点重下。可续传失败由上位保留 dest 与 sidecar；
    /// 其它失败由 `fetch_inner` 清理两者。
    async fn fetch_chunked_inner(
        &self,
        oid: &Oid,
        manifest: &Manifest,
        dest: &Path,
        sidecar: &Path,
    ) -> Result<(), StoreError> {
        let mut dest_file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dest)
            .await
            .map_err(|err| StoreError::io(dest, err))?;
        let dest_len = dest_file.metadata().await.map_err(|err| StoreError::io(dest, err))?.len();
        if dest_len > manifest.size {
            return Err(corrupt_object(
                oid,
                format!("本地目标已有 {dest_len} 字节，超过对象大小 {}", manifest.size),
            ));
        }

        // dest 只应停在分片边界；尾部不完整的字节没有通过分片校验，丢弃后按当前
        // 分片重新下载（一般来自追加中途被取消或异常中断）。
        let (mut complete_count, mut prefix_len) = completed_prefix(manifest, dest_len);
        if dest_len > prefix_len {
            dest_file.set_len(prefix_len).await.map_err(|err| StoreError::io(dest, err))?;
        }

        let mut whole_hasher = Some(Sha256Writer::new());
        let mut buffer = vec![0_u8; HASH_BUFFER_BYTES];
        let mut offset = 0_u64;
        for (index, chunk) in manifest.chunks[..complete_count].iter().enumerate() {
            dest_file
                .seek(SeekFrom::Start(offset))
                .await
                .map_err(|err| StoreError::io(dest, err))?;
            let mut chunk_hasher = Sha256Writer::new();
            let mut remaining = chunk.size;
            while remaining > 0 {
                let want =
                    if remaining < buffer.len() as u64 { remaining as usize } else { buffer.len() };
                let read = dest_file
                    .read(&mut buffer[..want])
                    .await
                    .map_err(|err| StoreError::io(dest, err))?;
                if read == 0 {
                    return Err(corrupt_object(
                        oid,
                        format!("本地目标在分片 {} 处提前结束（还差 {remaining} 字节）", chunk.oid),
                    ));
                }
                chunk_hasher.update(&buffer[..read]);
                if let Some(hasher) = whole_hasher.as_mut() {
                    hasher.update(&buffer[..read]);
                }
                remaining -= read as u64;
            }
            let digest = chunk_hasher.finish();
            if digest != chunk.oid.as_str() {
                // 已落盘的分片与清单不符：截断回该分片起点重下一次，而不是把坏
                // 字节继续拼进去；重下仍不符会在后面返回 HashMismatch。
                dest_file.set_len(offset).await.map_err(|err| StoreError::io(dest, err))?;
                remove_file_quietly(sidecar).await;
                complete_count = index;
                prefix_len = offset;
                whole_hasher = None;
                break;
            }
            offset += chunk.size;
        }

        let mut expected_len = prefix_len;
        if complete_count < manifest.chunks.len() {
            for chunk in &manifest.chunks[complete_count..] {
                // 先检查并（必要时）重置当前分片的 sidecar：过长或不可读的旧文件
                // 不能交给 get_file 当 Range 起点，否则会把 416 越界当永久错误。
                let (mut active_sidecar, mut temp_guard, mut sidecar_len) =
                    prepare_sidecar(sidecar, chunk.size).await;
                let mut retries = 0_u8;
                loop {
                    if sidecar_len != Some(chunk.size) {
                        self.fetch_chunk_sidecar(oid, chunk, &active_sidecar).await?;
                    }
                    dest_file
                        .seek(SeekFrom::Start(expected_len))
                        .await
                        .map_err(|err| StoreError::io(dest, err))?;
                    let chunk_digest = append_sidecar_with_hash(
                        dest,
                        &mut dest_file,
                        &active_sidecar,
                        &mut whole_hasher,
                        &mut buffer,
                    )
                    .await?;
                    if chunk_digest == chunk.oid.as_str() {
                        dest_file.flush().await.map_err(|err| StoreError::io(dest, err))?;
                        expected_len = expected_len.saturating_add(chunk.size);
                        break;
                    }
                    // 分片校验不符：截断回本分片起点并丢弃 sidecar；重下一次仍不符
                    // 才返回 HashMismatch。
                    dest_file
                        .set_len(expected_len)
                        .await
                        .map_err(|err| StoreError::io(dest, err))?;
                    whole_hasher = None;
                    if retries >= 1 {
                        return Err(StoreError::hash_mismatch(&chunk.oid, &chunk_digest));
                    }
                    retries += 1;
                    if reset_sidecar(&active_sidecar).await.is_err() {
                        active_sidecar = fresh_sidecar_path(&active_sidecar);
                        temp_guard = Some(SidecarGuard::new(active_sidecar.clone()));
                    }
                    sidecar_len = None;
                }
                // sidecar 清理失败只告警：分片已校验并追加进 dest，清理失败不能导致
                // 上层删除整个有效前缀；下一分片使用前会再次校验/重置。
                remove_file_quietly(&active_sidecar).await;
                drop(temp_guard);
            }
        }

        dest_file.flush().await.map_err(|err| StoreError::io(dest, err))?;
        let actual_size =
            dest_file.metadata().await.map_err(|err| StoreError::io(dest, err))?.len();
        drop(dest_file);
        if actual_size != manifest.size {
            return Err(corrupt_object(
                oid,
                format!("拼接后大小 {actual_size} 与清单 {} 不符", manifest.size),
            ));
        }
        let whole_digest = match whole_hasher {
            Some(hasher) => hasher.finish(),
            None => hash_file(dest).await.map_err(|err| StoreError::io(dest, err))?,
        };
        if whole_digest != oid.as_str() {
            return Err(StoreError::hash_mismatch(oid, &whole_digest));
        }
        // 全部分片已校验并拼好；清掉可能残留的 sidecar。
        remove_file_quietly(sidecar).await;
        Ok(())
    }

    /// 把当前分片下载到 sidecar（不计算哈希，哈希由追加循环同步完成）。
    ///
    /// `get_file` 的 `dest` 已有长度会驱动后端 Range 续传；缺失分片按对象损坏
    /// 处理，可续传传输错误原样上抛。
    async fn fetch_chunk_sidecar(
        &self,
        oid: &Oid,
        chunk: &ManifestChunk,
        sidecar: &Path,
    ) -> Result<(), StoreError> {
        let remote = self.remote_chunk(&chunk.oid);
        match self.blob.get_file(&remote, sidecar, chunk.size).await {
            Ok(()) => {},
            Err(BlobError::NotFound { .. }) => {
                return Err(corrupt_object(oid, format!("清单引用的分片 {} 不存在", chunk.oid)));
            },
            Err(err) => return Err(map_blob_error(err)),
        }
        let actual_size =
            tokio::fs::metadata(sidecar).await.map_err(|err| StoreError::io(sidecar, err))?.len();
        if actual_size != chunk.size {
            return Err(corrupt_object(
                oid,
                format!("分片 {} 大小不符：期望 {}，实际 {actual_size}", chunk.oid, chunk.size),
            ));
        }
        Ok(())
    }

    async fn delete_inner(&self, oid: &Oid) -> Result<(), StoreError> {
        let manifest = self.remote_manifest(oid);
        let direct = self.remote_object(oid);
        // 直接对象先删、清单后删，两者都尝试：若先删清单再删直接对象，中途失败/崩溃
        // 会让旧的直接对象在清单消失后立刻「复活」。分片是共享内容，不在这里删除。
        let direct_result = self.delete_remote_file(&direct).await;
        let manifest_result = self.delete_remote_file(&manifest).await;
        direct_result?;
        manifest_result
    }

    /// 删除单个远端文件；不存在视为成功。
    async fn delete_remote_file(&self, remote: &str) -> Result<(), StoreError> {
        // 契约要求后端把「本来就不存在」折成成功；这里再兜一层，避免实现疏漏变成 502。
        match self.blob.delete(remote).await {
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
            let size = match tokio::fs::metadata(local_source).await {
                Ok(meta) => {
                    span.record("bytes", meta.len());
                    meta.len()
                },
                Err(err) => return Err(StoreError::io(local_source, err)),
            };
            self.put_inner(oid, local_source, size).instrument(span).await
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
        BlobError::Interrupted { message, source } => StoreError::Interrupted { message, source },
        BlobError::Io { path, source } => StoreError::Io { path, source },
        BlobError::Unimplemented { operation } => StoreError::Unimplemented { operation },
        err @ (BlobError::NotFound { .. } | BlobError::AlreadyExists { .. }) => {
            let message = err.to_string();
            StoreError::Backend { message, source: Some(Box::new(err)) }
        },
    }
}

/// 分片下载 sidecar 的确定性路径：与 `dest` 同目录，文件名追加 `.chunks.part`。
///
/// 后缀仍是 `.part`，缓存目录启动清理（`Cache::sweep` 递归删除超龄 `*.part`）会
/// 覆盖它；下一次对同一 `dest` 的 `fetch` 能发现并继续当前分片的进度。
fn chunk_sidecar_path(dest: &Path) -> PathBuf {
    let mut path = dest.as_os_str().to_os_string();
    path.push(".chunks.part");
    PathBuf::from(path)
}

/// 计算 `dest` 中已经完整落盘的分片数与前缀长度。
///
/// 只按分片边界计数；末尾不完整的字节不算任何分片，调用方会截断丢弃。
fn completed_prefix(manifest: &Manifest, dest_len: u64) -> (usize, u64) {
    let mut count = 0_usize;
    let mut len = 0_u64;
    for chunk in &manifest.chunks {
        let next = len.saturating_add(chunk.size);
        if next > dest_len {
            break;
        }
        len = next;
        count += 1;
    }
    (count, len)
}

/// 检查当前分片 sidecar 是否可复用，返回可用路径、一次性路径守卫与已有长度。
///
/// 不存在或未超过分片长度的 sidecar 直接复用做 Range 续传（长度等于分片时由追加
/// 循环校验后决定是否使用）；超长或元数据异常的文件先尝试重置为空，重置失败或路径
/// 不可读时改用响应私有的一次性 sidecar，避免把越界 offset 交给 `get_file`。
async fn prepare_sidecar(
    base: &Path,
    chunk_size: u64,
) -> (PathBuf, Option<SidecarGuard>, Option<u64>) {
    match tokio::fs::metadata(base).await {
        Ok(meta) if meta.is_file() && meta.len() <= chunk_size => {
            let len = if meta.len() == 0 { None } else { Some(meta.len()) };
            (base.to_path_buf(), None, len)
        },
        Ok(_) => {
            if reset_sidecar(base).await.is_ok() {
                (base.to_path_buf(), None, None)
            } else {
                let fresh = fresh_sidecar_path(base);
                tracing::warn!(
                    path = %base.display(),
                    fresh = %fresh.display(),
                    "分片 sidecar 超长或不可用且无法重置，改用一次性 sidecar"
                );
                (fresh.clone(), Some(SidecarGuard::new(fresh)), None)
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => (base.to_path_buf(), None, None),
        Err(err) => {
            let fresh = fresh_sidecar_path(base);
            tracing::warn!(
                path = %base.display(),
                fresh = %fresh.display(),
                error = %err,
                "读取分片 sidecar 元数据失败，改用一次性 sidecar"
            );
            (fresh.clone(), Some(SidecarGuard::new(fresh)), None)
        },
    }
}

/// 生成与 `base` 同目录、后缀仍为 `.part` 的一次性 sidecar 路径。
fn fresh_sidecar_path(base: &Path) -> PathBuf {
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut random = [0_u8; 8];
    let suffix = match getrandom::fill(&mut random) {
        Ok(()) => format!("{}-{seq}-{}", std::process::id(), hex::encode(random)),
        Err(_) => format!("{}-{seq}", std::process::id()),
    };
    base.with_extension(format!("{suffix}.part"))
}

/// 把 sidecar 重置为空文件：优先删除，删不掉（如被占用）时退化为截断。
async fn reset_sidecar(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(remove_err) => {
            match tokio::fs::OpenOptions::new().write(true).truncate(true).open(path).await {
                Ok(_) => Ok(()),
                Err(_) => Err(remove_err),
            }
        },
    }
}

/// 把 sidecar 追加到 `dest`，同时计算分片 sha256 并累计整对象哈希。
///
/// 分片内容在写入过程中同步校验；调用方发现哈希不符时必须把 `dest` 截断回分片
/// 起点，不能留下未校验的字节。
async fn append_sidecar_with_hash(
    dest: &Path,
    dest_file: &mut tokio::fs::File,
    sidecar: &Path,
    whole_hasher: &mut Option<Sha256Writer>,
    buffer: &mut [u8],
) -> Result<String, StoreError> {
    let mut sidecar_file =
        tokio::fs::File::open(sidecar).await.map_err(|err| StoreError::io(sidecar, err))?;
    let mut chunk_hasher = Sha256Writer::new();
    loop {
        let read = sidecar_file.read(buffer).await.map_err(|err| StoreError::io(sidecar, err))?;
        if read == 0 {
            break;
        }
        chunk_hasher.update(&buffer[..read]);
        if let Some(hasher) = whole_hasher.as_mut() {
            hasher.update(&buffer[..read]);
        }
        dest_file.write_all(&buffer[..read]).await.map_err(|err| StoreError::io(dest, err))?;
    }
    Ok(chunk_hasher.finish())
}

/// 删掉校验失败的本地下载结果；失败只告警，别盖住真正的哈希错误。
async fn remove_file_quietly(path: &Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {},
        Err(err) if err.kind() == ErrorKind::NotFound => {},
        Err(err) => tracing::warn!(path = %path.display(), error = %err, "清理本地下载结果失败"),
    }
}

/// 分片下载 sidecar 的清理守卫：离开作用域时删除，可续传失败时通过 [`Self::keep`]
/// 解除删除以保留当前分片进度。
///
/// 与 [`LocalTempFile`] 一样用同步 unlink：Drop 不能 await，且一次 unlink 与内存
/// 分配同量级；删不掉的残留会由启动 `Cache::sweep` 按超龄 `.part` 回收。
struct SidecarGuard {
    /// sidecar 路径。
    path: PathBuf,
    /// 是否仍由 Drop 负责删除。
    armed: bool,
}

impl SidecarGuard {
    /// 绑定一个需要在离开作用域时删除的 sidecar 路径。
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    /// 可续传失败：保留 sidecar，解除 Drop 删除。
    fn keep(&mut self) {
        self.armed = false;
    }
}

impl Drop for SidecarGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => {},
            Err(err) if err.kind() == ErrorKind::NotFound => {},
            Err(err) => tracing::warn!(
                path = %self.path.display(),
                error = %err,
                "清理分片 sidecar 失败，留给启动扫描"
            ),
        }
    }
}

/// 确保下载目标 `dest` 的父目录存在。
async fn ensure_parent_dir(dest: &Path) -> Result<(), StoreError> {
    if let Some(parent) = dest.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await.map_err(|err| StoreError::io(parent, err))?;
    }
    Ok(())
}

/// 对象已提交但分片/清单数据损坏或缺失时的统一错误；不能伪装成 NotFound。
fn corrupt_object(oid: &Oid, reason: impl Into<String>) -> StoreError {
    StoreError::Backend {
        message: format!("对象 {oid} 的分片数据损坏：{}", reason.into()),
        source: None,
    }
}

/// 打开本地文件并最多读取 `max_bytes + 1` 字节，超过上限返回 IO 错误。
async fn read_limited(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let file = tokio::fs::File::open(path).await?;
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut limited = file.take(limit);
    let mut bytes = Vec::new();
    limited.read_to_end(&mut bytes).await?;
    if bytes.len() > max_bytes {
        return Err(std::io::Error::other(format!("文件超过 {max_bytes} 字节上限")));
    }
    Ok(bytes)
}

/// 进程内自增序号，保证并发 put/fetch 的本地临时文件名互不碰撞。
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 本地临时文件守卫：离开作用域时删除，覆盖成功、失败与 future 取消三条路径。
///
/// 文件落在 [`crate::cache::transient_dir`] 专用目录下（启动 `Cache::sweep` 会递归
/// 清理超龄 `*.part`，SIGKILL 残留不会永远占盘）；文件名带 pid、进程内序号与随机
/// 8 字节，创建用 `create_new` + 0600，降低可预测路径与权限窗口。与
/// `http::transfer` 的 `TempPath` 一样用同步 unlink：Drop 不能 await，且一次 unlink
/// 与内存分配同量级。
struct LocalTempFile {
    path: PathBuf,
}

impl LocalTempFile {
    /// 在专用中转目录安全创建一个空文件，返回清理守卫。
    async fn create(tag: &str) -> Result<Self, StoreError> {
        let (path, file) = open_unique(tag).await?;
        drop(file);
        Ok(Self { path })
    }

    /// 同 [`create`](Self::create)，同时返回已打开的写入句柄。
    async fn create_file(tag: &str) -> Result<(Self, tokio::fs::File), StoreError> {
        let (path, file) = open_unique(tag).await?;
        Ok((Self { path }, file))
    }

    /// 本地临时文件路径。
    fn path(&self) -> &Path {
        &self.path
    }
}

/// 在专用中转目录下以不可预测路径独占创建一个 0600 文件。
async fn open_unique(tag: &str) -> Result<(PathBuf, tokio::fs::File), StoreError> {
    let dir = crate::cache::transient_dir();
    tokio::fs::create_dir_all(&dir).await.map_err(|err| StoreError::io(&dir, err))?;
    let pid = std::process::id();
    for _ in 0..8 {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut random = [0_u8; 8];
        getrandom::fill(&mut random).map_err(|err| StoreError::Backend {
            message: format!("生成本地临时文件名失败：{err}"),
            source: Some(Box::new(err)),
        })?;
        let path = dir.join(format!("store-{pid}-{seq}-{}-{tag}.part", hex::encode(random)));
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&path).await {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {},
            Err(err) => return Err(StoreError::io(&path, err)),
        }
    }
    Err(StoreError::Backend {
        message: "多次尝试后仍无法创建唯一的本地临时文件".to_owned(),
        source: None,
    })
}

impl Drop for LocalTempFile {
    fn drop(&mut self) {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {},
            Err(err) if err.kind() == ErrorKind::NotFound => {},
            Err(err) => {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %err,
                    "清理本地存储临时文件失败"
                );
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use super::{CasStore, LocalTempFile};
    use crate::store::{
        BlobError, BlobFuture, BlobStore, ChunkSizeError, DEFAULT_CHUNK_SIZE_BYTES, ObjectStore,
        Oid, Overwrite, Sha256Writer, StoreError, hash_file,
    };
    use tempfile::TempDir;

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
        rewrite_source_on_put: Mutex<Option<(PathBuf, Vec<u8>)>>,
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

        fn insert_file(&self, path: &str, contents: &[u8]) {
            self.inner
                .files
                .lock()
                .expect("锁内存文件表")
                .insert(path.to_owned(), contents.to_vec());
        }

        fn remove_file(&self, path: &str) -> Option<Vec<u8>> {
            self.inner.files.lock().expect("锁内存文件表").remove(path)
        }

        fn clear_calls(&self) {
            self.inner.calls.lock().expect("锁调用记录").clear();
        }

        fn rewrite_source_on_next_put_file(&self, path: PathBuf, contents: Vec<u8>) {
            *self.inner.rewrite_source_on_put.lock().expect("锁改写注入") = Some((path, contents));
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
                let rewrite = self.inner.rewrite_source_on_put.lock().expect("锁改写注入").take();
                if let Some((source_path, replacement)) = rewrite {
                    tokio::fs::write(&source_path, replacement)
                        .await
                        .map_err(|source| BlobError::Io { path: source_path.clone(), source })?;
                }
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

    /// 按给定前缀创建临时目录；`tempfile::TempDir` 在 Drop 时递归清理。
    fn tempdir(prefix: &str) -> TempDir {
        tempfile::Builder::new().prefix(prefix).tempdir().expect("创建临时目录")
    }

    /// 写一个内容寻址夹具并返回 `(oid, 路径)`。
    async fn fixture(dir: &TempDir, contents: &[u8]) -> (Oid, PathBuf) {
        fixture_named(dir, "source.bin", contents).await
    }

    /// 与 [`fixture`] 相同，但允许指定文件名以同时保存多个夹具。
    async fn fixture_named(dir: &TempDir, name: &str, contents: &[u8]) -> (Oid, PathBuf) {
        let path = dir.path().join(name);
        tokio::fs::write(&path, contents).await.expect("写入夹具");
        let digest = hash_file(&path).await.expect("计算夹具哈希");
        (Oid::parse(&digest).expect("合法 oid"), path)
    }

    /// 计算一段字节的 sha256 作为分片 oid。
    fn chunk_oid(contents: &[u8]) -> Oid {
        let mut writer = Sha256Writer::new();
        writer.update(contents);
        Oid::parse(&writer.finish()).expect("合法分片 oid")
    }

    /// 造出长度与内容都可复现的测试数据。
    fn patterned(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|index| seed.wrapping_add((index % 251) as u8)).collect()
    }

    /// 用指定分片阈值构造 `CasStore`。
    fn store_with_chunk_size(blob: MemoryBlob, chunk_size: u64) -> CasStore<MemoryBlob> {
        CasStore::new(blob, "/apps/bdpan/lfs", "/apps/bdpan/lfs/tmp")
            .with_chunk_size(chunk_size)
            .expect("合法 chunk 大小")
    }

    #[test]
    fn given_oid_when_remote_paths_then_reuse_object_path_and_trim_root() {
        let oid = Oid::parse(&format!("{}{}", "aabbccdd", "0".repeat(56))).expect("合法 oid");
        let store = CasStore::<()>::new((), "/apps/bdpan/lfs/", "/apps/bdpan/lfs/tmp/");

        assert_eq!(store.remote_object(&oid), format!("/apps/bdpan/lfs/objects/aa/bb/{oid}"));
        assert_eq!(store.remote_object_dir(&oid), "/apps/bdpan/lfs/objects/aa/bb");
        assert_eq!(store.remote_manifest(&oid), format!("/apps/bdpan/lfs/manifests/aa/bb/{oid}"));
        assert_eq!(store.remote_manifest_dir(&oid), "/apps/bdpan/lfs/manifests/aa/bb");
        assert_eq!(store.remote_chunk(&oid), format!("/apps/bdpan/lfs/chunks/aa/bb/{oid}"));
        assert_eq!(store.remote_chunk_dir(&oid), "/apps/bdpan/lfs/chunks/aa/bb");
        assert_eq!(store.remote_tmp(&oid), format!("/apps/bdpan/lfs/tmp/{oid}"));
        assert_eq!(store.remote_tmp_chunk(&oid), format!("/apps/bdpan/lfs/tmp/chunks/{oid}"));
        assert_eq!(store.remote_tmp_manifest(&oid), format!("/apps/bdpan/lfs/tmp/manifests/{oid}"));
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

    /// move 冲突但目标已可见时 put 应幂等成功并清理中转文件。
    #[tokio::test]
    async fn given_move_conflict_with_object_visible_when_put_then_idempotent_and_tmp_removed() {
        let dir = tempdir("netdisk-lfs-cas");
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

    /// move 冲突且目标不存在时 put 应报后端错误并清理中转文件。
    #[tokio::test]
    async fn given_move_conflict_without_object_when_put_then_backend_error_and_tmp_removed() {
        let dir = tempdir("netdisk-lfs-cas");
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

    /// stat 后对象消失时 fetch 应报 `NotFound` 且不留目标文件。
    #[tokio::test]
    async fn given_object_vanishes_after_stat_when_fetch_then_not_found_and_dest_removed() {
        let dir = tempdir("netdisk-lfs-cas");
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

    #[test]
    fn given_chunk_size_zero_when_with_chunk_size_then_rejected_and_default_is_2gib() {
        let store = CasStore::<()>::new((), "/apps/bdpan/lfs", "/apps/bdpan/lfs/tmp");

        assert_eq!(DEFAULT_CHUNK_SIZE_BYTES, 2 * 1024 * 1024 * 1024);
        assert_eq!(store.chunk_size_bytes(), DEFAULT_CHUNK_SIZE_BYTES);
        assert_eq!(store.with_chunk_size(0).expect_err("0 应被拒绝"), ChunkSizeError);
        let custom = CasStore::<()>::new((), "/apps/bdpan/lfs", "/apps/bdpan/lfs/tmp")
            .with_chunk_size(4096)
            .expect("非零 chunk 大小");
        assert_eq!(custom.chunk_size_bytes(), 4096);
    }

    /// 对象大小跨过分片阈值时布局应从直接对象切换为 manifest。
    #[tokio::test]
    async fn given_sizes_around_threshold_when_put_then_layout_switches_at_threshold() {
        const CHUNK: u64 = 4096;
        let dir = tempdir("netdisk-lfs-cas-threshold");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK);
        let cases: [(&str, usize, bool); 4] = [
            ("empty.bin", 0, false),
            ("small.bin", 100, false),
            ("equal.bin", CHUNK as usize, false),
            ("over.bin", CHUNK as usize + 1, true),
        ];

        for (name, len, expect_chunked) in cases {
            let contents = patterned(len, 7);
            let (oid, source) = fixture_named(&dir, name, &contents).await;
            store.put(&oid, &source).await.expect("上传对象");

            assert_eq!(
                blob.file(&store.remote_object(&oid)).is_some(),
                !expect_chunked,
                "{name} 的直接对象布局与阈值判定不符"
            );
            assert_eq!(
                blob.file(&store.remote_manifest(&oid)).is_some(),
                expect_chunked,
                "{name} 的清单布局与阈值判定不符"
            );
            assert_eq!(
                store.exists(&oid).await.expect("探测").map(|meta| meta.size),
                Some(len as u64)
            );
            let dest = dir.path().join(format!("{name}.out"));
            store.fetch(&oid, &dest).await.expect("下载对象");
            assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
        }
    }

    /// 超过阈值的大对象应上传分片与清单并完整回读。
    #[tokio::test]
    async fn given_multichunk_object_when_put_then_manifest_and_fetch_roundtrip() {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-multichunk");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let data = patterned(CHUNK * 3 + 100, 11);
        let (oid, source) = fixture(&dir, &data).await;

        store.put(&oid, &source).await.expect("上传分片对象");

        assert_eq!(blob.file(&store.remote_object(&oid)), None, "分片对象不应有直接副本");
        let manifest_bytes = blob.file(&store.remote_manifest(&oid)).expect("应有清单");
        let manifest: serde_json::Value =
            serde_json::from_slice(&manifest_bytes).expect("清单 JSON");
        assert_eq!(manifest["version"], 1);
        assert_eq!(manifest["oid"], oid.as_str());
        assert_eq!(manifest["size"], data.len() as u64);
        assert_eq!(manifest["chunk_size"], CHUNK as u64);
        let chunks = manifest["chunks"].as_array().expect("chunks 数组");
        let expected_slices: Vec<&[u8]> = data.chunks(CHUNK).collect();
        let expected: Vec<(Oid, &[u8])> =
            expected_slices.iter().map(|piece| (chunk_oid(piece), *piece)).collect();
        assert_eq!(chunks.len(), expected.len());
        for (index, chunk) in chunks.iter().enumerate() {
            let (expected_oid, piece) = &expected[index];
            assert_eq!(chunk["oid"], expected_oid.as_str());
            assert_eq!(chunk["size"], piece.len() as u64);
            assert_eq!(blob.file(&store.remote_chunk(expected_oid)), Some((*piece).to_vec()));
        }
        assert_eq!(
            store.exists(&oid).await.expect("探测").map(|meta| meta.size),
            Some(data.len() as u64)
        );
        let dest = dir.path().join("out.bin");
        store.fetch(&oid, &dest).await.expect("下载分片对象");
        assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), data);
    }

    /// 重复内容的分片应只上传一次物理分片。
    #[tokio::test]
    async fn given_repeated_chunk_content_when_put_then_physical_chunk_uploaded_once() {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-reuse");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let repeated = patterned(CHUNK, 21);
        let tail = patterned(123, 99);
        let mut data = Vec::new();
        data.extend_from_slice(&repeated);
        data.extend_from_slice(&repeated);
        data.extend_from_slice(&tail);
        let (oid, source) = fixture(&dir, &data).await;

        store.put(&oid, &source).await.expect("上传分片对象");

        let repeated_oid = chunk_oid(&repeated);
        let expected_call = format!("put_file {}", store.remote_tmp_chunk(&repeated_oid));
        let uploads = blob.calls().iter().filter(|call| call.as_str() == expected_call).count();
        assert_eq!(uploads, 1, "同内容分片只应上传一次：{:?}", blob.calls());
        let manifest: serde_json::Value =
            serde_json::from_slice(&blob.file(&store.remote_manifest(&oid)).expect("应有清单"))
                .expect("清单 JSON");
        let chunks = manifest["chunks"].as_array().expect("chunks 数组");
        assert_eq!(chunks[0]["oid"], chunks[1]["oid"]);
        assert_eq!(chunks[0]["oid"], repeated_oid.as_str());
    }

    /// 已由其它对象上传的分片应复用，只补缺失分片。
    #[tokio::test]
    async fn given_shared_chunk_from_other_object_when_put_then_only_missing_chunks_uploaded() {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-partial");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let first = patterned(CHUNK, 31);
        let second = patterned(CHUNK, 32);
        let third = patterned(CHUNK, 33);
        let mut first_data = first.clone();
        first_data.extend_from_slice(&second);
        let mut second_data = first.clone();
        second_data.extend_from_slice(&third);
        let (first_oid, first_source) = fixture_named(&dir, "first.bin", &first_data).await;
        let (second_oid, second_source) = fixture_named(&dir, "second.bin", &second_data).await;

        store.put(&first_oid, &first_source).await.expect("上传第一个对象");
        blob.clear_calls();
        store.put(&second_oid, &second_source).await.expect("上传第二个对象");

        let shared_call = format!("put_file {}", store.remote_tmp_chunk(&chunk_oid(&first)));
        assert_eq!(
            blob.calls().iter().filter(|call| call.as_str() == shared_call).count(),
            0,
            "已存在的共享分片不应重复上传：{:?}",
            blob.calls()
        );
        let missing_call = format!("put_file {}", store.remote_tmp_chunk(&chunk_oid(&third)));
        assert_eq!(
            blob.calls().iter().filter(|call| call.as_str() == missing_call).count(),
            1,
            "缺失分片应上传一次：{:?}",
            blob.calls()
        );
        let first_dest = dir.path().join("first.out");
        store.fetch(&first_oid, &first_dest).await.expect("共享分片未被破坏时仍可读");
        assert_eq!(tokio::fs::read(&first_dest).await.expect("读取下载结果"), first_data);
    }

    /// 清单已存在时重复 put 应幂等且不重新上传分片。
    #[tokio::test]
    async fn given_manifest_exists_when_put_again_then_idempotent_without_reupload() {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-idempotent-chunked");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let data = patterned(CHUNK * 2 + 10, 101);
        let (oid, source) = fixture(&dir, &data).await;
        store.put(&oid, &source).await.expect("首次上传");
        blob.clear_calls();

        store.put(&oid, &source).await.expect("重复上传应幂等成功");

        assert!(
            blob.calls().iter().all(|call| !call.starts_with("put_file")),
            "幂等上传不应再上传分片：{:?}",
            blob.calls()
        );
        assert!(
            blob.calls().iter().all(|call| !call.starts_with("move_file")),
            "幂等上传不应再 move 文件：{:?}",
            blob.calls()
        );
    }

    /// 清单被删除后 exists/fetch 应回退到直接对象或报不存在。
    #[tokio::test]
    async fn given_manifest_removed_when_exists_and_fetch_then_direct_fallback_or_not_found() {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-missing-manifest");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let data = patterned(CHUNK * 2, 41);
        let (oid, source) = fixture(&dir, &data).await;
        store.put(&oid, &source).await.expect("上传分片对象");
        assert!(blob.remove_file(&store.remote_manifest(&oid)).is_some());

        assert_eq!(store.exists(&oid).await.expect("探测"), None);
        let dest = dir.path().join("out.bin");
        let err = store.fetch(&oid, &dest).await.expect_err("无清单且无直接对象应 NotFound");
        assert!(matches!(err, StoreError::NotFound { .. }), "实际错误：{err}");
        assert!(!dest.exists());
        assert!(
            blob.file(&store.remote_chunk(&chunk_oid(&data[..CHUNK]))).is_some(),
            "清单缺失不自动删除共享分片"
        );

        // 无清单时按现有直接对象布局读取。
        blob.insert_file(&store.remote_object(&oid), &data);
        assert_eq!(
            store.exists(&oid).await.expect("探测直接对象").map(|meta| meta.size),
            Some(data.len() as u64)
        );
        store.fetch(&oid, &dest).await.expect("无清单应走直接对象");
        assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), data);
    }

    /// 清单损坏且无直接对象时 exists/fetch 应报错。
    #[tokio::test]
    async fn given_corrupt_manifest_without_direct_object_when_exists_or_fetch_then_error() {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-corrupt-manifest");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let data = patterned(CHUNK * 2 + 5, 51);
        let (oid, source) = fixture(&dir, &data).await;
        store.put(&oid, &source).await.expect("上传分片对象");
        blob.insert_file(&store.remote_manifest(&oid), b"{not valid json");

        let err = store.exists(&oid).await.expect_err("损坏清单应报错而不是当作不存在");
        assert!(matches!(err, StoreError::Backend { .. }), "实际错误：{err}");
        let dest = dir.path().join("out.bin");
        let fetch_err = store.fetch(&oid, &dest).await.expect_err("损坏清单应报错");
        assert!(matches!(fetch_err, StoreError::Backend { .. }), "实际错误：{fetch_err}");
        assert!(!dest.exists());
    }

    /// 分片缺失时 fetch 应报非 `NotFound` 错误并删除目标文件。
    #[tokio::test]
    async fn given_chunk_missing_when_fetch_then_error_not_not_found_and_dest_removed() {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-missing-chunk");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let data = patterned(CHUNK * 2 + 7, 61);
        let (oid, source) = fixture(&dir, &data).await;
        store.put(&oid, &source).await.expect("上传分片对象");
        let missing_chunk = chunk_oid(&data[..CHUNK]);
        assert!(blob.remove_file(&store.remote_chunk(&missing_chunk)).is_some());

        assert_eq!(
            store.exists(&oid).await.expect("存在性只取决于清单").map(|meta| meta.size),
            Some(data.len() as u64)
        );
        let dest = dir.path().join("out.bin");
        let err = store.fetch(&oid, &dest).await.expect_err("缺失分片应报错");
        assert!(matches!(err, StoreError::Backend { .. }), "缺失分片不应伪装成 NotFound：{err}");
        assert!(!dest.exists());
    }

    /// 分片损坏时 fetch 应报哈希不符并删除目标文件。
    #[tokio::test]
    async fn given_corrupt_chunk_when_fetch_then_hash_mismatch_and_dest_removed() {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-corrupt-chunk");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let data = patterned(CHUNK * 2 + 9, 71);
        let (oid, source) = fixture(&dir, &data).await;
        store.put(&oid, &source).await.expect("上传分片对象");
        let corrupted_oid = chunk_oid(&data[..CHUNK]);
        let mut corrupted = data[..CHUNK].to_vec();
        corrupted[0] ^= 0xff;
        blob.insert_file(&store.remote_chunk(&corrupted_oid), &corrupted);

        let dest = dir.path().join("out.bin");
        let err = store.fetch(&oid, &dest).await.expect_err("损坏分片应报哈希不符");

        assert!(
            matches!(&err, StoreError::HashMismatch { oid, .. } if oid == &corrupted_oid),
            "实际错误：{err}"
        );
        assert!(!dest.exists());

        // 分片被截断（大小不符）同样必须报错，而不是按内容截短后继续拼接。
        blob.insert_file(&store.remote_chunk(&corrupted_oid), &corrupted[..corrupted.len() - 1]);
        let truncated_err = store.fetch(&oid, &dest).await.expect_err("截断分片应报错");
        assert!(matches!(truncated_err, StoreError::Backend { .. }), "实际错误：{truncated_err}");
        assert!(!dest.exists());
    }

    /// 分片路径的脏来源应被哈希校验拒绝且不提交清单。
    #[tokio::test]
    async fn given_dirty_source_larger_than_threshold_when_put_then_hash_mismatch_and_no_manifest()
    {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-dirty-chunked");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let (expected_oid, _) =
            fixture_named(&dir, "expected.bin", &patterned(CHUNK * 2, 111)).await;
        let (_, dirty_source) = fixture_named(&dir, "dirty.bin", &patterned(CHUNK * 2, 112)).await;

        let err = store
            .put(&expected_oid, &dirty_source)
            .await
            .expect_err("分片路径内容与 oid 不符也必须失败");

        assert!(matches!(err, StoreError::HashMismatch { .. }), "实际错误：{err}");
        assert_eq!(blob.file(&store.remote_manifest(&expected_oid)), None, "不得提交清单");
        assert_eq!(store.exists(&expected_oid).await.expect("探测"), None);
    }

    /// 上传期间来源被改写时应在提交清单前失败。
    #[tokio::test]
    async fn given_source_rewritten_during_chunk_upload_when_put_then_fails_before_manifest() {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-toctou");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let first = patterned(CHUNK, 121);
        let second = patterned(CHUNK, 122);
        let replacement = patterned(CHUNK, 123);
        let mut data = first.clone();
        data.extend_from_slice(&second);
        let (oid, source) = fixture(&dir, &data).await;
        let mut rewritten = first;
        rewritten.extend_from_slice(&replacement);
        blob.rewrite_source_on_next_put_file(source.clone(), rewritten);

        let err = store
            .put(&oid, &source)
            .await
            .expect_err("上传途中源文件被同长度改写必须被整对象哈希拦住");

        assert!(matches!(err, StoreError::HashMismatch { .. }), "实际错误：{err}");
        assert_eq!(blob.file(&store.remote_manifest(&oid)), None, "不得提交清单");
        assert_eq!(store.exists(&oid).await.expect("探测"), None);
    }

    #[test]
    fn given_too_many_chunks_when_estimate_manifest_then_rejected_before_upload() {
        assert!(super::ensure_manifest_fits(100_000, 1).is_err(), "预计清单超限应提前拒绝");
        assert!(super::ensure_manifest_fits(4096 * 4, 4096).is_ok());
    }

    #[tokio::test]
    async fn given_local_temp_file_when_created_then_in_transient_dir_private_and_removed_on_drop()
    {
        let temp = LocalTempFile::create("test").await.expect("创建临时文件");
        let path = temp.path().to_path_buf();

        assert_eq!(
            path.parent(),
            Some(crate::cache::transient_dir().as_path()),
            "本地临时文件应落在启动清理覆盖的专用中转目录"
        );
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                tokio::fs::metadata(&path).await.expect("读取临时文件元数据").permissions().mode()
                    & 0o777;
            assert_eq!(mode, 0o600, "临时文件权限应为 0600");
        }
        drop(temp);
        assert!(!path.exists(), "守卫 Drop 应删除临时文件");
    }

    /// 分片拼接结果与 oid 不符时 fetch 应报哈希不符。
    #[tokio::test]
    async fn given_concatenated_chunks_not_matching_oid_when_fetch_then_hash_mismatch() {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-object-hash");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let first = patterned(CHUNK, 81);
        let second = patterned(CHUNK, 82);
        let first_oid = chunk_oid(&first);
        let second_oid = chunk_oid(&second);
        blob.insert_file(&store.remote_chunk(&first_oid), &first);
        blob.insert_file(&store.remote_chunk(&second_oid), &second);
        // 全 f 的 oid 必然不是两片拼接内容的哈希；清单结构合法、每片哈希也合法，
        // 只有最后一步整对象 hash 复核能拦住它。
        let wrong_oid = Oid::parse(&"f".repeat(64)).expect("合法 oid");
        let manifest = serde_json::json!({
            "version": 1,
            "oid": wrong_oid.as_str(),
            "size": (first.len() + second.len()) as u64,
            "chunk_size": CHUNK as u64,
            "chunks": [
                {"oid": first_oid.as_str(), "size": CHUNK as u64},
                {"oid": second_oid.as_str(), "size": CHUNK as u64},
            ],
        });
        blob.insert_file(
            &store.remote_manifest(&wrong_oid),
            &serde_json::to_vec(&manifest).expect("序列化清单"),
        );
        let dest = dir.path().join("out.bin");

        let err = store.fetch(&wrong_oid, &dest).await.expect_err("整对象哈希不符应报错");

        assert!(
            matches!(&err, StoreError::HashMismatch { oid, .. } if oid == &wrong_oid),
            "实际错误：{err}"
        );
        assert!(!dest.exists());
    }

    /// 直接对象与清单并存时以直接对象为准，delete 应同时清理两者。
    #[tokio::test]
    async fn given_direct_object_and_manifest_coexist_when_fetch_then_direct_wins_and_delete_removes_both()
     {
        const CHUNK: usize = 4096;
        let dir = tempdir("netdisk-lfs-cas-coexist");
        let blob = MemoryBlob::default();
        let store = store_with_chunk_size(blob.clone(), CHUNK as u64);
        let data = patterned(CHUNK * 2 + 33, 91);
        let (oid, source) = fixture(&dir, &data).await;
        store.put(&oid, &source).await.expect("上传分片对象");
        blob.insert_file(&store.remote_object(&oid), &data);
        // 把清单改成损坏内容：直接对象优先，存在性/读取不应再去解析清单。
        blob.insert_file(&store.remote_manifest(&oid), b"{not valid json");

        assert_eq!(
            store.exists(&oid).await.expect("探测").map(|meta| meta.size),
            Some(data.len() as u64),
            "并存时以直接对象为准"
        );
        let dest = dir.path().join("out.bin");
        store.fetch(&oid, &dest).await.expect("应从直接对象读取而不是损坏清单");
        assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), data);

        let chunk_paths: Vec<String> =
            data.chunks(CHUNK).map(|piece| store.remote_chunk(&chunk_oid(piece))).collect();
        blob.clear_calls();
        store.delete(&oid).await.expect("删除对象");
        let calls = blob.calls();
        let direct_delete = format!("delete {}", store.remote_object(&oid));
        let manifest_delete = format!("delete {}", store.remote_manifest(&oid));
        let direct_pos =
            calls.iter().position(|call| call == &direct_delete).expect("应尝试删除直接对象");
        let manifest_pos =
            calls.iter().position(|call| call == &manifest_delete).expect("应尝试删除清单");
        assert!(direct_pos < manifest_pos, "应先删直接对象再删清单：{calls:?}");

        assert_eq!(blob.file(&store.remote_manifest(&oid)), None, "应删除清单");
        assert_eq!(blob.file(&store.remote_object(&oid)), None, "应删除并存的直接对象");
        for path in &chunk_paths {
            assert!(blob.file(path).is_some(), "共享分片不应自动删除：{path}");
        }
        assert_eq!(store.exists(&oid).await.expect("删除后探测"), None);
        store.delete(&oid).await.expect("删除应幂等");
    }
}
