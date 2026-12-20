//! `FakeStore` 自身的行为测试：本地内容寻址、哈希校验、配额统计与共享根目录。
//!
//! 用例只操作 `FakeStore` 创建的临时根目录，不访问网盘或外网。

use std::path::Path;

use netdisk_lfs::store::{ObjectStore, Oid, StoreError};

use crate::common::fake::store::FakeStore;
use crate::common::fixture;

/// 写入对象后 `exists` 应报告其字节数。
#[tokio::test]
async fn given_put_when_exists_then_reports_size() {
    let store = FakeStore::new();
    let (oid, source) = fixture(store.root(), "a.bin", b"hello lfs").await;

    store.put(&oid, &source).await.expect("写入对象");

    let meta = store.exists(&oid).await.expect("探测").expect("对象应存在");
    assert_eq!(meta.size, 9);
}

/// `put` 后再 `fetch` 应原样取回对象内容。
#[tokio::test]
async fn given_put_when_fetch_then_content_roundtrips() {
    let store = FakeStore::new();
    let contents = b"roundtrip payload".to_vec();
    let (oid, source) = fixture(store.root(), "b.bin", &contents).await;
    let dest = store.root().join("out").join("b.bin");

    store.put(&oid, &source).await.expect("写入对象");
    store.fetch(&oid, &dest).await.expect("下载对象");

    assert_eq!(tokio::fs::read(&dest).await.expect("读回"), contents);
}

/// 同一 oid 重复 `put` 应幂等成功且不改变对象大小。
#[tokio::test]
async fn given_existing_oid_when_put_again_then_idempotent() {
    let store = FakeStore::new();
    let (oid, source) = fixture(store.root(), "c.bin", b"same bytes").await;

    store.put(&oid, &source).await.expect("首次写入");
    store.put(&oid, &source).await.expect("重复写入应幂等");

    let meta = store.exists(&oid).await.expect("探测").expect("对象应存在");
    assert_eq!(meta.size, 10);
}

/// 删除已存在对象后 `exists` 应返回 `None`。
#[tokio::test]
async fn given_object_when_delete_then_exists_none() {
    let store = FakeStore::new();
    let (oid, source) = fixture(store.root(), "d.bin", b"to delete").await;
    store.put(&oid, &source).await.expect("写入对象");

    store.delete(&oid).await.expect("删除对象");

    assert!(store.exists(&oid).await.expect("探测").is_none());
}

/// 下载缺失对象应返回 `NotFound`。
#[tokio::test]
async fn given_missing_oid_when_fetch_then_not_found() {
    let store = FakeStore::new();
    let oid = Oid::parse(&"0".repeat(64)).expect("合法 oid");

    let err = store.fetch(&oid, &store.root().join("never.bin")).await.expect_err("缺失对象应报错");

    assert!(matches!(err, StoreError::NotFound { .. }), "实际错误：{err}");
}

/// 删除不存在的对象应幂等成功。
#[tokio::test]
async fn given_missing_oid_when_delete_then_idempotent() {
    let store = FakeStore::new();
    let oid = Oid::parse(&"1".repeat(64)).expect("合法 oid");

    store.delete(&oid).await.expect("删除不存在的对象应幂等");
}

/// 来源文件哈希与 oid 不符时 `put` 应拒绝且不落最终路径。
#[tokio::test]
async fn given_dirty_source_when_put_then_hash_mismatch() {
    let store = FakeStore::new();
    let (oid, source) = fixture(store.root(), "e.bin", b"original").await;
    let dirty = store.root().join("e-dirty.bin");
    tokio::fs::write(&dirty, b"tampered").await.expect("写入脏文件");

    let err = store.put(&oid, &dirty).await.expect_err("哈希不符应拒绝");

    assert!(matches!(err, StoreError::HashMismatch { .. }), "实际错误：{err}");
    assert!(store.exists(&oid).await.expect("探测").is_none(), "脏内容不得落最终路径");
    assert_eq!(tokio::fs::read(&source).await.expect("读回夹具"), b"original");
}

/// 注入下载损坏后 `fetch` 应因哈希不符失败且不留下坏目标文件。
#[tokio::test]
async fn given_injected_corruption_when_fetch_then_hash_mismatch_and_no_bad_file() {
    let store = FakeStore::new();
    let (oid, source) = fixture(store.root(), "f.bin", b"verify me").await;
    store.put(&oid, &source).await.expect("写入对象");
    let dest = store.root().join("corrupt.bin");

    store.inject_next_fetch_corruption();
    let err = store.fetch(&oid, &dest).await.expect_err("坏内容应被哈希校验抓住");

    assert!(matches!(err, StoreError::HashMismatch { .. }), "实际错误：{err}");
    assert!(!dest.exists(), "校验失败不得把坏文件留在 dest");
}

/// 配额查询应返回配置的总量，并按已提交对象字节数求和。
#[tokio::test]
async fn given_objects_when_quota_then_used_sums_object_bytes() {
    let store = FakeStore::new().with_quota_total(1_000);
    let (first, first_source) = fixture(store.root(), "g1.bin", b"12345").await;
    let (second, second_source) = fixture(store.root(), "g2.bin", b"678").await;
    store.put(&first, &first_source).await.expect("写入对象");
    store.put(&second, &second_source).await.expect("写入对象");

    let quota = store.quota().await.expect("查询配额");

    assert_eq!(quota.total, 1_000);
    assert_eq!(quota.used, 8);
    assert_eq!(quota.free(), 992);
}

/// `objects/` 树中残留的 `.part` 中转文件不应计入已用配额。
#[tokio::test]
async fn given_leaked_part_file_when_quota_then_not_counted() {
    let store = FakeStore::new();
    let (oid, source) = fixture(store.root(), "g3.bin", b"committed").await;
    store.put(&oid, &source).await.expect("写入对象");

    // 模拟取消泄漏：在 objects 树里塞一个 .part 中转文件。
    let leaked = store.root().join("objects").join("leak.part");
    if let Some(parent) = leaked.parent() {
        tokio::fs::create_dir_all(parent).await.expect("建目录");
    }
    tokio::fs::write(&leaked, b"staging junk").await.expect("写中转文件");

    let quota = store.quota().await.expect("查询配额");

    assert_eq!(quota.used, 9, "只统计已提交对象，.part 不计入");
}

/// 多个 `FakeStore` 共享同一根目录时应看到同一批对象。
#[tokio::test]
async fn given_shared_root_when_two_stores_then_see_same_objects() {
    let owner = FakeStore::new();
    let shared = Path::new(owner.root());
    let writer = FakeStore::with_root(shared);
    let reader = FakeStore::with_root(shared);
    let (oid, source) = fixture(owner.root(), "h.bin", b"shared").await;

    writer.put(&oid, &source).await.expect("写入对象");
    let dest = owner.root().join("h-out.bin");
    reader.fetch(&oid, &dest).await.expect("另一个实例应读到同一对象");

    assert_eq!(tokio::fs::read(&dest).await.expect("读回"), b"shared");
}
