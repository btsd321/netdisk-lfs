//! WebDAV 客户端实现：请求构造、流式上传/下载、错误分类与重试。

use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, HeaderValue, RANGE};
use reqwest::{Method, StatusCode, Url};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{Instrument, Span, warn};

const HEADER_DESTINATION: &str = "destination";
const HEADER_OVERWRITE: &str = "overwrite";

/// WebDAV 请求失败原因。
///
/// 分类的语义与 [`crate::bdpan::BdpanError`] 对齐：鉴权、不存在、前置条件、
/// 可重试的服务端状态与普通 4xx 是不同档位，上层可以据此决定 HTTP 状态码或是否
/// 幂等处理，而不是靠错误文案猜。
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WebdavError {
    /// 客户端配置不合法（基础 URL、超时或内部方法构造失败）；启动期应暴露。
    #[error("WebDAV 配置无效：{detail}")]
    Config {
        /// 具体哪里不合法。
        detail: String,
    },
    /// 请求路径包含非法段（`.`/`..`）或无法拼成 URL。
    #[error("WebDAV 路径不合法（{path}）：{detail}")]
    InvalidPath {
        /// 调用方传入的路径。
        path: String,
        /// 具体原因。
        detail: String,
    },
    /// 401/403：凭据错误、口令失效或权限不足。
    #[error("WebDAV {operation} {path} 鉴权失败（HTTP {status}）")]
    Auth {
        /// HTTP 方法名，如 `GET`。
        operation: &'static str,
        /// 请求的 WebDAV 路径。
        path: String,
        /// 服务端状态码。
        status: u16,
    },
    /// 404：目标不存在。
    #[error("WebDAV {operation} {path} 目标不存在")]
    NotFound {
        /// HTTP 方法名。
        operation: &'static str,
        /// 请求的 WebDAV 路径。
        path: String,
    },
    /// 412：目标已存在或前置条件失败（如 `MOVE` 的 `Overwrite: F`）。
    #[error("WebDAV {operation} {path} 前置条件失败（HTTP {status}）")]
    PreconditionFailed {
        /// HTTP 方法名。
        operation: &'static str,
        /// 请求的 WebDAV 路径。
        path: String,
        /// 服务端状态码。
        status: u16,
    },
    /// 可重试的 HTTP 状态（408/423/425/429/500/502/503/504/509）。
    #[error("WebDAV {operation} {path} 暂时不可用（HTTP {status}）")]
    RetryableStatus {
        /// HTTP 方法名。
        operation: &'static str,
        /// 请求的 WebDAV 路径。
        path: String,
        /// 服务端状态码。
        status: u16,
    },
    /// 其它非 2xx 状态；业务 4xx 不重试。
    #[error("WebDAV {operation} {path} 返回 HTTP {status}")]
    HttpStatus {
        /// HTTP 方法名。
        operation: &'static str,
        /// 请求的 WebDAV 路径。
        path: String,
        /// 服务端状态码。
        status: u16,
    },
    /// 连接、收发或读取响应体时的网络错误；可重试。
    #[error("WebDAV {operation} {path} 网络错误：{source}")]
    Network {
        /// HTTP 方法名。
        operation: &'static str,
        /// 请求的 WebDAV 路径。
        path: String,
        /// 底层 reqwest 错误。
        #[source]
        source: reqwest::Error,
    },
    /// 连接超时或单请求总超时；可重试。
    #[error("WebDAV {operation} {path} 请求超时：{source}")]
    Timeout {
        /// HTTP 方法名。
        operation: &'static str,
        /// 请求的 WebDAV 路径。
        path: String,
        /// 底层 reqwest 错误。
        #[source]
        source: reqwest::Error,
    },
    /// 本地文件不可用（上传源打不开、下载目标不可写等）。
    #[error("本地文件 {} 不可用（{action}）：{source}", path.display())]
    LocalIo {
        /// 出错的本地路径。
        path: PathBuf,
        /// 正在执行的动作。
        action: &'static str,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
    /// 响应形状不符合预期（缺少 `Content-Length`、`Content-Range` 与请求不符等）。
    #[error("WebDAV {operation} {path} 的响应不符合预期：{detail}")]
    Unexpected {
        /// HTTP 方法名。
        operation: &'static str,
        /// 请求的 WebDAV 路径。
        path: String,
        /// 具体哪里不符合预期。
        detail: String,
    },
    /// 响应体在到达声明长度前提前结束（短 206 等）；已写入的部分仍可续传。
    #[error("WebDAV {operation} {path} 传输中断：{detail}")]
    Incomplete {
        /// HTTP 方法名。
        operation: &'static str,
        /// 请求的 WebDAV 路径。
        path: String,
        /// 收到的字节数与声明长度的差异。
        detail: String,
    },
}

impl WebdavError {
    /// 对应的 HTTP 状态码（若有）；供上层把特定业务码（如 `MKCOL` 的 405/406/423）
    /// 折成幂等语义。
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::Auth { status, .. }
            | Self::PreconditionFailed { status, .. }
            | Self::RetryableStatus { status, .. }
            | Self::HttpStatus { status, .. } => Some(*status),
            Self::NotFound { .. } => Some(404),
            Self::Config { .. }
            | Self::InvalidPath { .. }
            | Self::Network { .. }
            | Self::Timeout { .. }
            | Self::LocalIo { .. }
            | Self::Unexpected { .. }
            | Self::Incomplete { .. } => None,
        }
    }

    /// 是否鉴权失败（401/403）。
    pub fn is_auth(&self) -> bool {
        matches!(self, Self::Auth { .. })
    }

    /// 是否目标不存在（404）。
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound { .. })
    }

    /// 是否目标已存在/前置条件失败（412）。
    pub fn is_precondition_failed(&self) -> bool {
        matches!(self, Self::PreconditionFailed { .. })
    }

    /// 这次失败是否值得退避重试：网络、超时与可重试 HTTP 状态。
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Network { .. } | Self::Timeout { .. } | Self::RetryableStatus { .. })
    }

    /// 这次失败是否属于可重试/可续传的暂时性传输中断。
    ///
    /// 网络、超时、可重试 HTTP 状态与响应体提前结束（短 206）都可以保留已下载的
    /// 前缀，下次从本地长度继续；永久 4xx、鉴权失败与响应形状错误不在此列。
    pub fn is_resumable(&self) -> bool {
        matches!(
            self,
            Self::Network { .. }
                | Self::Timeout { .. }
                | Self::RetryableStatus { .. }
                | Self::Incomplete { .. }
        )
    }
}

/// 重试策略：默认 3 次、退避 1s/4s/16s（与 `bdpan` 层保持一致）。
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct RetryPolicy {
    /// 首次失败后最多再试几次；`0` 表示不重试。
    pub max_retries: u32,
    /// 第一次退避时长。
    pub initial_delay: Duration,
    /// 每次退避的倍数；默认 4，于是 1s → 4s → 16s。
    pub multiplier: u32,
}

impl RetryPolicy {
    /// 自定义策略；测试常用极短的退避，生产用 [`Default`] 的 1s/4s/16s。
    pub const fn new(max_retries: u32, initial_delay: Duration, multiplier: u32) -> Self {
        Self { max_retries, initial_delay, multiplier }
    }

    /// 不重试；测试与「失败要立刻暴露」的场景用。
    pub const fn none() -> Self {
        Self { max_retries: 0, initial_delay: Duration::from_secs(1), multiplier: 4 }
    }

    /// 第 `retry` 次重试（从 0 开始）前的退避时长。
    pub fn delay(&self, retry: u32) -> Duration {
        let factor = self.multiplier.saturating_pow(retry);
        self.initial_delay.saturating_mul(factor)
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self { max_retries: 3, initial_delay: Duration::from_secs(1), multiplier: 4 }
    }
}

/// `MOVE` 遇到目标已存在时的策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Overwrite {
    /// 覆盖目标（发送 `Overwrite: T`）。
    Replace,
    /// 目标已存在时失败（发送 `Overwrite: F`，服务端通常应答 412）。
    FailIfExists,
}

/// `GET` 写入本地文件的结局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GetOutcome {
    /// 服务端返回 200 或 206，响应体已写入 `dest`。
    Downloaded {
        /// 本次调用新增到 `dest` 的字节数（跨重试累计后的净新增；若发生过 200
        /// 回退重写，则为重写后的完整长度）。
        bytes_written: u64,
        /// 写完后 `dest` 的总大小。
        total_bytes: u64,
        /// 服务端报告的对象总大小（来自 `Content-Range` 或 `Content-Length`）。
        remote_size: Option<u64>,
        /// 本次调用是否在调用开始前已有的内容上续传（调用前 `dest` 非空且期间未被
        /// 200 回退重置）。
        resumed: bool,
    },
    /// 最后一次尝试收到 416；416 响应本身不修改 `dest`（此前重试可能已写入部分数据）。
    ///
    /// `requested_offset` 是本次调用开始时的 `dest` 长度，而不是最后一次请求的偏移；
    /// 上层判断已完成还是越界时应结合当前 `dest` 长度或最终哈希。`remote_size` 为
    /// `None` 时说明服务端没有给出 `Content-Range: bytes */<total>`，只能按失败处理。
    RangeNotSatisfiable {
        /// 本次调用开始时的 `dest` 长度。
        requested_offset: u64,
        /// 服务端在 `Content-Range: bytes */<total>` 中报告的总大小。
        remote_size: Option<u64>,
    },
}

/// [`WebdavClient`] 的构造参数。
///
/// 字段全部可写，推荐用 [`Self::new`] 加链式 `with_*`。`Debug` 输出会对口令脱敏。
#[derive(Clone)]
#[non_exhaustive]
pub struct WebdavClientConfig {
    /// WebDAV 基础 URL，如 `http://127.0.0.1:5244/dav`；只允许 http/https。
    pub base_url: String,
    /// HTTP Basic 用户名。
    pub username: String,
    /// HTTP Basic 口令；不会进入日志、错误或 `Debug` 输出。
    pub password: String,
    /// 连接超时；`None` 表示不设连接超时。
    pub connect_timeout: Option<Duration>,
    /// 单请求总超时（含响应体）；`None` 表示只按吞吐/大小推导或完全不设。
    pub request_timeout: Option<Duration>,
    /// 传输类请求的最低吞吐（字节/秒）；`0` = 不按大小放大超时。
    pub min_throughput_bytes_per_sec: u64,
    /// 重试策略（`MOVE` 除外：`MOVE` 始终不自动重试）。
    pub retry: RetryPolicy,
    /// 同时进行的 WebDAV 请求上限（信号量许可数）。
    pub max_requests: usize,
}

impl WebdavClientConfig {
    /// 默认连接超时：10s。
    pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

    /// 默认单请求固定超时（也是传输请求的启动宽限）：300s。
    pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

    /// 传输请求默认的最低吞吐：100 KiB/s。
    pub const DEFAULT_MIN_THROUGHPUT: u64 = 102_400;

    /// 默认并发请求上限：2（OpenList 上传会完整落到本地 temp）。
    pub const DEFAULT_MAX_REQUESTS: usize = 2;

    /// 用默认超时、默认重试与 2 个并发许可构造。
    pub fn new(
        base_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            username: username.into(),
            password: password.into(),
            connect_timeout: Some(Self::DEFAULT_CONNECT_TIMEOUT),
            request_timeout: Some(Self::DEFAULT_REQUEST_TIMEOUT),
            min_throughput_bytes_per_sec: Self::DEFAULT_MIN_THROUGHPUT,
            retry: RetryPolicy::default(),
            max_requests: Self::DEFAULT_MAX_REQUESTS,
        }
    }

    /// 覆盖连接超时。
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// 覆盖单请求固定超时。
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    /// 关闭单请求固定超时（仍可能按大小/最低吞吐推导）。
    pub fn without_request_timeout(mut self) -> Self {
        self.request_timeout = None;
        self
    }

    /// 覆盖传输类请求的最低吞吐；`0` 表示关闭按大小放大。
    pub fn with_min_throughput(mut self, bytes_per_sec: u64) -> Self {
        self.min_throughput_bytes_per_sec = bytes_per_sec;
        self
    }

    /// 覆盖重试策略。
    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// 覆盖并发请求上限；`0` 会在建 [`WebdavClient`] 时被抬到 1。
    pub fn with_max_requests(mut self, max_requests: usize) -> Self {
        self.max_requests = max_requests;
        self
    }
}

impl fmt::Debug for WebdavClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebdavClientConfig")
            .field("base_url", &self.base_url)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("min_throughput_bytes_per_sec", &self.min_throughput_bytes_per_sec)
            .field("retry", &self.retry)
            .field("max_requests", &self.max_requests)
            .finish()
    }
}

/// 最小 WebDAV HTTP 客户端。
///
/// 除 `MOVE` 外的方法都带并发限流、超时与指数退避重试；只有网络、超时与可重试状态
/// 码会重试，业务 4xx、鉴权失败与 416 不会。`MOVE` 因为「首次可能已成功但响应丢失」，
/// 重试会拿到 404/412 而误报，始终不自动重试。future 被外部取消（Drop）时循环随之
/// 停止，不会在后台继续重试。
pub struct WebdavClient {
    http: reqwest::Client,
    base_url: Url,
    username: String,
    password: String,
    request_timeout: Option<Duration>,
    min_throughput_bytes_per_sec: u64,
    retry: RetryPolicy,
    permits: Arc<Semaphore>,
}

impl fmt::Debug for WebdavClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebdavClient")
            .field("base_url", &self.base_url.as_str())
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("request_timeout", &self.request_timeout)
            .field("min_throughput_bytes_per_sec", &self.min_throughput_bytes_per_sec)
            .field("retry", &self.retry)
            .finish()
    }
}

impl WebdavClient {
    /// 按配置构造客户端；基础 URL 只接受 http/https，不允许内嵌用户名、口令、
    /// 查询串或片段。
    pub fn new(config: WebdavClientConfig) -> Result<Self, WebdavError> {
        let base_url = parse_base_url(&config.base_url)?;
        let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if let Some(connect_timeout) = config.connect_timeout {
            builder = builder.connect_timeout(connect_timeout);
        }
        let http = builder.build().map_err(|source| WebdavError::Config {
            detail: format!("构造 HTTP 客户端失败：{source}"),
        })?;
        Ok(Self {
            http,
            base_url,
            username: config.username,
            password: config.password,
            request_timeout: config.request_timeout,
            min_throughput_bytes_per_sec: config.min_throughput_bytes_per_sec,
            retry: config.retry,
            // 0 个许可会让第一个调用永久挂起，比「少限流」严重得多，这里抬到 1。
            permits: Arc::new(Semaphore::new(config.max_requests.max(1))),
        })
    }

    /// 按调用规模推导单请求超时：`固定超时 + 字节数 / 最低吞吐`。
    ///
    /// - `bytes = None` 或未配置吞吐（`0`）：返回固定超时；
    /// - 传输请求：固定超时作宽限，再按字节数放大；
    /// - 固定超时为 `None` 时，若吞吐仍配置则只按大小计算，否则完全不设超时。
    pub fn timeout_for(&self, bytes: Option<u64>) -> Option<Duration> {
        match (self.min_throughput_bytes_per_sec, bytes) {
            (0, _) | (_, None) => self.request_timeout,
            (throughput, Some(size)) => {
                let transfer = Duration::from_secs(size.div_ceil(throughput));
                if transfer.is_zero() {
                    self.request_timeout
                } else {
                    Some(self.request_timeout.unwrap_or(Duration::ZERO) + transfer)
                }
            },
        }
    }

    /// `HEAD`：存在时返回对象大小，404 返回 `Ok(None)`。
    ///
    /// 成功响应必须带 `Content-Length`；缺失视为响应形状异常。
    pub async fn head(&self, path: &str) -> Result<Option<u64>, WebdavError> {
        let url = self.request_url(path)?;
        self.run_with_retry("HEAD", path, None, self.retry, || async {
            let response = self
                .request_builder(Method::HEAD, url.clone(), self.timeout_for(None))
                .send()
                .await
                .map_err(|source| transport_error("HEAD", path, source))?;
            let status = response.status();
            if status == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if let Some(err) = status_error("HEAD", path, status) {
                return Err(err);
            }
            let size = content_length_header(&response).ok_or_else(|| WebdavError::Unexpected {
                operation: "HEAD",
                path: path.to_owned(),
                detail: "成功响应缺少 Content-Length".to_owned(),
            })?;
            Ok(Some(size))
        })
        .await
    }

    /// `PUT`：流式上传本地文件，显式带 `Content-Length`，不把整文件读入内存。
    ///
    /// 每次重试都会重新打开本地文件从头发送；调用方负责在成功后校验内容哈希。
    pub async fn put_file(&self, path: &str, local: &Path) -> Result<(), WebdavError> {
        let url = self.request_url(path)?;
        let metadata = tokio::fs::metadata(local)
            .await
            .map_err(|source| local_io(local, "读取上传源元数据", source))?;
        if !metadata.is_file() {
            return Err(local_io(local, "打开上传源", io::Error::other("不是普通文件")));
        }
        let size = metadata.len();
        self.run_with_retry("PUT", path, Some(size), self.retry, || async {
            let file = tokio::fs::File::open(local)
                .await
                .map_err(|source| local_io(local, "打开上传源", source))?;
            let response = self
                .request_builder(Method::PUT, url.clone(), self.timeout_for(Some(size)))
                .header(CONTENT_LENGTH, HeaderValue::from(size))
                .body(reqwest::Body::from(file))
                .send()
                .await
                .map_err(|source| transport_error("PUT", path, source))?;
            if let Some(err) = status_error("PUT", path, response.status()) {
                return Err(err);
            }
            Ok(())
        })
        .await
    }

    /// `GET`：下载（或续传）到本地 `dest`。
    ///
    /// `dest` 已存在时从它的长度发出 `Range: bytes=<len>-`：
    /// - 206：校验 `Content-Range` 起点与声明长度，确认响应体字节数吻合后追加写入；
    /// - 200：服务端忽略 Range，截断 `dest` 从头重写；
    /// - 416：不写入本次响应体，返回 [`GetOutcome::RangeNotSatisfiable`]，带上本次调用
    ///   开始时的 `dest` 长度与服务端报告的总大小，供上层结合本地文件判断已完成还是
    ///   越界。
    ///
    /// `expected_size` 只用于推导单请求超时与后续判断，不用于截断响应体。
    pub async fn get_file(
        &self,
        path: &str,
        dest: &Path,
        expected_size: Option<u64>,
    ) -> Result<GetOutcome, WebdavError> {
        let url = self.request_url(path)?;
        // 重试会改变当前 dest 长度：统计字段以调用开始时的长度为准，而不是最后一次
        // attempt 的偏移。
        let initial_len = existing_len(dest).await?;
        let restarted = AtomicBool::new(false);
        let outcome = self
            .run_with_retry("GET", path, expected_size, self.retry, || async {
                let offset = existing_len(dest).await?;
                let mut request =
                    self.request_builder(Method::GET, url.clone(), self.timeout_for(expected_size));
                if offset > 0 {
                    let range = HeaderValue::from_str(&format!("bytes={offset}-")).map_err(|_| {
                        WebdavError::Unexpected {
                            operation: "GET",
                            path: path.to_owned(),
                            detail: "构造 Range 头失败".to_owned(),
                        }
                    })?;
                    request = request.header(RANGE, range);
                }
                let mut response =
                    request.send().await.map_err(|source| transport_error("GET", path, source))?;
                let status = response.status();
                if status == StatusCode::RANGE_NOT_SATISFIABLE {
                    let remote_size = response
                        .headers()
                        .get(CONTENT_RANGE)
                        .and_then(|value| value.to_str().ok())
                        .and_then(parse_unsatisfied_total);
                    return Ok(GetOutcome::RangeNotSatisfiable {
                        requested_offset: offset,
                        remote_size,
                    });
                }
                if let Some(err) = status_error("GET", path, status) {
                    return Err(err);
                }
                let (start_offset, resumed, expected_body, remote_size) =
                    match status.as_u16() {
                        206 => {
                            let content_range = response
                                .headers()
                                .get(CONTENT_RANGE)
                                .and_then(|value| value.to_str().ok())
                                .and_then(parse_content_range)
                                .ok_or_else(|| WebdavError::Unexpected {
                                    operation: "GET",
                                    path: path.to_owned(),
                                    detail: "206 响应缺少合法的 Content-Range".to_owned(),
                                })?;
                            if content_range.start != offset {
                                return Err(WebdavError::Unexpected {
                                    operation: "GET",
                                    path: path.to_owned(),
                                    detail: format!(
                                        "206 Content-Range 起始 {} 与请求偏移 {offset} 不一致",
                                        content_range.start
                                    ),
                                });
                            }
                            let expected_body = content_range
                                .end
                                .checked_sub(content_range.start)
                                .and_then(|length| length.checked_add(1))
                                .ok_or_else(|| WebdavError::Unexpected {
                                    operation: "GET",
                                    path: path.to_owned(),
                                    detail: "206 Content-Range 长度计算溢出".to_owned(),
                                })?;
                            (offset, offset > 0, Some(expected_body), content_range.total)
                        },
                        200 => {
                            if offset > 0 {
                                restarted.store(true, Ordering::Relaxed);
                            }
                            (0, false, None, content_length_header(&response))
                        },
                        other => {
                            return Err(WebdavError::Unexpected {
                                operation: "GET",
                                path: path.to_owned(),
                                detail: format!("GET 返回了未预期的成功状态 {other}"),
                            });
                        },
                    };
                let mut file = if resumed {
                    let mut file = tokio::fs::OpenOptions::new()
                        .write(true)
                        .open(dest)
                        .await
                        .map_err(|source| local_io(dest, "打开下载目标续写", source))?;
                    file.seek(io::SeekFrom::Start(start_offset))
                        .await
                        .map_err(|source| local_io(dest, "定位下载目标", source))?;
                    file
                } else {
                    tokio::fs::File::create(dest)
                        .await
                        .map_err(|source| local_io(dest, "创建下载目标", source))?
                };
                let mut written = 0u64;
                while let Some(chunk) =
                    response.chunk().await.map_err(|source| transport_error("GET", path, source))?
                {
                    if chunk.is_empty() {
                        continue;
                    }
                    file.write_all(&chunk)
                        .await
                        .map_err(|source| local_io(dest, "写入下载目标", source))?;
                    written = written.saturating_add(chunk.len() as u64);
                }
                if let Some(expected_body) = expected_body {
                    if written < expected_body {
                        if let (Some(expected), Some(remote)) = (expected_size, remote_size)
                            && expected != remote
                        {
                            return Err(WebdavError::Unexpected {
                                operation: "GET",
                                path: path.to_owned(),
                                detail: format!(
                                    "206 响应体只写入 {written} 字节，且远端大小 {remote} 与期望的 {expected} 字节不符"
                                ),
                            });
                        }
                        return Err(WebdavError::Incomplete {
                            operation: "GET",
                            path: path.to_owned(),
                            detail: format!(
                                "206 响应体只写入 {written} 字节，少于 Content-Range 声明的 {expected_body} 字节"
                            ),
                        });
                    }
                    if written > expected_body {
                        return Err(WebdavError::Unexpected {
                            operation: "GET",
                            path: path.to_owned(),
                            detail: format!(
                                "206 响应体写入 {written} 字节，超过 Content-Range 声明的 {expected_body} 字节"
                            ),
                        });
                    }
                }
                file.flush().await.map_err(|source| local_io(dest, "刷新下载目标", source))?;
                Ok(GetOutcome::Downloaded {
                    bytes_written: written,
                    total_bytes: start_offset.saturating_add(written),
                    remote_size,
                    resumed,
                })
            })
            .await?;
        let restarted = restarted.load(Ordering::Relaxed);
        Ok(match outcome {
            GetOutcome::Downloaded { total_bytes, remote_size, resumed, .. } => {
                let bytes_written =
                    if restarted { total_bytes } else { total_bytes.saturating_sub(initial_len) };
                GetOutcome::Downloaded {
                    bytes_written,
                    total_bytes,
                    remote_size,
                    resumed: resumed && initial_len > 0 && !restarted,
                }
            },
            GetOutcome::RangeNotSatisfiable { remote_size, .. } => {
                GetOutcome::RangeNotSatisfiable { requested_offset: initial_len, remote_size }
            },
        })
    }

    /// `MKCOL`：创建单个集合（目录）。
    ///
    /// 已存在/已锁定的服务端应答（如 405/406/423）不会被客户端吞掉：`423` 按可重试
    /// 状态重试后返回 [`WebdavError::RetryableStatus`]，上层可用
    /// [`WebdavError::status_code`] 判定幂等。
    pub async fn mkcol(&self, path: &str) -> Result<(), WebdavError> {
        let url = self.request_url(path)?;
        let method = dav_method("MKCOL", b"MKCOL")?;
        self.run_with_retry("MKCOL", path, None, self.retry, || async {
            let response = self
                .request_builder(method.clone(), url.clone(), self.timeout_for(None))
                .send()
                .await
                .map_err(|source| transport_error("MKCOL", path, source))?;
            if let Some(err) = status_error("MKCOL", path, response.status()) {
                return Err(err);
            }
            Ok(())
        })
        .await
    }

    /// `MOVE`：把 `source` 移到 `destination`。
    ///
    /// `Destination` 使用基于同一基础 URL 拼出的绝对 URI；`Overwrite` 明确覆盖或
    /// 拒绝覆盖目标。
    ///
    /// **不自动重试**：首次请求可能已被服务端执行但响应丢失，此时重试会拿到 404
    /// （源已不存在）或 412（目标已存在），无法与真实失败区分。`MOVE` 始终只发送一次
    /// 请求；需要重试时由上层先确认源/目标状态（如 HEAD destination）再决定。
    pub async fn move_path(
        &self,
        source: &str,
        destination: &str,
        overwrite: Overwrite,
    ) -> Result<(), WebdavError> {
        let source_url = self.request_url(source)?;
        let destination_url = self.request_url(destination)?;
        let destination_header = HeaderValue::from_str(destination_url.as_str()).map_err(|_| {
            WebdavError::InvalidPath {
                path: destination.to_owned(),
                detail: "目标 URL 无法放入 Destination 头".to_owned(),
            }
        })?;
        let overwrite_header = match overwrite {
            Overwrite::Replace => "T",
            Overwrite::FailIfExists => "F",
        };
        let method = dav_method("MOVE", b"MOVE")?;
        self.run_with_retry("MOVE", source, None, RetryPolicy::none(), || async {
            let response = self
                .request_builder(method.clone(), source_url.clone(), self.timeout_for(None))
                .header(HEADER_DESTINATION, destination_header.clone())
                .header(HEADER_OVERWRITE, overwrite_header)
                .send()
                .await
                .map_err(|err| transport_error("MOVE", source, err))?;
            if let Some(err) = status_error("MOVE", source, response.status()) {
                return Err(err);
            }
            Ok(())
        })
        .await
    }

    /// `DELETE`：删除文件；目标不存在（包括前一次尝试已删成功、响应丢失后重试拿到
    /// 404）也返回 `Ok(())`，调用方无需区分「删掉了」与「本来就没有」。
    pub async fn delete(&self, path: &str) -> Result<(), WebdavError> {
        let url = self.request_url(path)?;
        self.run_with_retry("DELETE", path, None, self.retry, || async {
            let response = self
                .request_builder(Method::DELETE, url.clone(), self.timeout_for(None))
                .send()
                .await
                .map_err(|source| transport_error("DELETE", path, source))?;
            let status = response.status();
            if status == StatusCode::NOT_FOUND {
                return Ok(());
            }
            if let Some(err) = status_error("DELETE", path, status) {
                return Err(err);
            }
            Ok(())
        })
        .await
    }

    /// 拼接基础 URL 与 WebDAV 路径；路径按解码后的段传入，逐段百分号编码。
    fn request_url(&self, path: &str) -> Result<Url, WebdavError> {
        for segment in path.split('/') {
            if segment == "." || segment == ".." {
                return Err(WebdavError::InvalidPath {
                    path: path.to_owned(),
                    detail: "路径不能包含 . 或 .. 段".to_owned(),
                });
            }
        }
        let mut url = self.base_url.clone();
        {
            let mut segments = url.path_segments_mut().map_err(|_| WebdavError::InvalidPath {
                path: path.to_owned(),
                detail: "基础 URL 不支持路径拼接".to_owned(),
            })?;
            segments.pop_if_empty();
            for segment in path.split('/').filter(|segment| !segment.is_empty()) {
                segments.push(segment);
            }
        }
        Ok(url)
    }

    fn request_builder(
        &self,
        method: Method,
        url: Url,
        timeout: Option<Duration>,
    ) -> reqwest::RequestBuilder {
        let builder =
            self.http.request(method, url).basic_auth(&self.username, Some(&self.password));
        match timeout {
            Some(timeout) => builder.timeout(timeout),
            None => builder,
        }
    }

    async fn acquire_permit(
        &self,
        operation: &'static str,
        path: &str,
    ) -> Result<OwnedSemaphorePermit, WebdavError> {
        self.permits.clone().acquire_owned().await.map_err(|_| WebdavError::Unexpected {
            operation,
            path: path.to_owned(),
            detail: "并发信号量已关闭".to_owned(),
        })
    }

    async fn run_with_retry<T, F, Fut>(
        &self,
        operation: &'static str,
        path: &str,
        bytes: Option<u64>,
        retry: RetryPolicy,
        mut try_once: F,
    ) -> Result<T, WebdavError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, WebdavError>>,
    {
        let span = tracing::info_span!(
            "webdav",
            op = operation,
            path = %path,
            bytes = tracing::field::Empty,
            attempt = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        if let Some(bytes) = bytes {
            span.record("bytes", bytes);
        }
        let _timer = DurationTimer::new(span.clone());
        let span_for_record = span.clone();
        async move {
            let mut attempt: u32 = 0;
            loop {
                span_for_record.record("attempt", u64::from(attempt + 1));
                let outcome = {
                    let _permit = self.acquire_permit(operation, path).await?;
                    try_once().await
                };
                match outcome {
                    Ok(value) => return Ok(value),
                    Err(err) if attempt < retry.max_retries && err.is_retryable() => {
                        let delay = retry.delay(attempt);
                        warn!(
                            op = operation,
                            path = %path,
                            attempt = attempt + 1,
                            delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                            error = %err,
                            "webdav 请求失败，退避后重试"
                        );
                        tokio::time::sleep(delay).await;
                        attempt += 1;
                    },
                    Err(err) => return Err(err),
                }
            }
        }
        .instrument(span)
        .await
    }
}

/// 解析并校验基础 URL：只接受 http/https，不内嵌凭据，不带查询串或片段。
fn parse_base_url(raw: &str) -> Result<Url, WebdavError> {
    let url = Url::parse(raw).map_err(|source| WebdavError::Config {
        detail: format!("无法解析基础 URL：{source}"),
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(WebdavError::Config {
            detail: format!("基础 URL 只支持 http/https，实际为 {}", url.scheme()),
        });
    }
    if url.host_str().is_none() {
        return Err(WebdavError::Config { detail: "基础 URL 缺少主机名".to_owned() });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(WebdavError::Config {
            detail: "基础 URL 不应内嵌用户名或口令，请使用配置字段".to_owned(),
        });
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(WebdavError::Config {
            detail: "基础 URL 不应带查询串或片段".to_owned()
        });
    }
    Ok(url)
}

/// 非成功状态统一分类；2xx 且非 207 返回 `None`。
fn status_error(operation: &'static str, path: &str, status: StatusCode) -> Option<WebdavError> {
    if status.is_success() && status != StatusCode::MULTI_STATUS {
        return None;
    }
    let code = status.as_u16();
    Some(match code {
        401 | 403 => WebdavError::Auth { operation, path: path.to_owned(), status: code },
        404 => WebdavError::NotFound { operation, path: path.to_owned() },
        412 => WebdavError::PreconditionFailed { operation, path: path.to_owned(), status: code },
        code if is_retryable_status(code) => {
            WebdavError::RetryableStatus { operation, path: path.to_owned(), status: code }
        },
        _ => WebdavError::HttpStatus { operation, path: path.to_owned(), status: code },
    })
}

/// 需要重试的 HTTP 状态：请求超时、锁定/过早/限流、常见网关错误与带宽超限。
///
/// 参照 Kopia、rclone 等成熟实现与 OpenList 的 WebDAV 行为；业务 4xx（400/405/409/
/// 412/416 等）重试不会变好，不在此列。
fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 423 | 425 | 429 | 500 | 502 | 503 | 504 | 509)
}

fn transport_error(operation: &'static str, path: &str, source: reqwest::Error) -> WebdavError {
    if source.is_timeout() {
        WebdavError::Timeout { operation, path: path.to_owned(), source }
    } else {
        WebdavError::Network { operation, path: path.to_owned(), source }
    }
}

fn local_io(path: &Path, action: &'static str, source: io::Error) -> WebdavError {
    WebdavError::LocalIo { path: path.to_path_buf(), action, source }
}

fn content_length_header(response: &reqwest::Response) -> Option<u64> {
    response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.trim().parse().ok())
}

async fn existing_len(path: &Path) -> Result<u64, WebdavError> {
    match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_file() => Ok(meta.len()),
        Ok(_) => Err(local_io(path, "读取下载目标元数据", io::Error::other("不是普通文件"))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(source) => Err(local_io(path, "读取下载目标元数据", source)),
    }
}

fn dav_method(operation: &'static str, raw: &'static [u8]) -> Result<Method, WebdavError> {
    Method::from_bytes(raw).map_err(|_| WebdavError::Config {
        detail: format!("内部 HTTP 方法 {operation} 非法"),
    })
}

/// 解析后的 `Content-Range: bytes <start>-<end>/<total|*>`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

fn parse_content_range(raw: &str) -> Option<ContentRange> {
    let rest = strip_bytes_unit(raw)?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse().ok()?;
    let end = end.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let total = parse_total(total)?;
    if total.is_some_and(|total| end >= total) {
        return None;
    }
    Some(ContentRange { start, end, total })
}

/// 解析 416 响应里的 `Content-Range: bytes */<total>`。
fn parse_unsatisfied_total(raw: &str) -> Option<u64> {
    let rest = strip_bytes_unit(raw)?;
    let (range, total) = rest.split_once('/')?;
    if range.trim() != "*" {
        return None;
    }
    parse_total(total)?
}

fn strip_bytes_unit(raw: &str) -> Option<&str> {
    let (unit, rest) = raw.trim().split_once(' ')?;
    if unit.eq_ignore_ascii_case("bytes") { Some(rest.trim()) } else { None }
}

fn parse_total(raw: &str) -> Option<Option<u64>> {
    let raw = raw.trim();
    if raw == "*" { Some(None) } else { raw.parse().ok().map(Some) }
}

/// 在 span 上记录 `duration_ms` 的守卫；正常返回、错误与取消都会经过 `Drop`。
struct DurationTimer {
    span: Span,
    started: Instant,
}

impl DurationTimer {
    fn new(span: Span) -> Self {
        Self { span, started: Instant::now() }
    }
}

impl Drop for DurationTimer {
    fn drop(&mut self) {
        let millis = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.span.record("duration_ms", millis);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RetryPolicy, WebdavClient, WebdavClientConfig, WebdavError, is_retryable_status,
        parse_content_range, parse_unsatisfied_total, status_error,
    };

    use std::time::Duration;

    use reqwest::StatusCode;

    fn error_for(code: u16) -> WebdavError {
        let status = StatusCode::from_u16(code).expect("测试用状态码合法");
        status_error("GET", "/objects/x", status).expect("非成功状态应有错误")
    }

    #[test]
    fn given_default_policy_when_delay_then_one_four_sixteen_seconds() {
        let policy = RetryPolicy::default();

        let delays: Vec<u64> = (0..3).map(|retry| policy.delay(retry).as_secs()).collect();

        assert_eq!(policy.max_retries, 3);
        assert_eq!(delays, vec![1, 4, 16]);
    }

    #[test]
    fn given_none_policy_when_delay_then_still_computable_but_unused() {
        let policy = RetryPolicy::none();

        assert_eq!(policy.max_retries, 0);
        assert_eq!(policy.delay(0), Duration::from_secs(1));
    }

    #[test]
    fn given_size_and_throughput_when_timeout_for_then_scales_by_floor() {
        let client =
            WebdavClient::new(WebdavClientConfig::new("http://example.test/dav", "user", "secret"))
                .expect("构造客户端");

        assert_eq!(
            client.timeout_for(Some(10 * 1024 * 1024)),
            Some(Duration::from_secs(300 + 103))
        );
        assert_eq!(client.timeout_for(None), Some(Duration::from_secs(300)));
        assert_eq!(client.timeout_for(Some(0)), Some(Duration::from_secs(300)));
    }

    #[test]
    fn given_zero_throughput_when_timeout_for_then_fixed_timeout() {
        let config = WebdavClientConfig::new("http://example.test/dav", "user", "secret")
            .with_min_throughput(0);
        let client = WebdavClient::new(config).expect("构造客户端");

        assert_eq!(
            client.timeout_for(Some(50 * 1024 * 1024 * 1024)),
            Some(WebdavClientConfig::DEFAULT_REQUEST_TIMEOUT)
        );
    }

    #[test]
    fn given_no_base_timeout_but_throughput_when_timeout_for_then_size_only() {
        let config = WebdavClientConfig::new("http://example.test/dav", "user", "secret")
            .without_request_timeout();
        let client = WebdavClient::new(config).expect("构造客户端");

        assert_eq!(client.timeout_for(Some(102_400)), Some(Duration::from_secs(1)));
        assert_eq!(client.timeout_for(None), None);
        assert_eq!(client.timeout_for(Some(0)), None);
    }

    #[test]
    fn given_retryable_statuses_when_classified_then_retryable_only_expected_codes() {
        for code in [408, 423, 425, 429, 500, 502, 503, 504, 509] {
            assert!(is_retryable_status(code), "HTTP {code} 应可重试");
            assert!(error_for(code).is_retryable(), "HTTP {code} 应可重试");
        }
        for code in [400, 401, 403, 404, 405, 409, 412, 416, 418, 422] {
            assert!(!is_retryable_status(code), "HTTP {code} 不应重试");
            assert!(!error_for(code).is_retryable(), "HTTP {code} 不应重试");
        }
    }

    #[test]
    fn given_statuses_when_classified_then_buckets_are_distinct() {
        assert!(matches!(error_for(401), WebdavError::Auth { status: 401, .. }));
        assert!(error_for(401).is_auth());
        assert!(matches!(error_for(403), WebdavError::Auth { status: 403, .. }));
        assert!(matches!(error_for(404), WebdavError::NotFound { .. }));
        assert!(error_for(404).is_not_found());
        assert!(matches!(error_for(412), WebdavError::PreconditionFailed { .. }));
        assert!(error_for(412).is_precondition_failed());
        assert_eq!(error_for(405).status_code(), Some(405));
        assert!(error_for(400).status_code() == Some(400));
        assert!(error_for(401).status_code() == Some(401));
        assert!(error_for(404).status_code() == Some(404));
        assert!(error_for(412).status_code() == Some(412));
        assert!(error_for(503).status_code() == Some(503));
        // 207 可能带失败成员，不当作成功。
        assert!(matches!(error_for(207), WebdavError::HttpStatus { status: 207, .. }));
        assert!(status_error("PUT", "/x", StatusCode::CREATED).is_none());
        assert!(status_error("PUT", "/x", StatusCode::NO_CONTENT).is_none());
    }

    #[test]
    fn given_content_range_when_parsed_then_totals_and_ranges_extracted() {
        let range = parse_content_range("bytes 5-9/10").expect("206 Content-Range");
        assert_eq!((range.start, range.end, range.total), (5, 9, Some(10)));

        let unknown_total = parse_content_range("bytes 0-4/*").expect("未知总大小");
        assert_eq!((unknown_total.start, unknown_total.end, unknown_total.total), (0, 4, None));

        assert!(parse_content_range("bytes 9-5/10").is_none());
        assert!(parse_content_range("bytes 0-9/9").is_none());
        assert!(parse_content_range("bytes 0-10/10").is_none());
        assert!(parse_content_range("bytes 9-9/10").is_some());
        assert!(parse_content_range("items 0-4/10").is_none());
        assert!(parse_content_range("bytes */10").is_none());
        assert!(parse_content_range("garbage").is_none());

        assert_eq!(parse_unsatisfied_total("bytes */10"), Some(10));
        assert_eq!(parse_unsatisfied_total("bytes */ 10"), Some(10));
        assert_eq!(parse_unsatisfied_total("bytes */*"), None);
        assert_eq!(parse_unsatisfied_total("bytes 0-9/10"), None);
    }

    #[test]
    fn given_base_url_with_trailing_slash_when_request_url_then_joined_and_encoded() {
        let client = WebdavClient::new(WebdavClientConfig::new(
            "http://example.test/dav/",
            "user",
            "secret",
        ))
        .expect("构造客户端");

        assert_eq!(
            client.request_url("/tmp/a b/中文#?.bin").expect("路径拼接成功").as_str(),
            "http://example.test/dav/tmp/a%20b/%E4%B8%AD%E6%96%87%23%3F.bin"
        );
        assert_eq!(
            client.request_url("/").expect("根路径拼接成功").as_str(),
            "http://example.test/dav"
        );
        assert!(client.request_url("/a/../b").is_err());
        assert!(client.request_url("/a/./b").is_err());
    }

    #[test]
    fn given_invalid_base_urls_when_built_then_config_error() {
        for raw in [
            "ftp://example.test/dav",
            "http://user:pass@example.test/dav",
            "http://example.test/dav?x=1",
            "http://example.test/dav#frag",
            "not a url",
        ] {
            let err = WebdavClient::new(WebdavClientConfig::new(raw, "user", "secret"))
                .expect_err("非法基础 URL 应拒绝");
            assert!(matches!(err, WebdavError::Config { .. }), "实际错误：{err}");
        }
    }

    #[test]
    fn given_config_debug_when_printed_then_password_redacted() {
        let config =
            WebdavClientConfig::new("http://example.test/dav", "user", "super-secret-password");
        let debug = format!("{config:?}");

        assert!(!debug.contains("super-secret-password"), "实际：{debug}");
        assert!(debug.contains("<redacted>"), "实际：{debug}");
    }
}
