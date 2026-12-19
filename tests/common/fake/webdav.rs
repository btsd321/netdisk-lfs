//! 本地假 WebDAV 服务（基于 axum，绑定 `127.0.0.1:0`）。
//!
//! 支持 `HEAD` / `PUT` / `GET`（含 Range）/ `MKCOL` / `MOVE` / `DELETE`、Basic Auth、
//! 可检查的远端文件/目录/请求记录，以及按操作注入的故障（状态码、响应丢失、慢响应、
//! 忽略 Range、截断响应体、部分 PUT）。
//!
//! 这是独立的测试替身，不依赖具体存储实现；默认用例只连本机回环，不访问外网。

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE, WWW_AUTHENTICATE,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use http_body_util::{BodyExt, Full};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// 假 WebDAV 服务记录的一次请求。
#[derive(Debug, Clone)]
pub struct WebdavRequest {
    /// HTTP 方法（如 `PUT`）。
    pub method: String,
    /// 百分号解码并规范化后的请求路径。
    pub path: String,
    /// 原始请求目标（含查询串，按客户端发送的原样）。
    pub target: String,
    /// 请求头。
    pub headers: HeaderMap,
    /// 请求体字节数（不保留正文，避免大对象占内存）。
    pub body_len: usize,
}

/// 故障注入匹配的操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebdavOp {
    /// `HEAD`。
    Head,
    /// `GET`。
    Get,
    /// `PUT`。
    Put,
    /// `MKCOL`。
    Mkcol,
    /// `MOVE`。
    Move,
    /// `DELETE`。
    Delete,
    /// 任意请求。
    Any,
}

impl WebdavOp {
    /// 判断故障规则是否匹配实际请求方法；`Any` 匹配所有方法。
    fn matches(self, operation: Self) -> bool {
        self == Self::Any || self == operation
    }

    /// 把 HTTP 方法名映射为故障注入匹配用的操作；未知方法返回 `Any`（只匹配 `Any` 规则）。
    fn from_method(method: &str) -> Self {
        match method {
            "HEAD" => Self::Head,
            "GET" => Self::Get,
            "PUT" => Self::Put,
            "MKCOL" => Self::Mkcol,
            "MOVE" => Self::Move,
            "DELETE" => Self::Delete,
            _ => Self::Any,
        }
    }
}

/// 可注入的一次性故障/异常行为。
///
/// 只适用于特定方法的故障（`IgnoreRange`、`TruncateBody`、`PartialPut`）注入到不匹配的
/// 请求上时，服务返回 500 诊断响应，而不是静默忽略。
#[derive(Debug, Clone)]
pub enum WebdavFault {
    /// 直接返回指定状态码，不执行操作、不改变状态。
    Status(StatusCode),
    /// 先正常执行请求，再中断连接不返回响应（模拟服务端已执行但响应丢失）。
    ///
    /// 实现上是在请求处理任务里 panic，由 hyper 关闭连接；测试日志会出现一条 panic
    /// 信息，但测试本身继续运行。
    LoseResponse,
    /// `GET` 忽略 `Range`，返回 200 全量内容。
    IgnoreRange,
    /// 延迟后再正常处理。
    Slow(Duration),
    /// `GET` 仍声明完整的 `Content-Length`，但正文只发送前 N 字节就结束（模拟传输中断）。
    TruncateBody(usize),
    /// `PUT` 只保存请求体前 N 字节并返回 500（模拟写出部分内容后失败）。
    PartialPut(usize),
}

#[derive(Debug, Clone)]
struct FaultRule {
    operation: WebdavOp,
    skip: usize,
    remaining: usize,
    fault: WebdavFault,
}

#[derive(Debug, Default)]
struct ServerState {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    directories: Mutex<BTreeSet<String>>,
    requests: Mutex<Vec<WebdavRequest>>,
    auth: Mutex<Option<String>>,
    auth_failure_status: Mutex<Option<StatusCode>>,
    faults: Mutex<Vec<FaultRule>>,
}

impl ServerState {
    /// 创建含根目录 `/` 的服务状态。
    fn new() -> Self {
        let state = Self::default();
        state.directories.lock().expect("锁假 WebDAV 目录").insert("/".to_owned());
        state
    }

    /// 追加一条故障规则：跳过 `skip` 次匹配请求后，连续 `remaining` 次命中 `fault`。
    fn push_rule(&self, operation: WebdavOp, skip: usize, remaining: usize, fault: WebdavFault) {
        self.faults.lock().expect("锁假 WebDAV 故障").push(FaultRule {
            operation,
            skip,
            remaining,
            fault,
        });
    }

    /// 取出下一条匹配 `operation` 的故障并推进计数；没有可用规则时返回 `None`。
    fn take_fault(&self, operation: WebdavOp) -> Option<WebdavFault> {
        let mut rules = self.faults.lock().expect("锁假 WebDAV 故障");
        let mut index = 0;
        while index < rules.len() {
            let rule = &mut rules[index];
            if !rule.operation.matches(operation) {
                index += 1;
                continue;
            }
            if rule.skip > 0 {
                rule.skip -= 1;
                index += 1;
                continue;
            }
            if rule.remaining == 0 {
                rules.remove(index);
                continue;
            }
            let fault = rule.fault.clone();
            rule.remaining = rule.remaining.saturating_sub(1);
            if rule.remaining == 0 {
                rules.remove(index);
            }
            return Some(fault);
        }
        None
    }
}

/// 运行在后台的假 WebDAV 服务句柄；Drop 时停止服务。
pub struct FakeWebdav {
    state: Arc<ServerState>,
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl FakeWebdav {
    /// 在 `127.0.0.1:0` 启动服务并返回句柄。
    pub async fn start() -> Self {
        let state = Arc::new(ServerState::new());
        let app = Router::new().fallback(handle).with_state(Arc::clone(&state));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定假 WebDAV 端口");
        let addr = listener.local_addr().expect("读取假 WebDAV 地址");
        let task = tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                eprintln!("假 WebDAV 服务结束：{err}");
            }
        });
        Self { state, addr, task }
    }

    /// 监听地址。
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// 基础 URL（`http://127.0.0.1:<port>`，不带尾部斜杠）。
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// 拼出指向本服务的完整 URL；`path` 是解码后的路径，按 URL path 规则百分号编码
    /// （保留 `/`）。
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url(), percent_encode_path(path))
    }

    /// 要求请求带指定 Basic Auth 凭据；缺失/不匹配时返回 401（可被
    /// [`set_auth_failure_status`](Self::set_auth_failure_status) 改成 403）。
    pub fn require_auth(&self, username: &str, password: &str) {
        let expected = format!("Basic {}", BASE64.encode(format!("{username}:{password}")));
        *self.state.auth.lock().expect("锁假 WebDAV 鉴权配置") = Some(expected);
    }

    /// 取消 Basic Auth 要求。
    pub fn clear_auth(&self) {
        *self.state.auth.lock().expect("锁假 WebDAV 鉴权配置") = None;
    }

    /// 设置鉴权失败时返回的状态码（默认 401；可设 403 以区分权限不足）。
    pub fn set_auth_failure_status(&self, status: StatusCode) {
        *self.state.auth_failure_status.lock().expect("锁假 WebDAV 鉴权失败状态") = Some(status);
    }

    /// 当前远端文件快照（按路径排序）。
    pub fn files(&self) -> BTreeMap<String, Vec<u8>> {
        self.state.files.lock().expect("锁假 WebDAV 文件").clone()
    }

    /// 读取某个远端文件的内容；`path` 是解码后的路径。
    pub fn file(&self, path: &str) -> Option<Vec<u8>> {
        let path = normalize_decoded_path(path);
        self.state.files.lock().expect("锁假 WebDAV 文件").get(&path).cloned()
    }

    /// 当前远端目录快照（含根目录 `/`，按路径排序）。
    pub fn directories(&self) -> BTreeSet<String> {
        self.state.directories.lock().expect("锁假 WebDAV 目录").clone()
    }

    /// 请求记录快照（按到达顺序）。
    pub fn requests(&self) -> Vec<WebdavRequest> {
        self.state.requests.lock().expect("锁假 WebDAV 请求记录").clone()
    }

    /// 清空请求记录。
    pub fn clear_requests(&self) {
        self.state.requests.lock().expect("锁假 WebDAV 请求记录").clear();
    }

    /// 直接摆放一个远端文件（解码后的路径），并按需创建父目录。
    ///
    /// 不记录请求、不触发故障，用于模拟「远端已有对象」。
    pub fn seed_file(&self, path: &str, contents: impl Into<Vec<u8>>) {
        let path = normalize_decoded_path(path);
        {
            let mut directories = self.state.directories.lock().expect("锁假 WebDAV 目录");
            if let Some(parent) = parent_path(&path) {
                ensure_dir_tree(&mut directories, &parent);
            }
        }
        self.state.files.lock().expect("锁假 WebDAV 文件").insert(path, contents.into());
    }

    /// 直接创建目录（含所有祖先，解码后的路径）。
    pub fn seed_dir(&self, path: &str) {
        let path = normalize_decoded_path(path);
        let mut directories = self.state.directories.lock().expect("锁假 WebDAV 目录");
        ensure_dir_tree(&mut directories, &path);
    }

    /// 让 `operation` 的下一次请求注入 `fault`。
    pub fn inject_next(&self, operation: WebdavOp, fault: WebdavFault) {
        self.state.push_rule(operation, 0, 1, fault);
    }

    /// 让 `operation` 的第 `nth` 次请求（从 1 开始）注入 `fault`。
    pub fn inject_nth(&self, operation: WebdavOp, nth: usize, fault: WebdavFault) {
        assert!(nth > 0, "inject_nth 的 nth 必须从 1 开始");
        self.state.push_rule(operation, nth - 1, 1, fault);
    }

    /// 让 `operation` 的每次请求都注入 `fault`。
    pub fn inject_always(&self, operation: WebdavOp, fault: WebdavFault) {
        self.state.push_rule(operation, 0, usize::MAX, fault);
    }
}

impl Drop for FakeWebdav {
    /// 停掉后台服务任务。
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 一次请求的故障执行选项。
#[derive(Debug, Default)]
struct ExecOptions {
    ignore_range: bool,
    truncate_body: Option<usize>,
    partial_put: Option<usize>,
}

/// 处理一次 HTTP 请求：记录请求、鉴权、取出故障并分发到具体方法。
async fn handle(State(state): State<Arc<ServerState>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes.to_vec(),
        Err(_) => return empty_response(StatusCode::BAD_REQUEST),
    };
    let method = parts.method.clone();
    let target = parts.uri.to_string();
    let path = decode_request_path(parts.uri.path());
    state.requests.lock().expect("锁假 WebDAV 请求记录").push(WebdavRequest {
        method: method.as_str().to_owned(),
        path: path.clone(),
        target,
        headers: parts.headers.clone(),
        body_len: body.len(),
    });

    if let Some(expected) = state.auth.lock().expect("锁假 WebDAV 鉴权配置").clone() {
        let actual = parts.headers.get(AUTHORIZATION).and_then(|value| value.to_str().ok());
        if actual != Some(expected.as_str()) {
            let status = state
                .auth_failure_status
                .lock()
                .expect("锁假 WebDAV 鉴权失败状态")
                .unwrap_or(StatusCode::UNAUTHORIZED);
            let mut response = empty_response(status);
            if status == StatusCode::UNAUTHORIZED {
                response.headers_mut().insert(
                    WWW_AUTHENTICATE,
                    HeaderValue::from_static("Basic realm=\"fake-webdav\""),
                );
            }
            return response;
        }
    }

    let operation = WebdavOp::from_method(method.as_str());
    let mut options = ExecOptions::default();
    let mut lose_response = false;
    match state.take_fault(operation) {
        None => {},
        Some(WebdavFault::Status(status)) => return empty_response(status),
        Some(WebdavFault::Slow(delay)) => tokio::time::sleep(delay).await,
        Some(WebdavFault::LoseResponse) => lose_response = true,
        Some(WebdavFault::IgnoreRange) if operation == WebdavOp::Get => {
            options.ignore_range = true;
        },
        Some(WebdavFault::TruncateBody(bytes)) if operation == WebdavOp::Get => {
            options.truncate_body = Some(bytes);
        },
        Some(WebdavFault::PartialPut(bytes)) if operation == WebdavOp::Put => {
            options.partial_put = Some(bytes);
        },
        Some(other) => return unsupported_fault_response(&other, operation),
    }

    let mut response = execute(&state, &method, &path, &parts.headers, body, &options);
    if lose_response {
        panic!("FakeWebdav 注入响应丢失：{method} {path}");
    }
    if let Some(bytes) = options.truncate_body {
        response = truncate_body(response, bytes).await;
    }
    response
}

/// 按 HTTP 方法分发到对应 handler；未知方法返回 405。
fn execute(
    state: &ServerState,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: Vec<u8>,
    options: &ExecOptions,
) -> Response {
    match method.as_str() {
        "HEAD" => handle_head(state, path),
        "GET" => handle_get(state, path, headers, options),
        "PUT" => handle_put(state, path, body, options),
        "MKCOL" => handle_mkcol(state, path),
        "MOVE" => handle_move(state, path, headers),
        "DELETE" => handle_delete(state, path),
        _ => empty_response(StatusCode::METHOD_NOT_ALLOWED),
    }
}

/// 处理 HEAD：存在文件返回长度，目录返回 0，不存在 404。
fn handle_head(state: &ServerState, path: &str) -> Response {
    let directories = state.directories.lock().expect("锁假 WebDAV 目录");
    let files = state.files.lock().expect("锁假 WebDAV 文件");
    if let Some(bytes) = files.get(path) {
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_LENGTH, bytes.len().to_string())
            .body(Body::empty())
            .expect("构造 HEAD 响应");
    }
    if directories.contains(path) {
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_LENGTH, "0")
            .body(Body::empty())
            .expect("构造 HEAD 目录响应");
    }
    empty_response(StatusCode::NOT_FOUND)
}

/// 处理 GET：支持单个 Range、越界 416 与 `IgnoreRange` 选项。
fn handle_get(
    state: &ServerState,
    path: &str,
    headers: &HeaderMap,
    options: &ExecOptions,
) -> Response {
    let Some(bytes) = state.files.lock().expect("锁假 WebDAV 文件").get(path).cloned() else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let total = bytes.len();
    let range = if options.ignore_range {
        None
    } else {
        headers.get(RANGE).and_then(|value| value.to_str().ok())
    };
    let (status, payload, content_range) = match range.and_then(|value| parse_range(value, total)) {
        Some(RangeResult::Unsatisfiable) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(CONTENT_RANGE, format!("bytes */{total}"))
                .body(Body::empty())
                .expect("构造 416 响应");
        },
        Some(RangeResult::Partial { start, end }) => {
            let payload = bytes[start..=end].to_vec();
            (StatusCode::PARTIAL_CONTENT, payload, Some(format!("bytes {start}-{end}/{total}")))
        },
        None => (StatusCode::OK, bytes, None),
    };
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_LENGTH, payload.len().to_string())
        .header(CONTENT_TYPE, "application/octet-stream");
    if let Some(content_range) = content_range {
        builder = builder.header(CONTENT_RANGE, content_range);
    }
    builder.body(Body::from(payload)).expect("构造 GET 响应")
}

/// 处理 PUT：要求目标父目录存在且目标不是目录；`PartialPut` 只保存前缀并回 500。
fn handle_put(state: &ServerState, path: &str, body: Vec<u8>, options: &ExecOptions) -> Response {
    let directories = state.directories.lock().expect("锁假 WebDAV 目录");
    if directories.contains(path) {
        return empty_response(StatusCode::METHOD_NOT_ALLOWED);
    }
    let parent_ok = parent_path(path).is_some_and(|parent| directories.contains(&parent));
    if !parent_ok {
        return empty_response(StatusCode::CONFLICT);
    }
    let mut files = state.files.lock().expect("锁假 WebDAV 文件");
    if let Some(bytes) = options.partial_put {
        let kept = bytes.min(body.len());
        files.insert(path.to_owned(), body[..kept].to_vec());
        return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let existed = files.insert(path.to_owned(), body).is_some();
    drop(files);
    empty_response(if existed { StatusCode::NO_CONTENT } else { StatusCode::CREATED })
}

/// 处理 MKCOL：单级创建集合，已存在返回 405，父目录不存在返回 409。
fn handle_mkcol(state: &ServerState, path: &str) -> Response {
    let mut directories = state.directories.lock().expect("锁假 WebDAV 目录");
    let files = state.files.lock().expect("锁假 WebDAV 文件");
    if directories.contains(path) || files.contains_key(path) {
        return empty_response(StatusCode::METHOD_NOT_ALLOWED);
    }
    let parent_ok = parent_path(path).is_some_and(|parent| directories.contains(&parent));
    if !parent_ok {
        return empty_response(StatusCode::CONFLICT);
    }
    directories.insert(path.to_owned());
    empty_response(StatusCode::CREATED)
}

/// 处理 MOVE：解析 Destination/Overwrite，处理目标文件或目录冲突并保持两张表一致。
fn handle_move(state: &ServerState, path: &str, headers: &HeaderMap) -> Response {
    let Some(destination) =
        headers.get("destination").and_then(|value| value.to_str().ok()).map(destination_path)
    else {
        return empty_response(StatusCode::BAD_REQUEST);
    };
    let overwrite = headers
        .get("overwrite")
        .and_then(|value| value.to_str().ok())
        .is_none_or(|value| !value.eq_ignore_ascii_case("F"));

    let mut directories = state.directories.lock().expect("锁假 WebDAV 目录");
    let parent_ok = parent_path(&destination).is_some_and(|parent| directories.contains(&parent));
    if !parent_ok {
        return empty_response(StatusCode::CONFLICT);
    }
    let mut files = state.files.lock().expect("锁假 WebDAV 文件");
    let Some(contents) = files.get(path).cloned() else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    if path == destination {
        return empty_response(if overwrite {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::PRECONDITION_FAILED
        });
    }
    let destination_is_dir = directories.contains(&destination);
    let destination_is_file = files.contains_key(&destination);
    let existed = destination_is_dir || destination_is_file;
    if existed {
        if !overwrite {
            return empty_response(StatusCode::PRECONDITION_FAILED);
        }
        if destination_is_dir {
            let prefix = format!("{destination}/");
            files.retain(|candidate, _| !candidate.starts_with(&prefix));
            directories
                .retain(|candidate| candidate != &destination && !candidate.starts_with(&prefix));
        } else {
            files.remove(&destination);
        }
    }
    files.remove(path);
    files.insert(destination, contents);
    empty_response(if existed { StatusCode::NO_CONTENT } else { StatusCode::CREATED })
}

/// 处理 DELETE：删除文件或集合（递归清理子项）；不存在返回 404。
fn handle_delete(state: &ServerState, path: &str) -> Response {
    let mut directories = state.directories.lock().expect("锁假 WebDAV 目录");
    let mut files = state.files.lock().expect("锁假 WebDAV 文件");
    if files.remove(path).is_some() {
        return empty_response(StatusCode::NO_CONTENT);
    }
    if path != "/" && directories.remove(path) {
        let prefix = format!("{path}/");
        files.retain(|candidate, _| !candidate.starts_with(&prefix));
        directories.retain(|candidate| !candidate.starts_with(&prefix));
        return empty_response(StatusCode::NO_CONTENT);
    }
    empty_response(StatusCode::NOT_FOUND)
}

/// 把响应正文截到前 `bytes` 字节但保留原 `Content-Length`，模拟传输中断。
async fn truncate_body(response: Response, bytes: usize) -> Response {
    let (parts, body) = response.into_parts();
    let Ok(body) = axum::body::to_bytes(body, usize::MAX).await else {
        return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    };
    if bytes >= body.len() {
        return Response::from_parts(parts, Body::from(body));
    }
    // 保留响应头里的完整 Content-Length，只把正文帧截短；帧后再挂一个短暂
    // Pending 的「trailer」future，迫使 hyper 先把前缀刷出去，再在正文提前结束时
    // 关闭连接，客户端看到的就是「传输中断 + 残缺正文」。
    let payload = Full::new(body)
        .map_frame(move |frame| frame.map_data(|data| data.slice(..bytes.min(data.len()))))
        .with_trailers(async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            None::<Result<HeaderMap, std::convert::Infallible>>
        });
    Response::from_parts(parts, Body::new(payload))
}

/// 构造无正文响应。
fn empty_response(status: StatusCode) -> Response {
    Response::builder().status(status).body(Body::empty()).expect("构造空响应")
}

/// 单个 Range 头的解析结果。
enum RangeResult {
    /// 合法闭区间 `bytes=start-end`。
    Partial { start: usize, end: usize },
    /// 起点越界或后缀为 0。
    Unsatisfiable,
}

/// 解析单个 `bytes=` Range；非法或多区间返回 `None`（按无 Range 处理），越界返回
/// [`RangeResult::Unsatisfiable`]。
fn parse_range(header: &str, total: usize) -> Option<RangeResult> {
    let spec = header.strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_raw, end_raw) = first.split_once('-')?;
    if start_raw.is_empty() {
        let suffix: usize = end_raw.parse().ok()?;
        if suffix == 0 || total == 0 {
            return Some(RangeResult::Unsatisfiable);
        }
        let start = total.saturating_sub(suffix);
        return Some(RangeResult::Partial { start, end: total - 1 });
    }
    let start: usize = start_raw.parse().ok()?;
    if start >= total {
        return Some(RangeResult::Unsatisfiable);
    }
    let end =
        if end_raw.is_empty() { total - 1 } else { end_raw.parse::<usize>().ok()?.min(total - 1) };
    if end < start {
        return Some(RangeResult::Unsatisfiable);
    }
    Some(RangeResult::Partial { start, end })
}

/// 把解码后的路径按 URL path 规则百分号编码：保留 `/` 与 unreserved 字符，其余字节
/// 逐字节编码为大写 `%XX`。
fn percent_encode_path(path: &str) -> String {
    let normalized = normalize_decoded_path(path);
    let mut encoded = String::with_capacity(normalized.len());
    for byte in normalized.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                encoded.push(char::from(byte));
            },
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// 故障与请求方法不匹配时返回 500 诊断响应，避免测试注入被静默吞掉。
fn unsupported_fault_response(fault: &WebdavFault, operation: WebdavOp) -> Response {
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(format!("FakeWebdav 故障 {fault:?} 不适用于 {operation:?}")))
        .expect("构造故障诊断响应")
}

/// 解码并规范化请求 URI 路径。
fn decode_request_path(raw: &str) -> String {
    normalize_decoded_path(&percent_decode(raw))
}

/// 规范化解码后的路径：确保 `/` 开头并去掉多余尾部 `/`（根路径保持 `/`）。
fn normalize_decoded_path(path: &str) -> String {
    let mut normalized = if path.is_empty() {
        "/".to_owned()
    } else if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    normalized
}

/// 从 `Destination` 头（绝对 URL 或路径）提取解码后的路径，忽略查询串与片段。
fn destination_path(value: &str) -> String {
    let path = match value.split_once("://") {
        Some((_, rest)) => match rest.find('/') {
            Some(index) => &rest[index..],
            None => "/",
        },
        None => value,
    };
    let path = path.split(['?', '#']).next().unwrap_or(path);
    decode_request_path(path)
}

/// 返回路径的父目录；根路径或无法拆分时返回 `None`。
fn parent_path(path: &str) -> Option<String> {
    if path == "/" {
        return None;
    }
    match path.rsplit_once('/') {
        Some(("", _)) => Some("/".to_owned()),
        Some((parent, _)) if !parent.is_empty() => Some(parent.to_owned()),
        _ => None,
    }
}

/// 把 `path` 及其所有祖先目录加入集合。
fn ensure_dir_tree(directories: &mut BTreeSet<String>, path: &str) {
    let mut current = normalize_decoded_path(path);
    loop {
        directories.insert(current.clone());
        if current == "/" {
            break;
        }
        current = parent_path(&current).unwrap_or_else(|| "/".to_owned());
    }
}

/// 把 `%XX` 转义解码为 UTF-8 字符串；非法转义按原样保留。
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            output.push((high << 4) | low);
            index += 3;
            continue;
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// 单个十六进制字符转数值。
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
