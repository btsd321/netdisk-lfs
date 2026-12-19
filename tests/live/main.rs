//! 真实后端验收测试门禁：默认不运行任何真实网络/网盘请求。
//!
//! 所有用例都带 `#[ignore]` 并额外检查 `NETDISK_LFS_LIVE_*` 环境变量：常规
//! `cargo test` / `scripts/check.sh` 不会运行它们；需要手工验收时才显式执行
//! `cargo test --test live -- --ignored`。真实 WebDAV/百度网盘对象操作用例尚未实现，
//! 变量约定见 `tests/README.md`。

#[path = "../common/mod.rs"]
pub mod common;

/// 真实 WebDAV 后端验收用例骨架：当前仅检查 `NETDISK_LFS_LIVE_WEBDAV_URL` 是否设置，
/// 已设置时 panic 表示用例尚未实现。
#[test]
#[ignore = "真实 WebDAV 后端验收：需要可写的 OpenList WebDAV 与 NETDISK_LFS_LIVE_WEBDAV_URL"]
fn given_live_webdav_when_explicitly_enabled_then_acceptance_skeleton_runs() {
    if std::env::var_os("NETDISK_LFS_LIVE_WEBDAV_URL").is_none() {
        eprintln!("跳过真实 WebDAV 验收：未设置 NETDISK_LFS_LIVE_WEBDAV_URL");
        return;
    }
    unimplemented!("真实 WebDAV 后端验收用例尚未实现");
}

/// 真实百度网盘后端验收用例骨架：当前仅检查 `NETDISK_LFS_LIVE_BDPAN_BIN` 是否设置，
/// 已设置时 panic 表示用例尚未实现。
#[test]
#[ignore = "真实百度网盘验收：需要已登录的 bdpan 与 NETDISK_LFS_LIVE_BDPAN_BIN"]
fn given_live_bdpan_when_explicitly_enabled_then_acceptance_skeleton_runs() {
    if std::env::var_os("NETDISK_LFS_LIVE_BDPAN_BIN").is_none() {
        eprintln!("跳过真实 bdpan 验收：未设置 NETDISK_LFS_LIVE_BDPAN_BIN");
        return;
    }
    unimplemented!("真实百度网盘后端验收用例尚未实现");
}
