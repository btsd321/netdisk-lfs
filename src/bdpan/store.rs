//! [`BdpanStore`]：网盘后端 [`ObjectStore`] 的兼容入口。
//!
//! 内容寻址状态机已提取到通用 [`CasStore`]；本类型只保留原有构造方式
//! （[`BdpanStore::new`] / [`BdpanStore::from_storage`]）并把 [`ObjectStore`] 调用
//! 转发给 `CasStore<BdpanBlobStore>`。

use std::path::Path;

use crate::bdpan::{BdpanBlobStore, BdpanClient};
use crate::config::StorageConfig;
use crate::store::{CasStore, ObjectMeta, ObjectStore, Oid, Quota, StoreFuture};

/// 网盘后端实现的 [`ObjectStore`]。
///
/// 构造时不做任何 IO：`bdpan` 只在第一次操作时才会被调用，所以构造失败的可能性都
/// 留在真实调用点上（B4 可以在启动时跑一次 `whoami` 提前发现）。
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

    /// 从 `[storage]` 配置构造。
    pub fn from_storage(storage: &StorageConfig) -> Self {
        Self {
            inner: CasStore::new(
                BdpanBlobStore::from_storage(storage),
                storage.objects_root.clone(),
                storage.tmp_root.clone(),
            ),
        }
    }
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
