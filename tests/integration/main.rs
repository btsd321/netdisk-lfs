//! HTTP/LFS/账户/健康检查/UI 集成测试 crate：共用 `tests/common` 的 helper。
//!
//! 所有用例通过 `tower::ServiceExt::oneshot` 直接打 `router(state)`，不绑定端口；
//! 需要 bdpan 的探活用 `tests/common/fixtures/bdpan` 桩，绝不访问外网。

#[path = "../common/mod.rs"]
pub mod common;

mod accounts_admin;
mod accounts_http;
mod health_metrics;
mod http_api;
mod http_transfer;
mod login_page;
mod session_auth;
mod ui_pages;
