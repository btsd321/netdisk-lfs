//! 集成测试共享辅助：临时目录、夹具、HTTP 请求构造与通用契约套件。
//!
//! 本目录不是独立的 test target：各测试 crate 的 `main.rs` 通过
//! `#[path = "../common/mod.rs"] pub mod common;` 引入。这里只放跨模块复用的
//! helper；具体测试替身见 [`fake`]，可复用的存储契约用例见 [`contract`]。

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use axum::body::Body;
use axum::http::header;
use axum::http::{HeaderMap, Method, Request};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use netdisk_lfs::{Oid, Sha256Writer, hash_file};

pub mod contract;
pub mod fake;

/// 进程内临时目录序号：与 PID 一起保证并发构造的目录互不碰撞。
static TEMP_SEQ: AtomicU32 = AtomicU32::new(0);

/// 临时目录 guard：在系统临时目录下独占创建一个唯一子目录，Drop 时递归清理。
///
/// `tests/**` 下的集成测试共用这一份实现，避免各文件各写一个 `TempDir` / `Workspace`。路径包含
/// 前缀、PID 与进程内序号；若撞上上次 SIGKILL 留下的同名目录，会换下一个序号
/// 重试，而不是静默复用脏目录。
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// 创建一个唯一临时目录。
    pub fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let mut seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        loop {
            let path = std::env::temp_dir().join(format!("{prefix}-{pid}-{seq}"));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self { path },
                Err(err) if err.kind() == ErrorKind::AlreadyExists => seq += 1,
                Err(err) => panic!("创建临时目录 {} 失败：{err}", path.display()),
            }
        }
    }

    /// 目录路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 在目录内写一个文本文件并返回路径；嵌套路径按需创建父目录。
    pub fn write(&self, name: &str, contents: &str) -> PathBuf {
        self.write_bytes(name, contents.as_bytes())
    }

    /// 在目录内写一个字节文件并返回路径；嵌套路径按需创建父目录。
    pub fn write_bytes(&self, name: &str, contents: &[u8]) -> PathBuf {
        let file = self.path.join(name);
        if let Some(parent) = file.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).expect("创建临时文件父目录");
        }
        std::fs::write(&file, contents).expect("写入临时文件");
        file
    }
}

impl Drop for TempDir {
    /// 递归删除临时目录；目录已不存在时静默跳过，其它清理错误只打印告警。
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.path) {
            // 临时目录可能已经被用例自己删掉；只有其它错误才值得告警。
            if err.kind() != ErrorKind::NotFound {
                eprintln!("清理临时目录 {} 失败：{err}", self.path.display());
            }
        }
    }
}

/// 写一个本地夹具文件并返回 `(oid, 路径)`；内容寻址要求 oid 就是内容哈希。
///
/// `dir` 可以是 [`TempDir::path`]，也可以是 `FakeStore::root` 等已有目录；`name`
/// 支持嵌套相对路径，父目录按需创建。
pub async fn fixture(dir: &Path, name: &str, contents: &[u8]) -> (Oid, PathBuf) {
    let path = dir.join(name);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await.expect("创建夹具目录");
    }
    tokio::fs::write(&path, contents).await.expect("写入夹具");
    let digest = hash_file(&path).await.expect("计算夹具哈希");
    (Oid::parse(&digest).expect("合法 oid"), path)
}

/// 计算一段字节的 sha256 十六进制摘要。
pub fn sha256_hex(input: &[u8]) -> String {
    let mut writer = Sha256Writer::new();
    writer.update(input);
    writer.finish()
}

/// 构造 HTTP Basic `Authorization` 头值。
pub fn basic_header(username: &str, password: &str) -> String {
    format!("Basic {}", BASE64.encode(format!("{username}:{password}")))
}

/// 构造不带请求体的请求；`auth` 非 `None` 时带上 `Authorization` 头。
pub fn request(method: Method, uri: &str, auth: Option<&str>) -> Request<Body> {
    request_with_body(method, uri, auth, Body::empty())
}

/// 构造带请求体的请求；`auth` 非 `None` 时带上 `Authorization` 头。
pub fn request_with_body(
    method: Method,
    uri: &str,
    auth: Option<&str>,
    body: Body,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(auth) = auth {
        builder = builder.header(header::AUTHORIZATION, auth);
    }
    builder.body(body).expect("构造请求")
}

/// 读取响应头并转成 `&str`；缺失或非 UTF-8 时 panic。
pub fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_else(|| panic!("缺少响应头 {name}"))
}
