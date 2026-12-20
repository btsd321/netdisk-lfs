//! WebDAV 客户端本地回环 HTTP 测试，位于 `tests/unit` 并随 `unit` target 运行。
//!
//! 所有服务端都是 127.0.0.1 上的 axum 假服务，默认测试不访问外网。覆盖：HEAD、PUT
//! 流式上传与 `Content-Length`、GET 的 206 续传/200 回退/416、MOVE 的绝对
//! `Destination` 与 412、MKCOL/DELETE、鉴权头、路径百分号编码以及重试开关。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_LENGTH, CONTENT_RANGE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use netdisk_lfs::webdav::{
    GetOutcome, Overwrite, RetryPolicy, WebdavClient, WebdavClientConfig, WebdavError,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const USERNAME: &str = "lfs-user";
const PASSWORD: &str = "correct horse battery staple:?";

/// 防止同进程并发构造的临时目录互相碰撞。
static TEMP_SEQ: AtomicU32 = AtomicU32::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("netdisk-lfs-webdav-{prefix}-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&path).expect("创建临时目录");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.path) {
            eprintln!("清理临时目录 {} 失败：{err}", self.path.display());
        }
    }
}

#[derive(Clone)]
struct Recorded {
    method: String,
    target: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

struct FakeState {
    seen: Mutex<Vec<Recorded>>,
    responder: Box<dyn Fn(&Recorded) -> Response + Send + Sync>,
}

async fn handle(State(state): State<Arc<FakeState>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes.to_vec(),
        Err(_) => return status_response(StatusCode::BAD_REQUEST),
    };
    let recorded = Recorded {
        method: parts.method.as_str().to_owned(),
        target: parts.uri.to_string(),
        headers: parts.headers,
        body,
    };
    state.seen.lock().expect("记录请求失败").push(recorded.clone());
    (state.responder)(&recorded)
}

struct FakeServer {
    addr: SocketAddr,
    state: Arc<FakeState>,
    handle: JoinHandle<()>,
}

impl FakeServer {
    async fn start(responder: impl Fn(&Recorded) -> Response + Send + Sync + 'static) -> Self {
        let state =
            Arc::new(FakeState { seen: Mutex::new(Vec::new()), responder: Box::new(responder) });
        let app = Router::new().fallback(handle).with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口");
        let addr = listener.local_addr().expect("读取本地地址");
        let handle = tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                eprintln!("fake WebDAV 服务结束：{err}");
            }
        });
        Self { addr, state, handle }
    }

    fn requests(&self) -> Vec<Recorded> {
        self.state.seen.lock().expect("读取请求记录").clone()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// 最小原始 TCP 假服务：用于精确制造「声明了长度但响应体中途断开」的故障。
struct RawServer {
    addr: SocketAddr,
    handle: JoinHandle<()>,
}

impl RawServer {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(usize, &str) -> Option<Vec<u8>> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口");
        let addr = listener.local_addr().expect("读取本地地址");
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            let mut attempt = 0usize;
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                attempt += 1;
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let request = read_request_head(&mut stream).await;
                    if let Some(response) = handler(attempt, &request) {
                        let _ = stream.write_all(&response).await;
                        let _ = stream.flush().await;
                    }
                });
            }
        });
        Self { addr, handle }
    }
}

impl Drop for RawServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn read_request_head(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            },
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

fn status_response(status: StatusCode) -> Response {
    Response::builder().status(status).body(Body::empty()).expect("构造响应")
}

fn bytes_response(status: StatusCode, content_type: &str, body: Vec<u8>) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_LENGTH, body.len().to_string())
        .header("content-type", content_type)
        .body(Body::from(body))
        .expect("构造响应")
}

fn range_response(content_range: &str, body: Vec<u8>) -> Response {
    Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(CONTENT_LENGTH, body.len().to_string())
        .header(CONTENT_RANGE, content_range)
        .body(Body::from(body))
        .expect("构造 206 响应")
}

fn client_with_addr(addr: SocketAddr, base_path: &str, retry: RetryPolicy) -> WebdavClient {
    let config = WebdavClientConfig::new(format!("http://{addr}{base_path}"), USERNAME, PASSWORD)
        .with_retry(retry);
    WebdavClient::new(config).expect("构造 WebdavClient")
}

fn client_with(server: &FakeServer, base_path: &str, retry: RetryPolicy) -> WebdavClient {
    client_with_addr(server.addr, base_path, retry)
}

fn client_for(server: &FakeServer, base_path: &str) -> WebdavClient {
    client_with(server, base_path, RetryPolicy::none())
}

fn assert_basic_auth(recorded: &Recorded) {
    let expected = format!("Basic {}", BASE64.encode(format!("{USERNAME}:{PASSWORD}")));
    assert_eq!(
        recorded.headers.get("authorization").and_then(|value| value.to_str().ok()),
        Some(expected.as_str())
    );
}

fn header<'a>(recorded: &'a Recorded, name: &str) -> Option<&'a str> {
    recorded.headers.get(name).and_then(|value| value.to_str().ok())
}

#[tokio::test]
async fn given_dav_base_when_head_then_encodes_path_and_sends_basic_auth() {
    let server = FakeServer::start(|_| {
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_LENGTH, "1234")
            .body(Body::empty())
            .expect("构造 HEAD 响应")
    })
    .await;
    let client = client_for(&server, "/dav/");

    let size = client.head("/tmp/a b/中文#?.bin").await.expect("HEAD 成功");

    assert_eq!(size, Some(1234));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "HEAD");
    assert_eq!(requests[0].target, "/dav/tmp/a%20b/%E4%B8%AD%E6%96%87%23%3F.bin");
    assert_basic_auth(&requests[0]);
}

#[tokio::test]
async fn given_missing_object_when_head_then_returns_none() {
    let server = FakeServer::start(|_| status_response(StatusCode::NOT_FOUND)).await;
    let client = client_for(&server, "/dav");

    let size = client.head("/objects/missing").await.expect("HEAD 404 应折成 None");

    assert_eq!(size, None);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn given_local_file_when_put_file_then_streams_with_content_length() {
    let server = FakeServer::start(|_| status_response(StatusCode::CREATED)).await;
    let temp = TempDir::new("put");
    let source = temp.path().join("object.bin");
    let data: Vec<u8> = (0..(256 * 1024)).map(|index| (index % 251) as u8).collect();
    tokio::fs::write(&source, &data).await.expect("写测试文件");
    let client = client_for(&server, "/dav");

    client.put_file("/objects/aa/bb/oid", &source).await.expect("PUT 成功");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "PUT");
    assert_eq!(requests[0].target, "/dav/objects/aa/bb/oid");
    let expected_len = data.len().to_string();
    assert_eq!(header(&requests[0], "content-length"), Some(expected_len.as_str()));
    assert_eq!(header(&requests[0], "transfer-encoding"), None);
    assert_eq!(requests[0].body, data);
    assert_basic_auth(&requests[0]);
}

#[tokio::test]
async fn given_partial_local_file_when_get_then_requests_range_and_appends() {
    let remote = b"0123456789abcdef".to_vec();
    let server = FakeServer::start({
        let remote = remote.clone();
        move |request| {
            if header(request, "range") != Some("bytes=5-") {
                return status_response(StatusCode::BAD_REQUEST);
            }
            range_response("bytes 5-15/16", remote[5..].to_vec())
        }
    })
    .await;
    let temp = TempDir::new("resume");
    let dest = temp.path().join("object.part");
    tokio::fs::write(&dest, &remote[..5]).await.expect("写残余内容");
    let client = client_for(&server, "/dav");

    let outcome =
        client.get_file("/objects/obj", &dest, Some(remote.len() as u64)).await.expect("GET 成功");

    assert_eq!(
        outcome,
        GetOutcome::Downloaded {
            bytes_written: 11,
            total_bytes: 16,
            remote_size: Some(16),
            resumed: true,
        }
    );
    let content = tokio::fs::read(&dest).await.expect("读取下载结果");
    assert_eq!(content, remote);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(header(&requests[0], "range"), Some("bytes=5-"));
}

#[tokio::test]
async fn given_server_ignores_range_when_get_then_truncates_and_rewrites() {
    let remote = b"0123456789".to_vec();
    let server = FakeServer::start({
        let remote = remote.clone();
        move |_| bytes_response(StatusCode::OK, "application/octet-stream", remote.clone())
    })
    .await;
    let temp = TempDir::new("fallback");
    let dest = temp.path().join("object.part");
    tokio::fs::write(&dest, b"xxxxxxxxxx").await.expect("写旧内容");
    let client = client_for(&server, "/dav");

    let outcome = client.get_file("/objects/obj", &dest, None).await.expect("GET 成功");

    assert_eq!(
        outcome,
        GetOutcome::Downloaded {
            bytes_written: 10,
            total_bytes: 10,
            remote_size: Some(10),
            resumed: false,
        }
    );
    let content = tokio::fs::read(&dest).await.expect("读取下载结果");
    assert_eq!(content, remote);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(header(&requests[0], "range"), Some("bytes=10-"));
}

#[tokio::test]
async fn given_complete_local_file_when_get_returns_416_then_reports_remote_size() {
    let server = FakeServer::start(|_| {
        Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(CONTENT_RANGE, "bytes */10")
            .body(Body::empty())
            .expect("构造 416 响应")
    })
    .await;
    let temp = TempDir::new("range416");
    let dest = temp.path().join("object.part");
    tokio::fs::write(&dest, b"0123456789").await.expect("写完整内容");
    let client = client_for(&server, "/dav");

    let outcome =
        client.get_file("/objects/obj", &dest, Some(10)).await.expect("416 应作为结局返回");

    assert_eq!(
        outcome,
        GetOutcome::RangeNotSatisfiable { requested_offset: 10, remote_size: Some(10) }
    );
    let content = tokio::fs::read(&dest).await.expect("读取下载结果");
    assert_eq!(content, b"0123456789".to_vec());
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(header(&requests[0], "range"), Some("bytes=10-"));
}

#[tokio::test]
async fn given_wrong_content_range_start_when_get_then_fails_without_modifying_dest() {
    let server = FakeServer::start(|_| range_response("bytes 0-4/10", b"01234".to_vec())).await;
    let temp = TempDir::new("bad-range");
    let dest = temp.path().join("object.part");
    tokio::fs::write(&dest, b"01234").await.expect("写残余内容");
    let client = client_for(&server, "/dav");

    let err = client
        .get_file("/objects/obj", &dest, Some(10))
        .await
        .expect_err("Content-Range 起点不符应报错");

    assert!(matches!(err, WebdavError::Unexpected { .. }), "实际错误：{err}");
    assert!(!err.is_retryable());
    let content = tokio::fs::read(&dest).await.expect("读取下载结果");
    assert_eq!(content, b"01234".to_vec());
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn given_content_range_end_not_below_total_when_get_then_unexpected() {
    let server = FakeServer::start(|_| range_response("bytes 5-10/10", b"567890".to_vec())).await;
    let temp = TempDir::new("bad-range-end");
    let dest = temp.path().join("object.part");
    tokio::fs::write(&dest, b"01234").await.expect("写残余内容");
    let client = client_for(&server, "/dav");

    let err = client
        .get_file("/objects/obj", &dest, Some(10))
        .await
        .expect_err("end 不小于 total 应报错");

    assert!(matches!(err, WebdavError::Unexpected { .. }), "实际错误：{err}");
    assert!(!err.is_retryable());
    let content = tokio::fs::read(&dest).await.expect("读取下载结果");
    assert_eq!(content, b"01234".to_vec());
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn given_206_body_shorter_than_content_range_when_get_then_incomplete_and_resumable() {
    let server = FakeServer::start(|_| range_response("bytes 5-9/10", b"5678".to_vec())).await;
    let temp = TempDir::new("short-range-body");
    let dest = temp.path().join("object.part");
    tokio::fs::write(&dest, b"01234").await.expect("写残余内容");
    let client = client_for(&server, "/dav");

    let err = client
        .get_file("/objects/obj", &dest, Some(10))
        .await
        .expect_err("响应体短于 Content-Range 应报错");

    assert!(matches!(err, WebdavError::Incomplete { .. }), "实际错误：{err}");
    assert!(!err.is_retryable());
    assert!(err.is_resumable());
    assert_eq!(server.requests().len(), 1);
    let content = tokio::fs::read(&dest).await.expect("读取下载结果");
    assert_eq!(content, b"012345678".to_vec(), "短 206 必须保留已落盘的前缀供续传");
}

#[tokio::test]
async fn given_short_206_with_remote_size_mismatch_when_get_then_unexpected() {
    let server = FakeServer::start(|_| range_response("bytes 5-9/10", b"5678".to_vec())).await;
    let temp = TempDir::new("short-range-remote-mismatch");
    let dest = temp.path().join("object.part");
    tokio::fs::write(&dest, b"01234").await.expect("写残余内容");
    let client = client_for(&server, "/dav");

    let err = client
        .get_file("/objects/obj", &dest, Some(11))
        .await
        .expect_err("远端大小与期望不符时短 206 应报永久响应错误");

    assert!(matches!(err, WebdavError::Unexpected { .. }), "实际错误：{err}");
    assert!(!err.is_resumable());
}

#[tokio::test]
async fn given_move_when_target_exists_then_destination_absolute_and_412_not_retried() {
    let server = FakeServer::start(|request| match header(request, "overwrite") {
        Some("F") => status_response(StatusCode::PRECONDITION_FAILED),
        Some("T") => status_response(StatusCode::NO_CONTENT),
        _ => status_response(StatusCode::BAD_REQUEST),
    })
    .await;
    let client = client_with(&server, "/dav", RetryPolicy::new(3, Duration::from_millis(1), 2));

    let err = client
        .move_path("/tmp/src oid", "/objects/aa/中文.bin", Overwrite::FailIfExists)
        .await
        .expect_err("目标已存在应返回 412");
    assert!(matches!(err, WebdavError::PreconditionFailed { status: 412, .. }), "实际错误：{err}");
    assert!(err.is_precondition_failed());
    client
        .move_path("/tmp/src oid", "/objects/aa/中文.bin", Overwrite::Replace)
        .await
        .expect("覆盖移动成功");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "MOVE");
    assert_eq!(requests[0].target, "/dav/tmp/src%20oid");
    assert_eq!(header(&requests[0], "overwrite"), Some("F"));
    let expected_destination =
        format!("http://{}/dav/objects/aa/%E4%B8%AD%E6%96%87.bin", server.addr);
    assert_eq!(header(&requests[0], "destination"), Some(expected_destination.as_str()));
    assert_eq!(header(&requests[1], "overwrite"), Some("T"));
    assert_eq!(header(&requests[1], "destination"), Some(expected_destination.as_str()));
}

#[tokio::test]
async fn given_move_ambiguous_failure_when_retry_enabled_then_not_retried_or_reported_404() {
    let attempts = Arc::new(AtomicU32::new(0));
    let server = FakeServer::start({
        let attempts = attempts.clone();
        move |request| {
            if request.method == "MOVE" {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    status_response(StatusCode::SERVICE_UNAVAILABLE)
                } else {
                    status_response(StatusCode::NOT_FOUND)
                }
            } else {
                status_response(StatusCode::BAD_REQUEST)
            }
        }
    })
    .await;
    let client = client_with(&server, "/dav", RetryPolicy::new(3, Duration::from_millis(1), 2));

    let err = client
        .move_path("/tmp/obj", "/objects/obj", Overwrite::Replace)
        .await
        .expect_err("首次 503 应直接返回");

    assert!(matches!(err, WebdavError::RetryableStatus { status: 503, .. }), "实际错误：{err}");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn given_mkcol_and_delete_when_called_then_methods_and_targets_are_sent() {
    let server = FakeServer::start(|request| match request.method.as_str() {
        "MKCOL" => status_response(StatusCode::CREATED),
        "DELETE" if request.target.ends_with("/missing") => status_response(StatusCode::NOT_FOUND),
        "DELETE" => status_response(StatusCode::NO_CONTENT),
        _ => status_response(StatusCode::BAD_REQUEST),
    })
    .await;
    let client = client_for(&server, "/dav");

    client.mkcol("/objects/aa").await.expect("MKCOL 成功");
    client.delete("/objects/aa/oid").await.expect("DELETE 成功");
    client.delete("/objects/aa/missing").await.expect("DELETE 404 幂等");

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method, "MKCOL");
    assert_eq!(requests[0].target, "/dav/objects/aa");
    assert_eq!(requests[1].method, "DELETE");
    assert_eq!(requests[1].target, "/dav/objects/aa/oid");
    assert_eq!(requests[2].target, "/dav/objects/aa/missing");
}

#[tokio::test]
async fn given_delete_retry_hits_404_after_lost_response_then_returns_ok() {
    let attempts = Arc::new(AtomicU32::new(0));
    let server = FakeServer::start({
        let attempts = attempts.clone();
        move |_| {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt == 1 {
                status_response(StatusCode::SERVICE_UNAVAILABLE)
            } else {
                status_response(StatusCode::NOT_FOUND)
            }
        }
    })
    .await;
    let client = client_with(&server, "/dav", RetryPolicy::new(3, Duration::from_millis(1), 2));

    client.delete("/objects/obj").await.expect("首次已删、重试 404 应视为成功");

    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn given_retryable_status_when_retrying_then_succeeds_after_backoff() {
    let attempts = Arc::new(AtomicU32::new(0));
    let server = FakeServer::start({
        let attempts = attempts.clone();
        move |_| {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt < 3 {
                status_response(StatusCode::SERVICE_UNAVAILABLE)
            } else {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_LENGTH, "7")
                    .body(Body::empty())
                    .expect("构造 HEAD 响应")
            }
        }
    })
    .await;
    let client = client_with(&server, "/dav", RetryPolicy::new(3, Duration::from_millis(1), 2));

    let size = client.head("/objects/obj").await.expect("重试后成功");

    assert_eq!(size, Some(7));
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn given_retry_disabled_when_503_then_returns_after_single_attempt() {
    let server = FakeServer::start(|_| status_response(StatusCode::SERVICE_UNAVAILABLE)).await;
    let client = client_for(&server, "/dav");

    let err = client.head("/objects/obj").await.expect_err("503 应报错");

    assert!(err.is_retryable());
    assert_eq!(err.status_code(), Some(503));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn given_auth_or_missing_when_retry_enabled_then_not_retried() {
    let server = FakeServer::start(|request| {
        if request.target.ends_with("/auth") {
            status_response(StatusCode::UNAUTHORIZED)
        } else {
            status_response(StatusCode::NOT_FOUND)
        }
    })
    .await;
    let client = client_with(&server, "/dav", RetryPolicy::new(3, Duration::from_millis(1), 2));

    let err = client.mkcol("/auth").await.expect_err("401 应报错");
    assert!(err.is_auth());
    assert_eq!(err.status_code(), Some(401));
    let err = client.mkcol("/missing").await.expect_err("404 应报错");
    assert!(err.is_not_found());
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn given_mkcol_405_when_called_then_status_code_is_available_to_upper_layer() {
    let server = FakeServer::start(|_| status_response(StatusCode::METHOD_NOT_ALLOWED)).await;
    let client = client_for(&server, "/dav");

    let err = client.mkcol("/objects").await.expect_err("405 应返回错误");

    assert_eq!(err.status_code(), Some(405));
    assert!(!err.is_retryable());
}

#[tokio::test]
async fn given_connection_closed_when_request_sent_then_network_error_is_retryable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口");
    let addr = listener.local_addr().expect("读取本地地址");
    let attempts = Arc::new(AtomicU32::new(0));
    let accept_attempts = attempts.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            let attempts = accept_attempts.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer).await;
                attempts.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            });
        }
    });
    let config = WebdavClientConfig::new(format!("http://{addr}/dav"), USERNAME, PASSWORD)
        .with_retry(RetryPolicy::new(2, Duration::from_millis(1), 2));
    let client = WebdavClient::new(config).expect("构造 WebdavClient");

    let err = client.head("/objects/obj").await.expect_err("连接关闭应报错");

    handle.abort();
    assert!(
        matches!(err, WebdavError::Network { .. } | WebdavError::Timeout { .. }),
        "实际错误：{err}"
    );
    assert!(err.is_retryable());
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn given_server_never_responds_when_request_times_out_then_timeout_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口");
    let addr = listener.local_addr().expect("读取本地地址");
    let handle = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    let config = WebdavClientConfig::new(format!("http://{addr}/dav"), USERNAME, PASSWORD)
        .with_request_timeout(Duration::from_millis(50))
        .with_retry(RetryPolicy::none());
    let client = WebdavClient::new(config).expect("构造 WebdavClient");

    let err = client.head("/objects/obj").await.expect_err("超时应报错");

    handle.abort();
    assert!(matches!(err, WebdavError::Timeout { .. }), "实际错误：{err}");
    assert!(err.is_retryable());
}

#[tokio::test]
async fn given_partial_body_failure_when_retried_then_outcome_reports_call_net_stats() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let handler_requests = Arc::clone(&requests);
    let server = RawServer::start(move |attempt, request| {
        handler_requests.lock().expect("记录请求失败").push(request.to_owned());
        if attempt == 1 {
            Some(
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n01234".to_vec(),
            )
        } else {
            Some(
                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 5-9/10\r\nContent-Length: 5\r\nConnection: close\r\n\r\n56789"
                    .to_vec(),
            )
        }
    })
    .await;
    let temp = TempDir::new("retry-stats");
    let dest = temp.path().join("object.part");
    let client =
        client_with_addr(server.addr, "/dav", RetryPolicy::new(3, Duration::from_millis(1), 2));

    let outcome = client.get_file("/objects/obj", &dest, Some(10)).await.expect("重试后成功");

    assert_eq!(
        outcome,
        GetOutcome::Downloaded {
            bytes_written: 10,
            total_bytes: 10,
            remote_size: Some(10),
            resumed: false,
        }
    );
    let content = tokio::fs::read(&dest).await.expect("读取下载结果");
    assert_eq!(content, b"0123456789".to_vec());
    let requests = requests.lock().expect("读取请求记录");
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].to_ascii_lowercase().contains("range: bytes=5-"),
        "第二次请求应带 Range：{}",
        requests[1]
    );
}

#[tokio::test]
async fn given_416_after_partial_retry_when_get_then_requested_offset_is_call_start() {
    let server = RawServer::start(|attempt, _request| {
        if attempt == 1 {
            Some(
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n012".to_vec(),
            )
        } else {
            Some(
                b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            )
        }
    })
    .await;
    let temp = TempDir::new("retry-416");
    let dest = temp.path().join("object.part");
    let client =
        client_with_addr(server.addr, "/dav", RetryPolicy::new(3, Duration::from_millis(1), 2));

    let outcome =
        client.get_file("/objects/obj", &dest, Some(3)).await.expect("416 应作为结局返回");

    assert_eq!(
        outcome,
        GetOutcome::RangeNotSatisfiable { requested_offset: 0, remote_size: Some(3) }
    );
    let content = tokio::fs::read(&dest).await.expect("读取下载结果");
    assert_eq!(content, b"012".to_vec());
}
