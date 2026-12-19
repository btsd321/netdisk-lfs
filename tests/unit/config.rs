//! 配置模型的根 API 行为测试：`WebdavConfig` 到客户端配置的映射与 `Debug` 脱敏。
//!
//! 解析与校验细节在 `src/config/load.rs` 的单测里；这里只通过 crate 根导出验证
//! 配置类型转换为客户端配置时的字段对应关系。

use std::time::Duration;

use netdisk_lfs::{WebdavClientConfig, WebdavConfig};

/// 构造测试用 `WebdavConfig`；`timeout_secs` 控制单请求固定超时映射。
fn webdav_config(timeout_secs: u64) -> WebdavConfig {
    WebdavConfig {
        url: "http://127.0.0.1:5244/dav".to_owned(),
        username: "netdisk-lfs".to_owned(),
        password: "test-password".to_owned(),
        objects_root: "/".to_owned(),
        tmp_root: "/tmp".to_owned(),
        max_requests: 3,
        timeout_secs,
        min_throughput_bytes_per_sec: 2048,
    }
}

/// `client_config` 应逐项映射业务配置，并把非 0 超时换成 `Some(Duration)`。
#[test]
fn given_webdav_config_when_client_config_then_fields_mapped() {
    let config = webdav_config(300).client_config();

    assert_eq!(config.base_url, "http://127.0.0.1:5244/dav");
    assert_eq!(config.username, "netdisk-lfs");
    assert_eq!(config.password, "test-password");
    assert_eq!(config.request_timeout, Some(Duration::from_secs(300)));
    assert_eq!(config.min_throughput_bytes_per_sec, 2048);
    assert_eq!(config.max_requests, 3);
    assert_eq!(config.connect_timeout, Some(WebdavClientConfig::DEFAULT_CONNECT_TIMEOUT));
}

/// `timeout_secs = 0` 映射为不设单请求固定超时。
#[test]
fn given_zero_timeout_when_client_config_then_request_timeout_disabled() {
    let config = webdav_config(0).client_config();

    assert_eq!(config.request_timeout, None);
    assert_eq!(config.min_throughput_bytes_per_sec, 2048, "吞吐换算仍保留");
}

/// `WebdavConfig` 的 Debug 输出必须隐藏口令。
#[test]
fn given_webdav_config_when_debug_then_password_redacted() {
    let debug = format!("{:?}", webdav_config(300));

    assert!(!debug.contains("test-password"), "Debug 不得包含口令：{debug}");
    assert!(debug.contains("<redacted>"), "Debug 应显示脱敏标记：{debug}");
}
