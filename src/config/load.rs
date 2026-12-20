//! TOML 解析、环境变量覆盖与启动期校验。
//!
//! 原始结构（`Raw*`）只负责如实反序列化；校验与归一化集中在 [`Config::from_raw`]，
//! 让「缺字段 / 类型错 / 语义错」在启动时就暴露，而不是等到第一个请求。

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::config::env::{self, EnvSource};
use crate::config::error::ConfigError;
use crate::config::model::{
    AccountsConfig, AuthConfig, BdpanConfig, CacheConfig, Config, DEFAULT_LOGIN_FAILURES_PER_5MIN,
    DEFAULT_MIN_PASSWORD_LEN, DEFAULT_REGISTRATION_PER_HOUR, RegistrationPolicy, Role, RuntimeEnv,
    ServerConfig, StorageBackend, StorageConfig, UserConfig, WebdavConfig,
};
use crate::store::DEFAULT_CHUNK_SIZE_BYTES;

/// 缓存预算缺省值：200 GiB，与 `specs/storage.md` 一致。
const DEFAULT_CACHE_MAX_BYTES: u64 = 214_748_364_800;
/// `bdpan` 授权目录；配置里的网盘路径必须落在它下面。
const AUTHORIZED_REMOTE_PREFIX: &str = "/apps/bdpan";
/// `chunk_size_bytes` 的安全上限：32 GiB。
const MAX_CHUNK_SIZE_BYTES: u64 = 32 * 1024 * 1024 * 1024;
/// WebDAV 单请求固定超时缺省值：300s。
const DEFAULT_WEBDAV_TIMEOUT_SECS: u64 = 300;
/// WebDAV 传输最低吞吐缺省值：100 KiB/s。
const DEFAULT_WEBDAV_MIN_THROUGHPUT: u64 = 102_400;
/// WebDAV 并发请求上限缺省值：2。
const DEFAULT_WEBDAV_MAX_REQUESTS: usize = 2;

impl Config {
    /// 读取并校验配置文件；`env` 中的机器相关值覆盖 TOML 中的同名配置。
    pub fn load_with(config_path: &Path, env: &EnvSource) -> Result<Self, ConfigError> {
        let raw_text = std::fs::read_to_string(config_path)
            .map_err(|source| ConfigError::Read { path: config_path.to_path_buf(), source })?;
        let raw: RawConfig = toml::from_str(&raw_text)
            .map_err(|source| ConfigError::Parse { path: config_path.to_path_buf(), source })?;
        Self::from_raw(raw, env)
    }

    /// 归一化并校验；返回的配置可直接用于启动。
    fn from_raw(raw: RawConfig, env: &EnvSource) -> Result<Self, ConfigError> {
        let RawConfig { server, storage, cache, accounts, auth } = raw;

        let runtime_env = match env.get(env::NETDISK_LFS_ENV) {
            Some(raw_env) => RuntimeEnv::parse(raw_env)?,
            None => RuntimeEnv::default(),
        };
        let data_dir = env.path(env::NETDISK_LFS_DATA_DIR);
        // 数据根必须是绝对路径：cache 与 accounts.db 都从它推导，相对路径会让
        // 数据库落点随进程 CWD 漂移（换目录启动就悄悄建一个空库）。
        if let Some(dir) = &data_dir
            && !dir.is_absolute()
        {
            return Err(ConfigError::invalid(format!(
                "NETDISK_LFS_DATA_DIR 必须是绝对路径，实际为 {}",
                dir.display()
            )));
        }

        let server = ServerConfig {
            listen: server.listen,
            public_base: validate_public_base(&server.public_base)?,
        };

        let storage = parse_storage(storage, env)?;

        let cache_dir = match (cache.dir, &data_dir) {
            (Some(dir), _) if !dir.as_os_str().is_empty() => dir,
            (_, Some(root)) => root.join("cache"),
            _ => {
                return Err(ConfigError::invalid(
                    "缺少 cache.dir，且未设置 NETDISK_LFS_DATA_DIR（缺省取 $NETDISK_LFS_DATA_DIR/cache）",
                ));
            },
        };

        let accounts_db = match (accounts.db.as_os_str().is_empty(), &data_dir) {
            (false, _) if accounts.db.is_absolute() => accounts.db,
            (false, _) => {
                return Err(ConfigError::invalid(format!(
                    "accounts.db 必须是绝对路径，实际为 {}",
                    accounts.db.display()
                )));
            },
            (true, Some(root)) => root.join("accounts.db"),
            (true, None) => {
                return Err(ConfigError::invalid(
                    "缺少 accounts.db，且未设置 NETDISK_LFS_DATA_DIR：请把 accounts.db 配成绝对路径，或设置 NETDISK_LFS_DATA_DIR（缺省取 $NETDISK_LFS_DATA_DIR/accounts.db）",
                ));
            },
        };

        let config = Self {
            server,
            storage,
            cache: CacheConfig { dir: cache_dir, max_bytes: cache.max_bytes },
            accounts: AccountsConfig {
                db: accounts_db,
                min_password_len: accounts.min_password_len,
                registration: accounts.registration,
                default_role: accounts.default_role,
                registration_per_hour: accounts.registration_per_hour,
                login_failures_per_5min: accounts.login_failures_per_5min,
                trust_proxy: accounts.trust_proxy,
            },
            auth: AuthConfig { users: auth.users },
            runtime_env,
            data_dir,
        };
        config.validate()?;
        Ok(config)
    }

    /// 语义校验：分片阈值在合法区间，当前活动后端的路径与上限合法。
    fn validate(&self) -> Result<(), ConfigError> {
        if self.storage.chunk_size_bytes == 0 {
            return Err(ConfigError::invalid("storage.chunk_size_bytes 必须大于 0"));
        }
        if self.storage.chunk_size_bytes > MAX_CHUNK_SIZE_BYTES {
            return Err(ConfigError::invalid(format!(
                "storage.chunk_size_bytes 不能超过 32 GiB（{MAX_CHUNK_SIZE_BYTES} 字节），实际为 {}",
                self.storage.chunk_size_bytes
            )));
        }
        // 非活动后端段在 parse_storage 中不会被构造，因此这里只出现活动后端。
        if let Some(bdpan) = &self.storage.bdpan {
            if !is_under_authorized_root(&bdpan.objects_root) {
                return Err(ConfigError::invalid(format!(
                    "storage.bdpan.objects_root 必须位于 {AUTHORIZED_REMOTE_PREFIX}/ 下，实际为 {}",
                    bdpan.objects_root
                )));
            }
            let tmp_prefix = format!("{}/", bdpan.objects_root);
            if !bdpan.tmp_root.starts_with(&tmp_prefix) {
                return Err(ConfigError::invalid(format!(
                    "storage.bdpan.tmp_root 必须是 storage.bdpan.objects_root（{}）的子目录，实际为 {}",
                    bdpan.objects_root, bdpan.tmp_root
                )));
            }
            // `max_object_bytes = 0` 是合法的「不限制」，只校验并发上限。
            if bdpan.max_bdpan_procs == 0 {
                return Err(ConfigError::invalid("storage.bdpan.max_bdpan_procs 必须至少为 1"));
            }
        }
        if let Some(webdav) = &self.storage.webdav
            && !is_strict_subdir(&webdav.objects_root, &webdav.tmp_root)
        {
            return Err(ConfigError::invalid(format!(
                "storage.webdav.tmp_root 必须是 storage.webdav.objects_root（{}）的子目录，实际为 {}",
                webdav.objects_root, webdav.tmp_root
            )));
        }
        if self.cache.max_bytes == 0 {
            return Err(ConfigError::invalid("cache.max_bytes 必须大于 0"));
        }
        // 与 accounts::password::MAX_PASSWORD_CHARS（128）保持一致：下界为 0 会关掉
        // 长度下限，上界超过 128 会让口令策略永远无法满足。
        if self.accounts.min_password_len == 0 || self.accounts.min_password_len > 128 {
            return Err(ConfigError::invalid(format!(
                "accounts.min_password_len 必须在 1..=128 之间，实际为 {}",
                self.accounts.min_password_len
            )));
        }
        // 默认角色只能是普通角色：admin 必须由 `[auth.users]` 显式引导，否则开放注册
        // 就等于任何人都能自助拿到管理员权限。
        if self.accounts.default_role == Role::Admin {
            return Err(ConfigError::invalid(
                "accounts.default_role 不能是 admin，管理员只能通过 [auth.users] 引导",
            ));
        }
        for (name, user) in &self.auth.users {
            if name.is_empty() {
                return Err(ConfigError::invalid("auth.users 的用户名不能为空"));
            }
            if name.contains(':') {
                return Err(ConfigError::invalid(format!(
                    "auth.users 用户名 {name} 不允许包含 ':'，否则 Basic Auth 的 user:password 拆分有歧义"
                )));
            }
            if user.password_sha256.is_empty() {
                return Err(ConfigError::invalid(format!(
                    "auth.users.{name}.password_sha256 不能为空"
                )));
            }
        }
        Ok(())
    }
}

/// 解析并归一化 `[storage]` 段；旧版扁平字段给出迁移说明后拒绝。
fn parse_storage(raw: RawStorage, env: &EnvSource) -> Result<StorageConfig, ConfigError> {
    let RawStorage {
        backend,
        max_object_bytes,
        chunk_size_bytes,
        bdpan,
        webdav,
        objects_root,
        tmp_root,
        bdpan_bin,
        max_bdpan_procs,
        bdpan_timeout_secs,
        bdpan_min_throughput_bytes_per_sec,
    } = raw;
    let legacy_hint = match backend {
        StorageBackend::Webdav => "，并新增 [storage.webdav] 段",
        StorageBackend::Bdpan => "，并保持 backend = \"bdpan\"",
    };
    for (name, present) in [
        ("objects_root", objects_root.is_some()),
        ("tmp_root", tmp_root.is_some()),
        ("bdpan_bin", bdpan_bin.is_some()),
        ("max_bdpan_procs", max_bdpan_procs.is_some()),
        ("bdpan_timeout_secs", bdpan_timeout_secs.is_some()),
        ("bdpan_min_throughput_bytes_per_sec", bdpan_min_throughput_bytes_per_sec.is_some()),
    ] {
        if present {
            return Err(ConfigError::invalid(format!(
                "storage.{name} 是旧版扁平存储配置字段，已不再支持：请把 bdpan 参数迁移到 [storage.bdpan]{legacy_hint}；迁移说明见 config.toml.example"
            )));
        }
    }
    // 只解析当前 backend 的 section；非活动段可以保留在 TOML 里供切换，但不构造、
    // 不要求满足活动后端的凭据/路径/必填字段。
    let (bdpan, webdav) = match backend {
        StorageBackend::Bdpan => {
            let table = bdpan.ok_or_else(|| {
                ConfigError::invalid("storage.backend = \"bdpan\" 时需要 [storage.bdpan] 段")
            })?;
            let raw: RawBdpan = table.try_into().map_err(|source| {
                ConfigError::invalid(format!("解析 [storage.bdpan] 失败：{source}"))
            })?;
            (Some(parse_bdpan_storage(raw, env)?), None)
        },
        StorageBackend::Webdav => {
            let table = webdav.ok_or_else(|| {
                ConfigError::invalid("storage.backend = \"webdav\" 时需要 [storage.webdav] 段")
            })?;
            let raw: RawWebdav = table.try_into().map_err(|source| {
                ConfigError::invalid(format!("解析 [storage.webdav] 失败：{source}"))
            })?;
            (None, Some(parse_webdav_storage(raw, env)?))
        },
    };
    Ok(StorageConfig { backend, max_object_bytes, chunk_size_bytes, bdpan, webdav })
}

/// 解析 `[storage.bdpan]` 段：校验网盘路径与可执行文件路径，合并 `BDPAN_BIN` 覆盖。
fn parse_bdpan_storage(raw: RawBdpan, env: &EnvSource) -> Result<BdpanConfig, ConfigError> {
    let objects_root = validate_remote_root(&raw.objects_root, "storage.bdpan.objects_root")?;
    let tmp_root = validate_remote_root(&raw.tmp_root, "storage.bdpan.tmp_root")?;
    let bdpan_bin = {
        let path = env.path(env::BDPAN_BIN).or(raw.bdpan_bin).ok_or_else(|| {
            ConfigError::invalid("缺少 storage.bdpan.bdpan_bin，且未设置 BDPAN_BIN")
        })?;
        if !path.is_absolute() {
            return Err(ConfigError::invalid(format!(
                "storage.bdpan.bdpan_bin 必须是绝对路径，实际为 {}",
                path.display()
            )));
        }
        path
    };
    Ok(BdpanConfig {
        objects_root,
        tmp_root,
        bdpan_bin,
        max_bdpan_procs: raw.max_bdpan_procs,
        bdpan_timeout_secs: raw.bdpan_timeout_secs,
        bdpan_min_throughput_bytes_per_sec: raw.bdpan_min_throughput_bytes_per_sec,
    })
}

/// 解析 `[storage.webdav]` 段：校验 URL、根路径，按环境覆盖口令并要求口令非空。
fn parse_webdav_storage(raw: RawWebdav, env: &EnvSource) -> Result<WebdavConfig, ConfigError> {
    let url = validate_webdav_url(&raw.url)?;
    let objects_root = validate_webdav_root(&raw.objects_root, "storage.webdav.objects_root")?;
    let tmp_root = validate_webdav_root(&raw.tmp_root, "storage.webdav.tmp_root")?;
    let password =
        env.get(env::NETDISK_LFS_WEBDAV_PASSWORD).map(str::to_owned).unwrap_or(raw.password);
    if password.is_empty() {
        return Err(ConfigError::invalid(
            "storage.webdav.password 不能为空：请在 [storage.webdav] 设置 password，或通过环境变量 NETDISK_LFS_WEBDAV_PASSWORD 提供",
        ));
    }
    Ok(WebdavConfig {
        url,
        username: raw.username,
        password,
        objects_root,
        tmp_root,
        max_requests: raw.max_requests,
        timeout_secs: raw.timeout_secs,
        min_throughput_bytes_per_sec: raw.min_throughput_bytes_per_sec,
    })
}

/// 去掉尾部 `/` 并拒绝空路径；网盘路径统一成不带尾斜杠的形式，便于后续拼接。
///
/// 同时拒绝 `.` / `..` 路径段：后续会在 root 下拼接对象子路径再交给 bdpan，
/// 词法逃逸（如 `/apps/bdpan/../etc`）必须在这里拦截。
fn validate_remote_root(raw: &str, key: &str) -> Result<String, ConfigError> {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ConfigError::invalid(format!("{key} 不能为空")));
    }
    if trimmed.split('/').any(|segment| segment == "." || segment == "..") {
        return Err(ConfigError::invalid(format!(
            "{key} 不允许包含 . 或 .. 路径段，实际为 {trimmed}"
        )));
    }
    Ok(trimmed.to_owned())
}

/// 校验 WebDAV 根路径：必须是以 `/` 开头的账号根内路径；`/` 表示账号根。
fn validate_webdav_root(raw: &str, key: &str) -> Result<String, ConfigError> {
    if raw.is_empty() {
        return Err(ConfigError::invalid(format!("{key} 不能为空")));
    }
    if !raw.starts_with('/') {
        return Err(ConfigError::invalid(format!(
            "{key} 必须是以 / 开头的账号根内路径，实际为 {raw}"
        )));
    }
    if raw == "/" {
        return Ok("/".to_owned());
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ConfigError::invalid(format!("{key} 不能为空")));
    }
    for segment in trimmed.split('/').skip(1) {
        if segment.is_empty() {
            return Err(ConfigError::invalid(format!(
                "{key} 不允许包含空路径段，实际为 {trimmed}"
            )));
        }
        if segment == "." || segment == ".." {
            return Err(ConfigError::invalid(format!(
                "{key} 不允许包含 . 或 .. 路径段，实际为 {trimmed}"
            )));
        }
    }
    Ok(trimmed.to_owned())
}

/// 校验 WebDAV 基础 URL：只接受 http/https，不内嵌凭据、查询串或片段。
fn validate_webdav_url(raw: &str) -> Result<String, ConfigError> {
    let url = reqwest::Url::parse(raw)
        .map_err(|_| ConfigError::invalid("storage.webdav.url 不是合法 URL"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ConfigError::invalid(format!(
            "storage.webdav.url 只支持 http:// 或 https://，实际协议为 {}",
            url.scheme()
        )));
    }
    if url.host_str().is_none() {
        return Err(ConfigError::invalid("storage.webdav.url 缺少主机名"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConfigError::invalid(
            "storage.webdav.url 不应内嵌用户名或口令，请使用 username/password 配置",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ConfigError::invalid("storage.webdav.url 不应带查询串或片段"));
    }
    Ok(url.to_string())
}

/// 判断 `child` 是否为 `parent` 的严格子目录；`parent = "/"` 时除 `/` 外的绝对路径都算子目录。
fn is_strict_subdir(parent: &str, child: &str) -> bool {
    if parent == "/" {
        return child != "/" && child.starts_with('/');
    }
    child.strip_prefix(parent).is_some_and(|rest| rest.starts_with('/'))
}

/// `public_base` 留空表示走相对路径；非空时必须是 http(s) 绝对地址。
fn validate_public_base(raw: &str) -> Result<String, ConfigError> {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(ConfigError::invalid(format!(
            "server.public_base 必须留空或以 http:// / https:// 开头，实际为 {trimmed}"
        )));
    }
    Ok(trimmed.to_owned())
}

/// 判断网盘路径是否落在授权目录内（允许授权目录本身）。
fn is_under_authorized_root(remote: &str) -> bool {
    remote == AUTHORIZED_REMOTE_PREFIX
        || remote.starts_with(&format!("{AUTHORIZED_REMOTE_PREFIX}/"))
}

/// 与 TOML 一一对应的原始结构，只做反序列化；`deny_unknown_fields` 让拼错的键启动即报错。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    server: RawServer,
    storage: RawStorage,
    #[serde(default)]
    cache: RawCache,
    #[serde(default)]
    accounts: RawAccounts,
    #[serde(default)]
    auth: RawAuth,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServer {
    listen: SocketAddr,
    #[serde(default)]
    public_base: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStorage {
    #[serde(default)]
    backend: StorageBackend,
    #[serde(default)]
    max_object_bytes: u64,
    #[serde(default = "default_chunk_size_bytes")]
    chunk_size_bytes: u64,
    #[serde(default)]
    bdpan: Option<toml::Table>,
    #[serde(default)]
    webdav: Option<toml::Table>,
    /// 旧版扁平 storage 字段：只用于启动期给出明确迁移错误，不再参与构造。
    #[serde(default)]
    objects_root: Option<String>,
    /// 旧版扁平 storage 字段：只用于启动期给出明确迁移错误。
    #[serde(default)]
    tmp_root: Option<String>,
    /// 旧版扁平 storage 字段：只用于启动期给出明确迁移错误。
    #[serde(default)]
    bdpan_bin: Option<PathBuf>,
    /// 旧版扁平 storage 字段：只用于启动期给出明确迁移错误。
    #[serde(default)]
    max_bdpan_procs: Option<usize>,
    /// 旧版扁平 storage 字段：只用于启动期给出明确迁移错误。
    #[serde(default)]
    bdpan_timeout_secs: Option<u64>,
    /// 旧版扁平 storage 字段：只用于启动期给出明确迁移错误。
    #[serde(default)]
    bdpan_min_throughput_bytes_per_sec: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBdpan {
    objects_root: String,
    tmp_root: String,
    #[serde(default)]
    bdpan_bin: Option<PathBuf>,
    max_bdpan_procs: usize,
    #[serde(default = "default_bdpan_timeout_secs")]
    bdpan_timeout_secs: u64,
    #[serde(default = "default_bdpan_min_throughput")]
    bdpan_min_throughput_bytes_per_sec: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWebdav {
    url: String,
    username: String,
    #[serde(default)]
    password: String,
    objects_root: String,
    tmp_root: String,
    #[serde(default = "default_webdav_max_requests")]
    max_requests: usize,
    #[serde(default = "default_webdav_timeout_secs")]
    timeout_secs: u64,
    #[serde(default = "default_webdav_min_throughput")]
    min_throughput_bytes_per_sec: u64,
}

/// 分片阈值缺省值：2 GiB。
fn default_chunk_size_bytes() -> u64 {
    DEFAULT_CHUNK_SIZE_BYTES
}

/// 非传输命令超时 / 传输启动宽限的缺省值：300s。
fn default_bdpan_timeout_secs() -> u64 {
    300
}

/// 传输最低吞吐缺省值：100 KiB/s（低于它视为卡死，按文件大小放大超时）。
fn default_bdpan_min_throughput() -> u64 {
    102_400
}

/// WebDAV 单请求固定超时缺省值。
fn default_webdav_timeout_secs() -> u64 {
    DEFAULT_WEBDAV_TIMEOUT_SECS
}

/// WebDAV 传输最低吞吐缺省值。
fn default_webdav_min_throughput() -> u64 {
    DEFAULT_WEBDAV_MIN_THROUGHPUT
}

/// WebDAV 并发请求上限缺省值。
fn default_webdav_max_requests() -> usize {
    DEFAULT_WEBDAV_MAX_REQUESTS
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCache {
    dir: Option<PathBuf>,
    #[serde(default = "default_cache_max_bytes")]
    max_bytes: u64,
}

impl Default for RawCache {
    fn default() -> Self {
        Self { dir: None, max_bytes: DEFAULT_CACHE_MAX_BYTES }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAccounts {
    /// 账户库路径；留空时由数据根推导。
    #[serde(default)]
    db: PathBuf,
    #[serde(default = "default_min_password_len")]
    min_password_len: usize,
    #[serde(default = "default_registration")]
    registration: RegistrationPolicy,
    #[serde(default = "default_default_role")]
    default_role: Role,
    #[serde(default = "default_registration_per_hour")]
    registration_per_hour: u64,
    #[serde(default = "default_login_failures_per_5min")]
    login_failures_per_5min: u64,
    #[serde(default)]
    trust_proxy: bool,
}

impl Default for RawAccounts {
    fn default() -> Self {
        // 整个 `[accounts]` 段缺失时走这里；字段级 serde default 不会生效，
        // 因此必须显式给出每个缺省值，否则会静默退化成 0（口令下限）或未知策略。
        Self {
            db: PathBuf::new(),
            min_password_len: default_min_password_len(),
            registration: default_registration(),
            default_role: default_default_role(),
            registration_per_hour: default_registration_per_hour(),
            login_failures_per_5min: default_login_failures_per_5min(),
            trust_proxy: false,
        }
    }
}

/// 口令最小长度缺省值。
fn default_min_password_len() -> usize {
    DEFAULT_MIN_PASSWORD_LEN
}

/// 注册策略缺省值：`approval`（新账户需管理员审批后才可登录）。
fn default_registration() -> RegistrationPolicy {
    RegistrationPolicy::default()
}

/// 默认角色缺省值：`readwrite`。
fn default_default_role() -> Role {
    Role::default()
}

/// 注册限速缺省值。
fn default_registration_per_hour() -> u64 {
    DEFAULT_REGISTRATION_PER_HOUR
}

/// 登录失败限速缺省值。
fn default_login_failures_per_5min() -> u64 {
    DEFAULT_LOGIN_FAILURES_PER_5MIN
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAuth {
    #[serde(default)]
    users: BTreeMap<String, UserConfig>,
}

fn default_cache_max_bytes() -> u64 {
    DEFAULT_CACHE_MAX_BYTES
}

#[cfg(test)]
mod tests {
    use super::{Config, DEFAULT_CACHE_MAX_BYTES};
    use crate::config::env::EnvSource;
    use crate::config::error::ConfigError;
    use crate::config::model::{RegistrationPolicy, Role, StorageBackend};

    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};

    /// 口令哈希用占位串：本阶段只校验非空，格式校验留给 B4 认证分支。
    const PASSWORD_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    const VALID_CONFIG: &str = r#"
[server]
listen = "127.0.0.1:9001"
public_base = ""

[storage]
max_object_bytes = 4294967296

[storage.bdpan]
objects_root = "/apps/bdpan/lfs"
tmp_root = "/apps/bdpan/lfs/tmp"
bdpan_bin = "/usr/local/bin/bdpan"
max_bdpan_procs = 4
bdpan_timeout_secs = 77
bdpan_min_throughput_bytes_per_sec = 2048

[storage.webdav]
url = "http://127.0.0.1:5244/dav"
username = "netdisk-lfs"
password = "test-password"
objects_root = "/"
tmp_root = "/tmp"
max_requests = 5
timeout_secs = 42
min_throughput_bytes_per_sec = 8192

[cache]
dir = "/var/lib/netdisk-lfs/cache"
max_bytes = 214748364800

[accounts]
db = "/var/lib/netdisk-lfs/accounts.db"

[auth.users]
alice = { password_sha256 = "0000000000000000000000000000000000000000000000000000000000000000", role = "readwrite" }
bob = { password_sha256 = "0000000000000000000000000000000000000000000000000000000000000000", role = "readonly" }
"#;

    /// 只配置 `[storage.webdav]` 且省略全部可选字段的最小合法配置。
    const WEBDAV_ONLY_CONFIG: &str = r#"
[server]
listen = "127.0.0.1:9001"

[storage]
max_object_bytes = 0

[storage.webdav]
url = "http://127.0.0.1:5244/dav"
username = "netdisk-lfs"
password = "test-password"
objects_root = "/"
tmp_root = "/tmp"

[cache]
dir = "/var/lib/netdisk-lfs/cache"

[accounts]
db = "/var/lib/netdisk-lfs/accounts.db"
"#;

    /// 只配置 `[storage.bdpan]` 并显式选择 bdpan 后端的最小合法配置。
    const BDPAN_ONLY_CONFIG: &str = r#"
[server]
listen = "127.0.0.1:9001"

[storage]
backend = "bdpan"
max_object_bytes = 0

[storage.bdpan]
objects_root = "/apps/bdpan/lfs"
tmp_root = "/apps/bdpan/lfs/tmp"
bdpan_bin = "/usr/local/bin/bdpan"
max_bdpan_procs = 4

[cache]
dir = "/var/lib/netdisk-lfs/cache"

[accounts]
db = "/var/lib/netdisk-lfs/accounts.db"
"#;

    /// 在临时目录写入配置并调用真实解析器；`env_pairs` 显式注入环境变量快照。
    fn load(contents: &str, env_pairs: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let dir =
            tempfile::Builder::new().prefix("netdisk-lfs-config").tempdir().expect("创建临时目录");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, contents).expect("写入配置");
        Config::load_with(&path, &EnvSource::from_pairs(env_pairs))
    }

    /// 断言配置被拒绝并返回错误文本，便于检查错误信息是否指向具体字段。
    fn load_error(contents: &str, env_pairs: &[(&str, &str)]) -> String {
        load(contents, env_pairs).expect_err("配置应被拒绝").to_string()
    }

    /// 把 `VALID_CONFIG` 的 backend 显式改为 bdpan，用于覆盖 bdpan 活动路径。
    fn bdpan_config() -> String {
        VALID_CONFIG.replacen("[storage]\n", "[storage]\nbackend = \"bdpan\"\n", 1)
    }

    /// 合法配置应只解析活动 webdav 段，并读取显式配置的可选字段。
    #[test]
    fn given_valid_config_when_load_then_active_webdav_section_parsed() {
        let config = load(VALID_CONFIG, &[]).expect("合法配置应加载成功");

        assert_eq!(config.server.listen, "127.0.0.1:9001".parse::<SocketAddr>().expect("地址"));
        assert_eq!(config.server.public_base, "");
        assert_eq!(config.storage.backend, StorageBackend::Webdav, "缺省后端为 webdav");
        assert_eq!(config.storage.max_object_bytes, 4_294_967_296);
        assert_eq!(
            config.storage.chunk_size_bytes,
            crate::store::DEFAULT_CHUNK_SIZE_BYTES,
            "缺省分片阈值为 2 GiB"
        );
        assert!(config.storage.bdpan.is_none(), "非活动 bdpan 段不应构造成完整配置");
        let webdav = config.storage.webdav.as_ref().expect("活动 webdav 段应被解析");
        assert_eq!(webdav.url, "http://127.0.0.1:5244/dav");
        assert_eq!(webdav.username, "netdisk-lfs");
        assert_eq!(webdav.password, "test-password");
        assert_eq!(webdav.objects_root, "/");
        assert_eq!(webdav.tmp_root, "/tmp");
        assert_eq!(webdav.max_requests, 5, "显式 max_requests 应覆盖缺省值");
        assert_eq!(webdav.timeout_secs, 42, "显式 timeout_secs 应覆盖缺省值");
        assert_eq!(webdav.min_throughput_bytes_per_sec, 8192, "显式 min_throughput 应覆盖缺省值");
        assert_eq!(config.cache.dir, PathBuf::from("/var/lib/netdisk-lfs/cache"));
        assert_eq!(config.cache.max_bytes, 214_748_364_800);
        assert_eq!(config.accounts.db, PathBuf::from("/var/lib/netdisk-lfs/accounts.db"));
        assert_eq!(config.accounts.min_password_len, 12);
        assert_eq!(
            config.accounts.registration,
            RegistrationPolicy::Approval,
            "默认需要管理员审批"
        );
        assert_eq!(config.accounts.default_role, Role::Readwrite, "新账户默认读写");
        assert_eq!(config.accounts.registration_per_hour, 5);
        assert_eq!(config.accounts.login_failures_per_5min, 10);
        assert!(!config.accounts.trust_proxy, "默认不信任 X-Forwarded-For");
        assert_eq!(config.auth.users.len(), 2);
        assert_eq!(config.auth.users["alice"].role, Role::Readwrite);
        assert_eq!(config.auth.users["bob"].role, Role::Readonly);
        assert_eq!(config.runtime_env, crate::config::model::RuntimeEnv::Dev);
        assert_eq!(config.data_dir, None);
    }

    /// 显式选择 bdpan 后应只解析 `[storage.bdpan]`，并读取非默认可选参数。
    #[test]
    fn given_bdpan_backend_when_load_then_bdpan_section_parsed_and_webdav_ignored() {
        let config = load(&bdpan_config(), &[]).expect("bdpan 配置应合法");

        assert_eq!(config.storage.backend, StorageBackend::Bdpan);
        assert!(config.storage.webdav.is_none(), "非活动 webdav 段不应构造成完整配置");
        let bdpan = config.storage.bdpan.as_ref().expect("活动 bdpan 段应被解析");
        assert_eq!(bdpan.objects_root, "/apps/bdpan/lfs");
        assert_eq!(bdpan.tmp_root, "/apps/bdpan/lfs/tmp");
        assert_eq!(bdpan.bdpan_bin, PathBuf::from("/usr/local/bin/bdpan"));
        assert_eq!(bdpan.max_bdpan_procs, 4);
        assert_eq!(bdpan.bdpan_timeout_secs, 77, "显式 bdpan_timeout_secs 应生效");
        assert_eq!(bdpan.bdpan_min_throughput_bytes_per_sec, 2048, "显式 bdpan 最低吞吐应生效");
    }

    /// 省略 `backend` 且只有 webdav 段时仍默认选择 webdav，并给可选项补缺省值。
    #[test]
    fn given_backend_omitted_with_webdav_only_when_load_then_defaults_to_webdav() {
        let config = load(WEBDAV_ONLY_CONFIG, &[]).expect("webdav 最小配置应合法");

        assert_eq!(config.storage.backend, StorageBackend::Webdav);
        assert!(config.storage.bdpan.is_none(), "未配置的 bdpan 段应为 None");
        let webdav = config.storage.webdav.as_ref().expect("webdav 段应存在");
        assert_eq!(webdav.max_requests, 2, "并发请求缺省 2");
        assert_eq!(webdav.timeout_secs, 300, "单请求超时缺省 300s");
        assert_eq!(webdav.min_throughput_bytes_per_sec, 102_400, "传输最低吞吐缺省 100 KiB/s");
        assert_eq!(config.storage.chunk_size_bytes, 2_147_483_648, "分片阈值缺省 2 GiB");
    }

    /// 显式 `backend = "bdpan"` 且只给 bdpan 段时应正常加载，不要求 webdav 段。
    #[test]
    fn given_explicit_bdpan_with_only_bdpan_section_when_load_then_accepted() {
        let config = load(BDPAN_ONLY_CONFIG, &[]).expect("bdpan 最小配置应合法");

        assert_eq!(config.storage.backend, StorageBackend::Bdpan);
        assert!(config.storage.webdav.is_none(), "未配置的 webdav 段应为 None");
        assert_eq!(
            config.storage.bdpan.as_ref().expect("bdpan 段应存在").objects_root,
            "/apps/bdpan/lfs"
        );
    }

    /// 默认 webdav 后端缺少 `[storage.webdav]` 段时必须启动报错并指出段名。
    #[test]
    fn given_default_webdav_without_webdav_section_when_load_then_rejected() {
        let contents = BDPAN_ONLY_CONFIG.replace("backend = \"bdpan\"\n", "");

        let message = load_error(&contents, &[]);

        assert!(message.contains("storage.webdav"), "实际错误：{message}");
    }

    /// 显式 bdpan 后端缺少 `[storage.bdpan]` 段时必须启动报错并指出段名。
    #[test]
    fn given_explicit_bdpan_without_bdpan_section_when_load_then_rejected() {
        let contents = WEBDAV_ONLY_CONFIG.replacen(
            "max_object_bytes = 0",
            "backend = \"bdpan\"\nmax_object_bytes = 0",
            1,
        );

        let message = load_error(&contents, &[]);

        assert!(message.contains("[storage.bdpan]"), "实际错误：{message}");
    }

    /// bdpan 为活动后端时，保留的 webdav 段即使口令为空且未设 env 也不阻断启动。
    #[test]
    fn given_bdpan_backend_with_empty_webdav_password_when_load_then_inactive_ignored() {
        let contents = bdpan_config().replace("password = \"test-password\"", "password = \"\"");

        let config = load(&contents, &[]).expect("非活动 webdav 缺口令不应阻断 bdpan 启动");

        assert_eq!(config.storage.backend, StorageBackend::Bdpan);
        assert!(config.storage.webdav.is_none());
        assert!(config.storage.bdpan.is_some());
    }

    /// webdav 为活动后端时，保留的 bdpan 段即使参数非法也不阻断启动。
    #[test]
    fn given_webdav_backend_with_invalid_bdpan_when_load_then_inactive_ignored() {
        let contents =
            VALID_CONFIG.replace("objects_root = \"/apps/bdpan/lfs\"", "objects_root = \"/lfs\"");

        let config = load(&contents, &[]).expect("非活动 bdpan 路径非法不应阻断 webdav 启动");

        assert_eq!(config.storage.backend, StorageBackend::Webdav);
        assert!(config.storage.bdpan.is_none());
        assert!(config.storage.webdav.is_some());
    }

    /// `/` 可以作为 webdav 账号根内对象根，`/tmp` 是它的严格子目录。
    #[test]
    fn given_webdav_objects_root_slash_when_load_then_root_and_subdir_accepted() {
        let config = load(WEBDAV_ONLY_CONFIG, &[]).expect("根路径配置应合法");

        let webdav = config.storage.webdav.as_ref().expect("webdav 段应存在");
        assert_eq!(webdav.objects_root, "/");
        assert_eq!(webdav.tmp_root, "/tmp");
    }

    /// webdav 根路径的尾斜杠应被去掉，保留账号根内路径语义。
    #[test]
    fn given_webdav_roots_with_trailing_slash_when_load_then_normalized() {
        let contents = WEBDAV_ONLY_CONFIG
            .replace("objects_root = \"/\"", "objects_root = \"/bdpan/lfs/\"")
            .replace("tmp_root = \"/tmp\"", "tmp_root = \"/bdpan/lfs/tmp/\"");

        let config = load(&contents, &[]).expect("带尾斜杠的路径应合法");

        let webdav = config.storage.webdav.as_ref().expect("webdav 段应存在");
        assert_eq!(webdav.objects_root, "/bdpan/lfs");
        assert_eq!(webdav.tmp_root, "/bdpan/lfs/tmp");
    }

    /// webdav 根路径为空时拒绝。
    #[test]
    fn given_empty_webdav_objects_root_when_load_then_rejected() {
        let contents = WEBDAV_ONLY_CONFIG.replace("objects_root = \"/\"", "objects_root = \"\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("storage.webdav.objects_root"), "实际错误：{message}");
    }

    /// webdav 根路径不是以 `/` 开头的账号根内路径时拒绝。
    #[test]
    fn given_relative_webdav_objects_root_when_load_then_rejected() {
        let contents =
            WEBDAV_ONLY_CONFIG.replace("objects_root = \"/\"", "objects_root = \"bdpan/lfs\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("storage.webdav.objects_root"), "实际错误：{message}");
    }

    /// webdav 根路径包含 `.`/`..` 路径段时拒绝。
    #[test]
    fn given_webdav_objects_root_with_dotdot_segment_when_load_then_rejected() {
        let contents =
            WEBDAV_ONLY_CONFIG.replace("objects_root = \"/\"", "objects_root = \"/bdpan/../lfs\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("路径段"), "实际错误：{message}");
    }

    /// webdav 根路径包含空路径段时拒绝。
    #[test]
    fn given_webdav_objects_root_with_empty_segment_when_load_then_rejected() {
        let contents =
            WEBDAV_ONLY_CONFIG.replace("objects_root = \"/\"", "objects_root = \"/bdpan//lfs\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("空路径段"), "实际错误：{message}");
    }

    /// `tmp_root` 不在 webdav `objects_root` 之下时拒绝。
    #[test]
    fn given_webdav_tmp_root_outside_objects_root_when_load_then_rejected() {
        let contents = WEBDAV_ONLY_CONFIG
            .replace("objects_root = \"/\"", "objects_root = \"/bdpan/lfs\"")
            .replace("tmp_root = \"/tmp\"", "tmp_root = \"/other-tmp\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("storage.webdav.tmp_root"), "实际错误：{message}");
    }

    /// `tmp_root` 与 webdav `objects_root` 相同（不是子目录）时拒绝；根 `/` 下的 `/` 也拒绝。
    #[test]
    fn given_webdav_tmp_root_equal_to_objects_root_when_load_then_rejected() {
        let nested = WEBDAV_ONLY_CONFIG
            .replace("objects_root = \"/\"", "objects_root = \"/bdpan/lfs\"")
            .replace("tmp_root = \"/tmp\"", "tmp_root = \"/bdpan/lfs\"");
        let root = WEBDAV_ONLY_CONFIG.replace("tmp_root = \"/tmp\"", "tmp_root = \"/\"");

        assert!(load_error(&nested, &[]).contains("storage.webdav.tmp_root"), "相同目录不是子目录");
        assert!(
            load_error(&root, &[]).contains("storage.webdav.tmp_root"),
            "根目录不是自己的子目录"
        );
    }

    /// `chunk_size_bytes = 0` 在配置校验阶段拒绝。
    #[test]
    fn given_zero_chunk_size_when_load_then_rejected() {
        let contents = VALID_CONFIG.replace(
            "max_object_bytes = 4294967296",
            "max_object_bytes = 4294967296\nchunk_size_bytes = 0",
        );

        let message = load_error(&contents, &[]);

        assert!(message.contains("storage.chunk_size_bytes"), "实际错误：{message}");
    }

    /// 超过 32 GiB 的分片阈值拒绝；恰好 32 GiB 接受。
    #[test]
    fn given_chunk_size_over_32gib_when_load_then_rejected_and_exact_limit_accepted() {
        let too_big = VALID_CONFIG.replace(
            "max_object_bytes = 4294967296",
            "max_object_bytes = 4294967296\nchunk_size_bytes = 34359738369",
        );
        let limit = VALID_CONFIG.replace(
            "max_object_bytes = 4294967296",
            "max_object_bytes = 4294967296\nchunk_size_bytes = 34359738368",
        );

        assert!(load_error(&too_big, &[]).contains("storage.chunk_size_bytes"), "超上限应被拒绝");
        let config = load(&limit, &[]).expect("恰好 32 GiB 应被接受");
        assert_eq!(config.storage.chunk_size_bytes, 34_359_738_368);
    }

    /// TOML 与 env 都没有 webdav 口令时启动报错，并提示环境变量名。
    #[test]
    fn given_missing_webdav_password_when_load_then_rejected_with_env_hint() {
        let contents =
            WEBDAV_ONLY_CONFIG.replace("password = \"test-password\"", "password = \"\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("storage.webdav.password"), "实际错误：{message}");
        assert!(message.contains("NETDISK_LFS_WEBDAV_PASSWORD"), "实际错误：{message}");
    }

    /// 环境变量口令优先于 TOML 口令。
    #[test]
    fn given_env_webdav_password_when_load_then_env_overrides_toml() {
        let config =
            load(VALID_CONFIG, &[(crate::config::NETDISK_LFS_WEBDAV_PASSWORD, "env-password")])
                .expect("带 env 口令的配置应合法");

        let webdav = config.storage.webdav.as_ref().expect("webdav 段应存在");
        assert_eq!(webdav.password, "env-password", "进程环境/.env 口令优先于 TOML");
    }

    /// 空环境变量按未设置处理，回退到 TOML 口令；TOML 为空时由 env 补齐。
    #[test]
    fn given_empty_env_password_when_toml_has_password_then_toml_used() {
        let from_toml = load(VALID_CONFIG, &[(crate::config::NETDISK_LFS_WEBDAV_PASSWORD, "")])
            .expect("空 env 应回退 TOML 口令");
        let from_env_config =
            WEBDAV_ONLY_CONFIG.replace("password = \"test-password\"", "password = \"\"");
        let from_env =
            load(&from_env_config, &[(crate::config::NETDISK_LFS_WEBDAV_PASSWORD, "env-password")])
                .expect("TOML 为空时 env 口令应生效");

        assert_eq!(from_toml.storage.webdav.as_ref().expect("webdav 段").password, "test-password");
        assert_eq!(from_env.storage.webdav.as_ref().expect("webdav 段").password, "env-password");
    }

    /// `WebdavConfig` 的 Debug 输出必须隐藏口令。
    #[test]
    fn given_webdav_config_when_debug_then_password_redacted() {
        let config = load(VALID_CONFIG, &[]).expect("合法配置");
        let webdav = config.storage.webdav.as_ref().expect("webdav 段应存在");

        let debug = format!("{webdav:?}");

        assert!(!debug.contains("test-password"), "Debug 不得包含口令：{debug}");
        assert!(debug.contains("<redacted>"), "Debug 应显示脱敏标记：{debug}");
    }

    /// 非 http/https 或无法解析的 webdav URL 在配置阶段拒绝，且错误不回显 URL 内容。
    #[test]
    fn given_invalid_webdav_url_when_load_then_rejected_without_echoing_url() {
        for (bad_url, expected) in [
            ("ftp://127.0.0.1:5244/dav", "http"),
            ("not-a-url-with-SECRET", "合法 URL"),
            ("http://user:SECRET@127.0.0.1:5244/dav", "内嵌"),
        ] {
            let contents = WEBDAV_ONLY_CONFIG
                .replace("url = \"http://127.0.0.1:5244/dav\"", &format!("url = \"{bad_url}\""));

            let message = load_error(&contents, &[]);

            assert!(message.contains("storage.webdav.url"), "实际错误：{message}");
            assert!(message.contains(expected), "实际错误：{message}");
            assert!(!message.contains("SECRET"), "错误不得回显 URL 中的凭据：{message}");
        }
    }

    /// 旧版扁平 storage 字段必须被拒绝，错误中给出迁移到嵌套段的说明。
    #[test]
    fn given_legacy_flat_storage_when_load_then_migration_error() {
        let contents = r#"
[server]
listen = "127.0.0.1:9001"

[storage]
objects_root = "/apps/bdpan/lfs"
tmp_root = "/apps/bdpan/lfs/tmp"
bdpan_bin = "/usr/local/bin/bdpan"
max_object_bytes = 4294967296
max_bdpan_procs = 4

[cache]
dir = "/var/lib/netdisk-lfs/cache"
"#;

        let message = load_error(contents, &[]);

        assert!(message.contains("旧版扁平"), "实际错误：{message}");
        assert!(message.contains("[storage.bdpan]"), "应提示迁移目标段：{message}");
        assert!(message.contains("[storage.webdav]"), "应提示新增 webdav 段：{message}");
        assert!(message.contains("迁移"), "应提示查阅迁移说明：{message}");
    }

    /// 旧版扁平字段在显式 bdpan 后端时提示迁移到 `[storage.bdpan]`，不要求 webdav 段。
    #[test]
    fn given_legacy_flat_storage_with_bdpan_backend_when_load_then_hint_omits_webdav() {
        let contents = r#"
[server]
listen = "127.0.0.1:9001"

[storage]
backend = "bdpan"
objects_root = "/apps/bdpan/lfs"
tmp_root = "/apps/bdpan/lfs/tmp"
bdpan_bin = "/usr/local/bin/bdpan"
max_object_bytes = 4294967296
max_bdpan_procs = 4

[cache]
dir = "/var/lib/netdisk-lfs/cache"
"#;

        let message = load_error(contents, &[]);

        assert!(message.contains("[storage.bdpan]"), "应提示迁移目标段：{message}");
        assert!(message.contains("backend = \"bdpan\""), "应提示保持 bdpan 后端：{message}");
        assert!(
            !message.contains("[storage.webdav]"),
            "bdpan 迁移提示不应要求 webdav 段：{message}"
        );
    }

    /// 缺少 `max_object_bytes` 时默认 0（不限制）。
    #[test]
    fn given_missing_max_object_bytes_when_load_then_defaults_to_unlimited() {
        let contents = WEBDAV_ONLY_CONFIG.replace("max_object_bytes = 0\n", "");

        let config = load(&contents, &[]).expect("max_object_bytes 应有缺省值 0");

        assert_eq!(config.storage.max_object_bytes, 0);
    }

    #[test]
    fn given_missing_required_section_when_load_then_parse_error_names_field() {
        let contents = VALID_CONFIG.replace("[server]", "[server-typo]");

        let message = load_error(&contents, &[]);

        assert!(message.contains("server"), "实际错误：{message}");
    }

    #[test]
    fn given_illegal_type_when_load_then_parse_error_points_at_key() {
        let contents = VALID_CONFIG.replace("listen = \"127.0.0.1:9001\"", "listen = 9001");

        let message = load_error(&contents, &[]);

        assert!(message.contains("invalid type"), "实际错误：{message}");
        assert!(message.contains("9001"), "实际错误：{message}");
    }

    /// `[storage.bdpan]` 拼错键名时 deny_unknown_fields 立即报错。
    #[test]
    fn given_unknown_field_when_load_then_typo_is_rejected() {
        let contents = bdpan_config().replace("max_bdpan_procs = 4", "max_bdpan_proc = 4");

        let message = load_error(&contents, &[]);

        assert!(message.contains("unknown field"), "实际错误：{message}");
    }

    /// 环境变量覆盖 BDPAN_BIN 与数据根；`[accounts]` 缺失时取缺省值。
    #[test]
    fn given_env_overrides_when_load_then_env_wins_and_data_dir_fills_cache() {
        let contents = r#"
[server]
listen = "127.0.0.1:9001"

[storage]
backend = "bdpan"
max_object_bytes = 4294967296

[storage.bdpan]
objects_root = "/apps/bdpan/lfs"
tmp_root = "/apps/bdpan/lfs/tmp"
bdpan_bin = "/usr/local/bin/bdpan"
max_bdpan_procs = 4
"#;
        let env = [
            ("BDPAN_BIN", "/opt/bdpan/bin/bdpan"),
            ("NETDISK_LFS_DATA_DIR", "/srv/netdisk-lfs"),
            ("NETDISK_LFS_ENV", "prod"),
        ];

        let config = load(contents, &env).expect("env 覆盖后应合法");

        assert_eq!(
            config.storage.bdpan.as_ref().expect("bdpan 段应存在").bdpan_bin,
            PathBuf::from("/opt/bdpan/bin/bdpan")
        );
        assert_eq!(config.cache.dir, PathBuf::from("/srv/netdisk-lfs/cache"));
        assert_eq!(config.cache.max_bytes, DEFAULT_CACHE_MAX_BYTES);
        assert_eq!(config.accounts.db, PathBuf::from("/srv/netdisk-lfs/accounts.db"));
        assert_eq!(
            config.accounts.min_password_len, 12,
            "[accounts] 段缺失时最小口令长度仍应是缺省 12"
        );
        assert_eq!(config.runtime_env, crate::config::model::RuntimeEnv::Prod);
        assert_eq!(config.data_dir.as_deref(), Some(Path::new("/srv/netdisk-lfs")));
    }

    /// `cache.dir` 与数据根都缺失时启动报错并提示环境变量名。
    #[test]
    fn given_no_cache_and_no_data_dir_when_load_then_cache_dir_required() {
        let contents = r#"
[server]
listen = "127.0.0.1:9001"

[storage]
backend = "bdpan"
max_object_bytes = 4294967296

[storage.bdpan]
objects_root = "/apps/bdpan/lfs"
tmp_root = "/apps/bdpan/lfs/tmp"
bdpan_bin = "/usr/local/bin/bdpan"
max_bdpan_procs = 4
"#;

        let message = load_error(contents, &[]);

        assert!(message.contains("cache.dir"), "实际错误：{message}");
        assert!(message.contains("NETDISK_LFS_DATA_DIR"), "实际错误：{message}");
    }

    /// 缺少 `storage.bdpan.bdpan_bin` 且未设置 `BDPAN_BIN` 时报错并给出环境变量提示。
    #[test]
    fn given_bdpan_bin_absent_when_load_then_env_hint_reported() {
        let contents = r#"
[server]
listen = "127.0.0.1:9001"

[storage]
backend = "bdpan"
max_object_bytes = 4294967296

[storage.bdpan]
objects_root = "/apps/bdpan/lfs"
tmp_root = "/apps/bdpan/lfs/tmp"
max_bdpan_procs = 4

[cache]
dir = "/var/lib/netdisk-lfs/cache"
"#;

        let message = load_error(contents, &[]);

        assert!(message.contains("BDPAN_BIN"), "实际错误：{message}");
    }

    /// bdpan 的 `objects_root` 不在授权目录 `/apps/bdpan/` 下时拒绝。
    #[test]
    fn given_remote_root_outside_authorized_dir_when_load_then_rejected() {
        let contents =
            bdpan_config().replace("objects_root = \"/apps/bdpan/lfs\"", "objects_root = \"/lfs\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("/apps/bdpan"), "实际错误：{message}");
    }

    /// bdpan 根路径含 `..` 路径段时拒绝。
    #[test]
    fn given_dotdot_segment_in_remote_root_when_load_then_rejected() {
        let contents = bdpan_config().replace(
            "objects_root = \"/apps/bdpan/lfs\"",
            "objects_root = \"/apps/bdpan/lfs/../..\"",
        );
        let tmp = bdpan_config().replace(
            "tmp_root = \"/apps/bdpan/lfs/tmp\"",
            "tmp_root = \"/apps/bdpan/lfs/tmp/../..\"",
        );

        assert!(load_error(&contents, &[]).contains("路径段"), "实际错误见上");
        assert!(load_error(&tmp, &[]).contains("路径段"), "实际错误见上");
    }

    /// bdpan 可执行路径不是绝对路径时拒绝。
    #[test]
    fn given_relative_bdpan_bin_when_load_then_rejected() {
        let contents =
            bdpan_config().replace("bdpan_bin = \"/usr/local/bin/bdpan\"", "bdpan_bin = \"bdpan\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("绝对路径"), "实际错误：{message}");
    }

    #[test]
    fn given_empty_or_colon_username_when_load_then_rejected() {
        let empty = VALID_CONFIG.replace("bob = { password_sha256", "\"\" = { password_sha256");
        let colon = VALID_CONFIG.replace("bob = { password_sha256", "\"a:b\" = { password_sha256");

        assert!(load_error(&empty, &[]).contains("用户名不能为空"), "实际错误见上");
        assert!(load_error(&colon, &[]).contains("':'"), "实际错误见上");
    }

    /// bdpan 的 `tmp_root` 不在其 `objects_root` 之下时拒绝。
    #[test]
    fn given_tmp_root_outside_objects_root_when_load_then_rejected() {
        let contents = bdpan_config()
            .replace("tmp_root = \"/apps/bdpan/lfs/tmp\"", "tmp_root = \"/apps/bdpan/other-tmp\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("storage.bdpan.tmp_root"), "实际错误：{message}");
    }

    #[test]
    fn given_zero_max_object_bytes_when_load_then_unlimited() {
        // 0 = 不限制（大对象场景），不是非法值。
        let contents =
            VALID_CONFIG.replace("max_object_bytes = 4294967296", "max_object_bytes = 0");

        let config = load(&contents, &[]).expect("0 表示不限制，应通过校验");

        assert_eq!(config.storage.max_object_bytes, 0);
    }

    /// bdpan 的并发进程上限为 0 时拒绝。
    #[test]
    fn given_zero_bdpan_procs_when_load_then_rejected() {
        let contents = bdpan_config().replace("max_bdpan_procs = 4", "max_bdpan_procs = 0");

        assert!(load_error(&contents, &[]).contains("max_bdpan_procs"));
    }

    #[test]
    fn given_relative_data_dir_when_load_then_rejected() {
        // 相对路径会让 cache/accounts.db 落点随 CWD 漂移。
        let message = load_error(VALID_CONFIG, &[("NETDISK_LFS_DATA_DIR", "relative/data")]);

        assert!(message.contains("绝对路径"), "实际错误：{message}");
    }

    #[test]
    fn given_out_of_range_min_password_len_when_load_then_rejected() {
        let anchor = "[accounts]\ndb = \"/var/lib/netdisk-lfs/accounts.db\"";
        let zero = VALID_CONFIG.replace(anchor, &format!("{anchor}\nmin_password_len = 0"));
        let too_big = VALID_CONFIG.replace(anchor, &format!("{anchor}\nmin_password_len = 129"));

        let zero_error = load_error(&zero, &[]);
        let big_error = load_error(&too_big, &[]);
        assert!(zero_error.contains("min_password_len"), "0 应被拒绝；实际错误：{zero_error}");
        assert!(big_error.contains("min_password_len"), ">128 应被拒绝；实际错误：{big_error}");
    }

    #[test]
    fn given_no_accounts_section_when_load_then_min_password_len_defaults_to_12() {
        let config = load(VALID_CONFIG, &[]).expect("合法配置");

        assert_eq!(config.accounts.min_password_len, 12);
    }

    #[test]
    fn given_policy_fields_omitted_when_load_then_match_accounts_default() {
        // VALID_CONFIG 的 [accounts] 只写了 db；其余字段应等于 AccountsConfig::default()，
        // 防止「字段级默认」与「整段默认」两处漂移。
        let config = load(VALID_CONFIG, &[]).expect("合法配置");
        let defaults = crate::config::model::AccountsConfig::default();

        assert_eq!(config.accounts.registration, defaults.registration);
        assert_eq!(config.accounts.default_role, defaults.default_role);
        assert_eq!(config.accounts.registration_per_hour, defaults.registration_per_hour);
        assert_eq!(config.accounts.login_failures_per_5min, defaults.login_failures_per_5min);
        assert_eq!(config.accounts.trust_proxy, defaults.trust_proxy);
    }

    #[test]
    fn given_unknown_role_when_load_then_rejected() {
        let contents = VALID_CONFIG.replace("role = \"readonly\"", "role = \"owner\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("role"), "实际错误：{message}");
    }

    #[test]
    fn given_admin_role_when_load_then_accepted() {
        let contents = VALID_CONFIG.replace("role = \"readonly\"", "role = \"admin\"");

        let config = load(&contents, &[]).expect("admin 是合法角色");

        assert_eq!(config.auth.users["bob"].role, Role::Admin);
    }

    /// `accounts.db` 留空且设置了数据根时由数据根推导账户库路径。
    #[test]
    fn given_empty_accounts_db_and_data_dir_when_load_then_under_data_root() {
        let contents = r#"
[server]
listen = "127.0.0.1:9001"

[storage]
backend = "bdpan"
max_object_bytes = 0

[storage.bdpan]
objects_root = "/apps/bdpan/lfs"
tmp_root = "/apps/bdpan/lfs/tmp"
bdpan_bin = "/usr/local/bin/bdpan"
max_bdpan_procs = 4

[cache]
dir = "/var/lib/netdisk-lfs/cache"

[accounts]
db = ""
"#;

        let config = load(contents, &[("NETDISK_LFS_DATA_DIR", "/srv/netdisk-lfs")])
            .expect("空 db 应由数据根推导");

        assert_eq!(config.accounts.db, PathBuf::from("/srv/netdisk-lfs/accounts.db"));
        assert_eq!(config.accounts.min_password_len, 12);
    }

    #[test]
    fn given_relative_accounts_db_when_load_then_rejected() {
        let contents = VALID_CONFIG
            .replace("db = \"/var/lib/netdisk-lfs/accounts.db\"", "db = \"accounts.db\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("绝对路径"), "实际错误：{message}");
    }

    #[test]
    fn given_no_accounts_db_and_no_data_dir_when_load_then_both_options_reported() {
        let contents =
            VALID_CONFIG.replace("db = \"/var/lib/netdisk-lfs/accounts.db\"", "db = \"\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("accounts.db"), "实际错误：{message}");
        assert!(message.contains("NETDISK_LFS_DATA_DIR"), "实际错误：{message}");
    }

    #[test]
    fn given_empty_password_hash_when_load_then_rejected() {
        let contents = VALID_CONFIG.replace(
            &format!("password_sha256 = \"{PASSWORD_HASH}\", role = \"readonly\""),
            "password_sha256 = \"\", role = \"readonly\"",
        );

        let message = load_error(&contents, &[]);

        assert!(message.contains("password_sha256"), "实际错误：{message}");
    }

    #[test]
    fn given_non_http_public_base_when_load_then_rejected() {
        let contents =
            VALID_CONFIG.replace("public_base = \"\"", "public_base = \"lfs.example.com\"");

        let message = load_error(&contents, &[]);

        assert!(message.contains("public_base"), "实际错误：{message}");
    }

    #[test]
    fn given_public_base_with_trailing_slash_when_load_then_normalized() {
        let contents = VALID_CONFIG
            .replace("public_base = \"\"", "public_base = \"https://lfs.example.com/\"");

        let config = load(&contents, &[]).expect("合法配置");

        assert_eq!(config.server.public_base, "https://lfs.example.com");
    }

    #[test]
    fn given_invalid_runtime_env_when_load_then_rejected() {
        let message = load_error(VALID_CONFIG, &[("NETDISK_LFS_ENV", "staging")]);

        assert!(message.contains("NETDISK_LFS_ENV"), "实际错误：{message}");
    }

    #[test]
    fn given_explicit_registration_fields_when_load_then_parsed() {
        let anchor = "[accounts]\ndb = \"/var/lib/netdisk-lfs/accounts.db\"";
        let contents = VALID_CONFIG.replace(
            anchor,
            &format!(
                "{anchor}\nregistration = \"open\"\ndefault_role = \"readonly\"\nregistration_per_hour = 0\nlogin_failures_per_5min = 3\ntrust_proxy = true"
            ),
        );

        let config = load(&contents, &[]).expect("显式注册配置应合法");

        assert_eq!(config.accounts.registration, RegistrationPolicy::Open);
        assert_eq!(config.accounts.default_role, Role::Readonly);
        assert_eq!(config.accounts.registration_per_hour, 0, "0 = 不限");
        assert_eq!(config.accounts.login_failures_per_5min, 3);
        assert!(config.accounts.trust_proxy);
    }

    #[test]
    fn given_unknown_registration_policy_when_load_then_rejected() {
        let anchor = "[accounts]\ndb = \"/var/lib/netdisk-lfs/accounts.db\"";
        let contents =
            VALID_CONFIG.replace(anchor, &format!("{anchor}\nregistration = \"invite\""));

        let message = load_error(&contents, &[]);

        assert!(message.contains("registration"), "实际错误：{message}");
    }

    #[test]
    fn given_admin_default_role_when_load_then_rejected() {
        let anchor = "[accounts]\ndb = \"/var/lib/netdisk-lfs/accounts.db\"";
        let contents = VALID_CONFIG.replace(anchor, &format!("{anchor}\ndefault_role = \"admin\""));

        let message = load_error(&contents, &[]);

        assert!(message.contains("default_role"), "实际错误：{message}");
        assert!(message.contains("admin"), "实际错误：{message}");
    }
}
