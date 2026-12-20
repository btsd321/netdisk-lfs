//! `bdpan` CLI 子进程封装、原始文件层 [`BdpanBlobStore`] 与兼容入口 [`BdpanStore`]。
//!
//! 存储通道唯一：对象只能经由 `bdpan` 子进程读写（见 `AGENTS.md`）。本模块把「起进程、
//! 超时、并发限流、指数退避重试、stdout JSON 容错解析、业务错误分类」收在一处，
//! handler 与缓存层都不必再直接碰 [`tokio::process::Command`]。
//!
//! 分工：
//!
//! - [`process`]：子进程执行、超时、信号量、重试与 [`BdpanError`]；
//! - `parse`：剥离进度条/ANSI 噪音后的 JSON 解析，以及按错误文案给失败分类；
//! - `blob`：原始文件层 [`BdpanBlobStore`]，把 stat/put/get/move/delete/mkdir 映射到
//!   `bdpan` 子命令；
//! - [`store`]：兼容入口 [`BdpanStore`]，内部使用通用
//!   [`CasStore`](crate::store::CasStore)。

mod blob;
mod parse;
mod process;
mod store;

pub use blob::BdpanBlobStore;
pub use parse::LsEntry;
pub use process::{BdpanClient, BdpanClientConfig, BdpanError, RetryPolicy};
pub use store::BdpanStore;
