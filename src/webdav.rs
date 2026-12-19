//! 最小 WebDAV HTTP 客户端与 [`BlobStore`](crate::store::BlobStore) 适配层。
//!
//! 只覆盖对象存储需要的六种方法：`HEAD` / `PUT` / `GET`（支持 Range 续传）/
//! `MKCOL` / `MOVE` / `DELETE`。不解析 `PROPFIND` 的 XML，也不使用 `LOCK` /
//! `UNLOCK`；对象路径与内容校验由上层 `CasStore` 负责。
//!
//! 这里集中处理 URL 拼接与百分号编码、HTTP Basic 认证、并发限流、连接/请求超时、
//! 错误分类与指数退避重试，调用方不需要再拼请求或判断哪些状态码值得重试。

mod blob;
mod client;

pub use blob::WebdavBlobStore;
pub use client::{
    GetOutcome, Overwrite, RetryPolicy, WebdavClient, WebdavClientConfig, WebdavError,
};
