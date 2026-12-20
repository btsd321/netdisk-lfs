# 测试目录约定

本仓库的测试按域拆成三个 Cargo test crate（`unit`、`integration`、`live`），共享
`tests/common/` 下的 helper 与 fake。默认测试**只访问回环地址与本机临时目录，不访问外网、
真实网盘/OpenList 或真实 `bdpan`**；真实后端验收单独放在 `tests/live/`，默认不运行。

```text
tests/
  common/                    共享 helper 与 fake（本身不是 test target）
    mod.rs                   TempDir（tempfile 薄封装）、fixture、sha256_hex、HTTP helper
    contract.rs              可复用的 ObjectStore 契约套件
    fake/
      mod.rs
      bdpan.rs               bdpan 桩脚本封装（路径、环境变量、调用日志）
      blob.rs                FakeBlobStore：内存 BlobStore + 故障注入
      store.rs               FakeStore：本地目录模拟内容寻址 ObjectStore
      webdav.rs              FakeWebdav：127.0.0.1:0 的 axum 假 WebDAV 服务
    fixtures/
      bdpan                  bdpan CLI 的 shell 桩脚本（可执行）
  unit/
    main.rs                  存储契约、CasStore、bdpan 桩、配置、账户库、WebDAV 客户端、fake 冒烟测试
    store_contract.rs        FakeStore 的 ObjectStore 契约
    cas_contract.rs          CasStore<FakeBlobStore> 的同一套契约
    bdpan_store.rs           BdpanClient / BdpanStore / BdpanBlobStore + 桩脚本
    cache_behavior.rs        LRU 缓存与 Range 下载行为
    resume.rs                下载断点续传：直接/分片对象跨请求 Range、.part 保留与清理
    accounts_store.rs        SQLite 账户库与口令原语
    config_example.rs        config.toml.example 可被真实解析器加载
    config.rs                WebdavConfig 到 WebdavClientConfig 的映射与 Debug 脱敏
    fake_blob.rs             FakeBlobStore 故障注入冒烟
    fake_store.rs            FakeStore 本地内容寻址、哈希校验与配额测试
    fake_webdav.rs           FakeWebdav 方法/Range/鉴权/故障冒烟
    webdav_client.rs         WebDAV 客户端本地回环 HTTP 测试（22 个用例）
  integration/
    main.rs                  HTTP/LFS/账户/健康/UI 集成测试
    accounts_admin.rs、accounts_http.rs、health_metrics.rs、http_api.rs、
    http_transfer.rs、login_page.rs、session_auth.rs、ui_pages.rs
  live/
    main.rs                  #[ignore] + 环境变量门禁的真实后端验收骨架
```

## 组织方式与 Cargo 自动发现

- Cargo 会自动把 `tests/<name>/main.rs` 发现为一个集成测试 target（此处为 `unit`、
  `integration`、`live`）；新增测试文件放在对应目录后，必须在 `main.rs` 里加
  `mod <file>;`，否则不会被编译。`tests/common/` 没有 `main.rs`，不会成为 target。
- **不需要修改 `Cargo.toml`** 来声明这些目录测试；测试专用依赖（如 `tempfile`、`tower`）
  仍写在 `[dev-dependencies]`。
- 每个测试 crate 的 `main.rs` 都用
  `#[path = "../common/mod.rs"] pub mod common;` 引入共享模块。写成 `pub mod` 是为了让
  `common` 里的公开项在测试 crate 里可达，避免 `unreachable_pub` / `dead_code` 告警；
  因此 `tests/common/` 中所有 `pub` 项都要有文档注释（仓库 lint 开启了
  `missing_docs`，且禁止散落 `#[allow]`）。
- `tests/common/` 的模块被每个 test crate 各编译一份，不要在 `common` 里放测试函数；
  可复用用例放在 `contract.rs`，由 `unit` 里的 `#[tokio::test]` 包装调用。
- `src/**` 的 inline 单测直接使用 dev-dependency `tempfile`（`tempfile::TempDir` /
  `tempfile::Builder`），不引用 `tests/common`：库的 `#[cfg(test)]` 模块与测试 crate
  是两次独立编译。
- 不再新增顶层 `tests/*.rs` 集成测试（每个文件都会变成独立 test crate，重复编译且
  无法共享 helper）；优先放进 `unit/` 或 `integration/`。
- `tests/` 根目录不再有独立 `.rs` 测试文件：原 `tests/webdav_client.rs` 的 22 个 WebDAV
  客户端用例已迁入 `tests/unit/webdav_client.rs`，随 `unit` target 运行。

## 共享 helper（`tests/common/mod.rs`）

- `TempDir::new(prefix)`：对 `tempfile::TempDir` 的薄封装（前缀 + `tempfile` 生成的
  唯一后缀，Drop 自动递归清理）。`tests/**` 下的测试共用这一份，不要再各写 `TempDir` /
  `Workspace`。`path()` 返回目录路径；`write` / `write_bytes` 写文件并按需创建父目录。
- `fixture(dir, name, contents).await`：写本地文件并计算内容 sha256，返回 `(Oid, 路径)`；
  `name` 支持嵌套相对路径。
- `sha256_hex`、`basic_header(username, password)`、`request` / `request_with_body`、
  `header_str`：跨文件重复的 HTTP/哈希 helper。带 `Host` / `Content-Type` / `Accept`
  等领域特化请求构造仍留在各测试模块里。
- 既有测试里 `workspace` 之类的本文件局部变量只是 `TempDir` 的别名，不再自带清理逻辑。

## Fake 约定（`tests/common/fake/`）

所有 fake 都在 127.0.0.1 / 内存 / 临时目录内工作；默认测试不得访问外网。故障注入
都通过 `inject_next`（下一次）、`inject_nth`（第 N 次，从 1 开始）、`inject_always`
（每次）按操作注入，状态可直接检查，便于断言「失败后后端/本地没有残留」。

### `FakeBlobStore`（`fake/blob.rs`）

- 实现当前 `netdisk_lfs::store::BlobStore`：`stat` / `put_file` / `get_file` /
  `move_file` / `delete` / `mkdir_all` / `quota`，落在内存，不校验 oid（那是
  `CasStore` 的职责）。
- `Clone` 共享同一份状态，因此可以先构造 `blob.clone()` 交给
  `CasStore::new(blob, objects_root, tmp_root)`，测试结束后继续检查 `files()` /
  `file()` / `calls()` 或注入故障。
- `FakeBlobStore::new()` 默认无配额（`quota()` 返回 `Unimplemented`）；
  `with_quota_total(total)` 打开配额，`used` 按当前文件字节数实时求和。
- 与真实后端一致，`put_file` / `move_file` 要求目标父目录已存在；测试需先用
  `seed_dir`（模拟部署预建根目录）或 `mkdir_all` 创建。`seed_file` 会自动补建父目录。
  缺父目录时返回 `BlobError::Backend` 并在消息中说明「目标目录不存在」。
- 状态/操作：`seed_file`、`seed_dir`、`remove_file`、`files`、`file`、`has_file`、
  `directories`、`calls`、`clear_calls`。
- 故障：`BlobOp::{Stat, PutFile, GetFile, MoveFile, Delete, MkdirAll, Quota, Any}` +
  `BlobFault::{Backend(String), NotFound, AlreadyExists, Slow(Duration),
  PartialWrite(n), TruncateOnRead(n), CorruptOnRead}`。`PartialWrite` 只保存前 N 字节后
  返回后端错误；`TruncateOnRead` / `CorruptOnRead` 仍返回成功，用来验证上层哈希校验；
  `Slow` 延迟后正常执行。注入到不适用的操作上会返回带说明的后端错误，而不是静默吞掉。
- 被 `CasStore` 契约测试（`unit/cas_contract.rs`）复用。

### `FakeStore`（`fake/store.rs`）

- 用本地真实文件模拟内容寻址的 `ObjectStore`：对象路径复用
  `netdisk_lfs::store::object_path`，`put` 先校验来源哈希再落最终路径，`fetch` 后再校验；
  只在临时目录内工作，不访问网盘。
- `FakeStore::new()` 在系统临时目录创建独占根目录，Drop 时递归清理；`with_root(root)`
  共享调用方提供的根目录且不负责创建/清理。`root()` 返回根目录，`with_quota_total(total)`
  调整配额总量（默认 1 TiB），`inject_next_fetch_corruption()` 让下一次 `fetch` 写出坏内容。
- 被 `unit/store_contract.rs`、`unit/cache_behavior.rs` 与 HTTP 集成测试复用；自身用例在
  `unit/fake_store.rs`（本地内容寻址、哈希校验、配额统计与共享根目录）。
- 不在 `netdisk_lfs` crate 根导出；测试从 `crate::common::fake::store::FakeStore` 导入。

### `FakeWebdav`（`fake/webdav.rs`）

- `FakeWebdav::start().await` 在 `127.0.0.1:0` 起 axum 服务，`base_url()` / `url(path)`
  给出访问地址（`url` 接收解码后的路径并做百分号编码）；Drop 时 abort 后台任务。
  该服务是独立的测试替身，不依赖具体存储实现。
- 支持 `HEAD` / `PUT` / `GET`（Range `bytes=start-end`、`bytes=start-`、`bytes=-suffix`，
  越界 416 带 `Content-Range: bytes */total`）/ `MKCOL` / `MOVE` / `DELETE`。
  - `PUT` / `MKCOL` 要求父目录存在（否则 409），`MKCOL` 已存在返回 405，
    `MOVE` 目标已存在且 `Overwrite: F` 返回 412，目标已有集合时 `Overwrite: T`
    会删除集合并落文件，`DELETE` 不存在返回 404；
  - `MOVE` 解析绝对 URL 或路径形式的 `Destination`，路径按百分号解码；
  - 鉴权：`require_auth(user, pass)` / `clear_auth()`，失败状态码默认 401（带
    `WWW-Authenticate`），可用 `set_auth_failure_status` 改为 403。
- 状态检查：`files`、`file(path)`、`directories`、`requests() -> Vec<WebdavRequest>`
  （方法、解码后路径、原始 target、请求头、body 长度）、`clear_requests`；测试可直接
  `seed_file` / `seed_dir` 摆放远端状态。路径在请求侧和 seed 侧都按解码后的路径处理。
- 故障：`WebdavOp::{Head, Get, Put, Mkcol, Move, Delete, Any}` +
  `WebdavFault::{Status(StatusCode), LoseResponse, IgnoreRange, Slow(Duration),
  TruncateBody(n), PartialPut(n)}`。
  - `Status` 不执行操作直接返回状态码（可用于 429/5xx/412 等）；
  - `IgnoreRange` 让带 Range 的 GET 回 200 全量；
  - `TruncateBody(n)` 保留原 `Content-Length` 但正文只发前 N 字节（模拟传输中断）；
  - `PartialPut(n)` 只保存前 N 字节并回 500；
  - 故障与请求方法不匹配（如对 `GET` 注入 `PartialPut`）时返回 500 诊断正文，
    不会静默消费规则；
  - `LoseResponse` 先执行请求再断开连接（实现上会在请求处理任务里 panic 以让 hyper
    关闭连接；测试输出会看到一条 panic 日志，测试不会失败），用于模拟「服务端已执行但
    响应丢失」的 MOVE/PUT 重试场景。

### `FakeBdpan`（`fake/bdpan.rs`）

- `fixture_bin()` 返回 `tests/common/fixtures/bdpan` 桩脚本的绝对路径（基于
  `CARGO_MANIFEST_DIR`，不依赖运行时工作目录）。
- `FakeBdpan::new()` 自带临时工作区、映射到 `/apps/bdpan/` 的本地 `remote` 根与
  `calls.log`；`workspace()` / `workspace_path()`、`remote_root()`、`remote_path(rel)`、
  `object_remote_path(oid)`、`call_log()` 暴露这些路径。
- `client*` / `store*` / `blob` 返回指向桩的客户端/存储；`apply_env(config, extra)`
  把 `FAKE_BDPAN_ROOT`、`FAKE_BDPAN_CALL_LOG` 与用例额外开关写进
  `BdpanClientConfig::with_env`（只传给子进程，绝不改本进程环境，避免并行测试竞态）。
- `calls(command)` 返回某子命令的原始参数列表，`call_count(command)` 返回次数，
  `clear_calls()` 清空日志。
- 常量 `REMOTE_OBJECTS_ROOT` / `REMOTE_TMP_ROOT` 与 `/apps/bdpan/lfs` 约定一致。

## 契约套件与后端接入

`tests/common/contract.rs` 提供只依赖公开 `ObjectStore` API 的用例：
`roundtrip`、`idempotent_put`、`missing_exists_none`、`missing_fetch_not_found`、
`dirty_put_rejected`、`delete_missing_idempotent`、`quota_used_matches_objects`、
`quota_unimplemented`。`unit/store_contract.rs`（`common::fake::store::FakeStore`）调用整组共享用例；
`unit/cas_contract.rs`（`CasStore<FakeBlobStore>`）复用除脏文件外的用例，脏文件
用例直接调用 `put`、先断言后端调用记录为空再探测 `exists`。其它 `ObjectStore` 实现
也可以直接包装调用，后端特有断言（原始落点、调用次数）留在各自的测试包装里。

## 真实后端测试门禁（`tests/live/`）

`live` crate 中所有用例都同时满足：

1. 带 `#[ignore = "..."]` 说明，常规 `cargo test` / `scripts/check.sh` 不会运行；
2. 运行时还检查环境变量，缺失则打印跳过信息并直接返回。

约定变量（由真实验收者显式提供，不写入仓库）：

- `NETDISK_LFS_LIVE_WEBDAV_URL`：可写的真实 OpenList/WebDAV 基础 URL；
- `NETDISK_LFS_LIVE_BDPAN_BIN`：可用的真实 `bdpan` 可执行文件路径。

手工验收命令（默认不会执行，当前骨架在设置变量后会明确报未实现）：

```bash
cargo test --test live -- --ignored --nocapture
```

**不要**给 live 用例去掉 `#[ignore]`，也不要在常规测试里读取真实凭据或访问外网。

## 常用命令

```bash
# 单轮门禁：fmt + clippy(all targets, --locked) + 全量 test + doctest
scripts/check.sh

# 只跑某个 test crate
cargo test --test unit
cargo test --test integration
cargo test --test live -- --ignored
```
