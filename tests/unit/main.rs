//! 存储层与配置测试 crate：共用 `tests/common` 的临时目录、fake 与契约套件。
//!
//! 这里放不依赖外部服务的测试（仅回环 fake 服务与本地临时目录）：`CasStore` / `FakeStore`
//! 契约、bdpan 桩、缓存行为、账户库、配置示例、WebDAV 客户端本地回环 HTTP 测试与测试替身
//! 自身的冒烟用例。

#[path = "../common/mod.rs"]
pub mod common;

mod accounts_store;
mod bdpan_store;
mod cache_behavior;
mod cas_contract;
mod config;
mod config_example;
mod fake_blob;
mod fake_store;
mod fake_webdav;
mod resume;
mod store_contract;
mod webdav_client;
