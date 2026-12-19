//! `/healthz`：进程存活、存储后端登录态/可达性与缓存可用性。
//!
//! 契约见 `specs/api.md`「端点」与 `specs/architecture.md`「失败模式」：token 失效或
//! 后端不可用必须能被探针发现，所以**后端一降级就回 503**，探针（systemd、
//! Caddy、Uptime Kuma）不必解析响应体也能触发告警。`status=ok` 才回 200。
//!
//! 探活与后端解耦：具体后端实现 [`StorageProbe`]（`bdpan` 的 `whoami` 或 WebDAV 对
//! 唯一路径的 `HEAD`），`/healthz` 只认三类后端无关结论 [`BackendState`] 与
//! [`BackendKind`]。
//!
//! `cache_enabled=false`（缓存目录不可用、已降级为直通）只上报、**不**触发 503：
//! 缓存只是加速层，关掉后每个请求都回源，响应依然正确。把性能降级算成 503 会让
//! 负载均衡/编排系统把还能干活的节点摘掉，反而放大故障。
//!
//! 三条设计要点：
//!
//! - **探活结果按 TTL 缓存**：健康探针可能每几秒打一次，每次 `bdpan whoami` 都起一个
//!   子进程、每次 WebDAV `HEAD` 都要走一次网络。结果（含失败结论）缓存 [`PROBE_TTL`]，
//!   期间直接复用；失败也必须缓存，否则故障期间每个探针都会打一次注定失败的探活。
//! - **降级 ≠ 不可用**：token 失效只影响**回源**（batch 探测、PUT、缓存未命中的 GET），
//!   本地缓存命中的 GET 仍然正常返回。所以 `/healthz` 的 503 是「需要人处理」的告警，
//!   不是「服务已死」——缓存仍可读这条性质由缓存层保证，本模块不改变它。
//! - **不挂认证**：探针与反向代理没有 LFS 账号，本端点必须留在 `/lfs` 认证层之外。

use std::future::Future;
use std::pin::Pin;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use tokio::sync::Mutex;
use tracing::warn;

use crate::bdpan::{BdpanClient, BdpanClientConfig, BdpanError, RetryPolicy as BdpanRetryPolicy};
use crate::config::StorageConfig;
use crate::http::AppState;
use crate::store::OBJECTS_DIR;
use crate::webdav::{
    RetryPolicy as WebdavRetryPolicy, WebdavClient, WebdavClientConfig, WebdavError,
};

/// 探活结论的复用时长。
///
/// 30s 是「故障发现延迟」与「探活开销」的折中：探针通常 10~30s 一次，30s 的 TTL
/// 让正常时段平均每分钟最多 2 次真实探活，异常时也能在半分钟内暴露。
pub const PROBE_TTL: Duration = Duration::from_secs(30);

/// 单次探活的超时。
///
/// 独立于业务命令/请求的默认超时：`/healthz` 必须在几秒内给出结论，探针不能陪大上传
/// 一起等。配合 `RetryPolicy::none`，最坏耗时就是这一个超时。
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// 进程内 WebDAV 探活序号，与进程号拼成每次探测的唯一文件名。
static WEBDAV_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 本次进程首次生成探活路径时的 Unix 纳秒时间戳。
///
/// 只靠 `pid + 序号` 在容器重启且 PID 复用时可能生成与上一进程相同的路径，从而命中
/// OpenList 的 30 分钟目录缓存；启动时刻分量让重启后的探测路径与旧进程不同。
static WEBDAV_PROBE_START_NANOS: LazyLock<u128> = LazyLock::new(|| {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos())
});

/// 存储后端种类，用于 `/healthz` 的 `backend_kind`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackendKind {
    /// 百度网盘（`bdpan` CLI）。
    Bdpan,
    /// WebDAV（OpenList）。
    Webdav,
}

impl BackendKind {
    /// 响应体与日志里用的固定字面量（`specs/api.md` 只认 `bdpan` / `webdav`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bdpan => "bdpan",
            Self::Webdav => "webdav",
        }
    }
}

/// 后端无关的探活结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackendState {
    /// 后端可用：`bdpan whoami` 成功，或 WebDAV 对唯一路径的 `HEAD` 返回 200/404。
    Ok,
    /// 登录态/鉴权失效（token 过期或 WebDAV 401/403）：需要人工处理。
    AuthFailed,
    /// 其余失败：CLI 缺失/无执行权限、网盘不可达、WebDAV 超时/5xx/网络错误等。
    Unavailable,
}

impl BackendState {
    /// 响应体与日志里用的固定字面量（`specs/api.md` 只认这三个值）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::AuthFailed => "auth_failed",
            Self::Unavailable => "unavailable",
        }
    }

    /// 是否健康（只有 `ok` 算健康）。
    pub fn is_healthy(self) -> bool {
        matches!(self, Self::Ok)
    }
}

/// [`StorageProbe::check`] 返回的装箱 future。
pub type ProbeFuture<'a> = Pin<Box<dyn Future<Output = BackendState> + Send + 'a>>;

/// 存储后端探活抽象。
///
/// 用装箱 future 而不是原生 `async fn in trait`，保持对象安全：`AppState` 用
/// `Arc<dyn StorageProbe>` 持有任意后端探活器，测试也能注入替身。实现负责按 TTL
/// 缓存结论，并把并发探针合并成一次真实探测。
pub trait StorageProbe: Send + Sync {
    /// 该探活器对应的后端种类。
    fn backend_kind(&self) -> BackendKind;

    /// 取当前结论；TTL 内复用缓存，并发调用共享同一次真实探测。
    fn check(&self) -> ProbeFuture<'_>;
}

/// 探活结论缓存：TTL 复用 + 并发探针合并。
struct CachedProbe {
    ttl: Duration,
    /// 上一次探活的结论与发生时刻；`None` 表示本次进程还没探过。
    ///
    /// 用 `tokio::sync::Mutex` 而不是 `std::sync::Mutex`：这里要跨异步探活持锁，
    /// 把并发的探针合并成一次真实探测（`docs/rust-style.md` 第 8 节）。
    cached: Mutex<Option<(Instant, BackendState)>>,
}

impl CachedProbe {
    /// 创建空缓存；`ttl` 是结论复用时长，首次 `check` 必定触发真实探活。
    fn new(ttl: Duration) -> Self {
        Self { ttl, cached: Mutex::new(None) }
    }

    /// 结论复用时长。
    fn ttl(&self) -> Duration {
        self.ttl
    }

    /// 持锁探活：并发探针在锁上排队，拿到锁后看到新鲜结论直接返回，
    /// 不会出现「一次故障被 N 个探针各探一次」的放大。
    async fn check<F, Fut>(&self, probe: F) -> BackendState
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = BackendState>,
    {
        let mut cached = self.cached.lock().await;
        if let Some((at, state)) = *cached
            && at.elapsed() < self.ttl
        {
            return state;
        }
        let state = probe().await;
        *cached = Some((Instant::now(), state));
        state
    }
}

/// `bdpan` 探活器：`whoami` + TTL 缓存。
///
/// 内部用独立的 [`BdpanClient`]（自带信号量），不排在业务上传/下载后面——否则 4 个
/// 在途大对象就能让 `/healthz` 一直等到 600s 超时。代价是极端情况下比
/// `max_bdpan_procs` 多一个子进程，由互斥锁保证同一时刻最多一个。
pub struct BdpanProbe {
    client: BdpanClient,
    cache: CachedProbe,
}

impl BdpanProbe {
    /// 按 `[storage]` 配置构造：沿用 `bdpan_bin` 与并发上限，换成探活专用超时与不重试。
    pub fn from_storage(storage: &StorageConfig) -> Self {
        let client = BdpanClient::new(
            BdpanClientConfig::from_storage(storage)
                .with_timeout(PROBE_TIMEOUT)
                // 探针不重试：1s/4s/16s 的退避会把一次「不可用」拖到 21 秒，探针要的是快。
                .with_retry(BdpanRetryPolicy::none()),
        );
        Self::new(client, PROBE_TTL)
    }

    /// 用给定客户端与 TTL 构造（测试注入桩 `bdpan` 时用）。
    pub fn new(client: BdpanClient, ttl: Duration) -> Self {
        Self { client, cache: CachedProbe::new(ttl) }
    }

    /// 结论复用时长。
    pub fn ttl(&self) -> Duration {
        self.cache.ttl()
    }

    /// 取当前结论：缓存还新鲜就直接返回，否则真的跑一次 `bdpan whoami`。
    ///
    /// 失败只记 warn 并归类成 [`BackendState`]，绝不向上抛错：探活失败是**被观测到**
    /// 的事实，不是 `/healthz` 自身的错误。
    pub async fn check(&self) -> BackendState {
        self.cache.check(|| self.whoami_state()).await
    }

    /// 真实执行一次 `bdpan whoami` 并归类成 [`BackendState`]；失败只记 warn，
    /// 不向上抛错。
    async fn whoami_state(&self) -> BackendState {
        match self.client.whoami().await {
            Ok(()) => BackendState::Ok,
            Err(error) if error.is_auth() => {
                // 只记分类，不回显 CLI 输出：`whoami` 的数据可能带账号凭据
                // （`BdpanClient::whoami` 的契约）。
                warn!(
                    state = BackendState::AuthFailed.as_str(),
                    backend_kind = BackendKind::Bdpan.as_str(),
                    "bdpan 探活失败：登录态失效，需重新登录"
                );
                BackendState::AuthFailed
            },
            Err(error) => {
                warn!(
                    state = BackendState::Unavailable.as_str(),
                    backend_kind = BackendKind::Bdpan.as_str(),
                    error = %describe(&error),
                    "bdpan 探活失败"
                );
                BackendState::Unavailable
            },
        }
    }
}

impl StorageProbe for BdpanProbe {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::Bdpan
    }

    fn check(&self) -> ProbeFuture<'_> {
        Box::pin(async move { BdpanProbe::check(self).await })
    }
}

/// WebDAV 探活器：对配置的 objects root 下唯一不存在的路径发 `HEAD`，带 TTL 缓存。
///
/// 用独立的 [`WebdavClient`]（独立并发限流、短超时、不重试），不与业务上传/下载抢
/// 并发许可。每次真实探测都使用带进程号、启动时刻与序号的唯一文件名，避开 OpenList
/// 的 30 分钟目录缓存，避免把缓存命中当成健康；只发 `HEAD`，不创建、不写入对象或目录。
///
/// 结论判定：200 与 404（唯一路径正常不存在）都说明存储查询成功 → `ok`；401/403 →
/// `auth_failed`；超时、网络错误、5xx 与其余非预期响应 → `unavailable`。
pub struct WebdavProbe {
    client: WebdavClient,
    /// 规范化后的探活目录，始终以 `/` 开头与结尾，例如 `/objects/`。
    probe_dir: String,
    cache: CachedProbe,
}

impl WebdavProbe {
    /// 用探活专用客户端、对象根与 TTL 构造。
    ///
    /// `objects_root` 是账号根内的对象根路径（如 `/` 或 `/bdpan/lfs`；当前配置尚未
    /// 拆分，由调用方传入 `StorageConfig::objects_root`），探活路径固定落在其 `objects/`
    /// 子目录内。`client` 必须是探活专用实例（独立并发、短超时、不重试）；也可直接用
    /// [`Self::from_client_config`] 从客户端配置派生。
    pub fn new(client: WebdavClient, objects_root: &str, ttl: Duration) -> Self {
        Self { client, probe_dir: objects_probe_dir(objects_root), cache: CachedProbe::new(ttl) }
    }

    /// 从客户端配置派生探活专用客户端：强制短连接/请求超时、`RetryPolicy::none()`、
    /// 单并发独立信号量，并使用默认 [`PROBE_TTL`]。
    ///
    /// 配置里的 URL/用户名/口令沿用业务配置；业务重试与并发上限不会被探活继承。
    ///
    /// # Errors
    ///
    /// `WebdavClient::new` 校验配置失败时返回 [`WebdavError::Config`]，例如基础 URL
    /// 不是 http/https、缺少主机名、内嵌凭据或无法解析。
    pub fn from_client_config(
        config: &WebdavClientConfig,
        objects_root: &str,
    ) -> Result<Self, WebdavError> {
        let probe_config = config
            .clone()
            .with_connect_timeout(PROBE_TIMEOUT)
            .with_request_timeout(PROBE_TIMEOUT)
            .with_min_throughput(0)
            .with_retry(WebdavRetryPolicy::none())
            .with_max_requests(1);
        let client = WebdavClient::new(probe_config)?;
        Ok(Self::new(client, objects_root, PROBE_TTL))
    }

    /// 结论复用时长。
    pub fn ttl(&self) -> Duration {
        self.cache.ttl()
    }

    /// 取当前结论：TTL 内复用缓存，否则对一个全新的唯一路径发 `HEAD`。
    ///
    /// 失败只记分类日志并归类成 [`BackendState`]，绝不向上抛错。
    pub async fn check(&self) -> BackendState {
        self.cache.check(|| self.head_state()).await
    }

    /// 对一个新的唯一路径发一次 `HEAD` 并归类成 [`BackendState`]；失败只记分类 warn，
    /// 不向上抛错，也不写入任何对象或目录。
    async fn head_state(&self) -> BackendState {
        let path = self.next_probe_path();
        match self.client.head(&path).await {
            Ok(_) | Err(WebdavError::NotFound { .. }) => BackendState::Ok,
            Err(error) if error.is_auth() => {
                warn!(
                    state = BackendState::AuthFailed.as_str(),
                    backend_kind = BackendKind::Webdav.as_str(),
                    "WebDAV 探活失败：鉴权失败，需检查用户名、口令与权限"
                );
                BackendState::AuthFailed
            },
            Err(error) => {
                warn!(
                    state = BackendState::Unavailable.as_str(),
                    backend_kind = BackendKind::Webdav.as_str(),
                    error = %describe_webdav_error(&error),
                    "WebDAV 探活失败"
                );
                BackendState::Unavailable
            },
        }
    }

    /// 生成下一次探测的唯一路径；只用于 `HEAD`，不写入任何内容。
    fn next_probe_path(&self) -> String {
        let seq = WEBDAV_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = probe_file_name(std::process::id(), *WEBDAV_PROBE_START_NANOS, seq);
        format!("{}{name}", self.probe_dir)
    }
}

impl StorageProbe for WebdavProbe {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::Webdav
    }

    fn check(&self) -> ProbeFuture<'_> {
        Box::pin(async move { WebdavProbe::check(self).await })
    }
}

/// 把对象根规范化为探活目录 `<objects_root>/objects/`。
///
/// 目录一律以 `/` 开头、以 `/` 结尾，忽略空段，避免任何 `//`；配置层已保证
/// `objects_root` 不含 `.`/`..` 段。
fn objects_probe_dir(objects_root: &str) -> String {
    let mut dir = String::from("/");
    for segment in objects_root.split('/').filter(|segment| !segment.is_empty()) {
        dir.push_str(segment);
        dir.push('/');
    }
    dir.push_str(OBJECTS_DIR);
    dir.push('/');
    dir
}

/// 拼出一次 WebDAV 探活的唯一文件名：`pid + 启动时刻 + 序号`。
///
/// 单独拆成纯函数，便于在单测里验证「同一 PID/序号但不同启动时刻也必须得到不同路径」。
fn probe_file_name(pid: u32, startup_nanos: u128, seq: u64) -> String {
    format!("healthz-probe-{pid}-{startup_nanos}-{seq}")
}

/// WebDAV 探活失败日志描述：只保留分类与状态码，不带路径、凭据或原始响应。
///
/// 与 `describe` 一样是穷尽匹配：新增 `WebdavError` 变体时编译器会强制在这里补一条
/// 脱敏分支，不会静默回显原始错误文案。
fn describe_webdav_error(error: &WebdavError) -> String {
    match error {
        WebdavError::Auth { status, .. } => format!("HEAD 鉴权失败（HTTP {status}）"),
        WebdavError::NotFound { .. } => "HEAD 目标不存在".to_owned(),
        WebdavError::PreconditionFailed { status, .. } => {
            format!("HEAD 前置条件失败（HTTP {status}）")
        },
        WebdavError::RetryableStatus { status, .. } | WebdavError::HttpStatus { status, .. } => {
            format!("HEAD 返回 HTTP {status}")
        },
        WebdavError::Timeout { .. } => "HEAD 请求超时".to_owned(),
        WebdavError::Network { .. } => "HEAD 网络错误".to_owned(),
        WebdavError::Config { .. } => "WebDAV 客户端配置无效".to_owned(),
        WebdavError::InvalidPath { .. } => "WebDAV 探测路径不合法".to_owned(),
        WebdavError::LocalIo { .. } => "本地文件不可用".to_owned(),
        WebdavError::Unexpected { .. } => "HEAD 响应不符合预期".to_owned(),
        WebdavError::Incomplete { .. } => "HEAD 响应体提前结束".to_owned(),
    }
}

/// 日志里的失败描述：去掉可能含凭据的原始文案，只留命令名与分类。
///
/// 带 `message` / `detail` / `path` 的变体一律显式脱敏：这些字段直接来自 CLI 输出
/// 或本地路径，`whoami --json` 的数据可能含账号凭据，绝不能进日志（本函数存在的
/// 唯一理由就是这条契约）。这里是穷尽匹配（`#[non_exhaustive]` 只约束下游 crate）：
/// 新增变体时编译器会强制在这里补一条脱敏分支，不会静默回显。
fn describe(error: &BdpanError) -> String {
    match error {
        BdpanError::Timeout { command, timeout } => {
            format!("{command} 超过 {}s 未结束", timeout.as_secs())
        },
        BdpanError::Spawn { command, .. } => format!("{command} 无法启动（检查 bdpan_bin 与权限）"),
        BdpanError::Decode { command, .. } | BdpanError::Exit { command, .. } => {
            format!("{command} 输出无法解析")
        },
        BdpanError::Auth { command, .. } => format!("{command} 登录态失效"),
        BdpanError::NotFound { command, .. } => format!("{command} 报告对象不存在"),
        BdpanError::DestinationExists { command, .. } => format!("{command} 目标已存在"),
        BdpanError::Unavailable { command, .. } => format!("{command} 暂时不可用"),
        BdpanError::Command { command, code, .. } => {
            format!("{command} 业务失败（code {code:?}）")
        },
        BdpanError::Unexpected { command, .. } => format!("{command} 输出不符合预期"),
        BdpanError::UploadRenamed { expected, .. } => {
            format!("upload 被自动重命名（期望 {expected}）")
        },
        BdpanError::LocalIo { .. } => "本地文件不可用".to_owned(),
    }
}

/// `/healthz` 响应体；字段名即契约（`specs/api.md`）。
#[derive(Debug, Serialize)]
struct HealthBody {
    /// `ok` 或 `degraded`。
    status: &'static str,
    /// `ok` / `auth_failed` / `unavailable`。
    backend: &'static str,
    /// `bdpan` / `webdav`。
    backend_kind: &'static str,
    /// 缓存是否可用；`false` 表示启动扫描失败、已降级为直通。
    ///
    /// 只上报不判定：缓存不可用只影响性能（每个请求回源），不影响正确性，
    /// 因此不参与 `status` 与状态码（理由见模块文档）。
    cache_enabled: bool,
}

/// 健康检查：进程活着就一定能回包，但**后端不可用时回 503**。
pub(crate) async fn healthz(State(state): State<AppState>) -> Response {
    let backend = match state.storage_probe() {
        Some(probe) => probe.check().await,
        // 没有注入探针（嵌入用法/测试）：宁可误报降级，也不谎报健康。
        None => BackendState::Unavailable,
    };
    let healthy = backend.is_healthy();
    let body = HealthBody {
        status: if healthy { "ok" } else { "degraded" },
        backend: backend.as_str(),
        backend_kind: state.backend_kind().as_str(),
        cache_enabled: state.cache().is_enabled(),
    };
    let status = if healthy { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (status, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;
    use std::time::Duration;

    use super::{
        BackendKind, BackendState, WEBDAV_PROBE_START_NANOS, WebdavProbe, describe,
        describe_webdav_error, objects_probe_dir, probe_file_name,
    };
    use crate::bdpan::BdpanError;
    use crate::webdav::{WebdavClient, WebdavClientConfig, WebdavError};

    /// 通过本机回环制造一个真实的 reqwest 网络错误；不访问外网。
    async fn reqwest_network_error() -> reqwest::Error {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定回环端口");
        let addr = listener.local_addr().expect("读取回环地址");
        // 释放端口后立即连接，连接被拒绝即可得到网络错误。
        drop(listener);
        let client = reqwest::Client::builder().build().expect("构造 reqwest 客户端");
        client
            .get(format!("http://{addr}/SECRET-PROBE-PATH"))
            .send()
            .await
            .expect_err("连接已关闭的端口应返回网络错误")
    }

    /// 通过本机回环制造一个真实的 reqwest 超时错误；不访问外网。
    async fn reqwest_timeout_error() -> reqwest::Error {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定回环端口");
        let addr = listener.local_addr().expect("读取回环地址");
        let hold = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(5)).await;
                drop(stream);
            }
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(100))
            .build()
            .expect("构造 reqwest 客户端");
        let error = client
            .get(format!("http://{addr}/SECRET-PROBE-PATH"))
            .send()
            .await
            .expect_err("服务端不响应时请求应超时");
        hold.abort();
        assert!(error.is_timeout(), "测试夹具应生成超时错误：{error}");
        error
    }

    #[test]
    fn given_message_bearing_errors_when_describe_then_credentials_stripped() {
        // whoami 的输出可能含账号凭据：所有带 CLI 文案的变体都不得把原文带进日志。
        let secret = "token=SECRET-VALUE";
        let errors = [
            BdpanError::Command { command: "whoami", code: Some(1), message: secret.to_owned() },
            BdpanError::Unavailable { command: "whoami", message: secret.to_owned() },
            BdpanError::NotFound { command: "whoami", message: secret.to_owned() },
            BdpanError::DestinationExists { command: "whoami", message: secret.to_owned() },
            BdpanError::Unexpected { command: "whoami", detail: secret.to_owned() },
            BdpanError::Auth { command: "whoami", message: secret.to_owned() },
            BdpanError::UploadRenamed {
                expected: "abc".to_owned(),
                actual: Some(secret.to_owned()),
            },
        ];

        for error in errors {
            let text = describe(&error);
            assert!(!text.contains("SECRET"), "日志描述不得回显原始文案：{text}");
        }
    }

    #[tokio::test]
    async fn given_all_webdav_error_variants_when_described_then_paths_and_sources_omitted() {
        // 与 bdpan 的 describe 测试一致：所有带 path/source/detail 的变体都不得回显原文。
        let secret = "SECRET-PROBE-VALUE";
        let secret_path = format!("/{secret}");
        let network_error = reqwest_network_error().await;
        let timeout_error = reqwest_timeout_error().await;
        let errors = [
            WebdavError::Auth { operation: "HEAD", path: secret_path.clone(), status: 401 },
            WebdavError::NotFound { operation: "HEAD", path: secret_path.clone() },
            WebdavError::PreconditionFailed {
                operation: "HEAD",
                path: secret_path.clone(),
                status: 412,
            },
            WebdavError::RetryableStatus {
                operation: "HEAD",
                path: secret_path.clone(),
                status: 503,
            },
            WebdavError::HttpStatus { operation: "HEAD", path: secret_path.clone(), status: 418 },
            WebdavError::Config { detail: format!("配置错误：{secret}") },
            WebdavError::InvalidPath {
                path: secret_path.clone(),
                detail: format!("路径错误：{secret}"),
            },
            WebdavError::Unexpected {
                operation: "HEAD",
                path: secret_path.clone(),
                detail: format!("响应错误：{secret}"),
            },
            WebdavError::LocalIo {
                path: PathBuf::from(&secret_path),
                action: "读取",
                source: io::Error::other(format!("IO 错误：{secret}")),
            },
            WebdavError::Network {
                operation: "HEAD",
                path: secret_path.clone(),
                source: network_error,
            },
            WebdavError::Timeout { operation: "HEAD", path: secret_path, source: timeout_error },
            WebdavError::Incomplete {
                operation: "HEAD",
                path: format!("/{secret}"),
                detail: format!("传输中断：{secret}"),
            },
        ];

        for error in &errors {
            let text = describe_webdav_error(error);
            assert!(!text.contains(secret), "日志描述不得回显路径、详情或来源：{text}");
            assert!(!text.is_empty(), "日志描述不得为空");
        }
    }

    #[test]
    fn given_backend_kinds_and_states_when_as_str_then_contract_values() {
        assert_eq!(BackendKind::Bdpan.as_str(), "bdpan");
        assert_eq!(BackendKind::Webdav.as_str(), "webdav");
        assert_eq!(BackendState::Ok.as_str(), "ok");
        assert_eq!(BackendState::AuthFailed.as_str(), "auth_failed");
        assert_eq!(BackendState::Unavailable.as_str(), "unavailable");
        assert!(BackendState::Ok.is_healthy());
        assert!(!BackendState::AuthFailed.is_healthy());
    }

    #[test]
    fn given_objects_root_variants_when_probe_dir_built_then_normalized() {
        assert_eq!(objects_probe_dir("/"), "/objects/");
        assert_eq!(objects_probe_dir("/bdpan/lfs"), "/bdpan/lfs/objects/");
        assert_eq!(objects_probe_dir("/bdpan/lfs/"), "/bdpan/lfs/objects/");
        assert_eq!(objects_probe_dir("bdpan//lfs/"), "/bdpan/lfs/objects/");
        assert_eq!(objects_probe_dir(""), "/objects/");
    }

    #[test]
    fn given_webdav_probe_when_probe_paths_generated_then_unique_and_under_objects_dir() {
        let client =
            WebdavClient::new(WebdavClientConfig::new("http://example.test/dav", "user", "secret"))
                .expect("测试用客户端配置合法");
        let probe = WebdavProbe::new(client, "/bdpan/lfs/", Duration::from_secs(30));

        let first = probe.next_probe_path();
        let second = probe.next_probe_path();

        assert!(first.starts_with("/bdpan/lfs/objects/healthz-probe-"), "实际：{first}");
        assert_ne!(first, second, "每次探测必须使用唯一路径");
        assert!(!first.contains("//"), "路径拼接不得出现双斜杠：{first}");
        assert!(
            first.contains(&format!("-{}-", *WEBDAV_PROBE_START_NANOS)),
            "路径应含进程启动时刻分量：{first}"
        );
        assert!(
            first.split('/').all(|segment| segment != "." && segment != ".."),
            "路径不得包含 . 或 .. 段：{first}"
        );
    }

    #[test]
    fn given_same_pid_and_seq_when_restarted_then_probe_file_name_changes_with_startup_time() {
        let before_restart = probe_file_name(42, 1_000, 7);
        let after_restart = probe_file_name(42, 2_000, 7);

        assert_eq!(before_restart, "healthz-probe-42-1000-7");
        assert_ne!(after_restart, before_restart, "PID 复用/重启后必须因启动时刻不同而换路径");
    }
}
