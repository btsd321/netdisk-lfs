//! `/healthz` 与 `/metrics` 的行为测试。
//!
//! `bdpan` 探活走 `tests/common/fixtures/bdpan` 桩（`whoami` 成功、登录态失效、可执行
//! 文件不存在）；WebDAV 探活走 `tests/common/fake/webdav.rs` 在 `127.0.0.1:0` 启动的
//! 假服务，并通过故障注入覆盖 200/404、401/403、5xx、网络错误与超时。部分用例直接调用
//! `WebdavProbe::check` 断言结论，其余经 `/healthz` 断言响应体。所有用例都不碰真实网盘
//! 或真实 OpenList，也不调用真实 `bdpan`。
//!
//! 覆盖的契约（`specs/api.md`「端点」+ `specs/architecture.md`「失败模式」）：
//! `status=ok` → 200、任何降级 → 503、`backend`/`backend_kind` 字段、探活结论按 TTL
//! 复用与并发合并、两个端点都不需要认证、`/metrics` 的六个指标名与取值来源。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{Method, StatusCode};
use http_body_util::BodyExt;
use netdisk_lfs::{
    AccountsConfig, AppState, AuthConfig, BackendKind, BackendState, BdpanClient, BdpanConfig,
    BdpanProbe, BlobError, BlobStore, Cache, CacheConfig, Config, DEFAULT_CHUNK_SIZE_BYTES,
    FakeStore, GetOutcome, ObjectStore, Oid, PROBE_TTL, RetryPolicy, Role, RuntimeEnv,
    ServerConfig, StorageBackend, StorageConfig, StorageProbe, UserConfig, WebdavBlobStore,
    WebdavClient, WebdavClientConfig, WebdavError, WebdavOverwrite, WebdavProbe, WebdavRetryPolicy,
    router,
};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::common::fake::bdpan::{FakeBdpan, REMOTE_OBJECTS_ROOT, REMOTE_TMP_ROOT, fixture_bin};
use crate::common::fake::webdav::{FakeWebdav, WebdavFault, WebdavOp};
use crate::common::{basic_header, header_str, request, sha256_hex};

const PASSWORD: &str = "s3cret";
const MAX_OBJECT_BYTES: u64 = 1_048_576;
const CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// 一套测试夹具：桩「网盘」根、调用日志、缓存目录与 `FakeStore` 后端。
struct Fixture {
    store: FakeStore,
    bdpan: FakeBdpan,
    config: Config,
}

impl Fixture {
    fn new() -> Self {
        // FakeStore 自带一个临时根目录；缓存目录挂在它下面，Drop 时一起清理。
        let store = FakeStore::new();
        let bdpan = FakeBdpan::new();
        let config = test_config(store.root(), max_users());
        Self { store, bdpan, config }
    }

    /// 指向桩的探活器；`ttl` 控制结论复用时长，`extra_env` 注入故障开关。
    fn probe(&self, ttl: Duration, extra_env: &[(&str, &str)]) -> BdpanProbe {
        BdpanProbe::new(self.client(fixture_bin().as_path(), extra_env), ttl)
    }

    /// 指向任意可执行文件的探活器（用于「CLI 不存在」用例）。
    fn probe_with_bin(&self, bin: &Path) -> BdpanProbe {
        BdpanProbe::new(self.client(bin, &[]), Duration::from_secs(60))
    }

    fn client(&self, bin: &Path, extra_env: &[(&str, &str)]) -> BdpanClient {
        self.bdpan.client_with_bin(bin, Duration::from_secs(30), RetryPolicy::none(), extra_env)
    }

    /// 用给定探活器装配 router；缓存索引为空、不扫描目录（`AppState::new` 语义）。
    async fn app(&self, probe: Option<BdpanProbe>) -> Router {
        let probe = probe.map(|probe| Arc::new(probe) as Arc<dyn StorageProbe>);
        self.app_with_probe(probe).await
    }

    /// 用任意后端的探活器装配 router；`None` 表示不注入探活器。
    async fn app_with_probe(&self, probe: Option<Arc<dyn StorageProbe>>) -> Router {
        let backend: Arc<dyn ObjectStore> = Arc::new(FakeStore::with_root(self.store.root()));
        let cache = Cache::open(&self.config.cache).await;
        let state = AppState::with_cache(backend, Arc::new(self.config.clone()), cache);
        match probe {
            Some(probe) => router(state.with_storage_probe(probe)),
            None => router(state),
        }
    }

    /// 桩记录里某个子命令被调用的次数（没有日志就是 0 次）。
    fn calls(&self, command: &str) -> usize {
        self.bdpan.call_count(command)
    }

    /// 写一个对象到 FakeStore 并返回 oid（内容寻址：oid 即内容哈希）。
    async fn seed(&self, contents: &[u8]) -> Oid {
        let oid = Oid::parse(&sha256_hex(contents)).expect("合法 oid");
        let source = self.store.root().join(format!("fixture-{oid}.bin"));
        tokio::fs::write(&source, contents).await.expect("写夹具文件");
        self.store.put(&oid, &source).await.expect("写入 FakeStore");
        oid
    }
}

fn max_users() -> &'static [(&'static str, Role)] {
    &[("alice", Role::Readwrite)]
}

/// 构造健康检查测试用配置：存储段沿用 bdpan 占位配置并指定认证用户。
fn test_config(root: &Path, users: &[(&str, Role)]) -> Config {
    let mut auth_users = BTreeMap::new();
    for (name, role) in users {
        auth_users.insert(
            (*name).to_owned(),
            UserConfig { password_sha256: sha256_hex(PASSWORD.as_bytes()), role: *role },
        );
    }
    Config {
        server: ServerConfig {
            listen: "127.0.0.1:0".parse().expect("合法监听地址"),
            public_base: String::new(),
        },
        storage: StorageConfig {
            backend: StorageBackend::Bdpan,
            max_object_bytes: MAX_OBJECT_BYTES,
            chunk_size_bytes: DEFAULT_CHUNK_SIZE_BYTES,
            bdpan: Some(BdpanConfig {
                objects_root: REMOTE_OBJECTS_ROOT.to_owned(),
                tmp_root: REMOTE_TMP_ROOT.to_owned(),
                bdpan_bin: fixture_bin(),
                max_bdpan_procs: 1,
                bdpan_timeout_secs: 300,
                bdpan_min_throughput_bytes_per_sec: 102_400,
            }),
            webdav: None,
        },
        cache: CacheConfig { dir: root.join("cache"), max_bytes: CACHE_MAX_BYTES },
        accounts: AccountsConfig { db: root.join("accounts.db"), ..AccountsConfig::default() },
        auth: AuthConfig { users: auth_users },
        runtime_env: RuntimeEnv::Dev,
        data_dir: Some(root.to_path_buf()),
    }
}

async fn get_json(router: &Router, uri: &str) -> (StatusCode, Value) {
    let response =
        router.clone().oneshot(request(Method::GET, uri, None)).await.expect("router 应处理请求");
    let status = response.status();
    let body = response.into_body().collect().await.expect("读取响应体").to_bytes();
    let value = serde_json::from_slice(&body).expect("响应体应是 JSON");
    (status, value)
}

async fn get_text(router: &Router, uri: &str) -> (StatusCode, String, String) {
    let response =
        router.clone().oneshot(request(Method::GET, uri, None)).await.expect("router 应处理请求");
    let status = response.status();
    let content_type = header_str(response.headers(), "content-type").to_owned();
    let body = response.into_body().collect().await.expect("读取响应体").to_bytes();
    (status, content_type, String::from_utf8(body.to_vec()).expect("响应体应是 UTF-8"))
}

/// 构造探活专用 WebDAV 客户端：独立单并发、短超时、不重试。
fn webdav_client(
    server: &FakeWebdav,
    username: &str,
    password: &str,
    timeout: Duration,
) -> WebdavClient {
    WebdavClient::new(
        WebdavClientConfig::new(server.base_url(), username, password)
            .with_connect_timeout(timeout)
            .with_request_timeout(timeout)
            .with_min_throughput(0)
            .with_retry(WebdavRetryPolicy::none())
            .with_max_requests(1),
    )
    .expect("构造 WebDAV 探活客户端")
}

/// 默认凭据与 2s 超时的 WebDAV 探活器；`ttl` 控制结论复用时长。
fn webdav_probe(server: &FakeWebdav, objects_root: &str, ttl: Duration) -> WebdavProbe {
    let client = webdav_client(server, "probe-user", "probe-secret", Duration::from_secs(2));
    WebdavProbe::new(client, objects_root, ttl)
}

/// 仅通过 crate 根导出构造 WebdavProbe 与 WebdavBlobStore，验证根 API 自洽且不联网。
#[tokio::test]
async fn given_root_exports_when_building_webdav_probe_and_store_then_ready_without_network() {
    let config = WebdavClientConfig::new("http://example.test/dav", "user", "root-api-password");
    let probe = WebdavProbe::from_client_config(&config, "/").expect("根 API 应能构造探活器");
    let client = WebdavClient::new(config).expect("根 API 应能构造客户端");
    let store = WebdavBlobStore::new(client);

    assert_eq!(probe.ttl(), PROBE_TTL);
    assert_eq!(probe.backend_kind(), BackendKind::Webdav);
    let err = store.quota().await.expect_err("WebDAV 不实现配额");
    assert!(matches!(err, BlobError::Unimplemented { operation: "quota" }), "实际错误：{err}");
    let err = WebdavClient::new(WebdavClientConfig::new(
        "ftp://example.test/dav",
        "user",
        "root-api-password",
    ))
    .expect_err("非法协议应暴露根导出的 WebdavError");
    assert!(matches!(err, WebdavError::Config { .. }), "实际错误：{err}");
    let outcome = GetOutcome::RangeNotSatisfiable { requested_offset: 0, remote_size: None };
    assert!(matches!(outcome, GetOutcome::RangeNotSatisfiable { .. }));
    assert_eq!(WebdavRetryPolicy::none().max_retries, 0);
    assert!(matches!(WebdavOverwrite::FailIfExists, WebdavOverwrite::FailIfExists));
}

/// 假 WebDAV 收到的 `HEAD` 路径（按到达顺序）。
fn head_paths(server: &FakeWebdav) -> Vec<String> {
    server
        .requests()
        .into_iter()
        .filter(|request| request.method == "HEAD")
        .map(|request| request.path)
        .collect()
}

#[tokio::test]
async fn given_healthy_bdpan_when_healthz_then_200_ok_without_auth() {
    let fixture = Fixture::new();
    let app = fixture.app(Some(fixture.probe(Duration::from_secs(60), &[]))).await;

    // 不带 Authorization：探针不持有 LFS 账号，/healthz 必须在认证层之外。
    let (status, body) = get_json(&app, "/healthz").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "status": "ok",
            "backend": "ok",
            "backend_kind": "bdpan",
            "cache_enabled": true
        })
    );
    assert_eq!(fixture.calls("whoami"), 1, "首次探活应真的调用一次 whoami");
}

#[tokio::test]
async fn given_two_probes_within_ttl_when_healthz_twice_then_whoami_called_once() {
    let fixture = Fixture::new();
    let app = fixture.app(Some(fixture.probe(Duration::from_secs(60), &[]))).await;

    let (first, _) = get_json(&app, "/healthz").await;
    let (second, _) = get_json(&app, "/healthz").await;

    assert_eq!((first, second), (StatusCode::OK, StatusCode::OK));
    assert_eq!(fixture.calls("whoami"), 1, "TTL 内的第二次探活必须复用上次结论");
}

#[tokio::test]
async fn given_zero_ttl_when_healthz_twice_then_whoami_called_each_time() {
    let fixture = Fixture::new();
    let app = fixture.app(Some(fixture.probe(Duration::ZERO, &[]))).await;

    let (first, body) = get_json(&app, "/healthz").await;
    let (second, _) = get_json(&app, "/healthz").await;

    assert_eq!((first, second), (StatusCode::OK, StatusCode::OK));
    assert_eq!(body["backend"], "ok");
    assert_eq!(body["backend_kind"], "bdpan");
    assert_eq!(fixture.calls("whoami"), 2, "TTL 为 0 时每次探活都要重新调用 whoami");
}

#[tokio::test]
async fn given_expired_token_when_healthz_then_503_auth_failed() {
    let fixture = Fixture::new();
    let probe = fixture.probe(Duration::from_secs(60), &[("FAKE_BDPAN_FAIL_AUTH", "1")]);
    let app = fixture.app(Some(probe)).await;

    let (status, body) = get_json(&app, "/healthz").await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "token 失效必须让探针发现");
    assert_eq!(
        body,
        json!({
            "status": "degraded",
            "backend": "auth_failed",
            "backend_kind": "bdpan",
            "cache_enabled": true
        })
    );
}

#[tokio::test]
async fn given_missing_bdpan_binary_when_healthz_then_503_unavailable() {
    let fixture = Fixture::new();
    let app = fixture.app(Some(fixture.probe_with_bin(Path::new("/nonexistent/bdpan")))).await;

    let (status, body) = get_json(&app, "/healthz").await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["status"], "degraded");
    assert_eq!(body["backend"], "unavailable");
    assert_eq!(body["backend_kind"], "bdpan");
}

#[tokio::test]
async fn given_degraded_bdpan_when_cache_hit_then_get_still_serves() {
    // token 失效只影响回源：缓存命中仍要能下载。这条性质必须在 /healthz 降级时成立，
    // 否则运维会误以为「整个服务挂了」而去做无谓的回滚。
    let fixture = Fixture::new();
    let contents = b"cached payload".to_vec();
    let oid = fixture.seed(&contents).await;
    let probe = fixture.probe(Duration::from_secs(60), &[("FAKE_BDPAN_FAIL_AUTH", "1")]);
    let app = fixture.app(Some(probe)).await;
    let auth = basic_header("alice", PASSWORD);

    // 第一次 GET 未命中（走 FakeStore 后端），把对象放进缓存。
    let response = app
        .clone()
        .oneshot(request(Method::GET, &format!("/lfs/objects/{oid}"), Some(&auth)))
        .await
        .expect("router 应处理请求");
    assert_eq!(response.status(), StatusCode::OK);

    let (status, body) = get_json(&app, "/healthz").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let response = app
        .clone()
        .oneshot(request(Method::GET, &format!("/lfs/objects/{oid}"), Some(&auth)))
        .await
        .expect("router 应处理请求");
    assert_eq!(response.status(), StatusCode::OK, "缓存命中不受 token 失效影响：{body}");
    let served = response.into_body().collect().await.expect("读取响应体").to_bytes();
    assert_eq!(served.as_ref(), contents.as_slice());
}

#[tokio::test]
async fn given_healthy_webdav_when_healthz_then_200_ok_with_webdav_kind_and_unique_head_path() {
    let fixture = Fixture::new();
    let server = FakeWebdav::start().await;
    let probe = webdav_probe(&server, "/", Duration::from_secs(60));
    let app = fixture.app_with_probe(Some(Arc::new(probe))).await;

    // 默认唯一路径不存在（HEAD 404）也说明存储查询成功。
    let (status, body) = get_json(&app, "/healthz").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "status": "ok",
            "backend": "ok",
            "backend_kind": "webdav",
            "cache_enabled": true
        })
    );
    let paths = head_paths(&server);
    assert_eq!(paths.len(), 1, "首次探活应发一次 HEAD");
    assert!(paths[0].starts_with("/objects/healthz-probe-"), "实际路径：{}", paths[0]);
    assert!(!paths[0].contains("//"), "路径拼接不得出现双斜杠：{}", paths[0]);
    assert!(server.files().is_empty(), "探活不得写入任何对象");
}

#[tokio::test]
async fn given_webdav_head_200_when_probe_then_ok() {
    let server = FakeWebdav::start().await;
    server.inject_next(WebdavOp::Head, WebdavFault::Status(StatusCode::OK));
    let probe = webdav_probe(&server, "/", Duration::from_secs(60));

    assert_eq!(probe.check().await, BackendState::Ok);
    assert_eq!(head_paths(&server).len(), 1);
}

#[tokio::test]
async fn given_webdav_auth_failure_when_healthz_then_503_auth_failed_for_401_and_403() {
    for failure_status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let fixture = Fixture::new();
        let server = FakeWebdav::start().await;
        server.require_auth("probe-user", "probe-secret");
        server.set_auth_failure_status(failure_status);
        // 口令故意不匹配，让假服务返回 401/403。
        let client = webdav_client(&server, "probe-user", "wrong", Duration::from_secs(2));
        let probe = WebdavProbe::new(client, "/", Duration::from_secs(60));
        let app = fixture.app_with_probe(Some(Arc::new(probe))).await;

        let (status, body) = get_json(&app, "/healthz").await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "HTTP {}", failure_status.as_u16());
        assert_eq!(
            body,
            json!({
                "status": "degraded",
                "backend": "auth_failed",
                "backend_kind": "webdav",
                "cache_enabled": true
            }),
            "HTTP {}",
            failure_status.as_u16()
        );
    }
}

#[tokio::test]
async fn given_webdav_5xx_when_healthz_then_503_unavailable_without_retry() {
    for failure_status in [StatusCode::INTERNAL_SERVER_ERROR, StatusCode::SERVICE_UNAVAILABLE] {
        let fixture = Fixture::new();
        let server = FakeWebdav::start().await;
        server.inject_always(WebdavOp::Head, WebdavFault::Status(failure_status));
        let probe = webdav_probe(&server, "/", Duration::from_secs(60));
        let app = fixture.app_with_probe(Some(Arc::new(probe))).await;

        let (status, body) = get_json(&app, "/healthz").await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "HTTP {}", failure_status.as_u16());
        assert_eq!(
            body,
            json!({
                "status": "degraded",
                "backend": "unavailable",
                "backend_kind": "webdav",
                "cache_enabled": true
            }),
            "HTTP {}",
            failure_status.as_u16()
        );
        assert_eq!(
            head_paths(&server).len(),
            1,
            "探活不得重试（HTTP {}）",
            failure_status.as_u16()
        );
    }
}

#[tokio::test]
async fn given_webdav_server_gone_when_probe_then_unavailable() {
    let server = FakeWebdav::start().await;
    let client = webdav_client(&server, "probe-user", "probe-secret", Duration::from_secs(2));
    // 服务停掉后连接被拒绝，归类为网络错误。
    drop(server);
    let probe = WebdavProbe::new(client, "/", Duration::from_secs(60));

    assert_eq!(probe.check().await, BackendState::Unavailable);
}

#[tokio::test]
async fn given_webdav_slow_when_probe_timeout_then_unavailable() {
    let server = FakeWebdav::start().await;
    server.inject_always(WebdavOp::Head, WebdavFault::Slow(Duration::from_secs(5)));
    let client = webdav_client(&server, "probe-user", "probe-secret", Duration::from_millis(500));
    let probe = WebdavProbe::new(client, "/", Duration::from_secs(60));

    let started = tokio::time::Instant::now();
    let state = probe.check().await;

    assert_eq!(state, BackendState::Unavailable);
    assert!(started.elapsed() < Duration::from_secs(2), "探活必须按短超时尽快失败");
    assert_eq!(head_paths(&server).len(), 1, "超时不应重试");
}

#[tokio::test]
async fn given_webdav_probe_when_checked_twice_within_ttl_then_single_head() {
    let server = FakeWebdav::start().await;
    let probe = webdav_probe(&server, "/", Duration::from_secs(60));

    assert_eq!(probe.check().await, BackendState::Ok);
    assert_eq!(probe.check().await, BackendState::Ok);

    assert_eq!(head_paths(&server).len(), 1, "TTL 内的第二次探活必须复用上次结论");
}

#[tokio::test]
async fn given_zero_ttl_when_webdav_probe_twice_then_two_unique_probe_paths() {
    let server = FakeWebdav::start().await;
    let probe = webdav_probe(&server, "/", Duration::ZERO);

    assert_eq!(probe.check().await, BackendState::Ok);
    assert_eq!(probe.check().await, BackendState::Ok);

    let paths = head_paths(&server);
    assert_eq!(paths.len(), 2, "TTL 为 0 时每次都要重新探测");
    assert_ne!(paths[0], paths[1], "每次探测必须使用唯一路径，绕开目录缓存");
    assert!(paths.iter().all(|path| path.starts_with("/objects/healthz-probe-")));
}

#[tokio::test]
async fn given_webdav_probes_for_different_roots_when_checked_then_cache_is_per_probe() {
    let server = FakeWebdav::start().await;
    let root_probe = webdav_probe(&server, "/", Duration::from_secs(60));
    let lfs_probe = webdav_probe(&server, "/bdpan/lfs/", Duration::from_secs(60));

    assert_eq!(root_probe.check().await, BackendState::Ok);
    assert_eq!(lfs_probe.check().await, BackendState::Ok);

    let paths = head_paths(&server);
    assert_eq!(paths.len(), 2, "不同探测器的缓存互不命中");
    assert!(paths[0].starts_with("/objects/healthz-probe-"), "实际：{}", paths[0]);
    assert!(paths[1].starts_with("/bdpan/lfs/objects/healthz-probe-"), "实际：{}", paths[1]);
    assert!(paths.iter().all(|path| !path.contains("//")), "实际：{paths:?}");
}

#[tokio::test]
async fn given_concurrent_webdav_probes_when_same_ttl_then_single_head() {
    let server = FakeWebdav::start().await;
    let probe = webdav_probe(&server, "/", Duration::from_secs(60));

    let (first, second) = tokio::join!(probe.check(), probe.check());

    assert_eq!((first, second), (BackendState::Ok, BackendState::Ok));
    assert_eq!(head_paths(&server).len(), 1, "并发探针必须合并成一次 HEAD");
}

#[tokio::test]
async fn given_webdav_client_config_when_probe_built_then_business_retry_not_inherited() {
    let server = FakeWebdav::start().await;
    server.inject_always(WebdavOp::Head, WebdavFault::Status(StatusCode::SERVICE_UNAVAILABLE));
    let config = WebdavClientConfig::new(server.base_url(), "probe-user", "probe-secret")
        .with_min_throughput(0)
        .with_retry(WebdavRetryPolicy::new(3, Duration::from_millis(1), 4))
        .with_max_requests(8);
    let probe = WebdavProbe::from_client_config(&config, "/").expect("探活客户端配置合法");

    assert_eq!(probe.ttl(), PROBE_TTL);
    assert_eq!(probe.check().await, BackendState::Unavailable);
    assert_eq!(head_paths(&server).len(), 1, "探活客户端必须强制不重试");
}

#[tokio::test]
async fn given_no_auth_when_metrics_then_prometheus_text() {
    let fixture = Fixture::new();
    let app = fixture.app(None).await;

    let (status, content_type, text) = get_text(&app, "/metrics").await;

    assert_eq!(status, StatusCode::OK, "只监听 127.0.0.1，/metrics 不挂认证");
    assert_eq!(content_type, "text/plain; version=0.0.4; charset=utf-8");
    assert_eq!(fixture.calls("whoami"), 0, "/metrics 不触达 bdpan");
    for name in [
        "netdisk_lfs_cache_objects",
        "netdisk_lfs_cache_used_bytes",
        "netdisk_lfs_cache_max_bytes",
        "netdisk_lfs_cache_hits_total",
        "netdisk_lfs_cache_misses_total",
        "netdisk_lfs_cache_evictions_total",
    ] {
        assert!(text.contains(&format!("# TYPE {name} ")), "缺少 TYPE 行：{name}\n{text}");
        assert!(text.contains(&format!("\n{name} ")), "缺少样本行：{name}\n{text}");
    }
    assert!(
        text.contains(&format!("netdisk_lfs_cache_max_bytes {CACHE_MAX_BYTES}")),
        "预算应来自配置：{text}"
    );
}

#[tokio::test]
async fn given_get_miss_then_hit_when_metrics_then_counters_reflect_one_each() {
    let fixture = Fixture::new();
    let contents = b"counted payload".to_vec();
    let oid = fixture.seed(&contents).await;
    let app = fixture.app(None).await;
    let auth = basic_header("alice", PASSWORD);
    let uri = format!("/lfs/objects/{oid}");

    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(request(Method::GET, &uri, Some(&auth)))
            .await
            .expect("router 应处理请求");
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.into_body().collect().await.expect("读完响应体");
    }

    let (_, _, text) = get_text(&app, "/metrics").await;

    assert!(text.contains("netdisk_lfs_cache_misses_total 1"), "一次冷读只记一次未命中：{text}");
    assert!(text.contains("netdisk_lfs_cache_hits_total 1"), "第二次请求命中缓存：{text}");
    assert!(text.contains("netdisk_lfs_cache_objects 1"), "对象应进缓存：{text}");
    assert!(
        text.contains(&format!("netdisk_lfs_cache_used_bytes {}", contents.len())),
        "已用字节应等于对象大小：{text}"
    );
    assert!(text.contains("netdisk_lfs_cache_evictions_total 0"), "预算充足不应有驱逐：{text}");
}
