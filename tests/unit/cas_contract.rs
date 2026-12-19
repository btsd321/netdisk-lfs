//! `CasStore<FakeBlobStore>` 的存储契约测试：与 `FakeStore` 共用
//! `common::contract` 的同一套用例，额外验证 `CasStore` 在后端的原始落点。
//!
//! 分片、续传等后续分支的契约不在这里。

use std::sync::Arc;

use netdisk_lfs::store::CasStore;
use netdisk_lfs::{ObjectStore, object_path};

use crate::common::contract;
use crate::common::fake::blob::FakeBlobStore;

const OBJECTS_ROOT: &str = "/lfs";
const TMP_ROOT: &str = "/lfs/tmp";

#[tokio::test]
async fn given_fake_blob_when_cas_store_put_exists_fetch_delete_then_full_roundtrip() {
    let store: Arc<dyn ObjectStore> =
        Arc::new(CasStore::new(FakeBlobStore::new(), OBJECTS_ROOT, TMP_ROOT));

    contract::roundtrip(store.as_ref()).await;
}

#[tokio::test]
async fn given_fake_blob_when_cas_store_put_twice_then_idempotent() {
    let store = CasStore::new(FakeBlobStore::new(), OBJECTS_ROOT, TMP_ROOT);

    contract::idempotent_put(&store).await;
}

#[tokio::test]
async fn given_fake_blob_when_cas_store_exists_unknown_oid_then_none() {
    let store = CasStore::new(FakeBlobStore::new(), OBJECTS_ROOT, TMP_ROOT);

    contract::missing_exists_none(&store).await;
}

#[tokio::test]
async fn given_fake_blob_when_cas_store_fetch_unknown_oid_then_not_found() {
    let store = CasStore::new(FakeBlobStore::new(), OBJECTS_ROOT, TMP_ROOT);

    contract::missing_fetch_not_found(&store).await;
}

#[tokio::test]
async fn given_fake_blob_when_cas_store_put_dirty_file_then_rejected_before_backend() {
    let blob = FakeBlobStore::new();
    let store = CasStore::new(blob.clone(), OBJECTS_ROOT, TMP_ROOT);

    let oid = contract::dirty_put_rejected(&store).await;

    assert!(
        !blob.has_file(&format!("{OBJECTS_ROOT}/{}", object_path(&oid))),
        "脏内容不得落最终远端路径"
    );
    assert!(!blob.has_file(&format!("{TMP_ROOT}/{oid}")), "脏内容不得落中转路径");
    let calls = blob.calls();
    assert!(
        calls.iter().all(|call| call.starts_with("stat ")),
        "哈希校验必须发生在任何后端写入之前：{calls:?}"
    );
}

#[tokio::test]
async fn given_fake_blob_when_cas_store_delete_unknown_oid_then_idempotent() {
    let store = CasStore::new(FakeBlobStore::new(), OBJECTS_ROOT, TMP_ROOT);

    contract::delete_missing_idempotent(&store).await;
}

#[tokio::test]
async fn given_fake_blob_with_quota_when_cas_store_quota_then_used_matches_objects() {
    let blob = FakeBlobStore::new().with_quota_total(4096);
    let store = CasStore::new(blob, OBJECTS_ROOT, TMP_ROOT);

    contract::quota_used_matches_objects(&store, 4096).await;
}

#[tokio::test]
async fn given_fake_blob_without_quota_when_cas_store_quota_then_unimplemented() {
    let store = CasStore::new(FakeBlobStore::new(), OBJECTS_ROOT, TMP_ROOT);

    contract::quota_unimplemented(&store).await;
}
