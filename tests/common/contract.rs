//! 存储层 `ObjectStore` 契约套件：同一组用例可以跑任意后端。
//!
//! 每个函数只依赖公开的 [`ObjectStore`] API 与本地 [`TempDir`](super::TempDir)，
//! 不关心后端是 `FakeStore`、`CasStore<FakeBlobStore>` 还是后续的
//! `CasStore<WebdavBlobStore>`。后端专属的原始路径/调用日志断言留在各测试包装里。
//!
//! 分片、续传等进阶契约不属于这里（由后续分支补充）。

use netdisk_lfs::{ObjectStore, Oid, StoreError};

use super::{TempDir, fixture};

/// `put` → `exists` → `fetch` → `delete` 的完整回路。
pub async fn roundtrip(store: &dyn ObjectStore) {
    let dir = TempDir::new("netdisk-lfs-contract-roundtrip");
    let contents = b"integration payload".to_vec();
    let (oid, source) = fixture(dir.path(), "payload.bin", &contents).await;
    let dest = dir.path().join("download.bin");

    store.put(&oid, &source).await.expect("写入对象");
    let meta = store.exists(&oid).await.expect("探测").expect("对象应存在");
    assert_eq!(meta.size, contents.len() as u64);

    store.fetch(&oid, &dest).await.expect("下载对象");
    assert_eq!(tokio::fs::read(&dest).await.expect("读回"), contents);

    store.delete(&oid).await.expect("删除对象");
    assert!(store.exists(&oid).await.expect("探测").is_none(), "删除后不应再存在");
}

/// 同一 oid 重复 `put` 幂等成功。
pub async fn idempotent_put(store: &dyn ObjectStore) {
    let dir = TempDir::new("netdisk-lfs-contract-idempotent");
    let (oid, source) = fixture(dir.path(), "idem.bin", b"idempotent").await;

    store.put(&oid, &source).await.expect("首次写入");
    store.put(&oid, &source).await.expect("重复写入应成功");

    let meta = store.exists(&oid).await.expect("探测").expect("对象应存在");
    assert_eq!(meta.size, 10);
}

/// 未知 oid 的 `exists` 返回 `None` 而不是错误。
pub async fn missing_exists_none(store: &dyn ObjectStore) {
    let oid = Oid::parse(&"a".repeat(64)).expect("合法 oid");

    assert!(store.exists(&oid).await.expect("探测不算错误").is_none());
}

/// 未知 oid 的 `fetch` 返回 `NotFound`。
pub async fn missing_fetch_not_found(store: &dyn ObjectStore) {
    let dir = TempDir::new("netdisk-lfs-contract-missing");
    let oid = Oid::parse(&"b".repeat(64)).expect("合法 oid");

    let err = store
        .fetch(&oid, &dir.path().join("missing.bin"))
        .await
        .expect_err("缺失对象应报 NotFound");

    assert!(matches!(err, StoreError::NotFound { .. }), "实际错误：{err}");
}

/// 脏文件 `put` 返回 `HashMismatch` 且对象不存在；返回被拒绝的 oid，供调用方
/// 追加后端原始路径断言。
pub async fn dirty_put_rejected(store: &dyn ObjectStore) -> Oid {
    let dir = TempDir::new("netdisk-lfs-contract-dirty");
    let (oid, _) = fixture(dir.path(), "clean.bin", b"clean").await;
    let dirty = dir.write_bytes("dirty.bin", b"dirty");

    let err = store.put(&oid, &dirty).await.expect_err("哈希不符应被拒绝");

    assert!(matches!(err, StoreError::HashMismatch { .. }), "实际错误：{err}");
    assert!(store.exists(&oid).await.expect("探测").is_none(), "脏内容不得落最终路径");
    oid
}

/// 删除不存在的对象幂等成功。
pub async fn delete_missing_idempotent(store: &dyn ObjectStore) {
    let oid = Oid::parse(&"c".repeat(64)).expect("合法 oid");

    store.delete(&oid).await.expect("删除不存在的对象应成功");
}

/// 已存对象的字节数计入配额；调用方负责把后端总容量配置成 `total`。
pub async fn quota_used_matches_objects(store: &dyn ObjectStore, total: u64) {
    let dir = TempDir::new("netdisk-lfs-contract-quota");
    let (first, first_source) = fixture(dir.path(), "q1.bin", b"12345").await;
    let (second, second_source) = fixture(dir.path(), "q2.bin", b"678").await;
    store.put(&first, &first_source).await.expect("写入对象");
    store.put(&second, &second_source).await.expect("写入对象");

    let quota = store.quota().await.expect("查询配额");

    assert_eq!(quota.total, total);
    assert_eq!(quota.used, 8);
    assert_eq!(quota.free(), total - 8);
}

/// 后端没有配额能力时返回 `Unimplemented`。
pub async fn quota_unimplemented(store: &dyn ObjectStore) {
    let err = store.quota().await.expect_err("默认配额能力应报未实现");

    assert!(matches!(err, StoreError::Unimplemented { .. }), "实际错误：{err}");
}
