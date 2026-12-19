//! 下载断点续传测试：真实 `WebdavClient` / `WebdavBlobStore` + `FakeWebdav` 与
//! `CasStore` / `Cache` 组合，覆盖直接对象与分片对象的跨请求续传、Range 被忽略、
//! 416、哈希不符、损坏清单、NotFound 以及可续传/不可续传失败的 `.part` 清理。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use axum::http::{HeaderMap, StatusCode};
use netdisk_lfs::store::{CasStore, StoreError, chunk_path, manifest_path, object_path};
use netdisk_lfs::webdav::{RetryPolicy, WebdavBlobStore, WebdavClient, WebdavClientConfig};
use netdisk_lfs::{Cache, CacheConfig, CachedFile, ObjectStore, Oid};

use crate::common::fake::webdav::{FakeWebdav, WebdavFault, WebdavOp};
use crate::common::{TempDir, sha256_hex};

const OBJECTS_ROOT: &str = "/lfs";
const TMP_ROOT: &str = "/lfs/tmp";

/// 构造一个不重试（避免客户端内部重试掩盖跨请求续传）的 `CasStore<WebdavBlobStore>`。
fn store_for(server: &FakeWebdav, chunk_size: Option<u64>) -> CasStore<WebdavBlobStore> {
    server.seed_dir(OBJECTS_ROOT);
    server.seed_dir(TMP_ROOT);
    let config = WebdavClientConfig::new(server.base_url(), "test-user", "test-pass")
        .with_retry(RetryPolicy::none());
    let client = WebdavClient::new(config).expect("构造 WebdavClient");
    let store = CasStore::new(WebdavBlobStore::new(client), OBJECTS_ROOT, TMP_ROOT);
    match chunk_size {
        Some(size) => store.with_chunk_size(size).expect("合法分片大小"),
        None => store,
    }
}

/// 在 `workspace/cache` 下打开带指定预算的缓存。
async fn open_cache(workspace: &Path, max_bytes: u64) -> Cache {
    Cache::open(&CacheConfig { dir: workspace.join("cache"), max_bytes }).await
}

/// 缓存固定中转路径 `<cache>/<oid>.part`。
fn cache_part_path(cache: &Cache, oid: &Oid) -> PathBuf {
    cache.path(oid).with_extension("part")
}

/// 分片下载 sidecar 的路径约定：dest 同目录、文件名追加 `.chunks.part`。
fn sidecar_for(dest: &Path) -> PathBuf {
    let mut path = dest.as_os_str().to_os_string();
    path.push(".chunks.part");
    PathBuf::from(path)
}

/// 缓存中转文件对应的分片 sidecar 路径。
fn cache_sidecar_path(cache: &Cache, oid: &Oid) -> PathBuf {
    sidecar_for(&cache_part_path(cache, oid))
}

/// 对象直接布局在 FakeWebdav 中的路径。
fn object_remote_path(oid: &Oid) -> String {
    format!("{OBJECTS_ROOT}/{}", object_path(oid))
}

/// 分片清单在 FakeWebdav 中的路径。
fn manifest_remote_path(oid: &Oid) -> String {
    format!("{OBJECTS_ROOT}/{}", manifest_path(oid))
}

/// 分片在 FakeWebdav 中的路径。
fn chunk_remote_path(chunk_oid: &Oid) -> String {
    format!("{OBJECTS_ROOT}/{}", chunk_path(chunk_oid))
}

/// 按内容哈希直接摆放一个直接对象，返回其 oid。
fn seed_direct(server: &FakeWebdav, contents: &[u8]) -> Oid {
    let oid = Oid::parse(&sha256_hex(contents)).expect("合法 oid");
    server.seed_file(&object_remote_path(&oid), contents.to_vec());
    oid
}

/// 按内容寻址布局摆放一个分片对象（分片文件 + 合法清单）；`oid` 由调用方给出，
/// 便于构造「分片哈希都对、整对象哈希不对」的损坏场景。
fn seed_chunked_for_oid(server: &FakeWebdav, data: &[u8], chunk_size: usize, oid: &Oid) {
    let mut manifest_chunks = Vec::new();
    for piece in data.chunks(chunk_size) {
        let chunk_oid = Oid::parse(&sha256_hex(piece)).expect("合法分片 oid");
        server.seed_file(&chunk_remote_path(&chunk_oid), piece.to_vec());
        manifest_chunks.push(serde_json::json!({
            "oid": chunk_oid.as_str(),
            "size": piece.len() as u64,
        }));
    }
    let manifest = serde_json::json!({
        "version": 1,
        "oid": oid.as_str(),
        "size": data.len() as u64,
        "chunk_size": chunk_size as u64,
        "chunks": manifest_chunks,
    });
    server
        .seed_file(&manifest_remote_path(oid), serde_json::to_vec(&manifest).expect("序列化清单"));
}

/// 按内容哈希摆放一个分片对象，返回其 oid。
fn seed_chunked(server: &FakeWebdav, data: &[u8], chunk_size: usize) -> Oid {
    let oid = Oid::parse(&sha256_hex(data)).expect("合法 oid");
    seed_chunked_for_oid(server, data, chunk_size, &oid);
    oid
}

/// 通过缓存执行一次 `store.fetch`，返回缓存层结果。
async fn fetch_via_cache(
    cache: &Cache,
    store: &CasStore<WebdavBlobStore>,
    oid: &Oid,
) -> Result<CachedFile, StoreError> {
    cache.fetch_once(oid, |part| async move { store.fetch(oid, &part).await }).await
}

/// 模拟一次带已有 `.part` 前缀的缓存 fetch：记录调用次数、观察保留前缀并写入完整对象。
async fn simulated_resume_fetch(
    part: PathBuf,
    calls: Arc<AtomicUsize>,
    saw_prefix: Arc<AtomicBool>,
    prefix: Vec<u8>,
    contents: Vec<u8>,
) -> Result<(), StoreError> {
    calls.fetch_add(1, Ordering::SeqCst);
    let existing = tokio::fs::read(&part).await.unwrap_or_default();
    if existing == prefix {
        saw_prefix.store(true, Ordering::SeqCst);
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    tokio::fs::write(&part, contents).await.map_err(|error| StoreError::io(&part, error))
}

/// 递归收集目录下的 `.part` 文件（含分片 sidecar）。
async fn part_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let mut reader = match tokio::fs::read_dir(&current).await {
            Ok(reader) => reader,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => panic!("读取目录 {} 失败：{error}", current.display()),
        };
        while let Some(entry) = reader.next_entry().await.expect("遍历目录") {
            let path = entry.path();
            if entry.file_type().await.expect("文件类型").is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "part") {
                found.push(path);
            }
        }
    }
    found
}

/// 把文件 mtime 调到距现在 `age` 之前，用于构造超龄残留。
fn set_mtime_ago(path: &Path, age: Duration) {
    let file = std::fs::File::options().write(true).open(path).expect("打开待改 mtime 的文件");
    let when = SystemTime::now().checked_sub(age).expect("时间可回退");
    file.set_times(std::fs::FileTimes::new().set_modified(when)).expect("修改 mtime");
}

/// 读取请求头（名称大小写不敏感）并转成字符串，缺失或非 UTF-8 时返回 `None`。
fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// 直接对象下载中途截断后缓存保留 `.part`，第二次请求按 Range 续传并进入缓存。
#[tokio::test]
async fn given_direct_download_interrupted_when_cache_fetches_again_then_resumes_range_and_caches()
{
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..96_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_direct(&server, &contents);
    let store = store_for(&server, None);
    let workspace = TempDir::new("netdisk-lfs-resume-direct");
    let cache = open_cache(workspace.path(), 1 << 20).await;
    let part = cache_part_path(&cache, &oid);

    server.inject_nth(WebdavOp::Get, 1, WebdavFault::TruncateBody(24));
    let err = fetch_via_cache(&cache, &store, &oid).await.expect_err("中途截断的下载应失败");

    assert!(matches!(err, StoreError::Interrupted { .. }), "实际错误：{err}");
    assert!(err.is_resumable());
    assert!(cache.get(&oid).await.is_none(), "未完成的 .part 不能被当成缓存命中");
    assert_eq!(cache.len(), 0, "未完成的下载不能进入缓存索引");
    let part_len = tokio::fs::metadata(&part).await.expect("读取保留的 .part 元数据").len();
    assert!(part_len > 0 && part_len < contents.len() as u64, "应保留部分前缀，实际 {part_len}");
    assert_eq!(
        tokio::fs::read(&part).await.expect("读取保留的 .part"),
        contents[..part_len as usize],
        "保留的 .part 应是已收到的有效前缀"
    );

    server.clear_requests();
    let fetched = fetch_via_cache(&cache, &store, &oid).await.expect("第二次 fetch 应续传成功");
    assert!(fetched.is_cached(), "成功下载应进入缓存");
    assert_eq!(tokio::fs::read(fetched.path()).await.expect("读取缓存对象"), contents);
    let remote = object_remote_path(&oid);
    let requests = server.requests();
    let get = requests
        .iter()
        .find(|request| request.method == "GET" && request.path == remote)
        .expect("第二次 fetch 应发出对象 GET");
    let expected_range = format!("bytes={part_len}-");
    assert_eq!(
        header(&get.headers, "range"),
        Some(expected_range.as_str()),
        "第二次 GET 应从上次保留的长度续传"
    );
    assert!(!part.exists(), "成功后 .part 应被 rename 进缓存");
    assert!(part_files(cache.root()).await.is_empty(), "成功后不应残留 .part");
    assert!(cache.get(&oid).await.is_some(), "最终应能命中缓存");
}

/// 分片对象第二个分片中断后，首个分片留在 dest、当前分片留在 sidecar，下一次请求续传拼接。
#[tokio::test]
async fn given_chunked_download_interrupted_on_second_chunk_then_sidecar_resumes_across_requests() {
    const CHUNK: usize = 16;
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..40_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_chunked(&server, &contents, CHUNK);
    let store = store_for(&server, Some(CHUNK as u64));
    let workspace = TempDir::new("netdisk-lfs-resume-chunked");
    let cache = open_cache(workspace.path(), 1 << 20).await;
    let part = cache_part_path(&cache, &oid);
    let sidecar = cache_sidecar_path(&cache, &oid);

    // GET #1 是清单，#2 是首个分片，#3 是第二个分片：截断第二个分片的传输。
    server.inject_nth(WebdavOp::Get, 3, WebdavFault::TruncateBody(5));
    let err = fetch_via_cache(&cache, &store, &oid).await.expect_err("第二个分片中断应失败");

    assert!(matches!(err, StoreError::Interrupted { .. }), "实际错误：{err}");
    assert!(err.is_resumable());
    assert!(cache.get(&oid).await.is_none(), "未完成对象不能当缓存命中");
    assert_eq!(
        tokio::fs::read(&part).await.expect("读取 dest 中已校验的分片"),
        contents[..CHUNK],
        "dest 只应包含已经校验完成的第一个分片"
    );
    let sidecar_len = tokio::fs::metadata(&sidecar).await.expect("读取当前分片 sidecar").len();
    assert!(
        sidecar_len > 0 && sidecar_len < CHUNK as u64,
        "sidecar 应保存第二个分片的部分进度，实际 {sidecar_len}"
    );
    assert_eq!(
        tokio::fs::read(&sidecar).await.expect("读取 sidecar 内容"),
        contents[CHUNK..CHUNK + sidecar_len as usize],
        "sidecar 应保存当前分片已收到的前缀"
    );

    server.clear_requests();
    let fetched = fetch_via_cache(&cache, &store, &oid).await.expect("第二次 fetch 应续传成功");
    assert!(fetched.is_cached());
    assert_eq!(tokio::fs::read(fetched.path()).await.expect("读取缓存对象"), contents);

    let chunk1_oid = Oid::parse(&sha256_hex(&contents[..CHUNK])).expect("分片 oid");
    let chunk2_oid = Oid::parse(&sha256_hex(&contents[CHUNK..2 * CHUNK])).expect("分片 oid");
    let chunk1_remote = chunk_remote_path(&chunk1_oid);
    let chunk2_remote = chunk_remote_path(&chunk2_oid);
    let requests = server.requests();
    let chunk2_gets: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "GET" && request.path == chunk2_remote)
        .collect();
    assert_eq!(chunk2_gets.len(), 1, "续传后第二个分片只应再 GET 一次");
    let expected_range = format!("bytes={sidecar_len}-");
    assert_eq!(
        header(&chunk2_gets[0].headers, "range"),
        Some(expected_range.as_str()),
        "当前分片应从 sidecar 长度继续 Range"
    );
    assert!(
        requests.iter().all(|request| !(request.method == "GET" && request.path == chunk1_remote)),
        "已校验并留在 dest 的第一个分片不应重新下载"
    );
    assert!(!part.exists(), "成功后 .part 应被 rename 进缓存");
    assert!(!sidecar.exists(), "分片完成后 sidecar 应删除");
    assert!(part_files(cache.root()).await.is_empty(), "成功后不应残留 .part");
}

/// 服务端忽略 Range 返回 200 时应从头重写；错误前缀保证只有 200 重启能成功。
#[tokio::test]
async fn given_server_ignores_range_when_direct_download_resumes_then_restarts_and_succeeds() {
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..64_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_direct(&server, &contents);
    let store = store_for(&server, None);
    let workspace = TempDir::new("netdisk-lfs-resume-ignore-direct");
    let dest = workspace.path().join("object.bin");
    let prefix = 10_usize;
    let mut wrong_prefix = contents[..prefix].to_vec();
    wrong_prefix[0] ^= 0xff;
    tokio::fs::write(&dest, wrong_prefix).await.expect("写长度相同但内容错误的已有前缀");

    server.inject_nth(WebdavOp::Get, 1, WebdavFault::IgnoreRange);
    store.fetch(&oid, &dest).await.expect("服务端忽略 Range 返回 200 时应重启并成功");

    assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
    let remote = object_remote_path(&oid);
    let requests = server.requests();
    let get = requests
        .iter()
        .find(|request| request.method == "GET" && request.path == remote)
        .expect("应发出 GET");
    let expected_range = format!("bytes={prefix}-");
    assert_eq!(
        header(&get.headers, "range"),
        Some(expected_range.as_str()),
        "客户端应仍尝试按已有前缀发送 Range"
    );
    assert!(!sidecar_for(&dest).exists(), "直接对象不应留下分片 sidecar");
}

/// 服务端忽略 Range 时应从头重写分片 sidecar；错误前缀与单次 GET 断言确保 206 续传不会误通过。
#[tokio::test]
async fn given_server_ignores_range_when_chunked_sidecar_resumes_then_restarts_current_chunk() {
    const CHUNK: usize = 16;
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..40_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_chunked(&server, &contents, CHUNK);
    let store = store_for(&server, Some(CHUNK as u64));
    let workspace = TempDir::new("netdisk-lfs-resume-ignore-chunked");
    let dest = workspace.path().join("object.bin");
    let sidecar = sidecar_for(&dest);
    let prefix = 4_usize;
    tokio::fs::write(&dest, &contents[..CHUNK]).await.expect("写已校验的首个分片");
    let mut wrong_prefix = contents[CHUNK..CHUNK + prefix].to_vec();
    wrong_prefix[0] ^= 0xff;
    tokio::fs::write(&sidecar, wrong_prefix).await.expect("写长度相同但内容错误的当前分片前缀");

    // GET #1 是清单；dest 已有首个分片，不再下载它；GET #2 是第二个分片。
    server.inject_nth(WebdavOp::Get, 2, WebdavFault::IgnoreRange);
    store.fetch(&oid, &dest).await.expect("忽略 Range 返回 200 时应从头重写当前分片");

    assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
    let chunk2_oid = Oid::parse(&sha256_hex(&contents[CHUNK..2 * CHUNK])).expect("分片 oid");
    let chunk2_remote = chunk_remote_path(&chunk2_oid);
    let requests = server.requests();
    let gets: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "GET" && request.path == chunk2_remote)
        .collect();
    assert_eq!(gets.len(), 1, "第二个分片应只发一次 GET");
    let expected_range = format!("bytes={prefix}-");
    assert_eq!(
        header(&gets[0].headers, "range"),
        Some(expected_range.as_str()),
        "客户端应尝试从 sidecar 长度续传"
    );
    assert!(!sidecar.exists(), "成功后 sidecar 应删除");
}

/// 本地已有的完整直接对象在服务端返回 416 时视为已完成并通过哈希复核。
#[tokio::test]
async fn given_complete_dest_when_get_returns_416_then_direct_fetch_succeeds() {
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..32_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_direct(&server, &contents);
    let store = store_for(&server, None);
    let workspace = TempDir::new("netdisk-lfs-resume-416-complete");
    let dest = workspace.path().join("object.bin");
    tokio::fs::write(&dest, &contents).await.expect("写完整本地文件");

    store.fetch(&oid, &dest).await.expect("416 且本地已完整时应视为成功");

    assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
    let remote = object_remote_path(&oid);
    let requests = server.requests();
    let get = requests
        .iter()
        .find(|request| request.method == "GET" && request.path == remote)
        .expect("应发出带 Range 的 GET");
    let expected_range = format!("bytes={}-", contents.len());
    assert_eq!(header(&get.headers, "range"), Some(expected_range.as_str()));
}

/// 本地目标超过对象大小导致 416 越界时按永久错误失败并清理 dest 与 sidecar。
#[tokio::test]
async fn given_oversized_dest_when_get_returns_416_then_fetch_errors_and_cleans_cleanup() {
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..32_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_direct(&server, &contents);
    let store = store_for(&server, None);
    let workspace = TempDir::new("netdisk-lfs-resume-416-out-of-range");
    let dest = workspace.path().join("object.bin");
    let mut oversized = contents.clone();
    oversized.push(b'#');
    tokio::fs::write(&dest, &oversized).await.expect("写越界本地文件");

    let err = store.fetch(&oid, &dest).await.expect_err("越界 416 不能当成功");

    assert!(!err.is_resumable(), "416 越界是永久错误：{err}");
    assert!(!dest.exists(), "永久错误必须清理本地目标");
    assert!(!sidecar_for(&dest).exists(), "永久错误不能留下 sidecar");
    assert!(part_files(workspace.path()).await.is_empty());
}

/// 分片内容损坏时返回 `HashMismatch`，缓存 `.part` 与 sidecar 都被删除且不入索引。
#[tokio::test]
async fn given_corrupt_chunk_when_cache_fetch_then_hash_mismatch_and_part_and_sidecar_removed() {
    const CHUNK: usize = 16;
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..40_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_chunked(&server, &contents, CHUNK);
    let chunk0_oid = Oid::parse(&sha256_hex(&contents[..CHUNK])).expect("分片 oid");
    let mut corrupted = contents[..CHUNK].to_vec();
    corrupted[0] ^= 0xff;
    server.seed_file(&chunk_remote_path(&chunk0_oid), corrupted);
    let store = store_for(&server, Some(CHUNK as u64));
    let workspace = TempDir::new("netdisk-lfs-resume-corrupt-chunk");
    let cache = open_cache(workspace.path(), 1 << 20).await;
    let part = cache_part_path(&cache, &oid);
    let sidecar = cache_sidecar_path(&cache, &oid);

    let err = fetch_via_cache(&cache, &store, &oid).await.expect_err("坏分片应报哈希不符");

    assert!(
        matches!(&err, StoreError::HashMismatch { oid, .. } if oid == &chunk0_oid),
        "实际错误：{err}"
    );
    assert!(!err.is_resumable());
    assert!(!part.exists(), "不可续传失败必须删除缓存 .part");
    assert!(!sidecar.exists(), "不可续传失败必须删除当前分片 sidecar");
    assert!(part_files(cache.root()).await.is_empty());
    assert_eq!(cache.len(), 0, "失败结果不得进入缓存索引");
}

/// 各分片自身合法但拼接后整对象哈希不符时返回 `HashMismatch` 并清理本地文件。
#[tokio::test]
async fn given_concatenated_chunks_not_matching_oid_when_fetch_then_hash_mismatch_and_cleanup() {
    const CHUNK: usize = 16;
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..32_u16).map(|index| (index % 251) as u8).collect();
    let wrong_oid = Oid::parse(&"f".repeat(64)).expect("合法 oid");
    seed_chunked_for_oid(&server, &contents, CHUNK, &wrong_oid);
    let store = store_for(&server, Some(CHUNK as u64));
    let workspace = TempDir::new("netdisk-lfs-resume-object-hash");
    let dest = workspace.path().join("object.bin");

    let err = store.fetch(&wrong_oid, &dest).await.expect_err("整对象哈希不符应报错");

    assert!(
        matches!(&err, StoreError::HashMismatch { oid, .. } if oid == &wrong_oid),
        "实际错误：{err}"
    );
    assert!(!err.is_resumable());
    assert!(!dest.exists(), "整对象哈希不符必须清理 dest");
    assert!(!sidecar_for(&dest).exists(), "整对象哈希不符必须清理 sidecar");
}

/// 清单损坏属于永久错误，缓存 `.part` 与 sidecar 都被删除且不入索引。
#[tokio::test]
async fn given_corrupt_manifest_when_cache_fetch_then_backend_error_and_partial_files_removed() {
    let server = FakeWebdav::start().await;
    let oid = Oid::parse(&"a".repeat(64)).expect("合法 oid");
    server.seed_file(&manifest_remote_path(&oid), b"{not valid json".to_vec());
    let store = store_for(&server, None);
    let workspace = TempDir::new("netdisk-lfs-resume-corrupt-manifest");
    let cache = open_cache(workspace.path(), 1 << 20).await;
    let part = cache_part_path(&cache, &oid);
    let sidecar = sidecar_for(&part);
    if let Some(parent) = part.parent() {
        tokio::fs::create_dir_all(parent).await.expect("建缓存分片目录");
    }
    tokio::fs::write(&part, b"partial").await.expect("写历史 .part");
    tokio::fs::write(&sidecar, b"stale sidecar").await.expect("写历史 sidecar");

    let err = fetch_via_cache(&cache, &store, &oid).await.expect_err("损坏清单应报错");

    assert!(matches!(err, StoreError::Backend { .. }), "损坏清单应是永久错误：{err}");
    assert!(!err.is_resumable());
    assert!(!part.exists(), "损坏清单是永久错误，必须删除 .part");
    assert!(!sidecar.exists(), "损坏清单是永久错误，必须删除 sidecar");
    assert!(part_files(cache.root()).await.is_empty());
    assert_eq!(cache.len(), 0);
}

/// 对象不存在时返回 `NotFound`，并清理已存在的 `.part` 与 sidecar。
#[tokio::test]
async fn given_missing_object_when_cache_fetch_then_not_found_and_partial_files_removed() {
    let server = FakeWebdav::start().await;
    let oid = Oid::parse(&"b".repeat(64)).expect("合法 oid");
    let store = store_for(&server, None);
    let workspace = TempDir::new("netdisk-lfs-resume-not-found");
    let cache = open_cache(workspace.path(), 1 << 20).await;
    let part = cache_part_path(&cache, &oid);
    let sidecar = sidecar_for(&part);
    if let Some(parent) = part.parent() {
        tokio::fs::create_dir_all(parent).await.expect("建缓存分片目录");
    }
    tokio::fs::write(&part, b"partial").await.expect("写历史 .part");
    tokio::fs::write(&sidecar, b"stale sidecar").await.expect("写历史 sidecar");

    let err = fetch_via_cache(&cache, &store, &oid).await.expect_err("缺失对象应报 NotFound");

    assert!(matches!(err, StoreError::NotFound { .. }), "实际错误：{err}");
    assert!(!err.is_resumable());
    assert!(!part.exists(), "NotFound 必须删除 .part");
    assert!(!sidecar.exists(), "NotFound 必须删除 sidecar");
    assert!(part_files(cache.root()).await.is_empty());
    assert_eq!(cache.len(), 0);
}

/// 通过缓存闭包验证可续传失败保留 `.part`、不可续传失败删除 `.part` 的差异。
#[tokio::test]
async fn given_resumable_or_permanent_cache_failure_then_part_is_kept_or_deleted() {
    let workspace = TempDir::new("netdisk-lfs-resume-cache-policy");
    let cache = open_cache(workspace.path(), 1 << 20).await;
    let oid = Oid::parse(&sha256_hex(b"cache policy payload")).expect("合法 oid");
    let part = cache_part_path(&cache, &oid);

    let err = cache
        .fetch_once(&oid, |part| async move {
            tokio::fs::write(&part, b"partial")
                .await
                .map_err(|error| StoreError::io(&part, error))?;
            Err(StoreError::Interrupted { message: "模拟传输中断".to_owned(), source: None })
        })
        .await
        .expect_err("可续传失败应返回错误");

    assert!(err.is_resumable(), "实际错误：{err}");
    assert_eq!(
        tokio::fs::read(&part).await.expect("读取保留的 .part"),
        b"partial",
        "可续传失败必须保留已写入的 .part"
    );
    assert!(cache.get(&oid).await.is_none(), "保留的 .part 不能被当成缓存命中");

    let mismatch_oid = oid.clone();
    let err = cache
        .fetch_once(&oid, move |part| async move {
            tokio::fs::write(&part, b"bad").await.map_err(|error| StoreError::io(&part, error))?;
            Err(StoreError::HashMismatch { oid: mismatch_oid, actual: sha256_hex(b"bad") })
        })
        .await
        .expect_err("不可续传失败应删除 .part");

    assert!(!err.is_resumable(), "实际错误：{err}");
    assert!(!part.exists(), "不可续传失败必须删除 .part");
    assert!(part_files(cache.root()).await.is_empty(), "不可续传失败不能留下 .part");
    assert_eq!(cache.len(), 0);
}

/// 启动清理会删除超龄的分片 sidecar（后缀同为 `.part`）。
#[tokio::test]
async fn given_stale_chunk_sidecar_when_cache_sweep_then_it_is_removed() {
    let workspace = TempDir::new("netdisk-lfs-resume-sweep");
    let cache = open_cache(workspace.path(), 1 << 20).await;
    let oid = Oid::parse(&sha256_hex(b"sweep sidecar")).expect("合法 oid");
    let sidecar = cache_sidecar_path(&cache, &oid);
    if let Some(parent) = sidecar.parent() {
        tokio::fs::create_dir_all(parent).await.expect("建缓存分片目录");
    }
    tokio::fs::write(&sidecar, b"stale").await.expect("写超龄 sidecar");
    set_mtime_ago(&sidecar, Duration::from_secs(2 * 3600));

    let report = cache.sweep(&[]).await;

    assert!(!sidecar.exists(), "启动清理必须覆盖 sidecar（后缀同为 .part）");
    assert_eq!(report.stale_parts, 1);
    assert_eq!(report.stale_bytes, b"stale".len() as u64);
}

/// 429 可续传失败保留已有 `.part`，随后的永久 403 删除它。
#[tokio::test]
async fn given_retryable_status_then_cache_keeps_part_and_permanent_403_deletes_it() {
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..32_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_direct(&server, &contents);
    let store = store_for(&server, None);
    let workspace = TempDir::new("netdisk-lfs-resume-status");
    let cache = open_cache(workspace.path(), 1 << 20).await;
    let part = cache_part_path(&cache, &oid);
    if let Some(parent) = part.parent() {
        tokio::fs::create_dir_all(parent).await.expect("建缓存分片目录");
    }
    let prefix = 8_usize;
    tokio::fs::write(&part, &contents[..prefix]).await.expect("写已有前缀");

    server.inject_nth(WebdavOp::Get, 1, WebdavFault::Status(StatusCode::TOO_MANY_REQUESTS));
    let err = fetch_via_cache(&cache, &store, &oid).await.expect_err("429 应失败");
    assert!(matches!(err, StoreError::Interrupted { .. }), "429 应可续传：{err}");
    assert_eq!(
        tokio::fs::read(&part).await.expect("读取保留的 .part"),
        contents[..prefix],
        "429 属于可续传失败，已有前缀必须保留"
    );

    server.inject_next(WebdavOp::Get, WebdavFault::Status(StatusCode::FORBIDDEN));
    let err = fetch_via_cache(&cache, &store, &oid).await.expect_err("403 应失败");
    assert!(matches!(err, StoreError::Backend { .. }), "403 应是永久后端错误：{err}");
    assert!(!err.is_resumable());
    assert!(!part.exists(), "永久 4xx 必须删除 .part");
    assert!(part_files(cache.root()).await.is_empty());
    assert_eq!(cache.len(), 0);
}

/// sidecar 已有完整分片时直接校验并追加到 dest，不为当前分片发网络请求。
#[tokio::test]
async fn given_complete_chunk_sidecar_when_fetch_then_appends_without_redownload() {
    const CHUNK: usize = 16;
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..40_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_chunked(&server, &contents, CHUNK);
    let store = store_for(&server, Some(CHUNK as u64));
    let workspace = TempDir::new("netdisk-lfs-resume-416-chunk-complete");
    let dest = workspace.path().join("object.bin");
    let sidecar = sidecar_for(&dest);
    tokio::fs::write(&dest, &contents[..CHUNK]).await.expect("写已校验的首个分片");
    tokio::fs::write(&sidecar, &contents[CHUNK..2 * CHUNK])
        .await
        .expect("写完整的当前分片 sidecar");

    store.fetch(&oid, &dest).await.expect("sidecar 已完整时应校验后直接追加");

    assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
    let chunk2_oid = Oid::parse(&sha256_hex(&contents[CHUNK..2 * CHUNK])).expect("分片 oid");
    let chunk2_remote = chunk_remote_path(&chunk2_oid);
    let requests = server.requests();
    let gets: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "GET" && request.path == chunk2_remote)
        .collect();
    assert!(gets.is_empty(), "完整 sidecar 不应为当前分片发起下载");
    assert!(!sidecar.exists(), "分片追加后 sidecar 应删除");
}

/// sidecar 超过当前分片大小时丢弃并重新下载，不能把越界 Range 当永久错误。
#[tokio::test]
async fn given_oversized_chunk_sidecar_when_fetch_then_resets_and_redownloads() {
    const CHUNK: usize = 16;
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..40_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_chunked(&server, &contents, CHUNK);
    let store = store_for(&server, Some(CHUNK as u64));
    let workspace = TempDir::new("netdisk-lfs-resume-416-chunk-oversized");
    let dest = workspace.path().join("object.bin");
    let sidecar = sidecar_for(&dest);
    tokio::fs::write(&dest, &contents[..CHUNK]).await.expect("写已校验的首个分片");
    let mut oversized = contents[CHUNK..2 * CHUNK].to_vec();
    oversized.push(b'#');
    tokio::fs::write(&sidecar, oversized).await.expect("写越界的当前分片 sidecar");

    store.fetch(&oid, &dest).await.expect("超长 sidecar 应被重置并重新下载当前分片");

    assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
    let chunk2_oid = Oid::parse(&sha256_hex(&contents[CHUNK..2 * CHUNK])).expect("分片 oid");
    let chunk2_remote = chunk_remote_path(&chunk2_oid);
    let requests = server.requests();
    let gets: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "GET" && request.path == chunk2_remote)
        .collect();
    assert_eq!(gets.len(), 1, "超长 sidecar 重置后应重新下载一次当前分片");
    assert_eq!(header(&gets[0].headers, "range"), None, "重置后的 sidecar 应从零下载");
    assert!(!sidecar.exists(), "成功后 sidecar 应删除");
}

/// dest 中已落盘分片损坏时截断回其起点并从远端重新下载。
#[tokio::test]
async fn given_corrupt_completed_chunk_in_dest_when_fetch_then_truncates_and_redownloads() {
    const CHUNK: usize = 16;
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..40_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_chunked(&server, &contents, CHUNK);
    let store = store_for(&server, Some(CHUNK as u64));
    let workspace = TempDir::new("netdisk-lfs-resume-corrupt-prefix");
    let dest = workspace.path().join("object.bin");
    let mut corrupted_prefix = contents[..CHUNK].to_vec();
    corrupted_prefix[0] ^= 0xff;
    tokio::fs::write(&dest, corrupted_prefix).await.expect("写损坏的已落盘分片");

    store.fetch(&oid, &dest).await.expect("已落盘分片损坏时截断重下应恢复");

    assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
    let chunk0_oid = Oid::parse(&sha256_hex(&contents[..CHUNK])).expect("分片 oid");
    let chunk0_remote = chunk_remote_path(&chunk0_oid);
    assert!(
        server
            .requests()
            .iter()
            .any(|request| request.method == "GET" && request.path == chunk0_remote),
        "损坏的首个分片应从远端重新下载"
    );
    assert!(!sidecar_for(&dest).exists(), "成功后不应残留 sidecar");
}

/// 取消进行中的 `fetch_once` 后必须删除 `.part` 与 sidecar，且不留下缓存索引。
#[tokio::test]
async fn given_fetch_future_cancelled_mid_download_then_part_and_sidecar_removed_without_cache_entry()
 {
    let workspace = TempDir::new("netdisk-lfs-resume-cancel");
    let cache = Arc::new(open_cache(workspace.path(), 1 << 20).await);
    let oid = Oid::parse(&sha256_hex(b"cancel payload")).expect("合法 oid");
    let part = cache_part_path(&cache, &oid);
    let sidecar = cache_sidecar_path(&cache, &oid);
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let cache_for_task = Arc::clone(&cache);
    let oid_for_task = oid.clone();
    let task = tokio::spawn(async move {
        cache_for_task
            .fetch_once(&oid_for_task, |part| async move {
                tokio::fs::write(&part, b"partial")
                    .await
                    .map_err(|error| StoreError::io(&part, error))?;
                let sidecar = sidecar_for(&part);
                tokio::fs::write(&sidecar, b"sidecar")
                    .await
                    .map_err(|error| StoreError::io(&sidecar, error))?;
                let _ = started_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
            .await
    });

    started_rx.await.expect("下载应已开始并写入部分文件");
    assert!(part.exists() && sidecar.exists(), "取消前 .part 与 sidecar 应存在");
    task.abort();
    let _ = task.await;

    assert!(!part.exists(), "取消后必须删除 .part");
    assert!(!sidecar.exists(), "取消后必须删除分片 sidecar");
    assert_eq!(cache.len(), 0, "取消的下载不能进入缓存索引");
    assert!(cache.get(&oid).await.is_none(), "取消的下载不能被当成命中");
    assert!(part_files(cache.root()).await.is_empty());
    drop(release_tx);
}

/// 已有保留 `.part` 时，同 oid 的并发 fetch 仍只触发一次下载且续传不被截断。
#[tokio::test]
async fn given_retained_part_when_two_fetches_concurrently_then_single_flight_resumes_once() {
    let workspace = TempDir::new("netdisk-lfs-resume-concurrent");
    let cache = open_cache(workspace.path(), 1 << 20).await;
    let contents = b"concurrent retained part".to_vec();
    let oid = Oid::parse(&sha256_hex(&contents)).expect("合法 oid");
    let prefix = contents[..8].to_vec();
    let part = cache_part_path(&cache, &oid);
    if let Some(parent) = part.parent() {
        tokio::fs::create_dir_all(parent).await.expect("建缓存分片目录");
    }
    tokio::fs::write(&part, &prefix).await.expect("写保留的 .part 前缀");
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_prefix = Arc::new(AtomicBool::new(false));
    let first = cache.fetch_once(&oid, {
        let calls = Arc::clone(&calls);
        let saw_prefix = Arc::clone(&saw_prefix);
        let prefix = prefix.clone();
        let contents = contents.clone();
        move |part| simulated_resume_fetch(part, calls, saw_prefix, prefix, contents)
    });
    let second = cache.fetch_once(&oid, {
        let calls = Arc::clone(&calls);
        let saw_prefix = Arc::clone(&saw_prefix);
        let prefix = prefix.clone();
        let contents = contents.clone();
        move |part| simulated_resume_fetch(part, calls, saw_prefix, prefix, contents)
    });

    let (first, second) = tokio::join!(first, second);
    let first = first.expect("第一个并发 fetch 应成功");
    let second = second.expect("第二个并发 fetch 应成功");

    assert_eq!(calls.load(Ordering::SeqCst), 1, "同一 oid 只能触发一次真实下载");
    assert!(saw_prefix.load(Ordering::SeqCst), "下载应看到并复用保留的 .part 前缀");
    assert_eq!(tokio::fs::read(first.path()).await.expect("读取缓存对象"), contents);
    assert_eq!(tokio::fs::read(second.path()).await.expect("读取缓存对象"), contents);
    assert!(!part.exists(), "成功后保留的 .part 应被 rename 进缓存");
    assert!(part_files(cache.root()).await.is_empty());
}

/// 重新打开缓存时保留的 `.part`/sidecar 不被索引，下一次 fetch 仍能读取保留前缀。
#[tokio::test]
async fn given_cache_reopened_over_retained_part_and_sidecar_then_not_indexed_and_fetch_resumes() {
    let workspace = TempDir::new("netdisk-lfs-resume-reopen");
    let config = CacheConfig { dir: workspace.path().join("cache"), max_bytes: 1 << 20 };
    let contents = b"reopen resume payload".to_vec();
    let oid = Oid::parse(&sha256_hex(&contents)).expect("合法 oid");
    let prefix = contents[..8].to_vec();
    let cache = Cache::open(&config).await;
    let part = cache_part_path(&cache, &oid);
    let sidecar = cache_sidecar_path(&cache, &oid);
    if let Some(parent) = part.parent() {
        tokio::fs::create_dir_all(parent).await.expect("建缓存分片目录");
    }
    tokio::fs::write(&part, &prefix).await.expect("写保留的 .part");
    tokio::fs::write(&sidecar, b"stale sidecar").await.expect("写遗留 sidecar");
    drop(cache);

    let reopened = Cache::open(&config).await;
    assert_eq!(reopened.len(), 0, "保留的 .part/sidecar 不能被索引为缓存对象");
    assert!(reopened.get(&oid).await.is_none(), "保留的 .part/sidecar 不能命中缓存");
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_prefix = Arc::new(AtomicBool::new(false));
    let fetched = reopened
        .fetch_once(&oid, {
            let calls = Arc::clone(&calls);
            let saw_prefix = Arc::clone(&saw_prefix);
            let prefix = prefix.clone();
            let contents = contents.clone();
            move |part| simulated_resume_fetch(part, calls, saw_prefix, prefix, contents)
        })
        .await
        .expect("重开后的 fetch 应成功");

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(saw_prefix.load(Ordering::SeqCst), "下一次 fetch 应看到保留的 .part 前缀");
    assert!(fetched.is_cached());
    assert_eq!(tokio::fs::read(fetched.path()).await.expect("读取缓存对象"), contents);
    assert!(!sidecar.exists(), "成功路径应清理遗留 sidecar");
    assert!(part_files(reopened.root()).await.is_empty());
}

/// 可续传失败保留的多个 partial 超出缓存预算时，按最旧 mtime 淘汰直到回到预算内。
#[tokio::test]
async fn given_retained_partials_exceed_budget_when_fetch_fails_then_oldest_partial_evicted() {
    let workspace = TempDir::new("netdisk-lfs-resume-partial-budget");
    let cache = open_cache(workspace.path(), 100).await;
    let first_oid = Oid::parse(&"1".repeat(64)).expect("合法 oid");
    let second_oid = Oid::parse(&"2".repeat(64)).expect("合法 oid");
    let first_part = cache_part_path(&cache, &first_oid);
    let second_part = cache_part_path(&cache, &second_oid);

    let err = cache
        .fetch_once(&first_oid, |part| async move {
            tokio::fs::write(&part, vec![b'a'; 80])
                .await
                .map_err(|error| StoreError::io(&part, error))?;
            Err(StoreError::Interrupted { message: "第一次中断".to_owned(), source: None })
        })
        .await
        .expect_err("第一次可续传失败应返回错误");
    assert!(err.is_resumable());
    assert!(first_part.exists());
    set_mtime_ago(&first_part, Duration::from_secs(60));

    let err = cache
        .fetch_once(&second_oid, |part| async move {
            tokio::fs::write(&part, vec![b'b'; 80])
                .await
                .map_err(|error| StoreError::io(&part, error))?;
            Err(StoreError::Interrupted { message: "第二次中断".to_owned(), source: None })
        })
        .await
        .expect_err("第二次可续传失败应返回错误");
    assert!(err.is_resumable());

    assert!(!first_part.exists(), "更旧的保留 partial 应被预算淘汰");
    assert!(second_part.exists(), "较新的保留 partial 应仍在预算内");
    let retained: u64 = part_files(cache.root())
        .await
        .iter()
        .map(|path| std::fs::metadata(path).expect("读取 partial 元数据").len())
        .sum();
    assert!(retained <= 100, "保留的 partial 总量应回到预算内，实际 {retained}");
}

/// 完整缓存对象已占用预算时，新保留的 partial 计入预算并被淘汰。
#[tokio::test]
async fn given_complete_object_uses_budget_when_failure_retains_partial_then_partial_evicted() {
    let workspace = TempDir::new("netdisk-lfs-resume-budget-with-object");
    let cache = open_cache(workspace.path(), 100).await;
    let cached = vec![b'c'; 70];
    let cached_oid = Oid::parse(&sha256_hex(&cached)).expect("合法 oid");
    let fetched = cache
        .fetch_once(&cached_oid, {
            let cached = cached.clone();
            move |part| async move {
                tokio::fs::write(&part, cached).await.map_err(|error| StoreError::io(&part, error))
            }
        })
        .await
        .expect("写入缓存对象");
    assert!(fetched.is_cached());
    let failing_oid = Oid::parse(&"3".repeat(64)).expect("合法 oid");
    let partial = cache_part_path(&cache, &failing_oid);

    let err = cache
        .fetch_once(&failing_oid, |part| async move {
            tokio::fs::write(&part, vec![b'd'; 50])
                .await
                .map_err(|error| StoreError::io(&part, error))?;
            Err(StoreError::Interrupted { message: "中断".to_owned(), source: None })
        })
        .await
        .expect_err("可续传失败应返回错误");
    assert!(err.is_resumable());

    assert!(!partial.exists(), "计入完整对象后超出预算的 partial 应被淘汰");
    assert!(cache.get(&cached_oid).await.is_some(), "撤销 partial 后完整对象仍在预算内");
}

/// Range 请求收到被截断的 206 响应后保留已写前缀，第二次 fetch 从新长度续传成功。
#[tokio::test]
async fn given_range_download_truncated_when_cache_fetches_again_then_resumes_from_new_length() {
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..96_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_direct(&server, &contents);
    let store = store_for(&server, None);
    let workspace = TempDir::new("netdisk-lfs-resume-range-truncate");
    let cache = open_cache(workspace.path(), 1 << 20).await;
    let part = cache_part_path(&cache, &oid);
    if let Some(parent) = part.parent() {
        tokio::fs::create_dir_all(parent).await.expect("建缓存分片目录");
    }
    let initial = 10_usize;
    tokio::fs::write(&part, &contents[..initial]).await.expect("写已有前缀");

    server.inject_nth(WebdavOp::Get, 1, WebdavFault::TruncateBody(5));
    let err = fetch_via_cache(&cache, &store, &oid).await.expect_err("Range 响应截断应失败");
    assert!(matches!(err, StoreError::Interrupted { .. }), "实际错误：{err}");
    let part_len = tokio::fs::metadata(&part).await.expect("读取 .part").len();
    assert!(part_len >= initial as u64, "已有前缀不能因截断被缩短，实际 {part_len}");
    assert!(part_len <= (initial + 5) as u64, "最多只应多写入截断响应收到的 5 字节");
    assert_eq!(
        tokio::fs::read(&part).await.expect("读取保留的 .part"),
        contents[..part_len as usize],
        "保留的 .part 应是已收到的有效前缀"
    );

    server.clear_requests();
    let fetched = fetch_via_cache(&cache, &store, &oid).await.expect("第二次 fetch 应续传成功");
    assert_eq!(tokio::fs::read(fetched.path()).await.expect("读取缓存对象"), contents);
    let remote = object_remote_path(&oid);
    let requests = server.requests();
    let get = requests
        .iter()
        .find(|request| request.method == "GET" && request.path == remote)
        .expect("第二次 fetch 应发出 GET");
    let expected_range = format!("bytes={part_len}-");
    assert_eq!(
        header(&get.headers, "range"),
        Some(expected_range.as_str()),
        "第二次请求应从截断后保留的新长度续传"
    );
}

/// 写满 size 但哈希不符的遗留 sidecar 应先截断 dest、删除 sidecar 并重新下载分片。
#[tokio::test]
async fn given_full_stale_sidecar_with_wrong_hash_when_fetch_then_retries_remote_chunk() {
    const CHUNK: usize = 16;
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..40_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_chunked(&server, &contents, CHUNK);
    let store = store_for(&server, Some(CHUNK as u64));
    let workspace = TempDir::new("netdisk-lfs-resume-stale-full-sidecar");
    let dest = workspace.path().join("object.bin");
    let sidecar = sidecar_for(&dest);
    tokio::fs::write(&dest, &contents[..CHUNK]).await.expect("写已校验的首个分片");
    let mut stale = contents[CHUNK..2 * CHUNK].to_vec();
    stale[0] ^= 0xff;
    tokio::fs::write(&sidecar, stale).await.expect("写哈希不符的完整 sidecar");

    store.fetch(&oid, &dest).await.expect("完整 sidecar 哈希不符时应重试远端分片并成功");

    assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
    let chunk2_oid = Oid::parse(&sha256_hex(&contents[CHUNK..2 * CHUNK])).expect("分片 oid");
    let chunk2_remote = chunk_remote_path(&chunk2_oid);
    let requests = server.requests();
    let gets: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "GET" && request.path == chunk2_remote)
        .collect();
    assert_eq!(gets.len(), 1, "遗留 sidecar 不应先产生网络请求，重试后只应下载一次");
    assert!(!sidecar.exists(), "成功后 sidecar 应删除");
}

/// dest 停在分片中间时截断到上一个分片边界，再从当前分片起点重新下载。
#[tokio::test]
async fn given_dest_ends_mid_chunk_when_fetch_then_truncates_and_downloads_remaining() {
    const CHUNK: usize = 16;
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..40_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_chunked(&server, &contents, CHUNK);
    let store = store_for(&server, Some(CHUNK as u64));
    let workspace = TempDir::new("netdisk-lfs-resume-mid-chunk");
    let dest = workspace.path().join("object.bin");
    tokio::fs::write(&dest, &contents[..CHUNK + 5]).await.expect("写停在分片中间的 dest");

    store.fetch(&oid, &dest).await.expect("分片中间的尾字节应被截断并重新下载");

    assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
    let chunk2_oid = Oid::parse(&sha256_hex(&contents[CHUNK..2 * CHUNK])).expect("分片 oid");
    let chunk2_remote = chunk_remote_path(&chunk2_oid);
    let requests = server.requests();
    let get = requests
        .iter()
        .find(|request| request.method == "GET" && request.path == chunk2_remote)
        .expect("第二个分片应重新下载");
    assert_eq!(header(&get.headers, "range"), None, "分片中间状态应被截断而非按 Range 续传");
    assert!(!sidecar_for(&dest).exists(), "成功后不应残留 sidecar");
}

/// dest 已超过清单声明的对象大小时按对象损坏的永久错误失败并清理本地文件。
#[tokio::test]
async fn given_dest_larger_than_manifest_when_fetch_then_corrupt_error_and_cleaned() {
    const CHUNK: usize = 16;
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..40_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_chunked(&server, &contents, CHUNK);
    let store = store_for(&server, Some(CHUNK as u64));
    let workspace = TempDir::new("netdisk-lfs-resume-oversized-dest");
    let dest = workspace.path().join("object.bin");
    let mut oversized = contents.clone();
    oversized.push(b'#');
    tokio::fs::write(&dest, oversized).await.expect("写超过对象大小的 dest");

    let err = store.fetch(&oid, &dest).await.expect_err("dest 超过对象大小应报损坏");

    assert!(matches!(err, StoreError::Backend { .. }), "实际错误：{err}");
    assert!(!err.is_resumable());
    assert!(!dest.exists(), "永久错误必须清理 dest");
    assert!(!sidecar_for(&dest).exists(), "永久错误必须清理 sidecar");
}

/// 所有分片已在 dest 且遗留 sidecar 时应直接校验成功并清掉 sidecar，不重新下载分片。
#[tokio::test]
async fn given_all_chunks_in_dest_with_leftover_sidecar_when_fetch_then_succeeds_and_cleans() {
    const CHUNK: usize = 16;
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..40_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_chunked(&server, &contents, CHUNK);
    let store = store_for(&server, Some(CHUNK as u64));
    let workspace = TempDir::new("netdisk-lfs-resume-all-chunks-sidecar");
    let dest = workspace.path().join("object.bin");
    let sidecar = sidecar_for(&dest);
    tokio::fs::write(&dest, &contents).await.expect("写完整 dest");
    tokio::fs::write(&sidecar, b"stale").await.expect("写遗留 sidecar");

    store.fetch(&oid, &dest).await.expect("全部分片已在 dest 时应直接成功");

    assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
    let chunk0_oid = Oid::parse(&sha256_hex(&contents[..CHUNK])).expect("分片 oid");
    let chunk0_remote = chunk_remote_path(&chunk0_oid);
    assert!(
        server
            .requests()
            .iter()
            .all(|request| !(request.method == "GET" && request.path == chunk0_remote)),
        "全部分片已在 dest 时不应重新下载分片"
    );
    assert!(!sidecar.exists(), "成功后遗留 sidecar 应清理");
}

/// 直接对象成功下载后也要清理之前可能残留的分片 sidecar。
#[tokio::test]
async fn given_stale_sidecar_when_direct_fetch_succeeds_then_sidecar_removed() {
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..32_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_direct(&server, &contents);
    let store = store_for(&server, None);
    let workspace = TempDir::new("netdisk-lfs-resume-direct-stale-sidecar");
    let dest = workspace.path().join("object.bin");
    let sidecar = sidecar_for(&dest);
    tokio::fs::write(&sidecar, b"stale sidecar").await.expect("写遗留 sidecar");

    store.fetch(&oid, &dest).await.expect("直接对象应正常下载");

    assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
    assert!(!sidecar.exists(), "直接对象成功后应清理遗留 sidecar");
}
