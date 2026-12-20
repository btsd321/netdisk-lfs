//! netdisk-lfs 二进制入口：加载环境与配置、初始化日志，再启动 HTTP 服务。
//!
//! 启动期的文件读取（`.env`、TOML）与日志初始化都在 tokio runtime 之前完成，
//! 避免在 async 上下文里做阻塞 IO（见 docs/rust-style.md 第 8 节）。配置、路由与
//! 存储层实现都在 `netdisk_lfs` 库里，本文件只做启动编排。

mod cli;

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use netdisk_lfs::http::upload_dir;
use netdisk_lfs::{
    AccountError, AppState, BdpanBlobStore, BdpanProbe, BlobStore, Cache, CasStore, ChunkSizeError,
    Config, ConfigError, EnvSource, ObjectStore, PROBE_TTL, StorageBackend, StorageConfig,
    StorageProbe, UserStore, WebdavBlobStore, WebdavClient, WebdavError, WebdavProbe, init_logging,
    router, transient_dir,
};
use tokio::net::TcpListener;
use tracing::info;

use crate::cli::Cli;

/// `.env` 只放机器相关值；缺失时由真实环境变量提供。
const DOTENV_FILE: &str = ".env";

fn main() -> ExitCode {
    // 锁守卫必须活到进程退出：`_lock` 随 `serve` 返回才被丢弃，
    // 期间任何第二个实例都会在启动阶段被拒绝。
    match bootstrap().and_then(serve) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            // 日志可能尚未初始化，直接写 stderr，保证启动失败一定有输出。
            // thiserror 的 Display 只含最外层信息，逐层展开 source 链才能
            // 区分 EADDRINUSE / EACCES 这类根因。
            eprintln!("启动失败：{err}");
            let mut source = std::error::Error::source(&err);
            while let Some(cause) = source {
                eprintln!("  原因：{cause}");
                source = cause.source();
            }
            ExitCode::FAILURE
        },
    }
}

/// 启动阶段拿到的、需要在异步服务里复用的句柄。
struct Startup {
    /// 已校验的配置。
    config: Config,
    /// 账户库；`open` 只在这里（阻塞阶段）调用一次。
    accounts: UserStore,
    /// 单实例锁；随进程存活，Drop 时释放。
    _lock: Vec<SingletonLock>,
}

/// 同步启动阶段：读 `.env`、解析参数与配置、初始化日志、抢单实例锁、打开账户库。
fn bootstrap() -> Result<Startup, StartupError> {
    let cli = Cli::parse();
    let env = EnvSource::load(Path::new(DOTENV_FILE))?;
    let config_path = cli.config_path(&env);
    let config = Config::load_with(&config_path, &env)?;
    init_logging(config.runtime_env)?;

    // 单实例：缓存目录与网盘中转都假定只有一个进程，第二个实例必须在绑定端口前退出。
    let lock = acquire_singleton(&config)?;

    // 账户库：`UserStore::open` 是同步的（建目录、开 WAL、建表），只应在启动期调用，
    // 所以放在 tokio runtime 之前的阻塞阶段；失败即退出，绝不带病运行。
    let accounts = UserStore::open(&config.accounts.db)?;

    let data_dir = config
        .data_dir
        .as_deref()
        .map_or_else(|| "(unset)".to_owned(), |dir| dir.display().to_string());
    info!(
        config = %config_path.display(),
        listen = %config.server.listen,
        public_base = %config.server.public_base,
        runtime_env = %config.runtime_env,
        backend = %config.storage.backend,
        max_object_bytes = config.storage.max_object_bytes,
        chunk_size_bytes = config.storage.chunk_size_bytes,
        cache_dir = %config.cache.dir.display(),
        cache_max_bytes = config.cache.max_bytes,
        data_dir = %data_dir,
        auth_users = config.auth.users.len(),
        accounts_db = %accounts.path().display(),
        registration = %config.accounts.registration,
        default_role = %config.accounts.default_role,
        "配置加载完成"
    );
    if let Some(bdpan) = &config.storage.bdpan {
        info!(
            objects_root = %bdpan.objects_root,
            tmp_root = %bdpan.tmp_root,
            bdpan_bin = %bdpan.bdpan_bin.display(),
            max_bdpan_procs = bdpan.max_bdpan_procs,
            bdpan_timeout_secs = bdpan.bdpan_timeout_secs,
            bdpan_min_throughput_bytes_per_sec = bdpan.bdpan_min_throughput_bytes_per_sec,
            "bdpan 存储配置"
        );
    }
    if let Some(webdav) = &config.storage.webdav {
        info!(
            url = %webdav.url,
            username = %webdav.username,
            objects_root = %webdav.objects_root,
            tmp_root = %webdav.tmp_root,
            max_requests = webdav.max_requests,
            timeout_secs = webdav.timeout_secs,
            min_throughput_bytes_per_sec = webdav.min_throughput_bytes_per_sec,
            "webdav 存储配置（口令不入日志）"
        );
    }
    // 逐个打印用户与角色，便于核对权限配置；口令哈希不入日志。
    for (name, user) in &config.auth.users {
        tracing::debug!(user = %name, role = %user.role, "加载 LFS 用户凭据");
    }
    Ok(Startup { config, accounts, _lock: lock })
}

/// 建立 tokio 多线程 runtime 并运行服务。
fn serve(startup: Startup) -> Result<(), StartupError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_name("netdisk-lfs")
        .enable_all()
        .build()
        .map_err(StartupError::Runtime)?;
    runtime.block_on(run(startup))
}

async fn run(startup: Startup) -> Result<(), StartupError> {
    let Startup { config, accounts, _lock } = startup;
    let addr = config.server.listen;

    // 构造后端不触发任何 IO：WebDAV 客户端只在首个请求/探活时发 HTTP，bdpan 只在
    // 第一次真实读写时起子进程，配置错误由启动期配置校验提前拦截。
    let selection = select_storage(&config.storage)?;
    let probe = selection.probe;
    let store = selection.store;
    info!(
        backend = %config.storage.backend,
        backend_kind = probe.backend_kind().as_str(),
        chunk_size_bytes = config.storage.chunk_size_bytes,
        "存储后端已初始化"
    );

    // 缓存启动清理：删除超龄 `.part` 残留、扫描目录重建索引、按预算收敛。
    // 三步都不返回错误（失败只降级为直通并记 warn）：缓存可随时清空、清空不影响
    // 正确性，所以缓存侧的问题绝不能阻止服务启动。
    // 降级直通模式的中转文件落在一个专用临时子目录里，同样纳入清理——
    // 不能把整个系统临时目录传进来（会误删其它进程的文件）。
    let cache = Cache::open(&config.cache).await;
    let sweep = cache.sweep(&[upload_dir(&config), transient_dir()]).await;
    info!(
        cache_dir = %cache.root().display(),
        cache_max_bytes = cache.max_bytes(),
        cache_objects = cache.len(),
        cache_used_bytes = cache.used_bytes(),
        cache_enabled = cache.is_enabled(),
        stale_parts = sweep.stale_parts,
        stale_bytes = sweep.stale_bytes,
        evicted_objects = sweep.evicted_objects,
        "缓存启动扫描完成"
    );

    // 探活器：后端专用客户端与超时，给 `/healthz` 用。构造它不发请求/不起子进程，
    // 第一次探测发生在首个 `/healthz` 请求（或探针轮询）时。
    info!(
        probe_ttl_secs = PROBE_TTL.as_secs(),
        backend_kind = probe.backend_kind().as_str(),
        "存储后端探活已启用：/healthz 会按 TTL 复用探活结论"
    );

    let state = AppState::with_cache(store, Arc::new(config), cache)
        .with_account_store(Arc::new(accounts))
        .with_storage_probe(probe);

    let listener =
        TcpListener::bind(addr).await.map_err(|source| StartupError::Bind { addr, source })?;
    let bound = listener.local_addr().unwrap_or(addr);
    info!(address = %bound, "开始监听");

    // 带 ConnectInfo：注册限速要按来源地址计数，不信任 X-Forwarded-For 时只能靠它。
    axum::serve(listener, router(state).into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(StartupError::Serve)?;
    info!("HTTP 服务已退出");
    Ok(())
}

/// 按配置选出的存储后端：对象存储句柄与其探活器。
struct StorageSelection {
    /// 业务读写使用的对象存储。
    store: Arc<dyn ObjectStore>,
    /// `/healthz` 使用的探活器；`backend_kind` 随探活器确定。
    probe: Arc<dyn StorageProbe>,
}

/// 按 `storage.backend` 选择并构造对象存储与探活器。
///
/// 构造本身不接触后端：WebDAV 只建 HTTP 客户端与信号量，bdpan 只建子进程封装；
/// 第一次请求或探活才真正触发 IO。
fn select_storage(storage: &StorageConfig) -> Result<StorageSelection, StartupError> {
    match storage.backend {
        StorageBackend::Webdav => {
            let webdav = storage.webdav.as_ref().ok_or_else(|| {
                StartupError::Config(ConfigError::Invalid(
                    "storage.backend = \"webdav\" 时需要 [storage.webdav] 段".to_owned(),
                ))
            })?;
            let client_config = webdav.client_config();
            let client = WebdavClient::new(client_config.clone())?;
            let store = cas_store(
                WebdavBlobStore::new(client),
                &webdav.objects_root,
                &webdav.tmp_root,
                storage.chunk_size_bytes,
            )?;
            let probe = WebdavProbe::from_client_config(&client_config, &webdav.objects_root)?;
            Ok(StorageSelection { store: Arc::new(store), probe: Arc::new(probe) })
        },
        StorageBackend::Bdpan => {
            let bdpan = storage.bdpan.as_ref().ok_or_else(|| {
                StartupError::Config(ConfigError::Invalid(
                    "storage.backend = \"bdpan\" 时需要 [storage.bdpan] 段".to_owned(),
                ))
            })?;
            let store = cas_store(
                BdpanBlobStore::from_storage(bdpan),
                &bdpan.objects_root,
                &bdpan.tmp_root,
                storage.chunk_size_bytes,
            )?;
            let probe = BdpanProbe::from_storage(bdpan);
            Ok(StorageSelection { store: Arc::new(store), probe: Arc::new(probe) })
        },
    }
}

/// 用原始文件后端构造 `CasStore` 并应用配置的分片阈值。
fn cas_store<B: BlobStore>(
    blob: B,
    objects_root: &str,
    tmp_root: &str,
    chunk_size_bytes: u64,
) -> Result<CasStore<B>, ChunkSizeError> {
    CasStore::new(blob, objects_root, tmp_root).with_chunk_size(chunk_size_bytes)
}

/// Ctrl+C 与 SIGTERM 都触发优雅退出：停止接收新请求，等在途请求结束。
///
/// 信号源注册失败只降级为忽略该源，绝不让本 future 提前结束——
/// `with_graceful_shutdown` 把返回视作停机指令，提前 resolve 等于误停机。
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    () = wait_ctrl_c() => {},
                    _ = sigterm.recv() => info!("收到 SIGTERM，开始优雅退出"),
                }
            },
            Err(err) => {
                tracing::warn!(error = %err, "监听 SIGTERM 失败，仅响应 Ctrl+C");
                wait_ctrl_c().await;
            },
        }
    }
    #[cfg(not(unix))]
    wait_ctrl_c().await;
}

/// 等待 Ctrl+C；注册失败时保持 pending（忽略该信号源），避免误触发停机。
async fn wait_ctrl_c() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => info!("收到 Ctrl+C，开始优雅退出"),
        Err(err) => {
            tracing::warn!(error = %err, "监听 Ctrl+C 失败，忽略该信号源");
            std::future::pending::<()>().await;
        },
    }
}

/// 单实例锁文件名（放在本地数据根下）。
const LOCK_FILE: &str = "netdisk-lfs.lock";
/// 主机级锁文件名：降级直通的中转目录是 `temp_dir()` 下的固定路径，与 data_dir 无关，
/// 所以除了数据根锁，还需要一把与数据根无关的锁，覆盖「两个实例用不同 data_dir」的场景。
const HOST_LOCK_FILE: &str = "netdisk-lfs-transient.lock";

/// 单实例锁：`File` 持有期间 flock 生效，进程退出（含崩溃）由内核自动释放。
///
/// 没有它时两个实例可以同时跑：缓存索引各记各的、上传中转共用 `tmp/<oid>`、
/// 同一个 oid 的 put 会互相覆盖。systemd 只能保证同名 unit 不重复，
/// 手工再起一个二进制仍会冲突，所以锁必须在进程内做。
#[derive(Debug)]
struct SingletonLock {
    /// 锁文件句柄；字段只靠 Drop 释放锁，不读取。
    _file: File,
}

/// 取单实例锁：数据根、缓存目录、主机级临时目录各一把。
///
/// 三者都是跨进程共享的状态：数据根放锁与上传缓冲，`cache.dir` 是 LRU 索引与
/// 驱逐的目标（两个实例共用会互相驱逐、索引各记各的），临时目录是降级直通中转
/// 的固定路径。只有全部拿到才算启动成功。
fn acquire_singleton(config: &Config) -> Result<Vec<SingletonLock>, StartupError> {
    acquire_locks(config.data_dir.as_deref(), &config.cache.dir, &std::env::temp_dir())
}

/// `acquire_singleton` 的可注入版本：测试用独立路径，避免并行用例互抢真实 /tmp 锁。
fn acquire_locks(
    data_dir: Option<&Path>,
    cache_dir: &Path,
    temp_root: &Path,
) -> Result<Vec<SingletonLock>, StartupError> {
    let mut dirs: Vec<(&Path, &str)> = Vec::with_capacity(3);
    if let Some(dir) = data_dir {
        dirs.push((dir, LOCK_FILE));
    }
    dirs.push((cache_dir, LOCK_FILE));
    dirs.push((temp_root, HOST_LOCK_FILE));

    let mut locks = Vec::with_capacity(dirs.len());
    let mut seen: Vec<&Path> = Vec::with_capacity(dirs.len());
    for (dir, name) in dirs {
        // 同一个目录只锁一次：同进程对同一路径两次 try_lock 会自锁。
        if seen.contains(&dir) {
            continue;
        }
        seen.push(dir);
        locks.push(acquire_lock(dir, name)?);
    }
    Ok(locks)
}

fn acquire_lock(dir: &Path, name: &str) -> Result<SingletonLock, StartupError> {
    std::fs::create_dir_all(dir)
        .map_err(|source| StartupError::LockIo { path: dir.to_path_buf(), source })?;
    let path = dir.join(name);
    // 拒绝符号链接：/tmp 是可写目录，预置的链接会让锁写到别处（甚至覆盖文件）。
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && meta.file_type().is_symlink()
    {
        return Err(StartupError::LockIo {
            path,
            source: io::Error::other("锁路径是符号链接，拒绝使用"),
        });
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // 新建时 0600：/tmp 下的锁不该让其他用户能打开（避免跨用户误锁与误写）。
        options.mode(0o600);
    }
    let file = options
        .open(&path)
        .map_err(|source| StartupError::LockIo { path: path.clone(), source })?;
    match file.try_lock() {
        Ok(()) => Ok(SingletonLock { _file: file }),
        Err(TryLockError::WouldBlock) => Err(StartupError::AlreadyRunning { path }),
        Err(TryLockError::Error(source)) => Err(StartupError::LockIo { path, source }),
    }
}

/// 启动期错误；`main` 统一打印并返回非零退出码。
#[derive(Debug, thiserror::Error)]
enum StartupError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Webdav(#[from] WebdavError),
    #[error(transparent)]
    ChunkSize(#[from] ChunkSizeError),
    #[error(transparent)]
    Accounts(#[from] AccountError),
    #[error("初始化 tracing 日志失败")]
    Logging(#[from] tracing_subscriber::util::TryInitError),
    #[error("构建 tokio 运行时失败")]
    Runtime(#[source] io::Error),
    #[error("绑定监听地址 {addr} 失败")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: io::Error,
    },
    #[error("HTTP 服务运行失败")]
    Serve(#[source] io::Error),
    #[error("已有 netdisk-lfs 实例在运行（锁文件 {path}）")]
    AlreadyRunning {
        /// 锁文件路径，便于定位是哪个数据根。
        path: PathBuf,
    },
    #[error("单实例锁 {} 不可用（若该文件属于其他用户，请用同一用户运行或设置 NETDISK_LFS_DATA_DIR）", path.display())]
    LockIo {
        /// 出错的锁文件或数据目录。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::{StartupError, acquire_locks, cas_store, select_storage};
    use netdisk_lfs::{
        BackendKind, BdpanConfig, ChunkSizeError, StorageBackend, StorageConfig, WebdavBlobStore,
        WebdavClient, WebdavConfig,
    };
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn temp_root() -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("netdisk-lfs-lock-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 构造只包含 `[storage.webdav]` 的测试配置；口令为占位值，构造过程不发请求。
    fn webdav_storage() -> StorageConfig {
        StorageConfig {
            backend: StorageBackend::Webdav,
            max_object_bytes: 0,
            chunk_size_bytes: 4096,
            bdpan: None,
            webdav: Some(WebdavConfig {
                url: "http://127.0.0.1:5244/dav".to_owned(),
                username: "netdisk-lfs".to_owned(),
                password: "test-password".to_owned(),
                objects_root: "/".to_owned(),
                tmp_root: "/tmp".to_owned(),
                max_requests: 2,
                timeout_secs: 300,
                min_throughput_bytes_per_sec: 102_400,
            }),
        }
    }

    /// 构造只包含 `[storage.bdpan]` 的测试配置；`bdpan_bin` 为不存在的占位路径，构造不执行它。
    fn bdpan_storage() -> StorageConfig {
        StorageConfig {
            backend: StorageBackend::Bdpan,
            max_object_bytes: 0,
            chunk_size_bytes: 4096,
            bdpan: Some(BdpanConfig {
                objects_root: "/apps/bdpan/lfs".to_owned(),
                tmp_root: "/apps/bdpan/lfs/tmp".to_owned(),
                bdpan_bin: PathBuf::from("/nonexistent/bdpan"),
                max_bdpan_procs: 1,
                bdpan_timeout_secs: 300,
                bdpan_min_throughput_bytes_per_sec: 102_400,
            }),
            webdav: None,
        }
    }

    /// 选择 webdav 后端时探活器种类为 webdav。
    #[test]
    fn given_webdav_storage_when_select_then_probe_kind_is_webdav() {
        let selection = select_storage(&webdav_storage()).expect("webdav 配置应可构造");

        assert_eq!(selection.probe.backend_kind(), BackendKind::Webdav);
    }

    /// 选择 bdpan 后端时探活器种类为 bdpan。
    #[test]
    fn given_bdpan_storage_when_select_then_probe_kind_is_bdpan() {
        let selection = select_storage(&bdpan_storage()).expect("bdpan 配置应可构造");

        assert_eq!(selection.probe.backend_kind(), BackendKind::Bdpan);
    }

    /// 分片阈值从配置传入 CasStore；0 会被构造期拒绝。
    #[test]
    fn given_chunk_size_when_building_cas_store_then_configured_threshold_applied() {
        let client_config =
            webdav_storage().webdav.as_ref().expect("测试配置应有 webdav 段").client_config();
        let blob =
            WebdavBlobStore::new(WebdavClient::new(client_config.clone()).expect("构造客户端"));

        let store = cas_store(blob, "/", "/tmp", 4096).expect("非 0 分片阈值应成功");

        assert_eq!(store.chunk_size_bytes(), 4096);
        let zero_blob = WebdavBlobStore::new(WebdavClient::new(client_config).expect("构造客户端"));
        let err = cas_store(zero_blob, "/", "/tmp", 0).expect_err("0 应被拒绝");
        assert_eq!(err, ChunkSizeError);
    }

    /// 手工构造缺少当前后端段的配置时选择 helper 返回配置错误而非 panic。
    #[test]
    fn given_missing_webdav_section_when_select_then_config_error() {
        let mut storage = webdav_storage();
        storage.webdav = None;

        let Err(err) = select_storage(&storage) else {
            panic!("缺少 webdav 段应报错");
        };

        assert!(matches!(err, StartupError::Config(_)), "实际错误：{err}");
        assert!(err.to_string().contains("storage.webdav"), "实际错误：{err}");
    }

    /// 手工构造缺少 bdpan 段的配置时选择 helper 返回配置错误而非 panic。
    #[test]
    fn given_missing_bdpan_section_when_select_then_config_error() {
        let mut storage = bdpan_storage();
        storage.bdpan = None;

        let Err(err) = select_storage(&storage) else {
            panic!("缺少 bdpan 段应报错");
        };

        assert!(matches!(err, StartupError::Config(_)), "实际错误：{err}");
        assert!(err.to_string().contains("storage.bdpan"), "实际错误：{err}");
    }

    /// 选择 helper 把非法 WebDAV URL 作为 Webdav 启动错误上抛；配置层也会提前拒绝。
    #[test]
    fn given_invalid_webdav_url_when_select_then_webdav_error() {
        let mut storage = webdav_storage();
        storage.webdav.as_mut().expect("测试配置应有 webdav 段").url =
            "ftp://127.0.0.1:5244/dav".to_owned();

        let Err(err) = select_storage(&storage) else {
            panic!("非法 URL 应报错");
        };

        assert!(matches!(err, StartupError::Webdav(_)), "实际错误：{err}");
    }

    /// 选择 helper 把 0 分片阈值作为分片配置错误上抛。
    #[test]
    fn given_zero_chunk_size_when_select_then_chunk_size_error() {
        let mut storage = webdav_storage();
        storage.chunk_size_bytes = 0;

        let Err(err) = select_storage(&storage) else {
            panic!("0 分片阈值应报错");
        };

        assert!(matches!(err, StartupError::ChunkSize(_)), "实际错误：{err}");
    }

    #[test]
    fn given_same_data_dir_when_second_instance_starts_then_rejected() {
        let root = temp_root();
        let data = root.join("data");
        let cache = root.join("cache");
        let temp = root.join("tmp");
        std::fs::create_dir_all(&temp).expect("建临时根");
        let first = acquire_locks(Some(&data), &cache, &temp).expect("首个实例应拿到锁");

        let err = acquire_locks(Some(&data), &cache, &temp).expect_err("第二个实例必须被拒绝");

        assert!(matches!(err, StartupError::AlreadyRunning { .. }), "实际错误：{err}");
        drop(first);
        acquire_locks(Some(&data), &cache, &temp).expect("释放后应能重新获取");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn given_different_data_dir_but_shared_cache_when_second_starts_then_rejected() {
        // 两个实例共用一个 cache.dir 会互相驱逐、索引各记各的：必须互斥。
        let root = temp_root();
        let cache = root.join("cache");
        let temp = root.join("tmp");
        std::fs::create_dir_all(&temp).expect("建临时根");
        let first = acquire_locks(Some(&root.join("data-a")), &cache, &temp).expect("首个实例");

        let err = acquire_locks(Some(&root.join("data-b")), &cache, &temp)
            .expect_err("共用缓存目录也必须互斥");

        assert!(matches!(err, StartupError::AlreadyRunning { .. }), "实际错误：{err}");
        drop(first);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn given_different_data_and_cache_but_shared_temp_when_second_starts_then_rejected() {
        // 降级中转目录是 temp 下的固定路径，与 data_dir/cache 无关。
        let root = temp_root();
        let temp = root.join("tmp");
        std::fs::create_dir_all(&temp).expect("建临时根");
        let first = acquire_locks(Some(&root.join("data-a")), &root.join("cache-a"), &temp)
            .expect("首个实例");

        let err = acquire_locks(Some(&root.join("data-b")), &root.join("cache-b"), &temp)
            .expect_err("共享临时中转目录也必须互斥");

        assert!(matches!(err, StartupError::AlreadyRunning { .. }), "实际错误：{err}");
        drop(first);
        let _ = std::fs::remove_dir_all(&root);
    }
}
