# 部署与运维

本文面向在 Linux 服务器上把 netdisk-lfs 跑起来并长期维护的人。协议与存储设计见
`AGENTS.md` 指向的本地规格（`.agents/specs/`），代码规范见
[rust-style.md](rust-style.md)，分支与发布流程见 [git-workflow.md](git-workflow.md)。

部署形态（`specs/architecture.md`「部署」）：

```text
git-lfs 客户端 ──HTTPS + Basic Auth──▶ Caddy（TLS 终止，可选）
                                          │ http://127.0.0.1:9001
                                          ▼
                                   netdisk-lfs（systemd system unit，User=lixinlong）
                                          │ 默认：WebDAV（HTTP Basic）──▶ OpenList 127.0.0.1:5244/dav
                                          │ 可切换：bdpan CLI 子进程
                                          ▼
                                   百度网盘 /apps/bdpan/lfs/
```

默认后端是 `webdav`：OpenList 的百度网盘存储按**挂载路径 `/bdpan`、根文件夹
`/apps/bdpan`** 配置，专用用户的 `base_path = /bdpan/lfs`；因此账号根内的 `/`
（`[storage.webdav] objects_root`）对应百度网盘 `/apps/bdpan/lfs`，与
`[storage.bdpan] objects_root` 是同一份目录，切换 `[storage] backend` 不需要搬迁对象。

## 0. 目标形态与假设

- 单实例：**同一数据根 / 缓存目录 / 临时中转目录都只允许一个 netdisk-lfs 进程**——启动时对
  三者分别 flock（`DATA_DIR/netdisk-lfs.lock`、`cache.dir/netdisk-lfs.lock`、
  `$TMPDIR/netdisk-lfs-transient.lock`），第二个实例在绑定端口前就以「已有实例在运行」退出
  （见第 10 节）。
- 服务只监听 `127.0.0.1:9001`，对外一律经反向代理；`/healthz` 与 `/metrics` 没有认证。
- 默认后端依赖可用的 OpenList；只有 `[storage] backend = "bdpan"` 时才需要 `bdpan` CLI 与
  登录凭据（两者可同时保留配置，便于切换）。
- 运行身份是普通用户 `lixinlong`。换用户要同时改 unit 的 `User=`/`Group=`、`PATH`、
  `ReadWritePaths=`、`bdpan_bin`（如用 bdpan）以及 `config.toml`/`webdav.env` 的属主
  （漏一处就会在运行期才暴露）。

安装后的文件与来源：

| 目标路径 | 来源 | 权限 |
|---|---|---|
| `/usr/local/bin/netdisk-lfs` | `cargo build --release` 产物 | `755 root:root` |
| `/etc/systemd/system/netdisk-lfs.service` | 仓库 `deploy/netdisk-lfs.service` | `644 root:root` |
| `/etc/netdisk-lfs/config.toml` | 仓库 `config.toml.example` 复制后修改 | `600 lixinlong:lixinlong` |
| `/etc/netdisk-lfs/webdav.env` | 手动创建，内容 `NETDISK_LFS_WEBDAV_PASSWORD=...`（systemd `EnvironmentFile` 读取；可选，默认后端需要） | `600 lixinlong:lixinlong` |
| `/var/lib/netdisk-lfs/` | unit 的 `StateDirectory=` 自动创建 | `750 lixinlong:lixinlong` |
| `/var/lib/netdisk-lfs/accounts.db` | 首次启动（或首个 config 用户登录）时自动创建，SQLite 账户库 | `640 lixinlong:lixinlong` |
| `/home/lixinlong/.config/bdpan/` | `bdpan login` 自动写入 | `700 lixinlong:lixinlong` |

## 1. 前置条件

- 构建机有 Rust 工具链（`rust-toolchain.toml` 固定版本）与网络：
  `cargo build --release --locked`。
- **默认 WebDAV 后端**：可用的 OpenList（WebDAV 端点只接受 http/https；样例为同机
  `http://127.0.0.1:5244/dav`，不走 Caddy），按 1.1 配置百度网盘存储与专用用户。
- **可选 bdpan 后端**（`[storage] backend = "bdpan"` 或切回时）：服务器有 `bdpan` CLI，放在
  `/home/lixinlong/.local/bin/bdpan`（`[storage.bdpan] bdpan_bin` 是绝对路径，不会去 `PATH`
  里找；环境变量 `BDPAN_BIN` 可覆盖）。网盘目录 `/apps/bdpan/lfs/{objects,tmp}` 已存在
  （`bdpan mkdir` 幂等，可一次建多级）；`tmp_root` 必须是 `objects_root` 的子目录，配置校验
  会拦。
- 反向代理（可选但推荐）：Caddy 或 nginx，能签发证书。

> 只对 `[storage] backend` 选中的 section 做解析与校验；另一个 section 可以原样保留以便
> 切换，但不要求满足当前后端的口令/路径/必填语义（切换后新段才会被要求）。旧版扁平
> storage 字段始终会被拒绝。

### 1.1 OpenList 百度网盘存储与专用用户（默认后端）

1. 确认 OpenList 已添加百度网盘存储：**挂载路径 `/bdpan`**、**根文件夹 `/apps/bdpan`**
   （与 `bdpan` CLI 的授权目录一致；新部署按此添加）。确认存储状态正常、WebDAV 端点可访问（OpenList 的
   WebDAV 路径是 `/dav`，例如 `http://127.0.0.1:5244/dav`），并确保百度网盘侧
   `/apps/bdpan/lfs/tmp` 已存在（可用 `bdpan mkdir` 或 OpenList 页面创建；`objects/`、
   `chunks/`、`manifests/` 会由服务在上传时自动创建）。
2. 新建专用 OpenList 用户（例如 `netdisk-lfs`）：`base_path` 填 `/bdpan/lfs`，授予 WebDAV
   读取/管理权限以及文件写、移动、删除权限。需要新建，不要直接复用现有的全盘账号
   （如 `admin` 或 `lixinlong`，其 `base_path = /`；且 `admin` 的权限位不含 WebDAV 管理
   权限，写入会返回 403）。
3. 用该用户验证 WebDAV 可写可读（也可在服务启动后看 `/healthz` 的 `backend` 与
   `backend_kind`）；口令只写进 3.2 的 `webdav.env`，不要贴进命令行历史、issue 或提交。
4. 两条后端的目录对应关系如下；验收“切回 bdpan”时两条通道必须看到同一批对象：

   | 位置 | 值 |
   |---|---|
   | OpenList 挂载路径 | `/bdpan` |
   | OpenList 存储根文件夹（百度网盘） | `/apps/bdpan` |
   | OpenList 专用用户 `base_path` | `/bdpan/lfs` |
   | `[storage.webdav] objects_root`（账号根内） | `/` |
   | `[storage.webdav] tmp_root`（账号根内） | `/tmp` |
   | 对应百度网盘物理目录 | `/apps/bdpan/lfs`（`objects/`、`chunks/`、`manifests/` 与 `tmp/`） |

OpenList 目录元数据默认缓存约 30 分钟，所以 `/healthz` 的 WebDAV 探活不用已缓存目录，而是
对 `objects/` 下每次新生成的唯一不存在路径发 `HEAD`（200/404 视为查询成功）。

## 2. bdpan 首次登录（带外操作，**不**放进 unit）

默认 `webdav` 部署可跳过本节；只有 `[storage] backend = "bdpan"` 或切回 bdpan 前才需要完成。

登录是交互式的：CLI 打印一个 URL 与设备码，等你在浏览器里授权。systemd 里没有
TTY、也没人盯着屏幕，把它写进 `ExecStartPre=` 只会让服务在无人值守时卡住，所以
**登录是一次性的人工步骤**，与 unit 无关。

以**服务运行用户**登录（凭据按用户隔离，用 root 登录会让凭据落在 `/root` 下，
服务进程读不到）：

```bash
sudo -u lixinlong -H bash -lc 'bdpan login'
```

- 输出里的 URL 与设备码就是凭据：不要贴进 issue、聊天记录或提交信息。
- 凭据落在 `/home/lixinlong/.config/bdpan/`（`config.json`、`.token_key`），
  权限 `600`。
- token 约 30 天有效；续期由 CLI 自己完成，前提是该目录**可写**（第 4 节的沙箱说
  明为什么 `ProtectHome` 不能设成 `true`）。在 bdpan 后端下续期失败时 `/healthz` 会报
  `auth_failed`（第 8 节）。
- 确认方式（不要贴输出）：

```bash
sudo -u lixinlong -H /home/lixinlong/.local/bin/bdpan whoami
```

## 3. 安装二进制、配置与目录

```bash
# 1) 二进制
sudo install -m 755 target/release/netdisk-lfs /usr/local/bin/netdisk-lfs

# 2) 配置目录（750 让运行用户能进，其他人不能列目录）
sudo install -d -m 750 -o root -g lixinlong /etc/netdisk-lfs

# 3) 配置文件：600，owner 是运行用户（unit 以 lixinlong 读它）
sudo install -m 600 -o lixinlong -g lixinlong config.toml.example /etc/netdisk-lfs/config.toml
sudoedit /etc/netdisk-lfs/config.toml
```

`config.toml` 里至少改这些：

1. `[auth.users]` 的口令哈希与用户名。生成哈希：

   ```bash
   printf '%s' '<口令>' | sha256sum      # 取输出的第一个字段（64 个十六进制字符）
   ```

   `role` 只能是 `readwrite`（可上传可下载）、`readonly`（只能下载）或 `admin`
   （读写 + `/admin` 账户管理，见第 13 节）。
   不要把口令本身写进配置文件或提交信息。

2. `[storage]`：确认 `backend`（默认 `webdav`）、`max_object_bytes`（可省略，缺省 0）、
   `chunk_size_bytes`；按需填写 `[storage.webdav]` 与 `[storage.bdpan]`（见 3.1）。
3. 若使用 bdpan：`[storage.bdpan] bdpan_bin` 指向真实的 CLI 绝对路径（默认已写好
   `/home/lixinlong/.local/bin/bdpan`）。
4. WebDAV 口令：若 `backend = "webdav"`（默认），按 3.2 写入
   `/etc/netdisk-lfs/webdav.env`（权限 `600`）；不要把真实口令写进 `config.toml` 或提交信息。

### 3.1 存储配置与默认值

`config.toml.example` 已按新结构给出完整样例（`[storage]` + `[storage.bdpan]` +
`[storage.webdav]`），关键字段如下：

```toml
[storage]
backend = "webdav"            # webdav（默认）| bdpan；切换只改这一行
max_object_bytes = 0          # 逻辑对象总上限（字节）；0 = 不限制，超限返回 422
chunk_size_bytes = 2147483648 # 分片阈值；默认 2 GiB，必须 > 0 且 ≤ 32 GiB

[storage.bdpan]
objects_root = "/apps/bdpan/lfs"
tmp_root = "/apps/bdpan/lfs/tmp"
bdpan_bin = "/home/lixinlong/.local/bin/bdpan"
max_bdpan_procs = 4
bdpan_timeout_secs = 300
bdpan_min_throughput_bytes_per_sec = 102400

[storage.webdav]
url = "http://127.0.0.1:5244/dav"
username = "netdisk-lfs"
password = ""                 # 生产留空，由 NETDISK_LFS_WEBDAV_PASSWORD 提供
objects_root = "/"
tmp_root = "/tmp"
max_requests = 2
timeout_secs = 300
min_throughput_bytes_per_sec = 102400
```

| 键 | 默认/约束 | 说明 |
|---|---|---|
| `storage.backend` | `webdav` | `webdav` 或 `bdpan`；选中的后端必须有对应 section，另一 section 可保留但当前不校验 |
| `storage.max_object_bytes` | 缺省 0（可省略，`0` = 不限制） | 逻辑对象总大小上限；非 0 超限在 batch 与 PUT 返回 422 |
| `storage.chunk_size_bytes` | 2 GiB；`> 0` 且 `≤ 32 GiB` | 逻辑对象超过该值改走分片 + manifest；非法值启动即报错 |
| `storage.bdpan.objects_root` / `tmp_root` / `bdpan_bin` | 选中 bdpan 时必填（`bdpan_bin` 可用 `BDPAN_BIN` 覆盖） | `objects_root` 必须在 `/apps/bdpan/` 下；`tmp_root` 是其子目录；`bdpan_bin` 绝对路径 |
| `storage.bdpan.max_bdpan_procs` | 选中 bdpan 时必填（样例 `4`） | 同时存在的 bdpan 子进程上限 |
| `storage.bdpan.bdpan_timeout_secs` | 300 | 非传输命令固定超时与传输启动宽限（秒）；`0` = 不设超时 |
| `storage.bdpan.bdpan_min_throughput_bytes_per_sec` | 102400（100 KiB/s） | 传输超时 = 启动宽限 + 文件大小/该值；`0` = 关闭按大小放大 |
| `storage.webdav.url` / `username` | 选中 webdav 时必填 | URL 只接受 http/https 且不得内嵌用户名/口令；`url` 不建议经 Caddy |
| `storage.webdav.password` | 可为空（改由环境变量提供） | 选中 webdav 时进程环境 / `.env` / TOML 至少一处非空，否则启动报错；优先级：进程环境 > `.env` > TOML；不进日志 |
| `storage.webdav.objects_root` / `tmp_root` | 选中 webdav 时必填（样例 `/` 与 `/tmp`） | 账号根内路径；`tmp_root` 必须是 `objects_root` 的严格子目录 |
| `storage.webdav.max_requests` | 2 | 同时进行的 WebDAV 请求上限（OpenList 上传会整包落临时目录） |
| `storage.webdav.timeout_secs` / `min_throughput_bytes_per_sec` | 300 / 102400 | 单请求固定超时与按分片大小放大超时；`0` 表示关闭对应项 |

- **大对象**：超过 `chunk_size_bytes` 的逻辑对象在服务端分片（`chunks/` + `manifests/`），
  所以 `max_object_bytes = 0` 时可以支持远超 64 GiB 的单个逻辑对象；`bdpan`/OpenList 的
  物理单文件上限（约 64 GiB）仍作用在每个直接对象/物理分片上。默认 2 GiB 分片下单个清单
  可容纳约 16 TiB 对象；极小分片配超大对象会因 1 MiB 清单上限在开始上传分片前被拒绝。
- **破坏性变更**：扁平 `[storage]` 下的 `objects_root`、`tmp_root`、`bdpan_bin`、
  `max_bdpan_procs`、`bdpan_timeout_secs`、`bdpan_min_throughput_bytes_per_sec` 已移除，
  启动时会报错并提示迁移。步骤见 9.1。
- **只校验活动后端**：只对 `backend` 选中的 section 做解析与校验；保留另一个 section 不影响
  当前后端，切换后新段才会被要求。不需要的 section 可以整段删除。

### 3.2 WebDAV 口令文件与权限

生产把口令放单独的环境文件（`600`，属主运行用户），由 systemd unit 的
`EnvironmentFile=-/etc/netdisk-lfs/webdav.env` 注入：

```bash
sudo install -m 600 -o lixinlong -g lixinlong /dev/null /etc/netdisk-lfs/webdav.env
sudoedit /etc/netdisk-lfs/webdav.env
```

文件内容只有一行（示例占位，不要把真实口令写进仓库或聊天）：

```text
NETDISK_LFS_WEBDAV_PASSWORD=<OpenList 专用用户的口令>
```

- 前缀 `-` 表示文件不存在也不报错；但默认 WebDAV 部署仍需要口令（TOML 或环境变量二选一）。
- 口令不会写入日志、错误体、tracing 字段或进程 argv；`WebdavConfig` 的 `Debug` 已脱敏。
- 使用 `scripts/deploy.sh` 安装时，脚本可在 `backend = "webdav"` 下把环境变量
  `NETDISK_LFS_WEBDAV_PASSWORD` 写入该文件（见第 12 节）。
- 修改口令后 `sudo systemctl restart netdisk-lfs`；`/healthz` 的探活结论最多 30s 刷新。
- 切回 `bdpan` 后可以保留该文件（无害），`[storage.webdav]` 也不会被校验；但切回 WebDAV 前
  要准备好口令。若删掉 `[storage.webdav]` 就不再需要它。

数据目录 `/var/lib/netdisk-lfs` 由 unit 的 `StateDirectory=` 在首次启动时创建并
chown 给 `User=`；想提前建也行：

```bash
sudo install -d -m 750 -o lixinlong -g lixinlong /var/lib/netdisk-lfs
```

> 目前没有 `--check-config` 之类的“只校验不启动”开关：配置错误会在启动时立刻以
> 非零码退出，错误信息带字段名（`journalctl -u netdisk-lfs -n 50` 即可看到）。
> 这是已知边界（第 10 节）。

## 4. systemd 安装与启动

```bash
sudo install -m 644 deploy/netdisk-lfs.service /etc/systemd/system/netdisk-lfs.service
# 可选：unit 的 Documentation= 指向这份本地副本（没有也不影响服务）
sudo install -D -m 644 docs/deploy.md /usr/share/doc/netdisk-lfs/deploy.md
sudo systemctl daemon-reload
sudo systemctl enable --now netdisk-lfs      # enable：开机自启；--now：立即启动
systemctl status netdisk-lfs
journalctl -u netdisk-lfs -f
```

首次启动会扫描缓存目录重建索引（200 GiB 预算、盘上已有大量对象时可能几十秒），
日志里出现「缓存启动扫描完成」才算就绪。这个扫描不受 systemd 启动超时约束
（unit 用 `Type=exec`，exec 成功即视为 started，原因写在 unit 注释里）。

冒烟检查：

```bash
curl -fsS http://127.0.0.1:9001/healthz            # 默认期望 {"status":"ok","backend":"ok","backend_kind":"webdav","cache_enabled":true}
# 切到 bdpan 后 backend_kind 应为 "bdpan"，其余字段语义不变
curl -s  http://127.0.0.1:9001/metrics | head      # 期望 6 个 netdisk_lfs_cache_* 指标
```

启动失败怎么查：

| 现象 | 常见原因 |
|---|---|
| `status=1`，日志有「配置加载失败」 | 字段拼错、缺字段、旧版扁平 `storage` 字段未迁移、`storage.webdav.password` 为空、`objects_root` 不在 `/apps/bdpan/` 下、`chunk_size_bytes` 越界、`cache.max_bytes = 0` |
| `status=1`，日志有「绑定监听地址失败」 | 9001 被占（`ss -ltnp \| grep 9001`），或 `listen` 写了别的地址 |
| `status=1`，日志有「创建缓存目录失败」 | `/var/lib/netdisk-lfs` 权限不对，或不在 `ReadWritePaths=` 内（`ProtectSystem=strict` 会拒绝写） |
| `/healthz` 503 `backend=unavailable`（webdav） | OpenList 未启动、URL 不可达、超时或返回 5xx（第 8 节） |
| `/healthz` 503 `backend=auth_failed`（webdav） | 专用用户口令/权限错误（WebDAV 401/403）；核对 `webdav.env` 与 1.1 的权限 |
| `/healthz` 503 `backend=unavailable`（bdpan） | CLI 路径错、无执行权限、输出无法解析或网盘不可达（第 8 节） |
| `/healthz` 503 `backend=auth_failed`（bdpan） | token 过期或被吊销，重新 `bdpan login`（第 2 节） |

崩溃循环会被 systemd 限速（默认 5 次/10 秒），此时 `systemctl status` 显示
`start request repeated too quickly`；修好配置后 `sudo systemctl reset-failed netdisk-lfs`
再启动。

## 5. Caddy 反向代理（TLS + Basic 透传 + 保留流式）

本节示例一律使用**占位域名 `lfs.example.com`**，请替换成你自己的域名；仓库是公开的，
不要把真实域名、IP 或证书私钥写进任何入库文件。

前提：DNS 的 `A`/`AAAA` 记录已指向运行 Caddy 的这台机器（服务只监听 `127.0.0.1`，
Caddy 与网关同机部署）。改完 Caddyfile 用 `sudo systemctl reload caddy` 生效。

### 5.1 标准端口（80/443，推荐）

```caddyfile
lfs.example.com {
	# 默认走 HTTP-01：需要公网的 80 端口可达。
	# 80 不可达、或需要泛域名时改用 DNS-01（以 Cloudflare 为例，token 由 systemd
	# 环境文件注入，不要写进 Caddyfile 或仓库）：
	# tls {
	#     dns cloudflare {env.CF_API_TOKEN}
	# }

	# 可选：不想把 /metrics 暴露到公网就挡掉（服务本身不鉴权）。
	@metrics path /metrics
	respond @metrics 404

	reverse_proxy 127.0.0.1:9001 {
		# 关闭响应刷新缓冲：大对象要边读边发，攒包会让客户端首字节和进度卡住。
		flush_interval -1
	}
}
```

Caddy 默认会透传 `Host` 与 `X-Forwarded-Proto`，服务端 `[server] public_base` **留空即可**
——batch 下发的 action href 会按请求自动推导成 `https://lfs.example.com/...`。
只有反代改写了主机名/端口、或客户端看到的外部地址与 Host 不一致时，才需要显式配置
`public_base`。

### 5.2 非标准端口（例如 :19333）

不想占用宿主 80/443（已跑别的站点）时，可以整站换端口：

```caddyfile
{
	https_port 19333
}

lfs.example.com:19333 {
	tls {
		dns cloudflare {env.CF_API_TOKEN}
		# 本机解析器看不到 ACME TXT 记录的环境（表现为
		# "timed out waiting for record to fully propagate"）需要这两行：
		propagation_delay 15s
		propagation_timeout -1
	}

	reverse_proxy 127.0.0.1:9001 {
		flush_interval -1
	}
}
```

此时客户端 `.lfsconfig` **必须带端口**：`https://lfs.example.com:19333/lfs/`。
DNS 记录仍只需 A/AAAA；IPv4 需要在路由器把该端口转发到本机，IPv6 需要在主机/路由器
防火墙放行该端口。Cloudflare 橙云（代理模式）不支持非标准端口且会缓冲响应，必须保持
**灰云（仅 DNS）**。

### 5.3 DNS 与证书注意事项

- **A / AAAA**：指向 Caddy 所在机器即可；只有 AAAA（IPv6）时，IPv4-only 的网络/CI
  连不上，建议双栈，或给 IPv4 客户端保留 SSH 隧道（见第 6 节）。
- **IPv6 地址是动态的**（SLAAC/前缀委派）时，前缀变化后 AAAA 会失效，建议用 DDNS
  脚本定时更新该记录。
- **证书**：标准端口直接 `caddy reload` 即可自动申请/续期；DNS-01 需要 DNS 服务商的
  API token（Cloudflare、阿里云、DNSPod 等都有 Caddy 插件，按需安装）。
- **DNS 还没生效时先本地验证**（不依赖公网解析）：

  ```bash
  curl --resolve lfs.example.com:443:127.0.0.1 https://lfs.example.com/healthz
  # 非标端口同理：--resolve lfs.example.com:19333:127.0.0.1
  ```

- **ACME TXT 残留**：Caddy 在挑战中途被重启时，DNS 服务商可能留下
  `_acme-challenge.<域名>` 的 TXT 记录，续期会报「同名记录已存在」（Cloudflare 81058）；
  删除残留 TXT 后重试即可。

三条**不要做**：

1. **不要设请求体上限**（`request_body { max_size ... }`）。Caddy 默认不限，对象上限由
   服务端按 `storage.max_object_bytes` 判定并返回协议错误（422）。在反代先截断，客户端
   看到的是 413，`git lfs` 只会报一个语焉不详的传输失败。
2. **不要开响应缓冲，也不要开响应压缩**。本项目所有大对象都是流式转发
   （`Content-Length` + 逐块写），缓冲只会增加内存与首字节延迟；`application/
   octet-stream` 的对象再压一遍纯属浪费 CPU（LFS 里存的多半已经是压缩过的二进制）。
   确实想省内网带宽，就用 matcher 只对 `/lfs/objects/batch` 这类 JSON 响应启用
   `encode`，并保持对象路径不压缩。
3. **不要在 Caddy 里再配 `basic_auth`**。LFS 的凭据由服务端校验（`[auth.users]`），
   Caddy 默认透传 `Authorization` 头即可；再叠一层会出现两套口令、401 挑战头错乱，
   以及 `git-lfs` 反复重试认证。

防火墙只放反向代理用到的端口（80/443 或你选的非标端口）；`9001` 只监听回环，不需要
对外。若必须跨机抓取 `/metrics`，用 SSH 隧道或在内网直连，不要把它开到公网。

## 6. 客户端配置

仓库内提交 `.lfsconfig`（不含口令）：

```ini
[lfs]
url = https://lfs.example.com/lfs/
```

- 结尾的 `/` 必须保留：客户端会拼 `objects/batch`。
- 还不想配域名/反代时，可以临时用 SSH 隧道（仅限本机测试）：
  `ssh -N -L 9001:127.0.0.1:9001 <user>@<server>`，然后 `.lfsconfig` 用
  `http://127.0.0.1:9001/lfs/`。注意这是明文 HTTP + Basic，只适合本机回环。
- 凭据交给 git credential（或 `~/.netrc`）：

  ```bash
  git config --global credential.https://lfs.example.com.helper store
  git lfs push --all origin main     # 首次会提示输入用户名/口令
  ```

- 只读账号（`role = "readonly"`）只能下载，`push` 会得到 403。
- 用自签证书时优先把 CA 装进系统信任库；临时绕过是
  `git config --global http.https://lfs.example.com.sslVerify false`（不推荐长期使用）。
- 排障时**不要**开 `GIT_CURL_VERBOSE`：它会把 `Authorization` 头（含 base64 口令）
  打到终端，粘日志前务必清掉。用 `GIT_TRACE=1 GIT_TRANSFER_TRACE=1` 足够看清
  协议往返。

## 7. 缓存运维

```bash
# 看缓存现状（对象数、已用/预算字节、命中/未命中/驱逐）
curl -s http://127.0.0.1:9001/metrics | grep '^netdisk_lfs_cache_'

# 清空缓存（随时可做，正确性不受影响，下一次 GET 会回源重下）
sudo systemctl stop netdisk-lfs
sudo rm -rf /var/lib/netdisk-lfs/cache/*
sudo systemctl start netdisk-lfs

# 调整预算：改 config.toml 的 cache.max_bytes 后重启，
# 启动扫描会按新预算做一次 LRU 收敛（不重启不会自动缩小）
sudoedit /etc/netdisk-lfs/config.toml
sudo systemctl restart netdisk-lfs
```

- 目录布局：`<cache.dir>/<aa>/<bb>/<oid>`。`<oid>.part` 是未完成下载的中转文件：WebDAV
  遇到可续传失败（断连、超时、429/5xx 等）会保留它，下一次同 oid 请求用 Range 从已有长度
  继续；不可续传失败（404、哈希不符、损坏清单、永久 4xx）立即删除。启动时会删掉超过 1 小时
  的 `.part` 残留。分片对象还会在同目录产生 `.part.chunks.part` sidecar 记录分片进度；
  保留的 partial 也计入缓存预算，超限时按 mtime 从最旧的开始淘汰。
- 缓存命中不写盘（访问序记在内存），所以 `atime` 不可作运维依据，看 `/metrics`。
- 上传缓冲在 `/var/lib/netdisk-lfs/upload/`，正常情况下请求结束即删除，残留同样
  由启动清理兜底。分片上传/清单/下载使用的本地临时文件在系统临时目录的
  `netdisk-lfs-transient/` 专用子目录（unit 开 `PrivateTmp=true` 时为服务私有 `/tmp`），
  异常退出时由启动扫描清理；`bdpan` 不支持 Range，失败不会保留 `.part`。
- 磁盘写满会让上传/入缓存失败（请求报错，缓存按“可降级”处理），目前**没有**
  剩余空间阈值主动拒绝上传（第 10 节），需要靠监控告警。
- 上游下载中断时对象请求会返回 **503**（`StoreError::Interrupted` → 503，可续传），
  后端/协议错误仍按 502/422 等映射；具体见 8 节与 `specs/api.md`。

## 8. 排障：后端降级与健康检查

`/healthz` 是判定入口，响应固定四个字段：

```json
{"status":"ok","backend":"ok","backend_kind":"webdav","cache_enabled":true}
```

| 字段/取值 | 含义 | 处理 |
|---|---|---|
| `status="ok"` / `"degraded"` | 只有 `backend="ok"` 才是 `ok` 并返回 **200**；否则 `degraded` 返回 **503** | — |
| `backend="ok"` | `bdpan whoami` 成功，或 WebDAV 对 `objects/` 下唯一不存在路径的 `HEAD` 返回 200/404 | — |
| `backend="auth_failed"` | bdpan token 过期/被吊销，或 WebDAV 返回 401/403 | bdpan：重新 `bdpan login`（第 2 节）；WebDAV：核对 `webdav.env` 中的专用用户口令与 1.1 的权限，无需重启，探活结论最多 30s 刷新 |
| `backend="unavailable"` | bdpan：CLI 起不来/输出无法解析/网盘不可达；WebDAV：OpenList 不可达、超时、网络错误或 5xx | 看 `journalctl` 里带 `backend_kind=` 的探活 warn，检查对应后端配置、OpenList 状态与网络 |
| `backend_kind="bdpan"` / `"webdav"` | 当前实际生效的后端 | 切换 `[storage] backend` 并重启后应随之变化 |
| `cache_enabled=false` | 缓存目录建不出来或扫描失败，已降级为直通 | 看启动 warn，检查目录权限与 `ReadWritePaths=`；**只上报不触发 503** |

旧版响应里的 `bdpan` 字段已移除，解析该字段的监控/脚本需改读 `backend` 与 `backend_kind`。
WebDAV 探活使用独立的短超时客户端（不重试、不占业务并发许可），每次对 `objects/` 下新生成的
唯一路径发 `HEAD`，避免 OpenList 的 30 分钟目录缓存造成假健康。

**后端失效不等于服务不可用**：token 失效或 OpenList 不可用只影响回源（batch 探测、PUT、
缓存未命中的 GET）。已经在本地缓存里的对象仍可正常下载，只是没有缓存的请求会失败。所以看到
503 时先确认影响面，再去修复对应后端，不要把缓存也一起清掉（会让影响面扩大到全部对象）。

定位具体请求：

```bash
# 每条响应都有服务端生成的 x-request-id，把它与日志里的 request_id 对上
journalctl -u netdisk-lfs --since "15 min ago" | grep -E 'bdpan 探活失败|WebDAV 探活失败'
journalctl -u netdisk-lfs --since "15 min ago" | grep '<粘贴的 request_id>'
```

> 请求 id 一律由服务端生成：客户端或反代传来的 `x-request-id` 不会被采信（防止伪造
> 关联关系），回写的是服务端自己那个。

## 9. 升级、迁移与验收

```bash
# 1) 构建（在开发机或服务器上）
cargo build --release --locked

# 2) 留一份回滚用的旧二进制
sudo cp -a /usr/local/bin/netdisk-lfs /usr/local/bin/netdisk-lfs.bak

# 3) 换二进制并重启
sudo systemctl stop netdisk-lfs
sudo install -m 755 target/release/netdisk-lfs /usr/local/bin/netdisk-lfs
sudo systemctl start netdisk-lfs

# 4) 验收
curl -fsS http://127.0.0.1:9001/healthz
curl -s  http://127.0.0.1:9001/metrics | grep -c '^netdisk_lfs_'
```

- 停机窗口主要是启动时的缓存扫描（重建索引，不重新下载对象），保留
  `/var/lib/netdisk-lfs/cache` 就不会变长。
- 改了 unit 文件要 `sudo systemctl daemon-reload`；只改 `config.toml` 要
  `sudo systemctl restart netdisk-lfs`。
- 回滚二进制：把 `netdisk-lfs.bak` 换回去再 `restart`。数据目录不用动，但旧二进制与旧
  配置必须配套：配置是 `deny_unknown_fields`，**不认识 `[accounts]`、嵌套的
  `[storage.bdpan]` / `[storage.webdav]`**，回滚前要恢复旧版扁平 `[storage]`（保留一份
  `config.toml` 旧副本）并注释掉 `[accounts]`，否则启动即报配置错误。旧二进制也不认识
  分片清单（`manifests/`、`chunks/`），回滚后分片对象不可读；如果已经写入分片对象，
  优先只回滚后端（同一新二进制把 `[storage] backend` 切回 `bdpan`），不要回滚二进制。

### 9.1 从旧版扁平 storage 迁移到 WebDAV 默认后端

旧版把 `objects_root`、`tmp_root`、`bdpan_bin` 等直接写在 `[storage]` 下；新版改为
`[storage]` 公共项 + `[storage.bdpan]` / `[storage.webdav]` 两个 section。旧扁平字段会被
启动校验明确拒绝。迁移前做好备份（`config.toml` 与数据目录），步骤：

1. **备份**：`sudo cp -a /etc/netdisk-lfs/config.toml /etc/netdisk-lfs/config.toml.bak`；
   至少备份 `/var/lib/netdisk-lfs/accounts.db`（缓存可重建）。若可能回滚旧二进制，保留一份
   旧配置文件在仓库之外。
2. **准备 OpenList**：按 1.1 确认挂载 `/bdpan`（根 `/apps/bdpan`）并新建专用用户
   `base_path = /bdpan/lfs`，并按 3.2 创建 `webdav.env`（`600`）。若用 `scripts/deploy.sh`
   自动生成配置，可在运行前设置 `NETDISK_LFS_WEBDAV_PASSWORD` 由脚本写入（见第 12 节）。
3. **改配置**：把 bdpan 参数原样搬到 `[storage.bdpan]`，新增 `[storage.webdav]`，
   `[storage]` 只保留 `backend`、`max_object_bytes`、`chunk_size_bytes`：

   ```toml
   # 旧写法（会启动失败，已移除）
   # [storage]
   # objects_root = "/apps/bdpan/lfs"
   # tmp_root = "/apps/bdpan/lfs/tmp"
   # bdpan_bin = "/home/lixinlong/.local/bin/bdpan"
   # max_bdpan_procs = 4
   # bdpan_timeout_secs = 300
   # bdpan_min_throughput_bytes_per_sec = 102400

   [storage]
   backend = "webdav"            # 需要先回滚到 bdpan 时填 "bdpan"
   max_object_bytes = 0
   chunk_size_bytes = 2147483648

   [storage.bdpan]
   objects_root = "/apps/bdpan/lfs"
   tmp_root = "/apps/bdpan/lfs/tmp"
   bdpan_bin = "/home/lixinlong/.local/bin/bdpan"
   max_bdpan_procs = 4
   bdpan_timeout_secs = 300
   bdpan_min_throughput_bytes_per_sec = 102400

   [storage.webdav]
   url = "http://127.0.0.1:5244/dav"
   username = "netdisk-lfs"
   password = ""                # 由 webdav.env 的 NETDISK_LFS_WEBDAV_PASSWORD 注入
   objects_root = "/"
   tmp_root = "/tmp"
   max_requests = 2
   timeout_secs = 300
   min_throughput_bytes_per_sec = 102400
   ```

   未显示的 `[server]`、`[cache]`、`[accounts]`、`[auth.users]` 保持原样；完整字段与默认值
   见 3.1 和 `config.toml.example`。
4. **更新 unit 与重启**：

   ```bash
   sudo install -m 644 deploy/netdisk-lfs.service /etc/systemd/system/netdisk-lfs.service
   sudo systemctl daemon-reload
   sudo systemctl restart netdisk-lfs
   journalctl -u netdisk-lfs -n 50    # 应显示实际后端为 webdav
   ```

5. **冒烟与验收**：`curl -fsS http://127.0.0.1:9001/healthz` 的 `backend_kind` 应为
   `webdav`、`backend` 为 `ok`；再按 9.2 完成小对象、>64 GiB、续传与切回 bdpan 验收。
6. **回滚**：
   - 同版本二进制只需回滚后端：把 `[storage] backend` 改成 `"bdpan"`（保留的
     `[storage.webdav]` 此时不校验），确认 bdpan 登录态，`restart` 后检查 `/healthz` 的
     `backend_kind` 为 `bdpan`；对象布局不需要迁移。
   - 对象目录未变：两端 `objects/` 的现有直接对象直接可读；切到 WebDAV 后写出的分片对象
     （`chunks/` + `manifests/`）两种后端共享 `CasStore`，同样可读。
   - 若必须回滚到旧版二进制，按本节开头说明先恢复旧扁平配置并移除嵌套 section；同时注意旧
     二进制不支持分片对象。

### 9.2 验收步骤（切换 WebDAV 后按顺序执行）

以下会读写真实网盘；先在非生产时间或用独立对象确认。客户端仓库配置见第 6 节，下面假设
已有可用 `.lfsconfig` 与 git 凭据。

1. **健康检查**：`curl -fsS http://127.0.0.1:9001/healthz` 应返回
   `backend="ok"`、`backend_kind="webdav"`、`cache_enabled=true`。在可中断 OpenList 的
   测试环境里可再验证：停 OpenList 后 503 且 `backend="unavailable"`；改错口令重启网关
   得到 `backend="auth_failed"`（验证后恢复）。旧监控字段 `bdpan` 已不存在。
2. **小对象**：提交并推送一个 1 MiB 文件，在另一客户端或清掉本地 `.git/lfs/objects` 后
   重新拉取，比对 sha256：

   ```bash
   head -c 1048576 /dev/urandom > small.bin
   git lfs track 'small.bin'
   git add .lfsconfig .gitattributes small.bin && git commit -m "lfs acceptance: small"
   git push origin main
   # 在另一台客户端，或先 rm -rf .git/lfs/objects 之后：
   git lfs pull
   sha256sum small.bin
   ```

   服务端应无回源/哈希错误；此时对象应在网盘 `/apps/bdpan/lfs/objects/<aa>/<bb>/<oid>`。
3. **>64 GiB 大对象**：确认网关本地上传缓冲、系统临时目录、OpenList 临时目录（如
   `/opt/openlist/data/temp`）和缓存盘都有足够余量（至少按 1 份完整对象 + 2 个分片缓冲
   预留；拉回时再留 1 份缓存）。用 `fallocate -l 70G big.bin` 生成（文件系统需支持稀疏/
   预分配）后提交推送：

   ```bash
   fallocate -l 70G big.bin
   git lfs track 'big.bin'
   git add .gitattributes big.bin && git commit -m "lfs acceptance: >64GiB"
   git push origin main
   # 在另一台客户端，或先 rm -rf .git/lfs/objects 之后：
   git lfs pull
   sha256sum big.bin
   ```

   默认 2 GiB 分片下应为 35 个分片 + 1 个清单，可在 OpenList/百度网盘
   `/apps/bdpan/lfs/` 下看到 `manifests/<aa>/<bb>/<oid>` 与
   `chunks/<aa>/<bb>/<chunk_oid>`；单个物理文件远小于 64 GiB。检查网关日志中分片上传与
   清单提交成功、`/healthz` 仍为 200。
4. **下载断点续传**：先用单测确认回归：`cargo test --test unit resume`（或
   `scripts/check.sh`）。手工验证需制造**网关到 OpenList 的上游中断**（客户端自己取消会清理
   当前未完成的 `.part`，不算此场景）：选一个未缓存的大对象开始 GET，中途停 OpenList 或
   断开其 WebDAV 连接；此时请求应返回 **503**，`/var/lib/netdisk-lfs/cache` 下保留
   `<oid>.part`（分片对象另有 `<oid>.part.chunks.part`）；恢复 OpenList 后重试同一请求，
   服务端应带 `Range` 从已有长度继续，最终 200 且 sha256 与 oid 一致，成功后 `.part` 消失。
   若中断期间是永久错误（404、哈希不符、损坏清单），`.part` 会被删除而不是保留。
5. **切回 bdpan**：确认 `sudo -u lixinlong -H /home/lixinlong/.local/bin/bdpan whoami` 正常，
   把 `[storage] backend` 改成 `"bdpan"`（`[storage.webdav]` 可保留，切到 bdpan 后不会被
   校验；切回 WebDAV 前再准备口令），`sudo systemctl restart netdisk-lfs`，确认
   `curl -fsS http://127.0.0.1:9001/healthz` 为 `backend_kind="bdpan"`、`backend="ok"`。
   重新拉取第 2、3 步的小对象与分片大对象并核对 sha256，确认 WebDAV 写入的分片/清单可被
   bdpan 读取；同时 `bdpan ls /apps/bdpan/lfs/manifests`、`bdpan ls /apps/bdpan/lfs/chunks`
   能看到对应路径。验收完成后把 `backend` 改回期望值并重启。

## 10. 已知边界

| 边界 | 说明 |
|---|---|
| 单实例 | 进程内强制，三把 flock 分别保护数据根、`cache.dir` 与临时中转目录：共用其中任何一个的第二个实例都会在启动时失败（崩溃由内核自动释放，无残留锁）。锁文件新建为 0600 且拒绝符号链接。跨机器仍没有分布式锁，同 oid 并发上传只靠 `mv` 冲突兜底 |
| bdpan token 30 天 | 仅 bdpan 后端：access_token 官方有效期 30 天、刷新后仍 30 天；长期凭据是 refresh_token（官方文档标称 **10 年**）。`bdpan` 内置刷新流程（`grant_type=refresh_token`），前提是 `~/.config/bdpan` 可写；只有 refresh_token 失效/被撤销或用户解除授权才需人工 `login` |
| 单对象大小与分片 | `storage.max_object_bytes` 默认 **0 = 不限制**（限制逻辑对象总大小）；超过 `storage.chunk_size_bytes`（默认 2 GiB、上限 32 GiB）的对象在服务端分片为 `chunks/` + `manifests/`，因此支持 >64 GiB 单个逻辑对象（默认分片约 16 TiB 级，受 1 MiB 清单上限约束）。`bdpan`/OpenList 的物理单文件上限（约 64 GiB）只作用在每个直接对象与物理分片上；非 0 的 `max_object_bytes` 超限返回 422 |
| 分片清理 | `chunks/` 没有引用计数/GC：删除对象只删 `objects/` 或 `manifests/`，共享分片与孤儿分片都会保留；上传失败/取消留下的远端 `tmp/` 残留由下次同内容上传前清理兜底或运维手工清理，已提交分片不随失败删除 |
| 大对象本地盘 | LFS PUT 仍把整个对象缓冲到本地上传目录，分片时再留 1 个分片临时文件；WebDAV 上传还会让 OpenList 整包落到其临时目录（如 `/opt/openlist/data/temp`）再分片。>64 GiB 上传需为两处留足磁盘；建议监控 OpenList 临时目录与 `/var/lib/netdisk-lfs/upload` |
| 下载续传 | WebDAV 支持直接对象/分片对象的 Range 续传，缓存 `<oid>.part` 与 `.part.chunks.part` 在可续传失败时保留、在 404/哈希不符/损坏清单等永久错误时删除；`bdpan` 不支持 Range，失败按后端错误（502）且清理 `.part`。向客户端提供 `Range` 仍由缓存文件支持 |
| OpenList 依赖 | 默认后端依赖同机 OpenList；它同时服务其它挂载时，大流量上传会争用其临时盘与线程，OpenList 不可用会让 LFS 回源失败（缓存命中仍可读）。目录缓存约 30 分钟，`/healthz` 已用唯一不存在路径探活规避假阳性；必要时可把 `backend` 切回 `bdpan` |
| 无 LFS 锁 | `git lfs lock` 系列端点未实现 |
| 删账户不删对象 | 对象全局共享、内容寻址：注销/删除账户只删账户行与凭据，**不删任何 LFS 对象**，也没有「某人的对象」视图（见 [accounts.md](accounts.md)） |
| 大对象超时 | 后端各自按「固定超时/启动宽限 + 大小 / 最低吞吐」推导：bdpan 用 `bdpan_timeout_secs`（默认 300s）+ 文件大小 / `bdpan_min_throughput_bytes_per_sec`；WebDAV 用 `timeout_secs`（默认 300s）+ 分片/请求大小 / `min_throughput_bytes_per_sec`（默认均 100 KiB/s）。平均速度低于 100 KiB/s 未传完才判卡死；0 表示关闭对应因子。上传期间进程被杀由 `kill_on_drop` 结束子进程或取消请求，残留由启动扫描清理 |
| 无配额/限速 | 不按账户限额，LFS 传输也没有速率限制；账户侧只有注册（来源地址/小时）与登录失败（用户名/5 分钟）限速，见 [accounts.md](accounts.md) |
| 指标有限 | `/metrics` 只有缓存维度；HTTP 延迟/状态码计数尚未导出 |
| 无配置自检 | 没有 `--check-config`，配置错误靠启动失败暴露 |
| 故障发现延迟 | 探活结论缓存 30s，最长 30s 后才发现 token 失效或 OpenList 不可用（换来的是不为每个探针起子进程/发请求） |
| 磁盘写满 | 请求会失败，但没有“剩余空间低于阈值就拒绝上传”的主动保护 |
| 无优雅分片上传 | 客户端 `git lfs` 的 basic transfer 是一次 PUT 整个对象，中断即重传；服务端已提交的分片按内容寻址复用，不必重传已完成分片 |

## 11. 监控接入

Prometheus 抓取（只在同机或经隧道可达，因为服务只听回环）：

```yaml
scrape_configs:
  - job_name: netdisk-lfs
    static_configs:
      - targets: ["127.0.0.1:9001"]     # 与 Prometheus 同机；跨机请走 ssh -L 或内网直连
```

```bash
# 跨机抓取的最小做法（读端执行）
ssh -N -L 9001:127.0.0.1:9001 lixinlong@lfs-host
```

建议告警：

| 指标来源 | 条件 | 含义 |
|---|---|---|
| `/healthz` 状态码 | 持续 503 超过 2 分钟 | 当前后端不可用（`backend=unavailable`）或鉴权失效（`backend=auth_failed`）；查看响应体的 `backend_kind` 判断是 webdav 还是 bdpan |
| `netdisk_lfs_cache_used_bytes / netdisk_lfs_cache_max_bytes` | 长期 > 0.9 | 预算太小，缓存在反复淘汰 |
| `rate(netdisk_lfs_cache_evictions_total[10m])` | 明显 > 0 | 同上，且表现为反复回源 |
| `rate(netdisk_lfs_cache_misses_total[10m])` | 突然抬升 | 新仓库拉取、缓存被清、或对象集合变化 |

## 12. 一键安装与卸载脚本

`scripts/` 下两个脚本把第 3、4 节的步骤自动化，默认装到 `/opt/netdisk-lfs`：

```bash
# 安装（默认 /opt/netdisk-lfs；会构建 release、渲染 unit、启动服务）
sudo scripts/deploy.sh

# 默认 webdav 且尚无口令文件/TOML 口令时：先在交互 shell 中安全提供环境变量
# （不要让口令进入 shell 历史或命令 argv），再让 sudo 保留该变量后运行脚本：
#   read -rsp 'OpenList WebDAV 密码: ' NETDISK_LFS_WEBDAV_PASSWORD
#   export NETDISK_LFS_WEBDAV_PASSWORD
#   sudo --preserve-env=NETDISK_LFS_WEBDAV_PASSWORD scripts/deploy.sh
# 也可以运行脚本按提示失败后，按 3.2 创建 /etc/netdisk-lfs/webdav.env 再重跑。

# 只装文件、不碰 systemd（无 root 也可，供自测/容器用）
SKIP_SYSTEMD=1 PREFIX=/tmp/ndlfs-smoke/opt/netdisk-lfs scripts/deploy.sh

# 卸载（默认保留配置与数据，方便重装）
sudo scripts/uninstall.sh

# 彻底清理（连 /etc/netdisk-lfs 与 /var/lib/netdisk-lfs 一起删）
sudo scripts/uninstall.sh --yes --purge
```

脚本行为约定：

| 行为 | 说明 |
|---|---|
| 安装位置 | `PREFIX`（默认 `/opt/netdisk-lfs`）：`bin/netdisk-lfs` + `share/deploy.md` + `share/config.toml.example` |
| 配置 | 缺失时才从 `config.toml.example` 生成到 `CONFIG_DIR`（默认 `/etc/netdisk-lfs`，权限 `600`），并把 `bdpan_bin`、`cache.dir` 改成当前环境值；**已存在则不覆盖**，但会校正属主并检查 `bdpan_bin`/`cache.dir` 是否与当前身份、`DATA_DIR` 一致 |
| WebDAV 口令 | 当前配置的后端为 `webdav` 时：优先读取环境变量 `NETDISK_LFS_WEBDAV_PASSWORD` 并写入权限 600 的 `/etc/netdisk-lfs/webdav.env`（口令不进入外部命令 argv 或日志）；已有 `webdav.env` 或 `config.toml` 里 `[storage.webdav] password` 非空则保留；都没有时脚本在启动服务前明确失败并给出创建/设置方法。`backend = "bdpan"` 不要求 `webdav.env` |
| 收尾提示 | 按当前 `backend` 区分后续动作：`webdav` 不再把 `bdpan login` 当必做；只有使用或切回 `bdpan` 时才要求（第 2 节） |
| 数据 | 创建 `DATA_DIR` 及 `cache/`、`upload/` 并 chown 给运行用户（默认 `/var/lib/netdisk-lfs`） |
| unit | 由 `deploy/netdisk-lfs.service` 渲染 `ExecStart`/`User`/`Group`/`WorkingDirectory`/`Environment`/`ReadWritePaths`（每个替换都校验模板未漂移），安装后 `daemon-reload` + `enable` + `restart`，再用 `is-active` 确认进程没在崩溃循环 |
| 构建 | 以调用用户（`SUDO_USER`）身份 `cargo build --release --locked`，避免 root 污染 `target/` 与 sudo 的 secure_path 找不到 cargo |
| 运行身份 | 默认 `$SUDO_USER`；不允许 root（bdpan 凭据在普通用户家目录） |
| 幂等 | 重复执行只刷新二进制与 unit 并重启服务（可当升级用），配置不动 |
| 路径安全 | 所有路径先归一化（去尾斜杠、拒绝空段/`.`/`..`），再按白名单校验：`PREFIX` 只能在 `/opt`、`/usr/local`、`/tmp` 下，`CONFIG_DIR` 只能在 `/etc`、`/tmp` 下，`DATA_DIR` 只能在 `/var/lib`、`/tmp` 下，且不能等于这些顶层目录本身 |
| 自测 | `scripts/deploy.sh --self-test` / `scripts/uninstall.sh --self-test` 覆盖归一化与白名单边界；`SKIP_SYSTEMD=1` 且 `UNIT_DIR` 仍是 `/etc/systemd/system` 时，卸载脚本拒绝删除 unit 文件，避免自测误删生产 unit |
| 卸载护栏 | 默认保留配置与数据；`--purge` 才删除；非交互环境必须显式 `--yes`；每个删除步骤失败都会带上下文报错 |
| 不触碰 | bdpan 登录凭据（`~/.config/bdpan`）、Caddy 配置、网盘对象；已有 `webdav.env` 或 TOML 中的 WebDAV 口令不覆盖 |

脚本不做、需要你手动完成的事：替换配置里的占位口令哈希；按 1.1 新建 OpenList 专用用户；
使用或切回 bdpan 时以运行用户执行 `bdpan login`（见第 2 节）。默认 webdav 时若运行前既没有
提供 `NETDISK_LFS_WEBDAV_PASSWORD`，也没有已有的 `webdav.env` 或配置里的非空 `password`，
脚本会在启动服务前失败并按提示给出创建/设置方法；按 3.2 补齐
`/etc/netdisk-lfs/webdav.env` 后重新运行脚本（或 `sudo systemctl restart netdisk-lfs`）。
命令细节用 `scripts/deploy.sh --help` / `scripts/uninstall.sh --help` 查看。

## 13. 账户与权限

分级账户已合入：账户落在 `DATA_DIR/accounts.db`（SQLite，WAL），口令用 Argon2id；
`config.toml` 的 `[auth.users]` 只保留**引导管理员与应急入口**。角色、注册审批、管理员
API 的完整说明见 [accounts.md](accounts.md)，本节只列部署相关动作。

| 角色 | 下载 | 上传 | 管理账户 |
|---|---|---|---|
| `readonly` | ✅ | ❌ 403 | ❌ |
| `readwrite`（新账户默认） | ✅ | ✅ | ❌ |
| `admin` | ✅ | ✅ | ✅ |

账户状态三种：`active`（可登录）、`pending`（待审批，注册策略 `approval` 的产物）、
`disabled`（已禁用，记录保留）。非 `active` 账户登录一律 401，与口令错误不可区分。

### 13.1 首次启用

1. 配置段用默认值即可（见 `config.toml.example` 的 `[accounts]`）：

   ```toml
   [accounts]
   db = "/var/lib/netdisk-lfs/accounts.db"
   registration = "approval"      # 默认：注册需审批
   default_role = "readwrite"     # 新账户默认读写
   trust_proxy = false            # 直连/SSH 隧道保持 false；在 Caddy 后面可开
   ```

2. 给运维账户引导管理员权限（`role` 新增 `admin`；没有 admin 时 `/admin/*` 403，
   服务仍可正常读写）：

   ```toml
   [auth.users]
   maintainer = { password_sha256 = "<sha256>", role = "admin" }
   ```

3. 重启并登录一次（首次登录会把该账户升级为库里的 Argon2id 账户）：

   ```bash
   sudo systemctl restart netdisk-lfs
   curl -fsS -u 'maintainer:<口令>' https://lfs.example.com/account/me
   ```

4. 打开 `https://lfs.example.com/admin` 确认能看到账户列表；再把注册页
   `https://lfs.example.com/account/register` 发给需要开户的人。

### 13.2 账户库备份（必做）

与第 7 节的缓存**相反**：缓存随时可删，`accounts.db` 删了就没人能登录。把它加进现有
备份任务（`.backup` 是 SQLite 一致性快照，服务在跑也能用）：

```bash
sudo install -d -m 700 /var/backups/netdisk-lfs
sudo sqlite3 /var/lib/netdisk-lfs/accounts.db \
  ".backup '/var/backups/netdisk-lfs/accounts-$(date +%F).db'"
```

- 文件权限是 `0640`（unit 的 `UMask=0027`），里面有口令哈希，备份目录同样要收紧。
- 恢复步骤（停服务 → 替换库 → 启动）与「丢失管理员」的应急方案见
  [accounts.md](accounts.md) 第 8 节。
- `scripts/uninstall.sh --purge` 会删除整个数据目录（含账户库），卸载前先备份。

### 13.3 反向代理与限速

- 注册限速按来源地址统计，登录失败按用户名统计；超限都是 **429**，登录失败超限后即使
  口令正确也拒，排障先看 `journalctl` 的 `reason=too_many_requests`。
- `trust_proxy = true` 时来源地址取 `X-Forwarded-For` 的**最后一段**。Caddy
  `reverse_proxy` 默认会追加该头，同机部署可以打开；服务直连公网或走 SSH 隧道时保持
  `false`，否则客户端能伪造来源绕过注册限速。
- 注册页与 `/admin` 都是普通 HTTP 端点，经同一个 Caddy 站点即可，不要额外叠 Basic Auth
  （见 5.3）。

### 13.3.1 浏览器登录对反代的要求

登录页与 `/account` 依赖会话 Cookie。要让 Cookie 正确带 `Secure`，反代必须：

- 透传原始 `Host`（Caddy 默认满足；不要改写成上游地址）；
- 设置 `X-Forwarded-Proto: https`；
- 服务端 `[accounts] trust_proxy = true`，或 `[server] public_base = "https://<你的域名>"`。

不满足时登录仍可用，但 Cookie 不带 `Secure`，且注册/登录限速会退化成共享桶（按反代地址计数）。会话在内存里，**重启 `netdisk-lfs` 会让所有浏览器掉线**，需要重新登录。

### 13.4 升级与回滚

- 从「纯 config 账户」升级：现有用户继续可用，首次登录自动升级为 Argon2id；建议把
  `maintainer` 改成 `admin` 并重启。完整步骤见 [accounts.md](accounts.md) 第 11 节。
- 回滚到不认识 `[accounts]` 的旧二进制前，先注释掉该段（配置是 `deny_unknown_fields`，
  否则启动失败）；`accounts.db` 可以留在原地，旧版本不读它。若旧二进制也不认识嵌套的
  `[storage.bdpan]`/`[storage.webdav]`，还要按第 9 节恢复旧版扁平 `[storage]`。

### 13.5 浏览器登录排障

| 现象 | 原因与处理 |
|---|---|
| 打开域名还是 404 | 旧版本没有 `/` 登录页；确认部署的是含登录页的版本（`GET /` 应 200） |
| 以前 `/admin` 弹 Basic 框，现在直接是登录页 | 这是新行为：浏览器走表单登录；curl/脚本仍可用 Basic |
| 登录成功但下一个请求又回登录页 | 反代没传 `Host`/`X-Forwarded-Proto`，或 `trust_proxy` 未开导致 Cookie 属性不一致；检查 Caddy 配置与 `[accounts]` |
| 登录后 Cookie 丢失 | HTTPS 站点下反代未设 `X-Forwarded-Proto` 且未配 `public_base`，`Secure` 判定不一致；二者至少配一个 |
| 退出后仍保持登录 | 用的是 Basic 认证（浏览器缓存的凭据无法由服务端注销），关闭浏览器或清除站点凭据；会话登录的退出按钮才有效 |
| 重启服务后要重新登录 | 会话在内存，属预期行为 |
| 登录 POST 返回 403 | 跨站来源被拒（登录 CSRF 防护）；浏览器正常表单不会触发，脚本请勿伪造 `Origin` |
| 登录 POST 返回 415 | `/login` 只接受 `application/x-www-form-urlencoded` 表单 |

### 13.6 账户相关排障

| 现象 | 原因与处理 |
|---|---|
| 账户端点回 503「账户库暂时不可用」 | 库在运行期打不开或查询失败（磁盘满、库文件被删、权限不对）。看 `journalctl` 里带「账户库」的 error；启动期开库失败会直接启动失败，不会带病运行 |
| 注册成功但登录 401 | `approval` 策略下账户还是 `pending`，到 `/admin` 批准；`closed` 下不会有新账户 |
| 登录 429 | 该用户名 5 分钟内失败次数超 `login_failures_per_5min`；等窗口滑出，或管理员确认没有爆破 |
| `/admin` 403 | 当前账户不是 `admin`：改 `[auth.users]` 的 `role` 后重启；检查是否已有其他 admin 生效；若只在**写操作**上 403，检查反代是否保留了原始 `Host`（CSRF 同站校验依赖它） |
| 管理端写请求 415 | JSON 请求要带 `Content-Type: application/json`；表单端点只收 urlencoded |
| 浏览器打开 `/admin` 不弹登录框 | 新版本 401 已带 `WWW-Authenticate`；仍不弹则清除该站点已保存的错误凭据后重试 |
| 引导管理员突然登不上 | 新版本已拒绝用 `[auth.users]` 保留名自助注册（409）；若库里已有历史同名记录（旧版本遗留），用另一个未入库的 config admin 登录删掉它，或按 accounts.md 8.4 改库 |
| 改了 config 口令却登不上 | 该账户已入库，库优先；用旧口令或管理员重置（见 accounts.md 7.2） |
