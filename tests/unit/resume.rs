//! 下载断点续传测试：真实 `WebdavClient` / `WebdavBlobStore` + `FakeWebdav` 与
//! `CasStore` / `Cache` 组合，覆盖直接对象与分片对象的跨请求续传、Range 被忽略、
//! 416、哈希不符、损坏清单、NotFound 以及可续传/不可续传失败的 `.part` 清理。

use std::path::{Path, PathBuf};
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

async fn open_cache(workspace: &Path, max_bytes: u64) -> Cache {
    Cache::open(&CacheConfig { dir: workspace.join("cache"), max_bytes }).await
}

fn cache_part_path(cache: &Cache, oid: &Oid) -> PathBuf {
    cache.path(oid).with_extension("part")
}

/// 分片下载 sidecar 的路径约定：dest 同目录、文件名追加 `.chunks.part`。
fn sidecar_for(dest: &Path) -> PathBuf {
    let mut path = dest.as_os_str().to_os_string();
    path.push(".chunks.part");
    PathBuf::from(path)
}

fn cache_sidecar_path(cache: &Cache, oid: &Oid) -> PathBuf {
    sidecar_for(&cache_part_path(cache, oid))
}

fn object_remote_path(oid: &Oid) -> String {
    format!("{OBJECTS_ROOT}/{}", object_path(oid))
}

fn manifest_remote_path(oid: &Oid) -> String {
    format!("{OBJECTS_ROOT}/{}", manifest_path(oid))
}

fn chunk_remote_path(chunk_oid: &Oid) -> String {
    format!("{OBJECTS_ROOT}/{}", chunk_path(chunk_oid))
}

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

fn seed_chunked(server: &FakeWebdav, data: &[u8], chunk_size: usize) -> Oid {
    let oid = Oid::parse(&sha256_hex(data)).expect("合法 oid");
    seed_chunked_for_oid(server, data, chunk_size, &oid);
    oid
}

async fn fetch_via_cache(
    cache: &Cache,
    store: &CasStore<WebdavBlobStore>,
    oid: &Oid,
) -> Result<CachedFile, StoreError> {
    cache.fetch_once(oid, |part| async move { store.fetch(oid, &part).await }).await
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

fn set_mtime_ago(path: &Path, age: Duration) {
    let file = std::fs::File::options().write(true).open(path).expect("打开待改 mtime 的文件");
    let when = SystemTime::now().checked_sub(age).expect("时间可回退");
    file.set_times(std::fs::FileTimes::new().set_modified(when)).expect("修改 mtime");
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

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

#[tokio::test]
async fn given_server_ignores_range_when_direct_download_resumes_then_restarts_and_succeeds() {
    let server = FakeWebdav::start().await;
    let contents: Vec<u8> = (0..64_u16).map(|index| (index % 251) as u8).collect();
    let oid = seed_direct(&server, &contents);
    let store = store_for(&server, None);
    let workspace = TempDir::new("netdisk-lfs-resume-ignore-direct");
    let dest = workspace.path().join("object.bin");
    let prefix = 10_usize;
    tokio::fs::write(&dest, &contents[..prefix]).await.expect("写已有前缀");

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
    tokio::fs::write(&sidecar, &contents[CHUNK..CHUNK + prefix]).await.expect("写当前分片前缀");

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

#[tokio::test]
async fn given_complete_chunk_sidecar_when_get_returns_416_then_chunk_is_appended() {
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

    store.fetch(&oid, &dest).await.expect("sidecar 已完整时 416 应视为当前分片完成");

    assert_eq!(tokio::fs::read(&dest).await.expect("读取下载结果"), contents);
    let chunk2_oid = Oid::parse(&sha256_hex(&contents[CHUNK..2 * CHUNK])).expect("分片 oid");
    let chunk2_remote = chunk_remote_path(&chunk2_oid);
    let requests = server.requests();
    let gets: Vec<_> = requests
        .iter()
        .filter(|request| request.method == "GET" && request.path == chunk2_remote)
        .collect();
    assert_eq!(gets.len(), 1, "完整 sidecar 只需一次 416 探测，不应重新下载");
    let expected_range = format!("bytes={CHUNK}-");
    assert_eq!(header(&gets[0].headers, "range"), Some(expected_range.as_str()));
    assert!(!sidecar.exists(), "分片追加后 sidecar 应删除");
}

#[tokio::test]
async fn given_oversized_chunk_sidecar_when_get_returns_416_then_fetch_fails_and_cleans() {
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

    let err = store.fetch(&oid, &dest).await.expect_err("越界 416 不能当成功");

    assert!(!err.is_resumable(), "416 越界是永久错误：{err}");
    assert!(!dest.exists(), "永久错误必须清理 dest");
    assert!(!sidecar.exists(), "永久错误必须清理 sidecar");
}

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
