# netdisk-lfs

用百度网盘当对象存储的自建 Git LFS 服务端。

客户端是标准 `git-lfs`，不需要百度账号；服务器上的网关把 LFS 协议的读写翻译成网盘操作：
默认经 OpenList 的 WebDAV 读写，可切换回 `bdpan` CLI。逻辑对象最终落在百度网盘
`/apps/bdpan/lfs/`。

> 状态：核心链路已实现（配置、可切换的 WebDAV/bdpan 后端、内容寻址与分片对象、
> batch/PUT/GET/verify、磁盘 LRU 缓存、下载断点续传、后端无关的 `/healthz` 探活与
> `/metrics`、systemd 部署单元、分级账户体系）；真实 OpenList/百度网盘端到端验证
> （>64 GiB 对象、断点续传、切回 bdpan）仍需手工验收。设计规格在本地 `.agents/`
> （不入库），仓库约定见 [`docs/`](docs/)。

## 它解决什么

- 自建 Git 服务器想挂 LFS，但不想为二进制历史买额外的对象存储；
- 已有大容量网盘（TiB 级）闲置，希望复用它做 LFS 的持久层；
- 同事只需要标准 `git clone` / `git lfs pull`，不接触网盘；
- 需要给人开账号、按人分权限（只读 / 读写 / 管理员），而不是共用一个口令。

## 存储后端与大对象

- **默认后端 `webdav`**：经 OpenList 的 WebDAV 读写百度网盘（推荐同机回环），可把
  `[storage] backend` 改回 `bdpan` 走 CLI。两条通道读写同一份内容寻址目录（OpenList
  专用用户 `base_path = /bdpan/lfs`，对应百度网盘 `/apps/bdpan/lfs`），切换后端不需要
  搬迁对象。
- **配置**：`[storage]` 选择 `backend`（默认 `webdav`）、`max_object_bytes`（缺省 `0`，
  `0` 表示不限制）、`chunk_size_bytes`（默认 2 GiB，上限 32 GiB）；bdpan 与 WebDAV 参数
  分别在 `[storage.bdpan]`、`[storage.webdav]`。只校验当前 `backend` 选中的 section，
  另一段可原样保留便于切换。旧版扁平 `[storage]` 字段已破坏性移除，迁移见
  [docs/deploy.md](docs/deploy.md)。
- **大对象分片**：不超过 `chunk_size_bytes` 的对象直传 `objects/`；更大的对象由服务端切成
  固定大小分片、按内容 sha256 寻址写到 `chunks/`，最后提交 `manifests/` 清单，对客户端仍是
  单个逻辑对象。默认分片可支持远超 64 GiB 的单个逻辑对象（受 1 MiB 清单上限与本地磁盘
  约束）；`bdpan`/OpenList 的物理单文件上限（约 64 GiB）只作用在每个物理分片上。分片没有
  引用计数/GC，删除对象不会回收共享分片。
- **下载续传**：WebDAV 后端支持 Range 断点续传（直接对象与分片对象），缓存中的 `.part`
  在可续传失败（断连、超时、429/5xx）时保留、下次请求从已有长度继续；不可续传失败
  （404、哈希不符、损坏清单等）会删除。`bdpan` 不支持 Range，失败后仍清理 `.part`。
- **安全边界**：只允许 `bdpan` CLI 与 WebDAV（OpenList）两条适配层通道，禁止绕过适配层
  直连百度开放平台 API。WebDAV 使用专用 OpenList 用户，口令来自
  `NETDISK_LFS_WEBDAV_PASSWORD` 或 `[storage.webdav] password`，不进入日志。

## 账户与权限

账户存在服务端 SQLite（`$NETDISK_LFS_DATA_DIR/accounts.db`），口令用 Argon2id；`config.toml` 的
`[auth.users]` 只保留引导管理员与应急入口。

| 角色 | 下载 | 上传 | 管理账户 |
|---|---|---|---|
| `readonly` | ✅ | ❌ | ❌ |
| `readwrite`（新账户默认） | ✅ | ✅ | ❌ |
| `admin` | ✅ | ✅ | ✅ |

- 自助注册：`GET/POST /account/register`（HTML 表单或 JSON）。策略 `approval`（默认，
  需管理员审批）/ `open`（立即生效）/ `closed`（关闭注册）。
- 自身账户：`GET /account/me`、`POST /account/password`、`DELETE /account`。
- **浏览器登录**：根路径 `/` 是登录页（用户名 + 口令，含「注册账号」入口）；登录后管理页 `/admin`、
  普通用户页 `/account`，可退出。登录态用服务端内存会话 + `HttpOnly; SameSite=Lax` Cookie，
  空闲 12h/绝对 7d，重启失效；改密/禁用/删除/改角色会立即踢下线。
- git-lfs/curl 仍走 HTTP Basic，浏览器与 Basic 两条通道互不影响；未登录访问 `/admin` 的
  浏览器请求会 `303 /?next=…`，API 仍是 `401`。详见 [docs/accounts.md](docs/accounts.md) 第 12 节。
- 管理员：`/admin` HTML 管理页，或 `/admin/users` JSON API（列表 / 创建 / 改角色 /
  禁用 / 删除 / 重置口令）。
- 删除账户**不删除任何 LFS 对象**（对象全局共享、内容寻址）。
- 详见 [docs/accounts.md](docs/accounts.md)。

## 它不做什么

- 不支持 LFS 文件锁（`git lfs lock`）；
- 不是通用对象存储网关，只实现 LFS 需要的那几个端点。
- 不做 WebDAV 服务端，也不直连百度开放平台 API；
- 不做运行时双写、自动回退或对象迁移；不做分片 GC/引用计数，也不支持客户端上传断点续传。

## 快速开始

浏览器入口：`https://<你的域名>/`（登录页）。

```bash
# 服务器（systemd unit 会以普通用户运行它，只监听 127.0.0.1）
netdisk-lfs --config /etc/netdisk-lfs/config.toml

# 客户端仓库
git config -f .lfsconfig lfs.url https://lfs.example.com/lfs/
git lfs push --all origin main
```

## 部署

服务器安装、OpenList WebDAV 专用用户与口令文件、`bdpan` 首次登录、systemd、Caddy 反代、
缓存运维、后端迁移与验收见 [docs/deploy.md](docs/deploy.md)。

- systemd unit：[deploy/netdisk-lfs.service](deploy/netdisk-lfs.service)
  （system unit、`Restart=always`、只监听回环，对外一律经反向代理；读取可选的
  `EnvironmentFile=-/etc/netdisk-lfs/webdav.env`）
- 配置样例：[config.toml.example](config.toml.example)
  （复制到 `/etc/netdisk-lfs/config.toml`，权限 `600`；默认 `webdav` 时 WebDAV 口令放
  权限 `600` 的 `/etc/netdisk-lfs/webdav.env`，内容形如
  `NETDISK_LFS_WEBDAV_PASSWORD=...`）
- 一键脚本：[scripts/deploy.sh](scripts/deploy.sh) / [scripts/uninstall.sh](scripts/uninstall.sh)
  （默认装到 `/opt/netdisk-lfs`；卸载默认保留配置与数据。默认 `webdav` 安装前可设置
  `NETDISK_LFS_WEBDAV_PASSWORD`，或先按 [docs/deploy.md](docs/deploy.md) 3.2 创建
  `/etc/netdisk-lfs/webdav.env`；`bdpan` 后端不要求口令文件）
- 账户库：`/var/lib/netdisk-lfs/accounts.db`（**必须纳入备份**，与可随时清空的缓存不同；
  见 [docs/accounts.md](docs/accounts.md) 第 8 节）
- 观测端点：`GET /healthz`（无认证；返回 `status`、`backend`、`backend_kind`、`cache_enabled`，
  后端探活不是 `ok` 时回 **503**）、
  `GET /metrics`（Prometheus 文本，仅缓存维度）

## 开发文档

- [docs/git-workflow.md](docs/git-workflow.md)：分支模型、提交规范、worktree 协作与发布流程
- [docs/rust-style.md](docs/rust-style.md)：Rust 编码规范、lint 配置与门禁
- [docs/deploy.md](docs/deploy.md)：部署与运维（WebDAV/bdpan 后端、systemd、反代、缓存、迁移、验收、升级）
- [docs/accounts.md](docs/accounts.md)：账户与权限（角色、注册审批、管理员操作、备份迁移）
- [tests/README.md](tests/README.md)：测试目录、fake 与真实后端验收门禁

## 参考项目

协议与实现大量参考以下开源项目，借鉴的是结构与接口设计，不复制代码。

| 项目 | 语言 | 参考点 |
|---|---|---|
| [git-lfs/git-lfs](https://github.com/git-lfs/git-lfs) | Go | `docs/api/` 是 batch API 的权威规范：字段、`transfers` 协商、错误体 |
| [git-lfs/lfs-test-server](https://github.com/git-lfs/lfs-test-server) | Go | 最小 LFS 服务端骨架（batch 路由、存储接口形状），官方定位为测试用 |
| [go-gitea/gitea](https://github.com/go-gitea/gitea) | Go | 协议层与存储层解耦：`ObjectStorage` 接口 + 多后端实现 |
| [jasonwhite/rudolfs](https://github.com/jasonwhite/rudolfs) | Rust | 同语言最佳参考：本地磁盘缓存、并发去重、损坏对象探测 |
| [OpenListTeam/OpenList](https://github.com/OpenListTeam/OpenList) | Go | 默认 WebDAV 后端的服务端；百度网盘接口细节（>20 MB 需 `User-Agent: pan.baidu.com`、分片上传） |
| [rclone/rclone](https://github.com/rclone/rclone) | Go | 不可随机 seek 的后端如何对外提供 `Range`/`HEAD` 与缓存；[chunker](https://rclone.org/chunker/) 的 2 GiB 分片与 manifest 思路 |

客户端传输代理路线（备用方案，本仓库未采用）可参考：
[lfs-folderstore](https://github.com/sinbad/lfs-folderstore)、
[git-lfs-webdav](https://github.com/mpotthoff/git-lfs-webdav)、
[lfs-dal](https://github.com/regen100/lfs-dal)。

## 许可

待定。
