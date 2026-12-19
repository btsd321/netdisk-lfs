//! [`BdpanStore`]：网盘后端 [`ObjectStore`] 的兼容入口。
//!
//! 内容寻址状态机已提取到通用 [`CasStore`]；本类型只保留原有构造方式
//! （[`BdpanStore::new`] / [`BdpanStore::from_storage`]）并把 [`ObjectStore`] 调用
//! 转发给 `CasStore<BdpanBlobStore>`。

use std::path::Path;

use crate::bdpan::{BdpanBlobStore, BdpanClient};
use crate::config::{ConfigError, StorageConfig};
use crate::store::{CasStore, ChunkSizeError, ObjectMeta, ObjectStore, Oid, Quota, StoreFuture};

/// 网盘后端实现的 [`ObjectStore`]。
///
/// 构造时不访问 `bdpan`：子进程只在第一次操作时才会被调用；[`Self::from_storage`]
/// 只做配置形态校验，可能在构造期返回 [`ConfigError`]。
#[derive(Debug)]
pub struct BdpanStore {
    inner: CasStore<BdpanBlobStore>,
}

impl BdpanStore {
    /// 用现成的 [`BdpanClient`] 与两个远端根构造。
    ///
    /// 两个根是**网盘路径**（必须以 `/apps/bdpan/` 开头），不是本地目录；测试用桩脚本
    /// 时也照旧传网盘路径，由桩把前缀映射到本地临时目录。尾斜杠会被去掉。
    pub fn new(
        client: BdpanClient,
        objects_root: impl Into<String>,
        tmp_root: impl Into<String>,
    ) -> Self {
        Self { inner: CasStore::new(BdpanBlobStore::new(client), objects_root, tmp_root) }
    }

    /// 从 `[storage]` 配置构造（兼容入口）：要求已配置 `[storage.bdpan]`，使用 `chunk_size_bytes`。
    ///
    /// # Errors
    /// 缺少 `[storage.bdpan]` 或 `chunk_size_bytes = 0` 时返回 [`ConfigError`]。
    pub fn from_storage(storage: &StorageConfig) -> Result<Self, ConfigError> {
        let bdpan = storage.bdpan.as_ref().ok_or_else(|| {
            ConfigError::Invalid("BdpanStore::from_storage 需要 [storage.bdpan] 段".to_owned())
        })?;
        let inner = CasStore::new(
            BdpanBlobStore::from_storage(bdpan),
            bdpan.objects_root.clone(),
            bdpan.tmp_root.clone(),
        )
        .with_chunk_size(storage.chunk_size_bytes)
        .map_err(chunk_size_config_error)?;
        Ok(Self { inner })
    }

    /// 当前分片阈值（字节）。
    pub fn chunk_size_bytes(&self) -> u64 {
        self.inner.chunk_size_bytes()
    }
}

/// 把 `CasStore` 的分片大小错误转成配置错误。
fn chunk_size_config_error(source: ChunkSizeError) -> ConfigError {
    ConfigError::Invalid(format!("storage.chunk_size_bytes 无效：{source}"))
}

impl ObjectStore for BdpanStore {
    fn exists<'a>(&'a self, oid: &'a Oid) -> StoreFuture<'a, Option<ObjectMeta>> {
        self.inner.exists(oid)
    }

    fn put<'a>(&'a self, oid: &'a Oid, local_source: &'a Path) -> StoreFuture<'a, ()> {
        self.inner.put(oid, local_source)
    }

    fn fetch<'a>(&'a self, oid: &'a Oid, dest: &'a Path) -> StoreFuture<'a, ()> {
        self.inner.fetch(oid, dest)
    }

    fn delete<'a>(&'a self, oid: &'a Oid) -> StoreFuture<'a, ()> {
        self.inner.delete(oid)
    }

    fn quota(&self) -> StoreFuture<'_, Quota> {
        self.inner.quota()
    }
}
