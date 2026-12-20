//! [`WebdavBlobStore`]：把 [`BlobStore`] 的原始文件操作映射到 [`WebdavClient`]。
//!
//! 超时、并发限流、重试与 HTTP 状态分类全部留在 [`WebdavClient`]；这里只做
//! WebDAV 语义适配：逐级 `MKCOL`（仅 405 视为已存在）、`MOVE` 的覆盖策略与
//! 412/404 分类、`DELETE` 的 404 幂等，以及下载结果与 416 时的大小完成判定。
//! 不实现配额查询，也不做分片、内容哈希校验或续传策略（这些由上层
//! [`CasStore`](crate::store::CasStore) 与缓存层负责）。

use std::io::ErrorKind;
use std::path::Path;

use super::client::{GetOutcome, Overwrite as WebdavOverwrite, WebdavClient, WebdavError};
use crate::store::{BlobError, BlobFuture, BlobStore, Overwrite};

/// 基于 [`WebdavClient`] 的原始文件存储。
#[derive(Debug)]
pub struct WebdavBlobStore {
    client: WebdavClient,
}

impl WebdavBlobStore {
    /// 用现成的 [`WebdavClient`] 构造。
    pub fn new(client: WebdavClient) -> Self {
        Self { client }
    }
}

impl BlobStore for WebdavBlobStore {
    fn stat<'a>(&'a self, path: &'a str) -> BlobFuture<'a, Option<u64>> {
        Box::pin(async move { self.client.head(path).await.map_err(map_error) })
    }

    fn put_file<'a>(&'a self, path: &'a str, local_file: &'a Path) -> BlobFuture<'a, ()> {
        Box::pin(async move { self.client.put_file(path, local_file).await.map_err(map_error) })
    }

    fn get_file<'a>(
        &'a self,
        path: &'a str,
        dest: &'a Path,
        expected_size: u64,
    ) -> BlobFuture<'a, ()> {
        Box::pin(async move {
            match self.client.get_file(path, dest, Some(expected_size)).await {
                Ok(GetOutcome::Downloaded { total_bytes, remote_size, .. }) => {
                    downloaded_result(path, expected_size, total_bytes, remote_size)
                },
                Ok(GetOutcome::RangeNotSatisfiable { remote_size, .. }) => {
                    range_result(path, dest, expected_size, remote_size).await
                },
                Err(WebdavError::NotFound { .. }) => {
                    Err(BlobError::NotFound { path: path.to_owned() })
                },
                Err(err) => Err(map_error(err)),
            }
        })
    }

    fn move_file<'a>(
        &'a self,
        src: &'a str,
        dst: &'a str,
        overwrite: Overwrite,
    ) -> BlobFuture<'a, ()> {
        Box::pin(async move {
            let dav_overwrite = match overwrite {
                Overwrite::Forbid => WebdavOverwrite::FailIfExists,
                Overwrite::Allow => WebdavOverwrite::Replace,
            };
            match self.client.move_path(src, dst, dav_overwrite).await {
                Ok(()) => Ok(()),
                Err(err @ WebdavError::PreconditionFailed { .. })
                    if overwrite == Overwrite::Forbid =>
                {
                    tracing::warn!(src, dst, error = %err, "WebDAV MOVE 目标已存在");
                    Err(BlobError::AlreadyExists { path: dst.to_owned() })
                },
                Err(WebdavError::NotFound { .. }) => {
                    Err(BlobError::NotFound { path: src.to_owned() })
                },
                Err(err) => Err(map_error(err)),
            }
        })
    }

    fn delete<'a>(&'a self, path: &'a str) -> BlobFuture<'a, ()> {
        Box::pin(async move { self.client.delete(path).await.map_err(map_error) })
    }

    fn mkdir_all<'a>(&'a self, path: &'a str) -> BlobFuture<'a, ()> {
        Box::pin(async move {
            // 不缓存已建目录：目录可能被其它进程/外部删除，缓存会误判；每次逐级
            // MKCOL，已存在仅由 405 折成幂等成功。
            for dir in directory_prefixes(path)? {
                match self.client.mkcol(&dir).await {
                    Ok(()) => {},
                    Err(err) if is_mkcol_exists(&err) => {
                        tracing::debug!(dir = %dir, status = ?err.status_code(), "WebDAV 目录已存在");
                    },
                    Err(err) => return Err(map_error(err)),
                }
            }
            Ok(())
        })
    }
}

/// 通用错误映射：本地文件错误保留为 [`BlobError::Io`]，可重试/可续传的暂时性
/// 传输失败映射为 [`BlobError::Interrupted`]，其余统一折成带 source 链的后端错误。
/// 对象级的 `NotFound`/`AlreadyExists` 由具体方法按语义先行处理。
fn map_error(err: WebdavError) -> BlobError {
    match err {
        WebdavError::LocalIo { path, source, .. } => BlobError::Io { path, source },
        err if err.is_resumable() => interrupted(err),
        other => backend(other),
    }
}

/// 把 WebDAV 错误包成 [`BlobError::Backend`]；原始错误留在 source 链里供排查。
fn backend(err: WebdavError) -> BlobError {
    BlobError::Backend { message: err.to_string(), source: Some(Box::new(err)) }
}

/// 把可续传的 WebDAV 错误包成 [`BlobError::Interrupted`]；原始错误留在 source 链。
fn interrupted(err: WebdavError) -> BlobError {
    BlobError::Interrupted { message: err.to_string(), source: Some(Box::new(err)) }
}

/// `MKCOL` 的「已存在」状态：只信任 405 Method Not Allowed（OpenList v4.2.10
/// 的 MKCOL 已存在返回 405）。406/423 可能分别表示不接受或锁定，不能当作目录
/// 已存在的证明，按后端错误传播。
fn is_mkcol_exists(err: &WebdavError) -> bool {
    err.status_code() == Some(405)
}

/// 把目录路径规范成从根开始的逐级前缀（含目标本身，不含根），并拒绝 `.`/`..` 段。
///
/// 空段与尾部斜杠会被忽略；根路径返回空列表，因此不会对 `/` 发 `MKCOL`。
fn directory_prefixes(path: &str) -> Result<Vec<String>, BlobError> {
    if path.split('/').any(|segment| segment == "." || segment == "..") {
        return Err(backend(WebdavError::InvalidPath {
            path: path.to_owned(),
            detail: "路径不能包含 . 或 .. 段".to_owned(),
        }));
    }
    let mut prefixes = Vec::new();
    let mut current = String::new();
    for segment in path.split('/').filter(|segment| !segment.is_empty()) {
        current.push('/');
        current.push_str(segment);
        prefixes.push(current.clone());
    }
    Ok(prefixes)
}

/// GET 返回 `Downloaded` 时校验大小：客户端可能在服务端只返回较短 206 或大小
/// 不符的 200 时仍报告成功；这里要求本地总大小等于期望值，且远端大小已知时也
/// 必须一致。
///
/// 本地已写入的字节数少于期望值时属于可续传的传输中断（保留前缀，返回
/// [`BlobError::Interrupted`]）；写超了或远端声明的大小与期望不符说明远端对象
/// 已变化或响应异常，按永久后端错误处理。
fn downloaded_result(
    path: &str,
    expected_size: u64,
    total_bytes: u64,
    remote_size: Option<u64>,
) -> Result<(), BlobError> {
    if total_bytes < expected_size && remote_size.is_none_or(|size| size == expected_size) {
        return Err(interrupted(WebdavError::Incomplete {
            operation: "GET",
            path: path.to_owned(),
            detail: format!(
                "本地只写入 {total_bytes} 字节，少于期望的 {expected_size} 字节（远端大小 {}）",
                describe_size(remote_size),
            ),
        }));
    }
    if total_bytes > expected_size {
        return Err(backend(WebdavError::Unexpected {
            operation: "GET",
            path: path.to_owned(),
            detail: format!(
                "本地写入 {total_bytes} 字节，超过期望的 {expected_size} 字节（远端大小 {}）",
                describe_size(remote_size),
            ),
        }));
    }
    if remote_size.is_some_and(|size| size != expected_size) {
        return Err(backend(WebdavError::Unexpected {
            operation: "GET",
            path: path.to_owned(),
            detail: format!(
                "下载结果与期望大小不符：期望 {expected_size}，本地 {total_bytes}，远端 {}",
                describe_size(remote_size),
            ),
        }));
    }
    Ok(())
}

/// GET 收到 416 时判定是否已完成：只有「本地文件存在且大小等于期望值，同时服务端
/// 报告的远端大小也等于期望值」才算完成；其余情况（短了、长了、远端大小缺失或
/// 不一致）都按永久后端错误返回，绝不把越界或损坏的本地文件当成功。
///
/// 本函数只判定是否完成，不删除、不截断本地文件；非完成时的 416 返回永久后端错误，
/// 是否保留本地文件由上层按错误分类决定。
async fn range_result(
    path: &str,
    dest: &Path,
    expected_size: u64,
    remote_size: Option<u64>,
) -> Result<(), BlobError> {
    let local_size = local_file_size(dest).await?;
    if local_size == Some(expected_size) && remote_size == Some(expected_size) {
        return Ok(());
    }
    Err(backend(WebdavError::Unexpected {
        operation: "GET",
        path: path.to_owned(),
        detail: format!(
            "收到 416 但无法确认下载已完成：期望大小 {expected_size}，本地 {} 大小 {}，远端大小 {}",
            dest.display(),
            describe_size(local_size),
            describe_size(remote_size),
        ),
    }))
}

/// 当前本地下载目标的长度；不存在返回 `None`，不是普通文件则报本地 IO 错误。
async fn local_file_size(dest: &Path) -> Result<Option<u64>, BlobError> {
    match tokio::fs::metadata(dest).await {
        Ok(meta) if meta.is_file() => Ok(Some(meta.len())),
        Ok(_) => Err(BlobError::Io {
            path: dest.to_path_buf(),
            source: std::io::Error::other("下载目标不是普通文件"),
        }),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(BlobError::Io { path: dest.to_path_buf(), source: err }),
    }
}

/// 错误文案里的大小描述：缺失时不伪装成 0。
fn describe_size(size: Option<u64>) -> String {
    match size {
        Some(size) => size.to_string(),
        None => "未知".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::Router;
    use axum::body::Body;
    use axum::extract::{Request, State};
    use axum::http::header::{CONTENT_LENGTH, CONTENT_RANGE};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::Response;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    use super::{WebdavBlobStore, directory_prefixes, map_error};
    use crate::store::{BlobError, BlobStore, Overwrite};
    use crate::webdav::client::{RetryPolicy, WebdavClient, WebdavClientConfig, WebdavError};

    const USERNAME: &str = "lfs-user";
    const PASSWORD: &str = "correct horse battery staple:?";

    /// 按给定前缀创建临时目录；`tempfile::TempDir` 在 Drop 时递归清理。
    fn tempdir(prefix: &str) -> tempfile::TempDir {
        tempfile::Builder::new().prefix(prefix).tempdir().expect("创建临时目录")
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
            let state = Arc::new(FakeState {
                seen: Mutex::new(Vec::new()),
                responder: Box::new(responder),
            });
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

    fn status_response(status: StatusCode) -> Response {
        Response::builder().status(status).body(Body::empty()).expect("构造响应")
    }

    fn head_response(size: u64) -> Response {
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_LENGTH, size.to_string())
            .body(Body::empty())
            .expect("构造 HEAD 响应")
    }

    fn bytes_response(status: StatusCode, body: &[u8]) -> Response {
        Response::builder()
            .status(status)
            .header(CONTENT_LENGTH, body.len().to_string())
            .body(Body::from(body.to_vec()))
            .expect("构造响应")
    }

    fn range_response(content_range: &str, body: &[u8]) -> Response {
        Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(CONTENT_LENGTH, body.len().to_string())
            .header(CONTENT_RANGE, content_range)
            .body(Body::from(body.to_vec()))
            .expect("构造 206 响应")
    }

    fn range_not_satisfiable_response(content_range: Option<&str>) -> Response {
        let builder = Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(CONTENT_LENGTH, "0");
        let builder = match content_range {
            Some(value) => builder.header(CONTENT_RANGE, value),
            None => builder,
        };
        builder.body(Body::empty()).expect("构造 416 响应")
    }

    fn store_with(server: &FakeServer, retry: RetryPolicy) -> WebdavBlobStore {
        let config =
            WebdavClientConfig::new(format!("http://{}/dav", server.addr), USERNAME, PASSWORD)
                .with_retry(retry);
        WebdavBlobStore::new(WebdavClient::new(config).expect("构造 WebdavClient"))
    }

    fn store_for(server: &FakeServer) -> WebdavBlobStore {
        store_with(server, RetryPolicy::none())
    }

    fn header<'a>(recorded: &'a Recorded, name: &str) -> Option<&'a str> {
        recorded.headers.get(name).and_then(|value| value.to_str().ok())
    }

    /// 取出 [`BlobError::Backend`] 里的原始 [`WebdavError`]，同时断言 source 链没丢。
    fn backend_source(err: &BlobError) -> &WebdavError {
        match err {
            BlobError::Backend { source: Some(source), .. } => {
                source.downcast_ref::<WebdavError>().expect("source 应为 WebdavError")
            },
            other => panic!("应映射为带 source 的 Backend，实际：{other}"),
        }
    }

    /// 取出 [`BlobError::Backend`] 或 [`BlobError::Interrupted`] 里的原始
    /// [`WebdavError`]，同时断言 source 链没丢。
    fn webdav_source(err: &BlobError) -> &WebdavError {
        match err {
            BlobError::Backend { source: Some(source), .. }
            | BlobError::Interrupted { source: Some(source), .. } => {
                source.downcast_ref::<WebdavError>().expect("source 应为 WebdavError")
            },
            other => panic!("应映射为带 source 的 Backend/Interrupted，实际：{other}"),
        }
    }

    #[tokio::test]
    async fn given_head_200_when_stat_then_returns_content_length() {
        let server = FakeServer::start(|recorded| {
            if recorded.method == "HEAD" {
                head_response(4321)
            } else {
                status_response(StatusCode::METHOD_NOT_ALLOWED)
            }
        })
        .await;
        let store = store_for(&server);

        let size = store.stat("/objects/aa/bb/oid").await.expect("HEAD 200 应成功");

        assert_eq!(size, Some(4321));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "HEAD");
        assert_eq!(requests[0].target, "/dav/objects/aa/bb/oid");
    }

    #[tokio::test]
    async fn given_head_404_when_stat_then_none() {
        let server = FakeServer::start(|_| status_response(StatusCode::NOT_FOUND)).await;
        let store = store_for(&server);

        assert_eq!(store.stat("/missing").await.expect("404 应折成 None"), None);
    }

    #[tokio::test]
    async fn given_head_401_when_stat_then_backend_with_source() {
        let server = FakeServer::start(|_| status_response(StatusCode::UNAUTHORIZED)).await;
        let store = store_for(&server);

        let err = store.stat("/x").await.expect_err("401 应报后端错误");

        assert!(
            matches!(backend_source(&err), WebdavError::Auth { status: 401, .. }),
            "实际错误：{err}"
        );
    }

    /// PUT 返回 201 时应上传文件内容并只发一次请求。
    #[tokio::test]
    async fn given_put_created_when_put_file_then_ok_and_uploads_body() {
        let server = FakeServer::start(|recorded| {
            if recorded.method == "PUT" {
                status_response(StatusCode::CREATED)
            } else {
                status_response(StatusCode::METHOD_NOT_ALLOWED)
            }
        })
        .await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-put-ok");
        let local = temp.path().join("upload.bin");
        std::fs::write(&local, "payload").expect("写入上传文件");

        store.put_file("/objects/x", &local).await.expect("PUT 201 应成功");

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PUT");
        assert_eq!(requests[0].body, b"payload".to_vec());
    }

    /// PUT 返回 403 时应映射为带源错误的鉴权后端错误。
    #[tokio::test]
    async fn given_put_403_when_put_file_then_backend_with_source() {
        let server = FakeServer::start(|_| status_response(StatusCode::FORBIDDEN)).await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-put-403");
        let local = temp.path().join("upload.bin");
        std::fs::write(&local, "payload").expect("写入上传文件");

        let err = store.put_file("/objects/x", &local).await.expect_err("403 应报后端错误");

        assert!(
            matches!(backend_source(&err), WebdavError::Auth { status: 403, .. }),
            "实际错误：{err}"
        );
    }

    #[tokio::test]
    async fn given_missing_local_file_when_put_file_then_io_error_with_path() {
        let server =
            FakeServer::start(|_| status_response(StatusCode::INTERNAL_SERVER_ERROR)).await;
        let store = store_for(&server);
        let missing = Path::new("/nonexistent/webdav-blob-upload.bin");

        let err = store.put_file("/objects/x", missing).await.expect_err("本地源缺失应映射 Io");

        match err {
            BlobError::Io { path, source } => {
                assert_eq!(path, missing);
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            },
            other => panic!("应映射 Io，实际：{other}"),
        }
        assert!(server.requests().is_empty(), "本地源缺失不应发请求");
    }

    /// 首次 GET 返回 200 时应完整写入目标文件且不带 Range。
    #[tokio::test]
    async fn given_get_200_when_get_file_then_writes_complete_dest() {
        let server = FakeServer::start(|recorded| {
            if recorded.method == "GET" {
                bytes_response(StatusCode::OK, b"hello world")
            } else {
                status_response(StatusCode::METHOD_NOT_ALLOWED)
            }
        })
        .await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-get");
        let dest = temp.path().join("object.bin");

        store.get_file("/objects/oid", &dest, 11).await.expect("GET 200 应成功");

        assert_eq!(std::fs::read(&dest).expect("读取下载结果"), b"hello world");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert!(header(&requests[0], "range").is_none(), "首次下载不应带 Range");
    }

    /// 目标已有前缀时 GET 应带 Range 从已有长度续传。
    #[tokio::test]
    async fn given_existing_prefix_when_get_file_then_resumes_from_dest_length() {
        let server = FakeServer::start(|recorded| {
            if recorded.method != "GET" {
                return status_response(StatusCode::METHOD_NOT_ALLOWED);
            }
            if header(recorded, "range") == Some("bytes=5-") {
                range_response("bytes 5-10/11", b" world")
            } else {
                status_response(StatusCode::RANGE_NOT_SATISFIABLE)
            }
        })
        .await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-resume");
        let dest = temp.path().join("object.bin");
        std::fs::write(&dest, b"hello").expect("写本地前缀");

        store.get_file("/objects/oid", &dest, 11).await.expect("206 续传应成功");

        assert_eq!(std::fs::read(&dest).expect("读取下载结果"), b"hello world");
    }

    /// 短 206 应判为中断并保留已有前缀。
    #[tokio::test]
    async fn given_short_206_when_get_file_then_interrupted_with_prefix_kept() {
        let server = FakeServer::start(|recorded| {
            if recorded.method == "GET" && header(recorded, "range") == Some("bytes=5-") {
                range_response("bytes 5-9/11", b" worl")
            } else {
                status_response(StatusCode::BAD_REQUEST)
            }
        })
        .await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-short-206");
        let dest = temp.path().join("object.bin");
        std::fs::write(&dest, b"hello").expect("写本地前缀");

        let err = store.get_file("/objects/oid", &dest, 11).await.expect_err("短 206 不能当成功");

        assert!(matches!(err, BlobError::Interrupted { .. }), "实际错误：{err}");
        assert!(matches!(webdav_source(&err), WebdavError::Incomplete { .. }), "实际错误：{err}");
        assert_eq!(std::fs::read(&dest).expect("读取下载结果"), b"hello worl");
    }

    /// 远端 200 正文短于期望大小时应报后端错误。
    #[tokio::test]
    async fn given_short_200_with_smaller_remote_size_when_get_file_then_backend_error() {
        let server = FakeServer::start(|recorded| {
            if recorded.method == "GET" {
                bytes_response(StatusCode::OK, b"hello")
            } else {
                status_response(StatusCode::METHOD_NOT_ALLOWED)
            }
        })
        .await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-short-200");
        let dest = temp.path().join("object.bin");

        let err = store.get_file("/objects/oid", &dest, 11).await.expect_err("短 200 不能当成功");

        assert!(matches!(err, BlobError::Backend { .. }), "实际错误：{err}");
        assert!(matches!(webdav_source(&err), WebdavError::Unexpected { .. }), "实际错误：{err}");
        assert_eq!(std::fs::read(&dest).expect("读取下载结果"), b"hello");
    }

    /// 200 正文超过期望大小时应报后端错误。
    #[tokio::test]
    async fn given_oversized_200_when_get_file_then_backend_error() {
        let server = FakeServer::start(|recorded| {
            if recorded.method == "GET" {
                bytes_response(StatusCode::OK, b"hello world")
            } else {
                status_response(StatusCode::METHOD_NOT_ALLOWED)
            }
        })
        .await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-long-200");
        let dest = temp.path().join("object.bin");

        let err =
            store.get_file("/objects/oid", &dest, 5).await.expect_err("过长的 200 不能当成功");

        assert!(matches!(backend_source(&err), WebdavError::Unexpected { .. }), "实际错误：{err}");
    }

    /// 206 的远端总大小与期望不符时应报后端错误。
    #[tokio::test]
    async fn given_206_remote_size_mismatch_when_get_file_then_backend_error() {
        let server = FakeServer::start(|recorded| {
            if recorded.method == "GET" && header(recorded, "range") == Some("bytes=4-") {
                range_response("bytes 4-4/10", b"o")
            } else {
                status_response(StatusCode::BAD_REQUEST)
            }
        })
        .await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-206-remote-mismatch");
        let dest = temp.path().join("object.bin");
        std::fs::write(&dest, b"hell").expect("写本地前缀");

        let err =
            store.get_file("/objects/oid", &dest, 5).await.expect_err("远端大小不符不能当成功");

        assert!(matches!(backend_source(&err), WebdavError::Unexpected { .. }), "实际错误：{err}");
    }

    /// 416 且本地文件已完整时应视为下载成功。
    #[tokio::test]
    async fn given_dest_matches_expected_size_when_get_416_then_ok() {
        let server = FakeServer::start(|recorded| {
            if recorded.method == "GET" && header(recorded, "range") == Some("bytes=5-") {
                range_not_satisfiable_response(Some("bytes */5"))
            } else {
                status_response(StatusCode::BAD_REQUEST)
            }
        })
        .await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-416-complete");
        let dest = temp.path().join("object.bin");
        std::fs::write(&dest, b"hello").expect("写完整本地文件");

        store.get_file("/objects/oid", &dest, 5).await.expect("416 且本地已完整应视为成功");
    }

    /// 416 且本地文件不完整时应报错且不改动前缀。
    #[tokio::test]
    async fn given_dest_not_complete_when_get_416_then_backend_error_keeps_prefix() {
        let server = FakeServer::start(|_| range_not_satisfiable_response(Some("bytes */5"))).await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-416-short");
        let dest = temp.path().join("object.bin");
        std::fs::write(&dest, b"hel").expect("写不完整本地文件");

        let err =
            store.get_file("/objects/oid", &dest, 5).await.expect_err("未完成时 416 不能当成功");

        assert!(matches!(err, BlobError::Backend { .. }), "实际错误：{err}");
        assert_eq!(std::fs::read(&dest).expect("读取本地前缀"), b"hel", "失败时不应改动本地前缀");
    }

    /// 416 的远端总大小与期望不符时应报后端错误。
    #[tokio::test]
    async fn given_remote_size_differs_when_get_416_then_backend_error() {
        let server = FakeServer::start(|_| range_not_satisfiable_response(Some("bytes */6"))).await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-416-remote");
        let dest = temp.path().join("object.bin");
        std::fs::write(&dest, b"hello").expect("写完整本地文件");

        let err = store.get_file("/objects/oid", &dest, 5).await.expect_err("远端大小不符应报错");

        assert!(matches!(err, BlobError::Backend { .. }), "实际错误：{err}");
    }

    /// 416 缺少远端总大小时应报后端错误。
    #[tokio::test]
    async fn given_416_without_remote_size_when_get_file_then_backend_error() {
        let server = FakeServer::start(|_| range_not_satisfiable_response(None)).await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-416-unknown");
        let dest = temp.path().join("object.bin");
        std::fs::write(&dest, b"hello").expect("写完整本地文件");

        let err =
            store.get_file("/objects/oid", &dest, 5).await.expect_err("缺少远端大小不能判定完成");

        assert!(matches!(err, BlobError::Backend { .. }), "实际错误：{err}");
    }

    /// GET 返回 404 时应映射为带路径的 `NotFound`。
    #[tokio::test]
    async fn given_get_404_when_get_file_then_not_found_with_path() {
        let server = FakeServer::start(|_| status_response(StatusCode::NOT_FOUND)).await;
        let store = store_for(&server);
        let temp = tempdir("webdav-blob-get-404");
        let dest = temp.path().join("object.bin");

        let err =
            store.get_file("/objects/missing", &dest, 1).await.expect_err("404 应映射 NotFound");

        match err {
            BlobError::NotFound { path } => assert_eq!(path, "/objects/missing"),
            other => panic!("应映射 NotFound，实际：{other}"),
        }
    }

    #[tokio::test]
    async fn given_move_412_when_forbid_then_already_exists_with_destination() {
        let server = FakeServer::start(|_| status_response(StatusCode::PRECONDITION_FAILED)).await;
        let store = store_for(&server);

        let err = store
            .move_file("/tmp/a", "/objects/aa/b", Overwrite::Forbid)
            .await
            .expect_err("412 应映射 AlreadyExists");

        match err {
            BlobError::AlreadyExists { path } => assert_eq!(path, "/objects/aa/b"),
            other => panic!("应映射 AlreadyExists，实际：{other}"),
        }
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "MOVE 不应自动重试");
        assert_eq!(requests[0].method, "MOVE");
        assert_eq!(header(&requests[0], "overwrite"), Some("F"));
        let expected_destination = format!("http://{}/dav/objects/aa/b", server.addr);
        assert_eq!(header(&requests[0], "destination"), Some(expected_destination.as_str()));
    }

    #[tokio::test]
    async fn given_move_412_when_allow_then_backend_error_with_source() {
        let server = FakeServer::start(|_| status_response(StatusCode::PRECONDITION_FAILED)).await;
        let store = store_for(&server);

        let err = store
            .move_file("/tmp/a", "/objects/b", Overwrite::Allow)
            .await
            .expect_err("Replace 下 412 不应映射 AlreadyExists");

        assert!(
            matches!(backend_source(&err), WebdavError::PreconditionFailed { status: 412, .. }),
            "实际错误：{err}"
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(header(&requests[0], "overwrite"), Some("T"));
    }

    #[tokio::test]
    async fn given_overwrite_allow_when_move_file_then_sends_overwrite_header_true() {
        let server = FakeServer::start(|_| status_response(StatusCode::CREATED)).await;
        let store = store_for(&server);

        store.move_file("/tmp/a", "/objects/b", Overwrite::Allow).await.expect("MOVE 201 应成功");

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(header(&requests[0], "overwrite"), Some("T"));
    }

    #[tokio::test]
    async fn given_move_404_when_move_file_then_not_found_with_source_path() {
        let server = FakeServer::start(|_| status_response(StatusCode::NOT_FOUND)).await;
        let store = store_for(&server);

        let err = store
            .move_file("/tmp/missing", "/objects/x", Overwrite::Forbid)
            .await
            .expect_err("404 应映射 NotFound");

        match err {
            BlobError::NotFound { path } => assert_eq!(path, "/tmp/missing"),
            other => panic!("应映射 NotFound，实际：{other}"),
        }
    }

    #[tokio::test]
    async fn given_move_503_when_move_file_then_interrupted_without_retry() {
        let server = FakeServer::start(|_| status_response(StatusCode::SERVICE_UNAVAILABLE)).await;
        let store = store_with(&server, RetryPolicy::new(2, Duration::from_millis(1), 1));

        let err = store
            .move_file("/tmp/a", "/objects/b", Overwrite::Allow)
            .await
            .expect_err("503 应报可重试错误");

        assert!(
            matches!(webdav_source(&err), WebdavError::RetryableStatus { status: 503, .. }),
            "实际错误：{err}"
        );
        assert!(matches!(err, BlobError::Interrupted { .. }), "实际错误：{err}");
        assert_eq!(server.requests().len(), 1, "MOVE 即使 503 也不能自动重试");
    }

    #[tokio::test]
    async fn given_delete_404_when_delete_then_ok() {
        let server = FakeServer::start(|_| status_response(StatusCode::NOT_FOUND)).await;
        let store = store_for(&server);

        store.delete("/tmp/missing").await.expect("DELETE 404 应幂等成功");

        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn given_delete_500_when_delete_then_interrupted_with_source() {
        let server =
            FakeServer::start(|_| status_response(StatusCode::INTERNAL_SERVER_ERROR)).await;
        let store = store_for(&server);

        let err = store.delete("/tmp/x").await.expect_err("500 应报可重试错误");

        assert!(
            matches!(webdav_source(&err), WebdavError::RetryableStatus { status: 500, .. }),
            "实际错误：{err}"
        );
        assert!(matches!(err, BlobError::Interrupted { .. }), "实际错误：{err}");
    }

    #[tokio::test]
    async fn given_missing_dirs_when_mkdir_all_then_creates_levels_in_order_and_is_idempotent() {
        let created: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let created_for_server = Arc::clone(&created);
        let server = FakeServer::start(move |recorded| {
            if recorded.method != "MKCOL" {
                return status_response(StatusCode::BAD_REQUEST);
            }
            let mut created = created_for_server.lock().expect("锁目录集合");
            if created.insert(recorded.target.clone()) {
                status_response(StatusCode::CREATED)
            } else {
                status_response(StatusCode::METHOD_NOT_ALLOWED)
            }
        })
        .await;
        let store = store_for(&server);

        store.mkdir_all("/objects//aa/bb/").await.expect("第一次建目录成功");

        assert_eq!(
            server.requests().into_iter().map(|request| request.target).collect::<Vec<_>>(),
            vec!["/dav/objects", "/dav/objects/aa", "/dav/objects/aa/bb"]
        );

        store.mkdir_all("/objects/aa/bb").await.expect("第二次幂等成功");

        let requests = server.requests();
        assert_eq!(requests.len(), 6);
        assert!(requests.iter().all(|request| request.method == "MKCOL"));
        assert_eq!(
            requests[3..].iter().map(|request| request.target.as_str()).collect::<Vec<_>>(),
            vec!["/dav/objects", "/dav/objects/aa", "/dav/objects/aa/bb"]
        );
    }

    #[tokio::test]
    async fn given_mkcol_405_when_mkdir_all_then_treated_as_existing() {
        let server = FakeServer::start(|recorded| {
            if recorded.method != "MKCOL" {
                return status_response(StatusCode::BAD_REQUEST);
            }
            let status = match recorded.target.as_str() {
                "/dav/a" => StatusCode::CREATED,
                "/dav/a/b" => StatusCode::METHOD_NOT_ALLOWED,
                _ => return status_response(StatusCode::BAD_REQUEST),
            };
            status_response(status)
        })
        .await;
        let store = store_for(&server);

        store.mkdir_all("/a/b").await.expect("405 应视为目录已存在");

        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn given_mkcol_406_when_mkdir_all_then_backend_error_and_stops() {
        let server = FakeServer::start(|recorded| match recorded.target.as_str() {
            "/dav/a" => status_response(StatusCode::CREATED),
            "/dav/a/b" => status_response(StatusCode::NOT_ACCEPTABLE),
            _ => status_response(StatusCode::BAD_REQUEST),
        })
        .await;
        let store = store_for(&server);

        let err = store.mkdir_all("/a/b/c").await.expect_err("406 不能证明目录已存在");

        assert!(
            matches!(backend_source(&err), WebdavError::HttpStatus { status: 406, .. }),
            "实际错误：{err}"
        );
        assert_eq!(server.requests().len(), 2, "406 后不应继续创建更深目录");
    }

    #[tokio::test]
    async fn given_mkcol_423_after_client_retries_when_mkdir_all_then_interrupted() {
        let server = FakeServer::start(|recorded| {
            if recorded.method == "MKCOL" {
                status_response(StatusCode::LOCKED)
            } else {
                status_response(StatusCode::BAD_REQUEST)
            }
        })
        .await;
        let store = store_with(&server, RetryPolicy::new(2, Duration::from_millis(1), 1));

        let err = store.mkdir_all("/tmp").await.expect_err("423 是锁定，不能当作目录已存在");

        assert!(
            matches!(webdav_source(&err), WebdavError::RetryableStatus { status: 423, .. }),
            "实际错误：{err}"
        );
        assert!(matches!(err, BlobError::Interrupted { .. }), "实际错误：{err}");
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn given_mkcol_409_when_mkdir_all_then_backend_error_and_stops() {
        let server = FakeServer::start(|recorded| match recorded.target.as_str() {
            "/dav/a" => status_response(StatusCode::CREATED),
            "/dav/a/b" => status_response(StatusCode::CONFLICT),
            _ => status_response(StatusCode::BAD_REQUEST),
        })
        .await;
        let store = store_for(&server);

        let err = store.mkdir_all("/a/b/c").await.expect_err("409 应报后端错误");

        assert!(
            matches!(backend_source(&err), WebdavError::HttpStatus { status: 409, .. }),
            "实际错误：{err}"
        );
        assert_eq!(server.requests().len(), 2, "409 后不应继续创建更深目录");
    }

    #[tokio::test]
    async fn given_root_path_when_mkdir_all_then_no_requests() {
        let server =
            FakeServer::start(|_| status_response(StatusCode::INTERNAL_SERVER_ERROR)).await;
        let store = store_for(&server);

        store.mkdir_all("/").await.expect("根目录无需创建");
        store.mkdir_all("///").await.expect("重复斜杠仍是根目录");

        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn given_dot_segment_when_mkdir_all_then_backend_error_without_requests() {
        let server =
            FakeServer::start(|_| status_response(StatusCode::INTERNAL_SERVER_ERROR)).await;
        let store = store_for(&server);

        let err = store.mkdir_all("/a/../b").await.expect_err("包含 .. 的路径应拒绝");

        assert!(matches!(backend_source(&err), WebdavError::InvalidPath { .. }), "实际错误：{err}");
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn given_webdav_store_when_quota_then_unimplemented_without_request() {
        let server =
            FakeServer::start(|_| status_response(StatusCode::INTERNAL_SERVER_ERROR)).await;
        let store = store_for(&server);

        let err = store.quota().await.expect_err("WebDAV 不实现配额");

        assert!(matches!(err, BlobError::Unimplemented { operation: "quota" }), "实际错误：{err}");
        assert!(server.requests().is_empty());
    }

    #[test]
    fn given_path_when_directory_prefixes_then_normalized_from_root() {
        assert_eq!(directory_prefixes("/a/b").expect("合法路径"), ["/a", "/a/b"]);
        assert_eq!(directory_prefixes("/a//b/").expect("合法路径"), ["/a", "/a/b"]);
        assert_eq!(directory_prefixes("a/b").expect("合法路径"), ["/a", "/a/b"]);
        assert!(directory_prefixes("/").expect("根目录").is_empty());
        assert!(directory_prefixes("").expect("空路径按根目录").is_empty());
        assert!(directory_prefixes("/a/./b").is_err());
        assert!(directory_prefixes("/a/../b").is_err());
    }

    #[test]
    fn given_webdav_status_errors_when_mapped_then_error_keeps_source() {
        let cases: Vec<WebdavError> = vec![
            WebdavError::Auth { operation: "PUT", path: "/x".to_owned(), status: 401 },
            WebdavError::NotFound { operation: "GET", path: "/x".to_owned() },
            WebdavError::PreconditionFailed {
                operation: "MOVE",
                path: "/x".to_owned(),
                status: 412,
            },
            WebdavError::RetryableStatus { operation: "GET", path: "/x".to_owned(), status: 503 },
            WebdavError::HttpStatus { operation: "MKCOL", path: "/x".to_owned(), status: 409 },
            WebdavError::Unexpected {
                operation: "GET",
                path: "/x".to_owned(),
                detail: "bad".to_owned(),
            },
            WebdavError::InvalidPath { path: "/a/../b".to_owned(), detail: "bad".to_owned() },
            WebdavError::Config { detail: "bad".to_owned() },
        ];

        for case in cases {
            let expected = std::mem::discriminant(&case);
            let err = map_error(case);
            assert_eq!(
                std::mem::discriminant(webdav_source(&err)),
                expected,
                "source 链应保留原始 WebdavError，实际：{err}"
            );
        }
    }

    #[test]
    fn given_local_io_error_when_mapped_then_io_keeps_path_and_source() {
        let path = PathBuf::from("/tmp/webdav-blob-local");
        let err = map_error(WebdavError::LocalIo {
            path: path.clone(),
            action: "写入下载目标",
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        });

        match err {
            BlobError::Io { path: actual, source } => {
                assert_eq!(actual, path);
                assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
            },
            other => panic!("应映射为 Io，实际：{other}"),
        }
    }
}
