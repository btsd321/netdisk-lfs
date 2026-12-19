//! 内存 `FakeBlobStore`：实现当前 `BlobStore` 契约并支持故障注入。
//!
//! 这是原始文件层替身，不理解 oid、不校验哈希；内容寻址状态机由 `CasStore` 负责。
//! 状态放在 `Arc` 里，克隆出的句柄共享同一份文件与故障注入配置，因此测试可以在把
//! `FakeBlobStore` 交给 `CasStore` 之后继续检查状态、注入下一次故障。
//!
//! 默认不配置配额（`quota()` 返回 `Unimplemented`）；需要配额契约用例时用
//! [`with_quota_total`](FakeBlobStore::with_quota_total) 打开。
//!
//! 与真实后端一致，`put_file` 与 `move_file` 要求目标父目录已存在（部署预建，或
//! 通过 `mkdir_all` / [`seed_dir`](FakeBlobStore::seed_dir) 创建），否则返回带说明的
//! 后端错误；`stat` / `get_file` / `delete` 不要求父目录存在。

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use netdisk_lfs::Quota;
use netdisk_lfs::store::{BlobError, BlobFuture, BlobStore, Overwrite};

/// 故障注入匹配的后端操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobOp {
    /// `stat`。
    Stat,
    /// `put_file`。
    PutFile,
    /// `get_file`。
    GetFile,
    /// `move_file`。
    MoveFile,
    /// `delete`。
    Delete,
    /// `mkdir_all`。
    MkdirAll,
    /// `quota`。
    Quota,
    /// 任意一次操作（用来模拟「下一次调用」而不关心具体方法）。
    Any,
}

impl BlobOp {
    /// 判断这条故障规则是否匹配实际执行的操作；`Any` 匹配所有操作。
    fn matches(self, operation: Self) -> bool {
        self == Self::Any || self == operation
    }
}

/// 可注入的一次性故障/异常行为。
///
/// `PartialWrite`/`TruncateOnRead`/`CorruptOnRead` 只对对应的操作有意义；注入到其它
/// 操作上时会返回带说明的后端错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobFault {
    /// 返回可重试的后端错误（模拟网络/5xx）。
    Backend(String),
    /// 返回 `NotFound`。
    NotFound,
    /// 返回 `AlreadyExists`（`move_file` 语义）。
    AlreadyExists,
    /// 延迟后再正常执行（延迟本身不改变结果）。
    Slow(Duration),
    /// `put_file` 只保存本地文件前 N 字节，然后返回后端错误（模拟中断上传留下半截）。
    PartialWrite(usize),
    /// `get_file` 成功写出，但只写文件前 N 字节（模拟静默截断）。
    TruncateOnRead(usize),
    /// `get_file` 成功写出，但在末尾追加一个字节（模拟内容损坏）。
    CorruptOnRead,
}

#[derive(Debug, Clone)]
struct FaultRule {
    operation: BlobOp,
    skip: usize,
    remaining: usize,
    fault: BlobFault,
}

#[derive(Debug, Default)]
struct Inner {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    directories: Mutex<BTreeSet<String>>,
    calls: Mutex<Vec<String>>,
    quota_total: Mutex<Option<u64>>,
    faults: Mutex<Vec<FaultRule>>,
}

/// 内存原始文件存储替身；`Clone` 共享同一份状态。
#[derive(Debug, Clone)]
pub struct FakeBlobStore {
    inner: Arc<Inner>,
}

impl FakeBlobStore {
    /// 创建空的、无配额能力的替身；根目录 `/` 预置为已存在。
    pub fn new() -> Self {
        let store = Self { inner: Arc::new(Inner::default()) };
        store.seed_dir("/");
        store
    }

    /// 打开配额能力并设置总容量（字节）；`used` 按当前所有文件大小实时求和。
    pub fn with_quota_total(self, total: u64) -> Self {
        *self.inner.quota_total.lock().expect("锁配额配置") = Some(total);
        self
    }

    /// 当前所有文件路径的快照（按路径排序）。
    pub fn files(&self) -> BTreeMap<String, Vec<u8>> {
        self.inner.files.lock().expect("锁内存文件表").clone()
    }

    /// 读取某个远端路径的当前内容。
    pub fn file(&self, path: &str) -> Option<Vec<u8>> {
        self.inner.files.lock().expect("锁内存文件表").get(path).cloned()
    }

    /// 某个远端路径是否存在。
    pub fn has_file(&self, path: &str) -> bool {
        self.inner.files.lock().expect("锁内存文件表").contains_key(path)
    }

    /// 当前已创建目录的快照（按路径排序）。
    pub fn directories(&self) -> Vec<String> {
        self.inner.directories.lock().expect("锁目录表").iter().cloned().collect()
    }

    /// 直接摆放一个远端文件（不记录调用、不触发故障），并按需创建父目录，用于模拟
    /// 「后端已有文件」。
    pub fn seed_file(&self, path: &str, contents: impl Into<Vec<u8>>) {
        let mut directories = self.inner.directories.lock().expect("锁目录表");
        if let Some(parent) = parent_path(path) {
            ensure_dir_tree(&mut directories, parent);
        }
        drop(directories);
        self.inner.files.lock().expect("锁内存文件表").insert(path.to_owned(), contents.into());
    }

    /// 直接创建目录及其所有祖先（不记录调用、不触发故障），用于模拟部署预建的根目录。
    pub fn seed_dir(&self, path: &str) {
        let mut directories = self.inner.directories.lock().expect("锁目录表");
        ensure_dir_tree(&mut directories, path);
    }

    /// 直接删除一个远端文件（不记录调用、不触发故障）。
    pub fn remove_file(&self, path: &str) -> Option<Vec<u8>> {
        self.inner.files.lock().expect("锁内存文件表").remove(path)
    }

    /// 调用记录快照，形如 `stat /objects/...`、`move_file src -> dst`。
    pub fn calls(&self) -> Vec<String> {
        self.inner.calls.lock().expect("锁调用记录").clone()
    }

    /// 清空调用记录。
    pub fn clear_calls(&self) {
        self.inner.calls.lock().expect("锁调用记录").clear();
    }

    /// 让 `operation` 的下一次调用注入 `fault`。
    pub fn inject_next(&self, operation: BlobOp, fault: BlobFault) {
        self.push_rule(operation, 0, 1, fault);
    }

    /// 让 `operation` 的第 `nth` 次调用（从 1 开始）注入 `fault`。
    pub fn inject_nth(&self, operation: BlobOp, nth: usize, fault: BlobFault) {
        assert!(nth > 0, "inject_nth 的 nth 必须从 1 开始");
        self.push_rule(operation, nth - 1, 1, fault);
    }

    /// 让 `operation` 的每次调用都注入 `fault`。
    pub fn inject_always(&self, operation: BlobOp, fault: BlobFault) {
        self.push_rule(operation, 0, usize::MAX, fault);
    }

    /// 追加一条故障规则：跳过 `skip` 次匹配调用后，连续 `remaining` 次命中 `fault`。
    fn push_rule(&self, operation: BlobOp, skip: usize, remaining: usize, fault: BlobFault) {
        self.inner.faults.lock().expect("锁故障注入").push(FaultRule {
            operation,
            skip,
            remaining,
            fault,
        });
    }

    /// 追加一条调用日志。
    fn record(&self, call: impl Into<String>) {
        self.inner.calls.lock().expect("锁调用记录").push(call.into());
    }

    /// 取出下一条匹配 `operation` 的故障并推进其计数；没有可用规则时返回 `None`。
    fn take_fault(&self, operation: BlobOp) -> Option<BlobFault> {
        let mut rules = self.inner.faults.lock().expect("锁故障注入");
        let mut index = 0;
        while index < rules.len() {
            let rule = &mut rules[index];
            if !rule.operation.matches(operation) {
                index += 1;
                continue;
            }
            if rule.skip > 0 {
                rule.skip -= 1;
                index += 1;
                continue;
            }
            if rule.remaining == 0 {
                rules.remove(index);
                continue;
            }
            let fault = rule.fault.clone();
            rule.remaining = rule.remaining.saturating_sub(1);
            if rule.remaining == 0 {
                rules.remove(index);
            }
            return Some(fault);
        }
        None
    }

    /// 取出该操作上的故障并执行通用前置行为（延迟/直接错误）；返回需要由具体方法
    /// 处理的 `PartialWrite`/`TruncateOnRead`/`CorruptOnRead`。
    async fn preflight(
        &self,
        operation: BlobOp,
        path: &str,
    ) -> Result<Option<BlobFault>, BlobError> {
        let Some(fault) = self.take_fault(operation) else {
            return Ok(None);
        };
        match fault {
            BlobFault::Backend(message) => Err(BlobError::Backend { message, source: None }),
            BlobFault::NotFound => Err(BlobError::NotFound { path: path.to_owned() }),
            BlobFault::AlreadyExists => Err(BlobError::AlreadyExists { path: path.to_owned() }),
            BlobFault::Slow(delay) => {
                tokio::time::sleep(delay).await;
                Ok(None)
            },
            BlobFault::PartialWrite(bytes) => Ok(Some(BlobFault::PartialWrite(bytes))),
            BlobFault::TruncateOnRead(bytes) => Ok(Some(BlobFault::TruncateOnRead(bytes))),
            BlobFault::CorruptOnRead => Ok(Some(BlobFault::CorruptOnRead)),
        }
    }
}

impl Default for FakeBlobStore {
    /// 等价于 [`FakeBlobStore::new`]。
    fn default() -> Self {
        Self::new()
    }
}

impl BlobStore for FakeBlobStore {
    fn stat<'a>(&'a self, path: &'a str) -> BlobFuture<'a, Option<u64>> {
        Box::pin(async move {
            self.record(format!("stat {path}"));
            if let Some(fault) = self.preflight(BlobOp::Stat, path).await? {
                return Err(unsupported_fault(&fault, BlobOp::Stat, path));
            }
            Ok(self
                .inner
                .files
                .lock()
                .expect("锁内存文件表")
                .get(path)
                .map(|bytes| bytes.len() as u64))
        })
    }

    fn put_file<'a>(&'a self, path: &'a str, local_file: &'a Path) -> BlobFuture<'a, ()> {
        Box::pin(async move {
            self.record(format!("put_file {path}"));
            let behavior = self.preflight(BlobOp::PutFile, path).await?;
            let Some(parent) = parent_path(path) else {
                return Err(BlobError::Backend {
                    message: format!("FakeBlobStore 目标路径缺少父目录：{path}"),
                    source: None,
                });
            };
            {
                let directories = self.inner.directories.lock().expect("锁目录表");
                if !directories.contains(parent) {
                    return Err(BlobError::Backend {
                        message: format!("FakeBlobStore 目标目录不存在：{parent}"),
                        source: None,
                    });
                }
            }
            let mut contents = tokio::fs::read(local_file)
                .await
                .map_err(|source| BlobError::Io { path: local_file.to_path_buf(), source })?;
            match behavior {
                Some(BlobFault::PartialWrite(bytes)) => {
                    let kept = bytes.min(contents.len());
                    contents.truncate(kept);
                    self.inner
                        .files
                        .lock()
                        .expect("锁内存文件表")
                        .insert(path.to_owned(), contents);
                    return Err(BlobError::Backend {
                        message: format!("FakeBlobStore 注入部分写入：{path} 只保留前 {kept} 字节"),
                        source: None,
                    });
                },
                Some(other) => return Err(unsupported_fault(&other, BlobOp::PutFile, path)),
                None => {},
            }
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
            self.record(format!("get_file {path}"));
            let behavior = self.preflight(BlobOp::GetFile, path).await?;
            let mut contents = self
                .inner
                .files
                .lock()
                .expect("锁内存文件表")
                .get(path)
                .cloned()
                .ok_or_else(|| BlobError::NotFound { path: path.to_owned() })?;
            match behavior {
                Some(BlobFault::TruncateOnRead(bytes)) => {
                    let kept = bytes.min(contents.len());
                    contents.truncate(kept);
                },
                Some(BlobFault::CorruptOnRead) => contents.push(b'#'),
                Some(other) => return Err(unsupported_fault(&other, BlobOp::GetFile, path)),
                None => {},
            }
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
            self.record(format!("move_file {src} -> {dst}"));
            match self.take_fault(BlobOp::MoveFile) {
                None => {},
                Some(BlobFault::Backend(message)) => {
                    return Err(BlobError::Backend { message, source: None });
                },
                Some(BlobFault::NotFound) => {
                    return Err(BlobError::NotFound { path: src.to_owned() });
                },
                Some(BlobFault::AlreadyExists) => {
                    return Err(BlobError::AlreadyExists { path: dst.to_owned() });
                },
                Some(BlobFault::Slow(delay)) => tokio::time::sleep(delay).await,
                Some(other) => {
                    return Err(unsupported_fault(&other, BlobOp::MoveFile, src));
                },
            }
            let directories = self.inner.directories.lock().expect("锁目录表");
            let mut files = self.inner.files.lock().expect("锁内存文件表");
            let contents = files
                .get(src)
                .cloned()
                .ok_or_else(|| BlobError::NotFound { path: src.to_owned() })?;
            if src == dst {
                return if overwrite == Overwrite::Forbid {
                    Err(BlobError::AlreadyExists { path: dst.to_owned() })
                } else {
                    Ok(())
                };
            }
            let Some(parent) = parent_path(dst) else {
                return Err(BlobError::Backend {
                    message: format!("FakeBlobStore 目标路径缺少父目录：{dst}"),
                    source: None,
                });
            };
            if !directories.contains(parent) {
                return Err(BlobError::Backend {
                    message: format!("FakeBlobStore 目标目录不存在：{parent}"),
                    source: None,
                });
            }
            if files.contains_key(dst) {
                if overwrite == Overwrite::Forbid {
                    return Err(BlobError::AlreadyExists { path: dst.to_owned() });
                }
                files.remove(dst);
            }
            files.remove(src);
            files.insert(dst.to_owned(), contents);
            Ok(())
        })
    }

    fn delete<'a>(&'a self, path: &'a str) -> BlobFuture<'a, ()> {
        Box::pin(async move {
            self.record(format!("delete {path}"));
            if let Some(fault) = self.preflight(BlobOp::Delete, path).await? {
                return Err(unsupported_fault(&fault, BlobOp::Delete, path));
            }
            self.inner.files.lock().expect("锁内存文件表").remove(path);
            Ok(())
        })
    }

    fn mkdir_all<'a>(&'a self, path: &'a str) -> BlobFuture<'a, ()> {
        Box::pin(async move {
            self.record(format!("mkdir_all {path}"));
            if let Some(fault) = self.preflight(BlobOp::MkdirAll, path).await? {
                return Err(unsupported_fault(&fault, BlobOp::MkdirAll, path));
            }
            let mut directories = self.inner.directories.lock().expect("锁目录表");
            ensure_dir_tree(&mut directories, path);
            Ok(())
        })
    }

    fn quota(&self) -> BlobFuture<'_, Quota> {
        Box::pin(async move {
            self.record("quota");
            if let Some(fault) = self.preflight(BlobOp::Quota, "quota").await? {
                return Err(unsupported_fault(&fault, BlobOp::Quota, "quota"));
            }
            let Some(total) = *self.inner.quota_total.lock().expect("锁配额配置") else {
                return Err(BlobError::Unimplemented { operation: "quota" });
            };
            let used = self
                .inner
                .files
                .lock()
                .expect("锁内存文件表")
                .values()
                .map(|bytes| bytes.len() as u64)
                .sum();
            Ok(Quota::new(total, used))
        })
    }
}

/// 故障形态与当前操作不匹配时的统一错误，避免静默吞掉测试注入。
fn unsupported_fault(fault: &BlobFault, operation: BlobOp, path: &str) -> BlobError {
    BlobError::Backend {
        message: format!("FakeBlobStore 故障 {fault:?} 不适用于 {operation:?}（路径 {path}）"),
        source: None,
    }
}

/// 返回后端路径的父目录；根路径或无法拆分父目录时返回 `None`。
fn parent_path(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return None;
    }
    match trimmed.rsplit_once('/') {
        Some(("", _)) => Some("/"),
        Some((parent, _)) if !parent.is_empty() => Some(parent),
        _ => None,
    }
}

/// 把 `path` 及其所有祖先目录加入目录表；后端路径统一按 `/` 分隔。
fn ensure_dir_tree(directories: &mut BTreeSet<String>, path: &str) {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        directories.insert("/".to_owned());
        return;
    }
    let mut cursor = String::new();
    for segment in trimmed.split('/').filter(|segment| !segment.is_empty()) {
        cursor.push('/');
        cursor.push_str(segment);
        directories.insert(cursor.clone());
    }
}
