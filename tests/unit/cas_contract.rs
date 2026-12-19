//! `CasStore<FakeBlobStore>` 的存储契约测试：除需要直接观察后端调用记录的脏文件
//! 用例外，复用 `common::contract` 的用例，并验证 `CasStore` 在后端的原始落点。
//!
//! 分片、续传等进阶契约不在本文件范围内。

use std::sync::Arc;

use netdisk_lfs::store::CasStore;
use netdisk_lfs::{ObjectStore, StoreError, object_path};

use crate::common::fake::blob::FakeBlobStore;
use crate::common::{TempDir, contract, fixture, sha256_hex};

const OBJECTS_ROOT: &str = "/lfs";
const TMP_ROOT: &str = "/lfs/tmp";

/// 创建已预建对象根与上传中转根的 `FakeBlobStore`；`put_file`/`move_file` 会检查
/// 目标父目录存在。
fn seeded_blob() -> FakeBlobStore {
    let blob = FakeBlobStore::new();
    blob.seed_dir(OBJECTS_ROOT);
    blob.seed_dir(TMP_ROOT);
    blob
}

/// `CasStore<FakeBlobStore>` 满足完整 roundtrip 契约，并可作为 `dyn ObjectStore` 使用。
#[tokio::test]
async fn given_fake_blob_when_cas_store_put_exists_fetch_delete_then_full_roundtrip() {
    let store: Arc<dyn ObjectStore> =
        Arc::new(CasStore::new(seeded_blob(), OBJECTS_ROOT, TMP_ROOT));

    contract::roundtrip(store.as_ref()).await;
}

/// 同一 oid 重复 put 在 `CasStore<FakeBlobStore>` 上幂等成功。
#[tokio::test]
async fn given_fake_blob_when_cas_store_put_twice_then_idempotent() {
    let store = CasStore::new(seeded_blob(), OBJECTS_ROOT, TMP_ROOT);

    contract::idempotent_put(&store).await;
}

/// 未知 oid 的 exists 在 `CasStore<FakeBlobStore>` 上返回 `None` 而非错误。
#[tokio::test]
async fn given_fake_blob_when_cas_store_exists_unknown_oid_then_none() {
    let store = CasStore::new(seeded_blob(), OBJECTS_ROOT, TMP_ROOT);

    contract::missing_exists_none(&store).await;
}

/// 未知 oid 的 fetch 在 `CasStore<FakeBlobStore>` 上返回 `NotFound`。
#[tokio::test]
async fn given_fake_blob_when_cas_store_fetch_unknown_oid_then_not_found() {
    let store = CasStore::new(seeded_blob(), OBJECTS_ROOT, TMP_ROOT);

    contract::missing_fetch_not_found(&store).await;
}

/// 脏源文件在 `CasStore::put` 的哈希校验阶段被拒绝：`put` 返回 `HashMismatch` 且
/// 不触达后端，随后 `exists` 返回 `None`，最终路径与中转路径均无对象。
#[tokio::test]
async fn given_fake_blob_when_cas_store_put_dirty_file_then_rejected_before_backend() {
    let dir = TempDir::new("netdisk-lfs-cas-contract-dirty");
    let (oid, _) = fixture(dir.path(), "clean.bin", b"clean").await;
    let dirty = dir.write_bytes("dirty.bin", b"dirty");
    let expected_actual = sha256_hex(b"dirty");
    let blob = seeded_blob();
    let store = CasStore::new(blob.clone(), OBJECTS_ROOT, TMP_ROOT);

    let err = store.put(&oid, &dirty).await.expect_err("哈希不符应被拒绝");

    assert!(
        matches!(
            &err,
            StoreError::HashMismatch { oid: mismatch_oid, actual }
                if mismatch_oid == &oid && actual == &expected_actual
        ),
        "实际错误：{err}"
    );
    assert!(blob.calls().is_empty(), "脏文件 put 本身不得触达后端，实际调用：{:?}", blob.calls());
    assert!(store.exists(&oid).await.expect("探测不算错误").is_none(), "脏内容不得落最终路径");
    assert!(
        !blob.has_file(&format!("{OBJECTS_ROOT}/{}", object_path(&oid))),
        "脏内容不得落最终远端路径"
    );
    assert!(!blob.has_file(&format!("{TMP_ROOT}/{oid}")), "脏内容不得落中转路径");
}

/// 删除不存在的 oid 在 `CasStore<FakeBlobStore>` 上幂等成功。
#[tokio::test]
async fn given_fake_blob_when_cas_store_delete_unknown_oid_then_idempotent() {
    let store = CasStore::new(seeded_blob(), OBJECTS_ROOT, TMP_ROOT);

    contract::delete_missing_idempotent(&store).await;
}

/// 配额能力打开时，`CasStore<FakeBlobStore>` 的已用字节等于已存对象大小之和。
#[tokio::test]
async fn given_fake_blob_with_quota_when_cas_store_quota_then_used_matches_objects() {
    let blob = seeded_blob().with_quota_total(4096);
    let store = CasStore::new(blob, OBJECTS_ROOT, TMP_ROOT);

    contract::quota_used_matches_objects(&store, 4096).await;
}

/// 配额能力关闭时，`CasStore<FakeBlobStore>` 返回 `Unimplemented`。
#[tokio::test]
async fn given_fake_blob_without_quota_when_cas_store_quota_then_unimplemented() {
    let store = CasStore::new(seeded_blob(), OBJECTS_ROOT, TMP_ROOT);

    contract::quota_unimplemented(&store).await;
}

/// 成功 put 后对象落在 `objects_root` 下的 oid 分片路径，中转文件与分片目录状态一致。
#[tokio::test]
async fn given_fake_blob_when_cas_store_put_succeeds_then_final_path_and_tmp_cleanup_are_visible() {
    let dir = TempDir::new("netdisk-lfs-cas-layout");
    let contents = b"layout payload".to_vec();
    let (oid, source) = fixture(dir.path(), "payload.bin", &contents).await;
    let blob = seeded_blob();
    let store = CasStore::new(blob.clone(), OBJECTS_ROOT, TMP_ROOT);

    store.put(&oid, &source).await.expect("写入对象");

    let (first, second) = oid.shards();
    assert_eq!(
        blob.file(&format!("{OBJECTS_ROOT}/{}", object_path(&oid))),
        Some(contents),
        "成功 put 后对象应落在最终分片路径"
    );
    assert!(!blob.has_file(&format!("{TMP_ROOT}/{oid}")), "成功后中转文件应已清理");
    let object_dir = format!("{OBJECTS_ROOT}/objects/{first}/{second}");
    assert!(
        blob.directories().contains(&object_dir),
        "对象分片目录应已创建：{:?}",
        blob.directories()
    );
}
