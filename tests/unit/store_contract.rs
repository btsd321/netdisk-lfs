//! 存储层契约测试：`FakeStore` 与 `CasStore<FakeBlobStore>` 共用 `common::contract`
//! 里的同一套用例，只用 `netdisk_lfs` 的公开 API。
//!
//! 这里刻意把后端装进 `Arc<dyn ObjectStore>`，顺带验证 trait 的 dyn 兼容性——
//! 协议层就是靠它按配置在具体后端与 [`FakeStore`] 之间切换。

use std::sync::Arc;

use netdisk_lfs::{ObjectStore, Oid, Sha256Writer, hash_file, object_path};

use crate::common::fake::store::FakeStore;
use crate::common::{TempDir, contract, fixture};

#[tokio::test]
async fn given_content_when_put_exists_fetch_delete_then_full_roundtrip() {
    let store: Arc<dyn ObjectStore> = Arc::new(FakeStore::new());

    contract::roundtrip(store.as_ref()).await;
}

#[tokio::test]
async fn given_same_oid_when_put_twice_then_idempotent() {
    let store = FakeStore::new();

    contract::idempotent_put(&store).await;
}

#[tokio::test]
async fn given_unknown_oid_when_exists_then_none_without_error() {
    let store = FakeStore::new();

    contract::missing_exists_none(&store).await;
}

#[tokio::test]
async fn given_unknown_oid_when_fetch_then_not_found() {
    let store = FakeStore::new();

    contract::missing_fetch_not_found(&store).await;
}

#[tokio::test]
async fn given_dirty_file_when_put_then_hash_mismatch_and_nothing_stored() {
    let store = FakeStore::new();

    let oid = contract::dirty_put_rejected(&store).await;

    // 落盘位置必须由 oid 推导，不在别处留下副本。
    let stored = store.root().join(object_path(&oid));
    assert!(!stored.exists());
}

#[tokio::test]
async fn given_unknown_oid_when_delete_then_idempotent() {
    let store = FakeStore::new();

    contract::delete_missing_idempotent(&store).await;
}

#[tokio::test]
async fn given_stored_objects_when_quota_then_used_matches_object_bytes() {
    let store = FakeStore::new().with_quota_total(4096);

    contract::quota_used_matches_objects(&store, 4096).await;
}

#[tokio::test]
async fn given_same_bytes_when_file_hash_and_incremental_hash_then_same_oid() {
    let dir = TempDir::new("netdisk-lfs-hash");
    let contents: Vec<u8> = (0..200_000).map(|index| (index % 251) as u8).collect();
    let (oid, source) = fixture(dir.path(), "hash.bin", &contents).await;

    let mut writer = Sha256Writer::new();
    for chunk in contents.chunks(1000) {
        writer.update(chunk);
    }

    assert_eq!(writer.finish(), oid.as_str());
    assert_eq!(hash_file(&source).await.expect("文件哈希"), oid.as_str());
}

#[test]
fn given_oid_when_object_path_then_two_level_fanout() {
    let raw = format!("{}{}", "fedcba98", "0".repeat(56));
    let oid = Oid::parse(&raw).expect("合法 oid");

    assert_eq!(object_path(&oid), format!("objects/fe/dc/{raw}"));
}
