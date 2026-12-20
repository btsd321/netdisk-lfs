//! 测试替身（fake）集中地：默认测试只与这些本地替身交互，不访问外网。
//!
//! - [`bdpan`]：仓库内 bdpan shell 桩的现代化封装（路径、环境变量、调用日志）；
//! - [`blob`]：内存 [`FakeBlobStore`](blob::FakeBlobStore)，实现 `BlobStore` 并支持故障注入；
//! - [`store`]：本地真实文件模拟内容寻址存储的 [`FakeStore`](store::FakeStore)；
//! - [`webdav`]：绑定 `127.0.0.1:0` 的假 WebDAV 服务，供 WebDAV 相关测试使用。

pub mod bdpan;
pub mod blob;
pub mod store;
pub mod webdav;
