//! `FakeBlobStore` 故障注入与调用语义的冒烟测试。
//!
//! 这里验证 fake 本身的能力（下一次/第 N 次失败、截断/损坏、部分写入），供后续
//! 分片与续传用例放心复用；不涉及这些进阶契约本身。

use netdisk_lfs::store::{BlobError, BlobStore, CasStore};
use netdisk_lfs::{ObjectStore, StoreError, object_path};

use crate::common::fake::blob::{BlobFault, BlobOp, FakeBlobStore};
use crate::common::{TempDir, fixture};

#[tokio::test]
async fn given_injected_nth_stat_failure_when_stat_then_only_nth_call_fails() {
    let blob = FakeBlobStore::new();
    blob.seed_file("/a/b.bin", b"hello".to_vec());
    blob.inject_nth(BlobOp::Stat, 2, BlobFault::Backend("注入失败".to_owned()));

    let first = blob.stat("/a/b.bin").await.expect("第一次应成功");
    assert_eq!(first, Some(5));
    let err = blob.stat("/a/b.bin").await.expect_err("第二次应失败");
    assert!(matches!(err, BlobError::Backend { .. }), "实际错误：{err}");
    let third = blob.stat("/a/b.bin").await.expect("第三次应成功");
    assert_eq!(third, Some(5));
}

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

#[tokio::test]
async fn given_injected_partial_put_when_cas_put_then_backend_error_and_no_object() {
    let dir = TempDir::new("netdisk-lfs-fake-blob-partial");
    let (oid, source) = fixture(dir.path(), "payload.bin", b"partial upload").await;
    let blob = FakeBlobStore::new();
    blob.inject_next(BlobOp::PutFile, BlobFault::PartialWrite(3));
    let store = CasStore::new(blob.clone(), "/lfs", "/lfs/tmp");

    let err = store.put(&oid, &source).await.expect_err("部分写入应报错");

    assert!(matches!(err, StoreError::Backend { .. }), "实际错误：{err}");
    assert!(!blob.has_file(&format!("/lfs/tmp/{oid}")), "失败后应清理中转文件");
    assert!(!blob.has_file(&format!("/lfs/{}", object_path(&oid))), "失败后不得落最终对象");
}

#[tokio::test]
async fn given_injected_corrupt_read_when_cas_fetch_then_hash_mismatch_and_dest_removed() {
    let dir = TempDir::new("netdisk-lfs-fake-blob-corrupt");
    let contents = b"verify me".to_vec();
    let (oid, source) = fixture(dir.path(), "payload.bin", &contents).await;
    let blob = FakeBlobStore::new();
    let store = CasStore::new(blob.clone(), "/lfs", "/lfs/tmp");
    store.put(&oid, &source).await.expect("写入对象");
    blob.inject_next(BlobOp::GetFile, BlobFault::CorruptOnRead);
    let dest = dir.path().join("out.bin");

    let err = store.fetch(&oid, &dest).await.expect_err("坏内容应被哈希校验抓住");

    assert!(matches!(err, StoreError::HashMismatch { .. }), "实际错误：{err}");
    assert!(!dest.exists(), "校验失败不得把坏文件留在 dest");
}
