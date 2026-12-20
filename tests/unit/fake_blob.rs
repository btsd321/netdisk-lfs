//! `FakeBlobStore` 故障注入与调用语义的冒烟测试。
//!
//! 这里验证 fake 本身的能力（下一次/第 N 次失败、截断/损坏、部分写入、父目录约束）；
//! 不涉及分片、续传等存储契约。

use netdisk_lfs::store::{BlobError, BlobStore, CasStore, Overwrite};
use netdisk_lfs::{ObjectStore, StoreError, object_path};

use crate::common::fake::blob::{BlobFault, BlobOp, FakeBlobStore};
use crate::common::{TempDir, fixture};

/// 第 N 次 stat 命中注入的 `Backend` 故障，前后两次仍成功，且错误消息保留注入内容。
#[tokio::test]
async fn given_injected_nth_stat_failure_when_stat_then_only_nth_call_fails() {
    let blob = FakeBlobStore::new();
    blob.seed_file("/a/b.bin", b"hello".to_vec());
    blob.inject_nth(BlobOp::Stat, 2, BlobFault::Backend("注入失败".to_owned()));

    let first = blob.stat("/a/b.bin").await.expect("第一次应成功");
    assert_eq!(first, Some(5));
    let err = blob.stat("/a/b.bin").await.expect_err("第二次应失败");
    assert!(
        matches!(&err, BlobError::Backend { message, .. } if message.contains("注入失败")),
        "实际错误：{err}"
    );
    let third = blob.stat("/a/b.bin").await.expect("第三次应成功");
    assert_eq!(third, Some(5));
}

/// 注入 `TruncateOnRead` 后 `get_file` 仍返回成功，但本地目标只写入前缀。
#[tokio::test]
async fn given_injected_truncated_read_when_get_file_then_only_prefix_written() {
    let dir = TempDir::new("netdisk-lfs-fake-blob-truncate");
    let dest = dir.path().join("dest.bin");
    let blob = FakeBlobStore::new();
    blob.seed_file("/a/b.bin", b"abcdef".to_vec());
    blob.inject_next(BlobOp::GetFile, BlobFault::TruncateOnRead(2));

    blob.get_file("/a/b.bin", &dest, 6).await.expect("注入截断仍返回成功");

    assert_eq!(tokio::fs::read(&dest).await.expect("读回"), b"ab");
}

/// 注入 `PartialWrite` 后 `CasStore` 返回带注入特征的后端错误，并清理半截中转文件。
#[tokio::test]
async fn given_injected_partial_put_when_cas_put_then_backend_error_and_no_object() {
    let dir = TempDir::new("netdisk-lfs-fake-blob-partial");
    let (oid, source) = fixture(dir.path(), "payload.bin", b"partial upload").await;
    let blob = FakeBlobStore::new();
    // 部署会预建 tmp_root；FakeBlobStore 的 put_file 要求父目录存在。
    blob.seed_dir("/lfs/tmp");
    blob.inject_next(BlobOp::PutFile, BlobFault::PartialWrite(3));
    let store = CasStore::new(blob.clone(), "/lfs", "/lfs/tmp");

    let err = store.put(&oid, &source).await.expect_err("部分写入应报错");

    assert!(
        matches!(&err, StoreError::Backend { message, .. } if message.contains("部分写入")),
        "实际错误：{err}"
    );
    assert!(!blob.has_file(&format!("/lfs/tmp/{oid}")), "失败后应清理中转文件");
    assert!(!blob.has_file(&format!("/lfs/{}", object_path(&oid))), "失败后不得落最终对象");
}

/// 注入 `CorruptOnRead` 后 `CasStore` 的哈希校验失败并删除坏的目标文件。
#[tokio::test]
async fn given_injected_corrupt_read_when_cas_fetch_then_hash_mismatch_and_dest_removed() {
    let dir = TempDir::new("netdisk-lfs-fake-blob-corrupt");
    let contents = b"verify me".to_vec();
    let (oid, source) = fixture(dir.path(), "payload.bin", &contents).await;
    let blob = FakeBlobStore::new();
    // 部署会预建 tmp_root；FakeBlobStore 的 put_file 要求父目录存在。
    blob.seed_dir("/lfs/tmp");
    let store = CasStore::new(blob.clone(), "/lfs", "/lfs/tmp");
    store.put(&oid, &source).await.expect("写入对象");
    blob.inject_next(BlobOp::GetFile, BlobFault::CorruptOnRead);
    let dest = dir.path().join("out.bin");

    let err = store.fetch(&oid, &dest).await.expect_err("坏内容应被哈希校验抓住");

    assert!(matches!(err, StoreError::HashMismatch { .. }), "实际错误：{err}");
    assert!(!dest.exists(), "校验失败不得把坏文件留在 dest");
}

/// `put_file`/`move_file` 在目标父目录不存在时返回带说明的后端错误，且不改变文件状态。
#[tokio::test]
async fn given_missing_parent_when_put_or_move_then_backend_error_and_state_kept() {
    let dir = TempDir::new("netdisk-lfs-fake-blob-parent");
    let (_, source) = fixture(dir.path(), "payload.bin", b"data").await;
    let blob = FakeBlobStore::new();

    let err =
        blob.put_file("/missing/object.bin", &source).await.expect_err("缺少父目录的 put 应失败");
    assert!(
        matches!(&err, BlobError::Backend { message, .. } if message.contains("目标目录不存在")),
        "实际错误：{err}"
    );
    assert!(!blob.has_file("/missing/object.bin"));

    blob.seed_file("/src/file.bin", b"data".to_vec());
    let err = blob
        .move_file("/src/file.bin", "/missing/out.bin", Overwrite::Allow)
        .await
        .expect_err("缺少目标父目录的 move 应失败");
    assert!(
        matches!(&err, BlobError::Backend { message, .. } if message.contains("目标目录不存在")),
        "实际错误：{err}"
    );
    assert_eq!(blob.file("/src/file.bin"), Some(b"data".to_vec()));
    assert!(!blob.has_file("/missing/out.bin"));
}

/// 源与目标路径相同时，`Overwrite::Forbid` 返回 `AlreadyExists`，`Overwrite::Allow`
/// 保持文件不变并返回成功。
#[tokio::test]
async fn given_same_source_and_destination_when_move_then_overwrite_policy_applies() {
    let blob = FakeBlobStore::new();
    blob.seed_file("/src/file.bin", b"data".to_vec());

    let err = blob
        .move_file("/src/file.bin", "/src/file.bin", Overwrite::Forbid)
        .await
        .expect_err("同路径 move 且不允许覆盖应报 AlreadyExists");
    assert!(matches!(err, BlobError::AlreadyExists { .. }), "实际错误：{err}");

    blob.move_file("/src/file.bin", "/src/file.bin", Overwrite::Allow)
        .await
        .expect("同路径 move 且允许覆盖应成功");
    assert_eq!(blob.file("/src/file.bin"), Some(b"data".to_vec()));
}
