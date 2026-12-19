//! 仓库内 `bdpan` 桩脚本的封装：路径、故障开关环境变量与调用日志。
//!
//! 桩脚本本体在 `tests/common/fixtures/bdpan`，把远端 `/apps/bdpan/...` 映射到
//! 临时目录，绝不可能碰到真实网盘。所有 `FAKE_BDPAN_*` 开关只通过
//! `BdpanClientConfig::with_env` 传给子进程，不改本进程环境（并行测试里那是全局
//! 竞态）。

use std::path::{Path, PathBuf};
use std::time::Duration;

use netdisk_lfs::bdpan::BdpanBlobStore;
use netdisk_lfs::{BdpanClient, BdpanClientConfig, BdpanStore, Oid, RetryPolicy};

use crate::common::TempDir;

/// 测试用远端对象根：与生产默认一致，桩会把它映射到本地临时目录。
pub const REMOTE_OBJECTS_ROOT: &str = "/apps/bdpan/lfs";
/// 测试用远端临时上传根：与生产默认一致。
pub const REMOTE_TMP_ROOT: &str = "/apps/bdpan/lfs/tmp";

/// 桩脚本路径（编译期确定，不依赖运行时工作目录）。
pub fn fixture_bin() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/fixtures/bdpan")
}

/// 一套桩环境：独立临时工作区、映射的「网盘」根与调用日志。
///
/// 构造时即创建 `<workspace>/remote/lfs/tmp`；所有方法共用同一份路径约定，测试
/// 可以直接通过 [`remote_path`](Self::remote_path) 摆放/检查远端文件。
pub struct FakeBdpan {
    workspace: TempDir,
    remote_root: PathBuf,
    call_log: PathBuf,
}

impl FakeBdpan {
    /// 用默认前缀创建一套桩环境。
    pub fn new() -> Self {
        Self::with_prefix("netdisk-lfs-bdpan")
    }

    /// 用指定临时目录前缀创建一套桩环境。
    pub fn with_prefix(prefix: &str) -> Self {
        let workspace = TempDir::new(prefix);
        let remote_root = workspace.path().join("remote");
        std::fs::create_dir_all(remote_root.join("lfs/tmp")).expect("创建桩网盘目录");
        let call_log = workspace.path().join("calls.log");
        Self { workspace, remote_root, call_log }
    }

    /// 临时工作区（本地夹具文件可写在这里）。
    pub fn workspace(&self) -> &TempDir {
        &self.workspace
    }

    /// 临时工作区的绝对路径。
    pub fn workspace_path(&self) -> &Path {
        self.workspace.path()
    }

    /// `FAKE_BDPAN_ROOT` 指向的本地根（远端 `/apps/bdpan/` 映射到这里）。
    pub fn remote_root(&self) -> &Path {
        &self.remote_root
    }

    /// 桩追加调用日志的本地路径。
    pub fn call_log(&self) -> &Path {
        &self.call_log
    }

    /// 桩「网盘」里的本地路径；`relative` 相对 `/apps/bdpan/lfs/`。
    pub fn remote_path(&self, relative: &str) -> PathBuf {
        self.remote_root.join("lfs").join(relative)
    }

    /// 对象的最终远端落点（按 oid 两段分片）。
    pub fn object_remote_path(&self, oid: &Oid) -> PathBuf {
        let (first, second) = oid.shards();
        self.remote_path(&format!("objects/{first}/{second}/{oid}"))
    }

    /// 给 `bdpan` 客户配置补上桩所需的基础环境变量与用例额外的故障开关。
    pub fn apply_env(
        &self,
        mut config: BdpanClientConfig,
        extra_env: &[(&str, &str)],
    ) -> BdpanClientConfig {
        config = config
            .with_env("FAKE_BDPAN_ROOT", self.remote_root.as_os_str().to_owned())
            .with_env("FAKE_BDPAN_CALL_LOG", self.call_log.as_os_str().to_owned());
        for (key, value) in extra_env {
            config = config.with_env(*key, *value);
        }
        config
    }

    /// 指向指定可执行文件（默认桩脚本或故意不存在的路径）的客户端。
    ///
    /// 超时与重试策略由调用方显式给出；并发上限固定为桩测试常用的 4。
    pub fn client_with_bin(
        &self,
        bin: &Path,
        timeout: Duration,
        retry: RetryPolicy,
        extra_env: &[(&str, &str)],
    ) -> BdpanClient {
        let config =
            BdpanClientConfig::new(bin).with_timeout(timeout).with_retry(retry).with_max_procs(4);
        BdpanClient::new(self.apply_env(config, extra_env))
    }

    /// 指向桩脚本的客户端。
    pub fn client(
        &self,
        timeout: Duration,
        retry: RetryPolicy,
        extra_env: &[(&str, &str)],
    ) -> BdpanClient {
        self.client_with_bin(&fixture_bin(), timeout, retry, extra_env)
    }

    /// 默认超时 30s、不重试的 `BdpanStore`（重试单独成用例，避免失败用例白等）。
    pub fn store(&self, extra_env: &[(&str, &str)]) -> BdpanStore {
        self.store_with(Duration::from_secs(30), RetryPolicy::none(), extra_env)
    }

    /// 指定超时与重试策略的 `BdpanStore`。
    pub fn store_with(
        &self,
        timeout: Duration,
        retry: RetryPolicy,
        extra_env: &[(&str, &str)],
    ) -> BdpanStore {
        BdpanStore::new(
            self.client(timeout, retry, extra_env),
            REMOTE_OBJECTS_ROOT,
            REMOTE_TMP_ROOT,
        )
    }

    /// 直接指向桩的原始文件层，用于 `BlobStore` 层用例。
    pub fn blob(&self) -> BdpanBlobStore {
        BdpanBlobStore::new(self.client(Duration::from_secs(30), RetryPolicy::none(), &[]))
    }

    /// 桩记录的某子命令原始参数；没有日志时返回空表。
    pub fn calls(&self, command: &str) -> Vec<String> {
        let Ok(text) = std::fs::read_to_string(&self.call_log) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(name, _)| *name == command)
            .map(|(_, args)| args.to_owned())
            .collect()
    }

    /// 桩记录的某子命令调用次数。
    pub fn call_count(&self, command: &str) -> usize {
        self.calls(command).len()
    }

    /// 清空调用日志（后续调用仍会追加到同一路径）。
    pub fn clear_calls(&self) {
        match std::fs::remove_file(&self.call_log) {
            Ok(()) => {},
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {},
            Err(err) => panic!("清空桩调用日志失败：{err}"),
        }
    }
}

impl Default for FakeBdpan {
    fn default() -> Self {
        Self::new()
    }
}
