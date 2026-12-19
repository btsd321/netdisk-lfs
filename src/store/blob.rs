//! 原始文件操作抽象：[`BlobStore`] 按后端路径读写文件，不理解 oid、不校验内容哈希。
//!
//! 内容寻址状态机（sha256 校验、tmp → 最终路径、幂等与同 oid 锁）在
//! [`super::CasStore`]；具体后端（bdpan、WebDAV）只需实现这里的原始操作。

use std::error::Error;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use crate::store::Quota;

/// 原始文件操作返回的 future；生命周期约定与 [`super::StoreFuture`] 相同。
pub type BlobFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, BlobError>> + Send + 'a>>;

/// 原始文件层失败的原因。
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BlobError {
    /// 远端路径不存在；`stat` 用 `Ok(None)` 表示，只有 `get_file`/`move_file` 等返回它。
    #[error("远端路径 {path} 不存在")]
    NotFound {
        /// 缺失的后端路径。
        path: String,
    },
    /// 目标路径已存在，且调用方不允许覆盖。
    #[error("远端路径 {path} 已存在")]
    AlreadyExists {
        /// 已存在的目标路径。
        path: String,
    },
    /// 后端自身报错（网络、鉴权、子进程失败等）；原始错误保留在 source 链中。
    #[error("存储后端失败：{message}")]
    Backend {
        /// 已解析成人类可读形式的失败原因。
        message: String,
        /// 原始错误，保留 source 链供排查。
        #[source]
        source: Option<Box<dyn Error + Send + Sync>>,
    },
    /// 传输被暂时性故障中断（网络、超时、429/5xx、响应体截断等），可重试或续传。
    ///
    /// 对 `get_file`，`dest` 里已经写好的内容仍是有效前缀，下一次调用可以从它的
    /// 长度继续；`NotFound`、永久 4xx、内容哈希不符等不属于此变体，调用方应丢弃
    /// 未完成的本地文件。
    #[error("存储后端暂时中断，可重试：{message}")]
    Interrupted {
        /// 已解析成人类可读形式的中断原因。
        message: String,
        /// 原始错误，保留 source 链供排查。
        #[source]
        source: Option<Box<dyn Error + Send + Sync>>,
    },
    /// 与操作相关的本地文件失败（如上传源不可读、下载目标不可写）。
    #[error("本地文件 {path} 操作失败")]
    Io {
        /// 出错的本地路径。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
    /// 后端不具备该能力（如 WebDAV 没有配额查询）。
    #[error("存储后端不支持：{operation}")]
    Unimplemented {
        /// 操作名，如 `quota`。
        operation: &'static str,
    },
}

/// [`BlobStore::move_file`] 遇到目标已存在时的策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Overwrite {
    /// 目标已存在时返回 [`BlobError::AlreadyExists`]，不覆盖。
    Forbid,
    /// 允许覆盖已存在目标；不保证替换是原子的。
    Allow,
}

/// 原始文件存储抽象：按后端路径操作文件，不理解内容寻址语义。
///
/// 路径是「后端路径」：bdpan 为 `/apps/bdpan/...` 的绝对路径，WebDAV 为服务端路径，
/// 由上层把根目录与相对布局拼好后传入。实现只负责把一次操作映射到后端，不做哈希校验、
/// 不做 oid 解析、不吞掉未知的失败（`stat` 只有在明确不存在时才返回 `Ok(None)`）。
pub trait BlobStore: Send + Sync {
    /// 探测文件是否存在；存在时返回其字节数，不存在（含父目录不存在）返回 `Ok(None)`。
    fn stat<'a>(&'a self, path: &'a str) -> BlobFuture<'a, Option<u64>>;

    /// 把本地文件上传到 `path`。
    ///
    /// 上传前不校验内容，调用方负责哈希；调用方也负责确保父目录存在（可用
    /// [`mkdir_all`](Self::mkdir_all)）。后端不能覆盖且目标已存在时返回
    /// [`BlobError::AlreadyExists`]，实现方负责清理 CLI 自动改名的副本。
    fn put_file<'a>(&'a self, path: &'a str, local_file: &'a Path) -> BlobFuture<'a, ()>;

    /// 把远端文件写入本地 `dest`，覆盖已有内容。
    ///
    /// `expected_size` 是远端文件大小，供实现推导超时或规划续传，不用于内容校验；
    /// 实现可以复用 `dest` 已有前缀做续传，但成功时 `dest` 必须与远端内容一致。
    /// 远端不存在返回 [`BlobError::NotFound`]；可续传的传输中断返回
    /// [`BlobError::Interrupted`]，此时 `dest` 中已写入的前缀必须保持可继续下载；
    /// 其余失败不保证前缀有效。`dest` 的父目录由调用方创建。
    fn get_file<'a>(
        &'a self,
        path: &'a str,
        dest: &'a Path,
        expected_size: u64,
    ) -> BlobFuture<'a, ()>;

    /// 把 `src` 移动到 `dst`（两者都是完整文件路径）。
    ///
    /// 目标存在且 `overwrite` 为 [`Overwrite::Forbid`] 时返回
    /// [`BlobError::AlreadyExists`]；允许覆盖时替换目标。成功返回时 `dst` 已可见。
    /// 后端不能改名时（如 bdpan `mv` 保持文件名不变），末段不同的请求按后端错误处理。
    fn move_file<'a>(
        &'a self,
        src: &'a str,
        dst: &'a str,
        overwrite: Overwrite,
    ) -> BlobFuture<'a, ()>;

    /// 删除文件；不存在视为成功（实现必须把后端的 not found 折成 `Ok(())`）。
    fn delete<'a>(&'a self, path: &'a str) -> BlobFuture<'a, ()>;

    /// 幂等创建目录；允许一次创建多级目录。
    fn mkdir_all<'a>(&'a self, path: &'a str) -> BlobFuture<'a, ()>;

    /// 查询后端配额；后端没有配额概念时返回 [`BlobError::Unimplemented`]。
    ///
    /// 默认实现直接返回 `Unimplemented`，有配额能力的后端按需覆盖。
    fn quota(&self) -> BlobFuture<'_, Quota> {
        Box::pin(async { Err(BlobError::Unimplemented { operation: "quota" }) })
    }
}
