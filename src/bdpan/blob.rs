//! [`BdpanBlobStore`]：把 [`BlobStore`] 的原始文件操作映射到 `bdpan` 子命令。
//!
//! 超时、并发限流、重试与错误分类全部留在 [`BdpanClient`]；这里只做路径到
//! `ls`/`upload`/`download`/`mv`/`rm`/`mkdir` 的语义适配（含 CLI 同名自动改名的清理）。

use std::path::Path;

use crate::bdpan::{BdpanClient, BdpanError};
use crate::config::BdpanConfig;
use crate::store::{BlobError, BlobFuture, BlobStore, Overwrite, Quota};

/// 基于 `bdpan` CLI 的原始文件存储。
#[derive(Debug)]
pub struct BdpanBlobStore {
    client: BdpanClient,
}

impl BdpanBlobStore {
    /// 用现成的 [`BdpanClient`] 构造。
    pub fn new(client: BdpanClient) -> Self {
        Self { client }
    }

    /// 从 `[storage.bdpan]` 段构造。
    pub fn from_storage(storage: &BdpanConfig) -> Self {
        Self::new(BdpanClient::from_storage(storage))
    }

    /// 删除远端文件；失败只告警——调用方多半已经在返回另一个错误了。
    async fn remove_quietly(&self, remote: &str, why: &str) {
        match self.client.rm(remote).await {
            Ok(true) => tracing::debug!(remote, why, "已清理远端文件"),
            Ok(false) => tracing::debug!(remote, why, "待清理的远端文件本来就不存在"),
            Err(err) => tracing::warn!(remote, why, error = %err, "清理远端文件失败"),
        }
    }
}

impl BlobStore for BdpanBlobStore {
    fn stat<'a>(&'a self, path: &'a str) -> BlobFuture<'a, Option<u64>> {
        Box::pin(async move {
            let (dir, name) = parent_and_name(path).ok_or_else(|| invalid_path(path))?;
            let Some(entries) = self.client.ls(dir).await.map_err(backend)? else {
                return Ok(None);
            };
            // `ls` 默认返回上限是 1000 条：单个目录在 LFS 场景里很少超过这个数，但不是
            // 不可能。真超了就会漏看同名条目，此时 put 里的「move 目标已存在 → 回读」兜底。
            Ok(entries
                .iter()
                .find(|entry| !entry.is_dir && entry.name == name)
                .map(|entry| entry.size))
        })
    }

    fn put_file<'a>(&'a self, path: &'a str, local_file: &'a Path) -> BlobFuture<'a, ()> {
        Box::pin(async move {
            match self.client.upload(local_file, path).await {
                Ok(()) => Ok(()),
                Err(err @ BdpanError::UploadRenamed { .. }) => {
                    // 改名副本落在实际名上，不在请求路径：必须连它一起删，否则会永久占着
                    // 网盘配额，且下次同路径上传时还会撞名。
                    if let BdpanError::UploadRenamed { actual: Some(actual), .. } = &err
                        && let Some((dir, _)) = parent_and_name(path)
                    {
                        let stray = join_path(dir, actual);
                        self.remove_quietly(&stray, "清理被改名的上传副本").await;
                    }
                    // CLI 同名自动重命名意味着请求路径已被占用；这是「目标已存在」而
                    // 不是一般后端故障。
                    tracing::warn!(path, error = %err, "bdpan upload 目标路径已存在");
                    Err(BlobError::AlreadyExists { path: path.to_owned() })
                },
                Err(BdpanError::LocalIo { path: local_path, source }) => {
                    Err(BlobError::Io { path: local_path, source })
                },
                Err(err) => Err(backend(err)),
            }
        })
    }

    fn get_file<'a>(
        &'a self,
        path: &'a str,
        dest: &'a Path,
        expected_size: u64,
    ) -> BlobFuture<'a, ()> {
        Box::pin(async move {
            match self.client.download(path, dest, expected_size).await {
                Ok(()) => Ok(()),
                Err(BdpanError::NotFound { .. }) => {
                    Err(BlobError::NotFound { path: path.to_owned() })
                },
                Err(err) => Err(backend(err)),
            }
        })
    }

    fn move_file<'a>(
        &'a self,
        src: &'a str,
        dst: &'a str,
        overwrite: Overwrite,
    ) -> BlobFuture<'a, ()> {
        Box::pin(async move {
            // `mv` 的目标只能是目录且保持文件名不变：先确认两端文件名一致，再按目标目录调用。
            let (_, src_name) = parent_and_name(src).ok_or_else(|| invalid_path(src))?;
            let (dst_dir, dst_name) = parent_and_name(dst).ok_or_else(|| invalid_path(dst))?;
            if src_name != dst_name {
                return Err(BlobError::Backend {
                    message: format!("bdpan mv 保持文件名不变，无法把 {src} 改名为 {dst}"),
                    source: None,
                });
            }
            if overwrite == Overwrite::Allow {
                // `mv` 本身不覆盖；允许覆盖时先确认源存在，再删目标，避免源缺失时白白
                // 删掉已有目标。源存在但随后消失的竞态无法在 CLI 侧原子消除。
                if self.stat(src).await?.is_none() {
                    return Err(BlobError::NotFound { path: src.to_owned() });
                }
                self.client.rm(dst).await.map_err(backend)?;
            }
            match self.client.mv(src, dst_dir).await {
                Ok(()) => Ok(()),
                Err(err @ BdpanError::DestinationExists { .. }) => {
                    tracing::warn!(src, dst, error = %err, "bdpan mv 目标已存在");
                    Err(BlobError::AlreadyExists { path: dst.to_owned() })
                },
                Err(BdpanError::NotFound { .. }) => {
                    Err(BlobError::NotFound { path: src.to_owned() })
                },
                Err(err) => Err(backend(err)),
            }
        })
    }

    fn delete<'a>(&'a self, path: &'a str) -> BlobFuture<'a, ()> {
        Box::pin(async move {
            match self.client.rm(path).await {
                Ok(true) => Ok(()),
                Ok(false) => {
                    tracing::debug!(remote = path, "远端文件本来就不存在");
                    Ok(())
                },
                Err(err) => Err(backend(err)),
            }
        })
    }

    fn mkdir_all<'a>(&'a self, path: &'a str) -> BlobFuture<'a, ()> {
        Box::pin(async move { self.client.mkdir(path).await.map_err(backend) })
    }

    fn quota(&self) -> BlobFuture<'_, Quota> {
        Box::pin(async move { self.client.quota().await.map_err(backend) })
    }
}

/// 封装层错误 → 原始文件层错误；原始错误留在 source 链里供排查。
fn backend(err: BdpanError) -> BlobError {
    BlobError::Backend { message: err.to_string(), source: Some(Box::new(err)) }
}

/// 把后端文件路径拆成「父目录 + 文件名」；缺少父目录或文件名为空时返回 `None`。
fn parent_and_name(path: &str) -> Option<(&str, &str)> {
    let (dir, name) = path.rsplit_once('/')?;
    if name.is_empty() {
        return None;
    }
    let dir = if dir.is_empty() { "/" } else { dir };
    Some((dir, name))
}

/// 拼回父目录与文件名，避免根目录 `/` 时产生 `//`。
fn join_path(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

/// 路径缺少父目录或文件名时的统一错误。
fn invalid_path(path: &str) -> BlobError {
    BlobError::Backend {
        message: format!("bdpan 路径缺少父目录或文件名：{path}"), source: None
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{BdpanBlobStore, join_path, parent_and_name};
    use crate::bdpan::{BdpanClient, BdpanClientConfig};
    use crate::store::{BlobError, BlobStore, Overwrite};

    /// 构造一个不会真的起进程的存储：这些用例只验证路径推导，不触发任何 IO。
    fn store() -> BdpanBlobStore {
        let client = BdpanClient::new(BdpanClientConfig::new("/nonexistent/bdpan"));
        BdpanBlobStore::new(client)
    }

    #[test]
    fn given_path_when_parent_and_name_then_splits_dir_and_file() {
        assert_eq!(
            parent_and_name("/apps/bdpan/lfs/tmp/abc"),
            Some(("/apps/bdpan/lfs/tmp", "abc"))
        );
        assert_eq!(parent_and_name("/abc"), Some(("/", "abc")));
        assert_eq!(parent_and_name("abc"), None);
        assert_eq!(parent_and_name("/apps/bdpan/lfs/tmp/"), None);
    }

    #[test]
    fn given_dir_when_join_then_no_double_slash() {
        assert_eq!(join_path("/apps/bdpan/lfs/tmp", "abc"), "/apps/bdpan/lfs/tmp/abc");
        assert_eq!(join_path("/", "abc"), "/abc");
    }

    #[tokio::test]
    async fn given_invalid_path_when_stat_then_backend_error_without_spawning() {
        let err = store().stat("no-parent").await.expect_err("缺少父目录应报错");

        assert!(matches!(err, BlobError::Backend { .. }), "实际错误：{err}");
    }

    #[tokio::test]
    async fn given_missing_local_source_when_put_file_then_io_error_without_spawning() {
        let missing = Path::new("/nonexistent/local-upload-source.bin");

        let err = store()
            .put_file("/apps/bdpan/lfs/tmp/x", missing)
            .await
            .expect_err("本地源缺失应报 Io");

        match err {
            BlobError::Io { path, .. } => assert_eq!(path, missing),
            other => panic!("应映射为 BlobError::Io，实际：{other}"),
        }
    }

    #[tokio::test]
    async fn given_different_file_name_when_move_file_then_backend_error_without_spawning() {
        let err = store()
            .move_file(
                "/apps/bdpan/lfs/tmp/a",
                "/apps/bdpan/lfs/objects/aa/bb/b",
                Overwrite::Forbid,
            )
            .await
            .expect_err("bdpan mv 不改名应报错");

        assert!(matches!(err, BlobError::Backend { .. }), "实际错误：{err}");
    }
}
