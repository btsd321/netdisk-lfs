# netdisk-lfs

本文件面向在本仓库工作的 AI agent。人类使用说明见 [README.md](README.md)。

## 项目一句话

一个自建的 Git LFS 服务端（Rust），对象存储后端是百度网盘：默认经 OpenList 的 WebDAV 读写，
可切换为服务器上的 `bdpan` CLI；两条通道读写同一份内容寻址目录（`/apps/bdpan/lfs/`）。

## 工作流

分支、提交与合并遵循 [docs/git-workflow.md](docs/git-workflow.md)：特性分支从 `develop` 切出、以 `--no-ff` 合回；提交用 Conventional Commits 中文描述并带 `-s` 签署；特性分支不 push 到远程。

## 硬约束（改动前必读）

- **存储通道受控**：对象只能经两条获批通道读写：`bdpan` CLI 子进程（作用域固定为网盘 `/apps/bdpan/`），或 WebDAV（OpenList，专用用户 `base_path=/bdpan/lfs`）。两者都藏在 `BlobStore` 适配层之后，handler 不得直接 `Command::new` 或发 HTTP。禁止绕过适配层直连百度开放平台 API，除非同时提交新的 ADR。
- **协议以官方规范为准**：Git LFS batch API 见 `.agents/specs/api.md`，任何端点行为变更先改文档再改代码。
- **内容寻址不可妥协**：对象路径由 oid（sha256）决定，上传必须校验哈希后再落最终路径，禁止「先写最终路径再校验」。分片同样按内容 sha256 寻址（`chunks/<aa>/<bb>/<chunk_oid>`），整对象 sha256 校验通过后才提交 `manifests/`。
- **后端与分片约束**：`[storage] backend` 默认 `webdav`、可切 `bdpan`；`max_object_bytes` 缺省 0（可省略，`0` = 不限制逻辑对象总大小；非 0 超限 422）；`chunk_size_bytes` 默认 2 GiB、必须 >0 且 ≤32 GiB，超过阈值的逻辑对象走分片 + manifest。`bdpan`/OpenList 的物理单文件上限（约 64 GiB）仍作用在每个直接对象/物理分片上；OpenList WebDAV 上传仍会整包落临时目录。分片无引用计数/GC，清单有 1 MiB 上限。只解析/校验当前 `backend` 选中的 section，另一段可保留便于切换（切换后新段才被要求）；旧版扁平 storage 字段会被拒绝（见 `config.toml.example`）。超时按后端各自参数推导：bdpan 用 `bdpan_timeout_secs`（默认 300s）+ 大小/`bdpan_min_throughput_bytes_per_sec`（默认 100 KiB/s）；WebDAV 用 `timeout_secs`（默认 300s）+ 分片大小/`min_throughput_bytes_per_sec`（默认 100 KiB/s）；0 表示关闭对应项。
- **缓存 `.part` 的保留语义**：WebDAV 可续传失败（断连、超时、429/5xx）保留 `.part`（分片对象另有 `.chunks.part` sidecar）供下次 Range 续传；404、哈希不符、损坏清单等不可续传失败必须删除。`bdpan` 不支持 Range，失败仍删除 `.part`。

## 目录

```text
src/            实现（CasStore 状态机，及 bdpan/ 与 webdav/ 两个 BlobStore 适配层）
tests/          测试：unit/、integration/、live/ 与 common/fake（见 tests/README.md）
docs/           入库文档：部署与运维、账户、Git 工作流、Rust 规范
.agents/        本地规划与调研（**不入 git**，见 .gitignore）
```

## 构建与测试

```bash
cargo build
cargo test
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt --check
./scripts/check.sh   # 单轮门禁：fmt + clippy --locked + 全量 test + doctest
```

默认测试只连回环 fake 服务或 `tests/common/fixtures/bdpan` 桩，不得访问真实网盘/OpenList；
真实后端验收放 `tests/live/`（`#[ignore]` + 环境变量门禁，默认不跑）。

## 编码约定

完整规范见 [docs/rust-style.md](docs/rust-style.md)（入库）。以下为必须遵守的摘要：

- 生产路径不使用 `unwrap()` / `expect()`（启动期配置校验除外），错误用 `thiserror` 定义域内错误类型。
- lint 统一配置在 `Cargo.toml` 的 `[lints]`，禁止在代码里散落 `#[allow]`。
- async 里禁止阻塞调用（`std::fs`、`std::process`、`thread::sleep`），见规范第 8 节。
- 所有对外 HTTP 行为打 `tracing` span，字段至少含 `oid`、`bytes`、`duration_ms`。
- 后端调用一律经 `BlobStore`/`CasStore` 与对应客户端（`BdpanClient` / `WebdavClient`），禁止在 handler 里直接起子进程或发 HTTP。
- WebDAV 口令不进日志、错误体、tracing 字段或进程 argv；`WebdavConfig` 的 `Debug` 必须保持脱敏。
- 新增依赖先进 `.agents/decisions/` 记一条理由，再改 `Cargo.toml`。

## 本地工作区

`.agents/` 存放规划、规格、ADR 与调研笔记，已被 `.gitignore` 排除。提交前确认 `git status` 里没有它的内容。
