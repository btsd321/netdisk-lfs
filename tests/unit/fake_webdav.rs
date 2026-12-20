//! `FakeWebdav` 冒烟测试：通过真实 TCP 访问假服务，覆盖方法语义、Range、Basic Auth
//! 与故障注入。

use std::net::SocketAddr;
use std::time::Duration;

use axum::http::StatusCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common::basic_header;
use crate::common::fake::webdav::{FakeWebdav, WebdavFault, WebdavOp};

/// 原始 HTTP 响应：状态码、小写化后的头部与正文。
struct RawResponse {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

/// 通过原始 TCP 发送一次 HTTP/1.1 请求并解析完整响应；`body` 非空时补
/// `Content-Length`，等待响应超时为 5 秒，连接/读取/超时失败会 panic。
async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> RawResponse {
    let mut stream = TcpStream::connect(addr).await.expect("连接假 WebDAV");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if !body.is_empty() {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.expect("写请求头");
    stream.write_all(body).await.expect("写请求体");
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut bytes))
        .await
        .expect("等待响应超时")
        .expect("读响应");
    parse_response(&bytes)
}

/// 解析原始 HTTP 响应；缺少头部结束标记或状态行无法解析时会 panic。
fn parse_response(bytes: &[u8]) -> RawResponse {
    let Some(split) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
        panic!("响应缺少头部结束标记：{:?}", String::from_utf8_lossy(bytes));
    };
    let headers = String::from_utf8_lossy(&bytes[..split]).into_owned();
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("解析状态行");
    RawResponse { status, headers: headers.to_ascii_lowercase(), body: bytes[split + 4..].to_vec() }
}

/// 覆盖 HEAD/PUT/GET/Range/416/路径解码/DELETE 与请求记录的基础 HTTP 语义。
#[tokio::test]
async fn given_webdav_files_when_head_put_get_range_delete_then_http_semantics_hold() {
    let server = FakeWebdav::start().await;
    server.seed_dir("/dav");
    assert_eq!(server.url("/dav/a b#?.bin"), format!("{}/dav/a%20b%23%3F.bin", server.base_url()));

    let missing = send(server.addr(), "HEAD", "/dav/missing.bin", &[], &[]).await;
    assert_eq!(missing.status, 404);

    let put = send(server.addr(), "PUT", "/dav/a.bin", &[], b"hello world").await;
    assert_eq!(put.status, 201);
    assert_eq!(server.file("/dav/a.bin"), Some(b"hello world".to_vec()));

    let head = send(server.addr(), "HEAD", "/dav/a.bin", &[], &[]).await;
    assert_eq!(head.status, 200);
    assert!(head.headers.contains("content-length: 11"), "响应头：{}", head.headers);

    let get = send(server.addr(), "GET", "/dav/a.bin", &[], &[]).await;
    assert_eq!(get.status, 200);
    assert_eq!(get.body, b"hello world");

    let ranged = send(server.addr(), "GET", "/dav/a.bin", &[("Range", "bytes=2-5")], &[]).await;
    assert_eq!(ranged.status, 206);
    assert!(ranged.headers.contains("content-range: bytes 2-5/11"), "响应头：{}", ranged.headers);
    assert_eq!(ranged.body, b"llo ");

    let unsatisfiable =
        send(server.addr(), "GET", "/dav/a.bin", &[("Range", "bytes=20-")], &[]).await;
    assert_eq!(unsatisfiable.status, 416);
    assert!(
        unsatisfiable.headers.contains("content-range: bytes */11"),
        "响应头：{}",
        unsatisfiable.headers
    );

    let encoded = send(server.addr(), "PUT", "/dav/a%20b.bin", &[], b"spaces").await;
    assert_eq!(encoded.status, 201);
    assert_eq!(server.file("/dav/a b.bin"), Some(b"spaces".to_vec()));

    let delete = send(server.addr(), "DELETE", "/dav/a.bin", &[], &[]).await;
    assert_eq!(delete.status, 204);
    let after_delete = send(server.addr(), "GET", "/dav/a.bin", &[], &[]).await;
    assert_eq!(after_delete.status, 404);

    let requests = server.requests();
    assert_eq!(requests.len(), 9);
    assert_eq!(requests[1].method, "PUT");
    assert_eq!(requests[1].path, "/dav/a.bin");
    assert_eq!(requests[6].path, "/dav/a b.bin");
}

/// 覆盖 MKCOL 的 201/405/409、MOVE 的目标冲突 412 与缺父目录 409。
#[tokio::test]
async fn given_mkcol_and_move_when_parent_or_destination_conflicts_then_status_codes() {
    let server = FakeWebdav::start().await;

    assert_eq!(send(server.addr(), "MKCOL", "/tmp", &[], &[]).await.status, 201);
    assert_eq!(send(server.addr(), "MKCOL", "/tmp", &[], &[]).await.status, 405);
    assert_eq!(send(server.addr(), "MKCOL", "/missing/child", &[], &[]).await.status, 409);
    assert_eq!(send(server.addr(), "PUT", "/tmp/src", &[], b"data").await.status, 201);
    let destination = server.url("/tmp/dst");
    let moved = send(
        server.addr(),
        "MOVE",
        "/tmp/src",
        &[("Destination", &destination), ("Overwrite", "F")],
        &[],
    )
    .await;
    assert_eq!(moved.status, 201);
    assert_eq!(server.file("/tmp/src"), None);
    assert_eq!(server.file("/tmp/dst"), Some(b"data".to_vec()));

    assert_eq!(send(server.addr(), "PUT", "/tmp/existing", &[], b"old").await.status, 201);
    let conflict = send(
        server.addr(),
        "MOVE",
        "/tmp/dst",
        &[("Destination", &server.url("/tmp/existing")), ("Overwrite", "F")],
        &[],
    )
    .await;
    assert_eq!(conflict.status, 412);
    assert_eq!(server.file("/tmp/existing"), Some(b"old".to_vec()));

    let replaced = send(
        server.addr(),
        "MOVE",
        "/tmp/dst",
        &[("Destination", &server.url("/tmp/existing")), ("Overwrite", "T")],
        &[],
    )
    .await;
    assert_eq!(replaced.status, 204);
    assert_eq!(server.file("/tmp/dst"), None);
    assert_eq!(server.file("/tmp/existing"), Some(b"data".to_vec()));

    let missing_parent = send(
        server.addr(),
        "MOVE",
        "/tmp/existing",
        &[("Destination", &server.url("/missing/target"))],
        &[],
    )
    .await;
    assert_eq!(missing_parent.status, 409);
}

/// 目标路径是已有集合时，MOVE 在 `Overwrite: F` 下返回 412，在 `Overwrite: T` 下删除
/// 集合后落文件，并同步清理集合内子文件与目录记录。
#[tokio::test]
async fn given_existing_directory_when_move_overwrite_then_conflict_or_replaced_consistently() {
    let server = FakeWebdav::start().await;
    assert_eq!(send(server.addr(), "MKCOL", "/tmp", &[], &[]).await.status, 201);
    assert_eq!(send(server.addr(), "PUT", "/tmp/src", &[], b"payload").await.status, 201);
    assert_eq!(send(server.addr(), "MKCOL", "/tmp/dir", &[], &[]).await.status, 201);
    assert_eq!(send(server.addr(), "PUT", "/tmp/dir/child", &[], b"old").await.status, 201);

    let conflict = send(
        server.addr(),
        "MOVE",
        "/tmp/src",
        &[("Destination", &server.url("/tmp/dir")), ("Overwrite", "F")],
        &[],
    )
    .await;
    assert_eq!(conflict.status, 412);
    assert_eq!(server.file("/tmp/src"), Some(b"payload".to_vec()));
    assert_eq!(server.file("/tmp/dir/child"), Some(b"old".to_vec()));
    assert!(server.directories().contains("/tmp/dir"));

    let replaced = send(
        server.addr(),
        "MOVE",
        "/tmp/src",
        &[("Destination", &server.url("/tmp/dir")), ("Overwrite", "T")],
        &[],
    )
    .await;
    assert_eq!(replaced.status, 204);
    assert_eq!(server.file("/tmp/src"), None);
    assert_eq!(server.file("/tmp/dir"), Some(b"payload".to_vec()));
    assert_eq!(server.file("/tmp/dir/child"), None);
    assert!(!server.directories().contains("/tmp/dir"));
}

/// 覆盖 Basic Auth 的 401/403、正确凭据与错误凭据不改变远端状态。
#[tokio::test]
async fn given_basic_auth_required_when_credentials_wrong_or_right_then_expected_status() {
    let server = FakeWebdav::start().await;
    server.seed_dir("/dav");
    server.require_auth("alice", "correct horse battery");

    let no_auth = send(server.addr(), "PUT", "/dav/x", &[], b"x").await;
    assert_eq!(no_auth.status, 401);
    assert!(no_auth.headers.contains("www-authenticate: basic"), "响应头：{}", no_auth.headers);

    let wrong = send(
        server.addr(),
        "PUT",
        "/dav/x",
        &[("Authorization", &basic_header("alice", "wrong"))],
        b"x",
    )
    .await;
    assert_eq!(wrong.status, 401);
    assert_eq!(server.file("/dav/x"), None);

    let right = send(
        server.addr(),
        "PUT",
        "/dav/x",
        &[("Authorization", &basic_header("alice", "correct horse battery"))],
        b"x",
    )
    .await;
    assert_eq!(right.status, 201);
    assert_eq!(server.file("/dav/x"), Some(b"x".to_vec()));

    server.set_auth_failure_status(StatusCode::FORBIDDEN);
    let forbidden = send(server.addr(), "HEAD", "/dav/x", &[], &[]).await;
    assert_eq!(forbidden.status, 403);
}

/// 覆盖状态码、忽略 Range、第 N 次失败、截断响应与部分 PUT 的故障注入。
#[tokio::test]
async fn given_injected_faults_when_requests_arrive_then_faults_and_state_are_observable() {
    let server = FakeWebdav::start().await;
    server.seed_file("/dav/file.bin", b"hello world".to_vec());

    server.inject_next(WebdavOp::Get, WebdavFault::Status(StatusCode::SERVICE_UNAVAILABLE));
    let unavailable = send(server.addr(), "GET", "/dav/file.bin", &[], &[]).await;
    assert_eq!(unavailable.status, 503);

    server.inject_next(WebdavOp::Get, WebdavFault::IgnoreRange);
    let ignored = send(server.addr(), "GET", "/dav/file.bin", &[("Range", "bytes=0-1")], &[]).await;
    assert_eq!(ignored.status, 200);
    assert_eq!(ignored.body, b"hello world");

    server.inject_nth(WebdavOp::Get, 2, WebdavFault::Status(StatusCode::TOO_MANY_REQUESTS));
    let first = send(server.addr(), "GET", "/dav/file.bin", &[], &[]).await;
    let second = send(server.addr(), "GET", "/dav/file.bin", &[], &[]).await;
    let third = send(server.addr(), "GET", "/dav/file.bin", &[], &[]).await;
    assert_eq!(first.status, 200);
    assert_eq!(second.status, 429);
    assert_eq!(third.status, 200);

    server.inject_next(WebdavOp::Get, WebdavFault::TruncateBody(4));
    let truncated = send(server.addr(), "GET", "/dav/file.bin", &[], &[]).await;
    assert_eq!(truncated.status, 200);
    assert!(truncated.headers.contains("content-length: 11"), "响应头：{}", truncated.headers);
    assert_eq!(truncated.body, b"hell");

    server.inject_next(WebdavOp::Put, WebdavFault::PartialPut(4));
    let partial = send(server.addr(), "PUT", "/dav/partial.bin", &[], b"abcdefgh").await;
    assert_eq!(partial.status, 500);
    assert_eq!(server.file("/dav/partial.bin"), Some(b"abcd".to_vec()));
}

/// 故障与请求方法不匹配时返回 500 诊断响应，不静默消费规则。
#[tokio::test]
async fn given_fault_for_different_method_when_request_then_diagnostic_500() {
    let server = FakeWebdav::start().await;
    server.seed_file("/dav/file.bin", b"payload".to_vec());
    server.inject_next(WebdavOp::Get, WebdavFault::PartialPut(3));

    let response = send(server.addr(), "GET", "/dav/file.bin", &[], &[]).await;

    assert_eq!(response.status, 500);
    let body = String::from_utf8_lossy(&response.body);
    assert!(body.contains("不适用于"), "诊断正文应说明故障与操作不匹配：{body}");
    assert_eq!(server.file("/dav/file.bin"), Some(b"payload".to_vec()));
}
