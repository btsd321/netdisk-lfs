//! 入库的 `config.toml.example` 必须始终能被**真实配置解析器**接受。
//!
//! 比 `tomllib.load()` 更强：`Config` 的 `deny_unknown_fields` 会抓出拼错的键，
//! 语义校验会抓出「bdpan 路径不在 /apps/bdpan/ 下」「分片阈值越界」这类错误。
//! 示例文件一旦与 `src/config/model.rs` 脱节，这里立刻失败——比等到部署时才发现
//! 好。示例的 WebDAV 口令留空，由环境变量 `NETDISK_LFS_WEBDAV_PASSWORD` 注入。
//!
//! 同时锁定部署形态的关键取值（listen、objects_root、缓存预算等），避免有人「顺手
//! 调整」示例里的值却没同步 docs/deploy.md。

use std::path::Path;

use netdisk_lfs::{
    Config, EnvSource, NETDISK_LFS_WEBDAV_PASSWORD, RegistrationPolicy, Role, StorageBackend,
};

use crate::common::TempDir;

/// 仓库内 `config.toml.example` 的绝对路径。
fn example_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("config.toml.example")
}

/// 用示例所需的 WebDAV 口令环境变量加载 `config.toml.example`。
fn load_example() -> Config {
    let env = EnvSource::from_pairs(&[(NETDISK_LFS_WEBDAV_PASSWORD, "example-webdav-password")]);
    Config::load_with(&example_path(), &env)
        .expect("config.toml.example 必须能被真实配置解析器加载")
}

/// 示例文件必须能被真实解析器加载，并锁定部署形态的后端与关键取值。
#[test]
fn given_shipped_example_when_loaded_then_valid_and_deploy_shaped() {
    let config = load_example();

    assert_eq!(config.server.listen.to_string(), "127.0.0.1:9001", "只监听回环");
    assert_eq!(config.server.public_base, "", "留空时按请求 Host/协议推导绝对 href");
    assert_eq!(config.storage.backend, StorageBackend::Webdav, "示例默认 webdav 后端");
    assert_eq!(config.storage.max_object_bytes, 0, "0 = 不限制单对象大小");
    assert_eq!(config.storage.chunk_size_bytes, 2_147_483_648, "默认分片阈值 2 GiB");
    assert!(config.storage.bdpan.is_none(), "非活动 bdpan 段不应构造成完整配置");
    let webdav = config.storage.webdav.as_ref().expect("活动 webdav 段应被解析");
    assert_eq!(webdav.url, "http://127.0.0.1:5244/dav");
    assert_eq!(webdav.username, "netdisk-lfs");
    assert_eq!(webdav.password, "example-webdav-password", "口令来自环境变量");
    assert_eq!(webdav.objects_root, "/");
    assert_eq!(webdav.tmp_root, "/tmp");
    assert_eq!(webdav.max_requests, 2);
    assert_eq!(webdav.timeout_secs, 300);
    assert_eq!(webdav.min_throughput_bytes_per_sec, 102_400);
    assert_eq!(config.cache.dir, Path::new("/var/lib/netdisk-lfs/cache"));
    assert_eq!(config.cache.max_bytes, 214_748_364_800, "缓存预算 200 GiB");
    assert_eq!(config.accounts.db, Path::new("/var/lib/netdisk-lfs/accounts.db"));
    assert_eq!(config.accounts.min_password_len, 12, "口令最少 12 个字符");
    assert_eq!(
        config.accounts.registration,
        RegistrationPolicy::Approval,
        "示例默认需要管理员审批"
    );
    assert_eq!(config.accounts.default_role, Role::Readwrite, "新账户默认读写");
    assert_eq!(config.accounts.registration_per_hour, 5, "每 IP 每小时最多 5 个账户");
    assert_eq!(config.accounts.login_failures_per_5min, 10, "每用户名 5 分钟最多 10 次失败");
    assert!(!config.accounts.trust_proxy, "示例不假设自己处在可信反代之后");
    assert_eq!(config.auth.users.len(), 2, "示例给一个读写、一个只读账号");
    assert_eq!(config.auth.users["maintainer"].role, Role::Readwrite);
    assert_eq!(config.auth.users["reader"].role, Role::Readonly);
}

/// 示例文件必须保留两段配置且 WebDAV 口令留空，防止真实口令误入库。
#[test]
fn given_shipped_example_when_read_raw_then_sections_present_and_password_empty() {
    let raw = std::fs::read_to_string(example_path()).expect("读取 config.toml.example");
    let parsed: toml::Value = toml::from_str(&raw).expect("示例应是合法 TOML");

    assert!(parsed["storage"]["bdpan"].is_table(), "示例应保留 [storage.bdpan] 以便切换");
    assert!(parsed["storage"]["webdav"].is_table(), "示例应包含 [storage.webdav]");
    assert_eq!(
        parsed["storage"]["webdav"]["password"].as_str(),
        Some(""),
        "入库示例的 password 必须为空字符串，真实口令走环境变量"
    );
}

/// 默认 webdav 后端在没有任何 WebDAV 口令来源时应拒绝启动并提示环境变量。
#[test]
fn given_shipped_example_without_password_when_loaded_then_rejected() {
    let err = Config::load_with(&example_path(), &EnvSource::from_pairs(&[]))
        .expect_err("默认 webdav 缺口令时应报错");
    let message = err.to_string();

    assert!(message.contains("storage.webdav.password"), "实际错误：{message}");
    assert!(message.contains("NETDISK_LFS_WEBDAV_PASSWORD"), "实际错误：{message}");
}

/// 示例切换为 backend = "bdpan" 且不设 WebDAV 口令环境变量时仍可加载。
#[test]
fn given_shipped_example_switched_to_bdpan_when_loaded_then_webdav_password_not_required() {
    let raw = std::fs::read_to_string(example_path()).expect("读取 config.toml.example");
    let switched = raw.replace("backend = \"webdav\"", "backend = \"bdpan\"");
    assert_ne!(switched, raw, "示例应包含 backend = \"webdav\" 行");
    let dir = TempDir::new("netdisk-lfs-config-example-bdpan");
    let path = dir.write("config.toml", &switched);

    let config = Config::load_with(&path, &EnvSource::from_pairs(&[]))
        .expect("切换 bdpan 后不要求 webdav 口令");

    assert_eq!(config.storage.backend, StorageBackend::Bdpan);
    assert!(config.storage.webdav.is_none(), "非活动 webdav 段不应构造成完整配置");
    let bdpan = config.storage.bdpan.as_ref().expect("活动 bdpan 段应被解析");
    assert_eq!(bdpan.objects_root, "/apps/bdpan/lfs");
    assert_eq!(bdpan.tmp_root, "/apps/bdpan/lfs/tmp");
    assert_eq!(bdpan.bdpan_bin, Path::new("/home/lixinlong/.local/bin/bdpan"));
    assert_eq!(bdpan.max_bdpan_procs, 4);
    assert_eq!(bdpan.bdpan_timeout_secs, 300, "非传输/启动宽限 5 分钟");
    assert_eq!(bdpan.bdpan_min_throughput_bytes_per_sec, 102_400, "传输按 100 KiB/s 下限推导超时");
}

/// 示例里的口令哈希必须是 64 个十六进制字符的 sha256 占位串。
#[test]
fn given_shipped_example_when_reading_hashes_then_they_are_sha256_hex_placeholders() {
    let config = load_example();

    for (name, user) in &config.auth.users {
        assert_eq!(
            user.password_sha256.len(),
            64,
            "auth.users.{name}.password_sha256 必须是 64 个十六进制字符（sha256 摘要）"
        );
        assert!(
            user.password_sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "auth.users.{name}.password_sha256 含非十六进制字符"
        );
    }
}
