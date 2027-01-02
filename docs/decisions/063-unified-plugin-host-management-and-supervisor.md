# ADR-063：双插件宿主统一管理面与共享 Supervisor 底座（Stage 1 + Stage 2）

## 状态

草案 / Proposed（待项目负责人审阅确认后分期实施）

## 背景

在 Lux 与 Hexgate 后端融合（ADR-056）及 Lux 插件平台 v2/v3（ADR-055 / ADR-057 / ADR-060 / ADR-062）持续演进后，系统内目前并存两套外部插件托管体系：

1. **Lux 插件运行时**（`src/application/plugin_runtime.rs`、`src/application/plugins/`、`crates/lux-plugin-protocol`、`crates/lux-plugin-supervisor`）：
   - 承载元数据、媒体探测、弹幕、字幕、章节、通知、IP 归属、STRM 解析、登录背景与通用自动化插件；
   - 支持 `stdio-jsonrpc`（v1/v2）与 `lux-uds.v1` UDS HTTP/1.1（v3）两种传输，已通过 `crates/lux-plugin-supervisor` 实现 `UdsRpcClient`、`wait_until_healthy`、`RestartBackoff` 与反向 Host RPC 回调服务（`HostCallbackServer`）。
2. **Hexgate 插件宿主**（`crates/hexgate-server/src/pluginhost/`，共 ~10.3k LOC：`installer.rs`、`manager.rs`、`adapters.rs`、`client.rs`、`binfmt.rs`）：
   - 承载云盘存储驱动（`storage`）、资源搜索/订阅源（`source`）与下载器（`downloader`）插件；
   - 基于 UDS HTTP/1.1（`vfs.v1` / `lux-uds.v1`）服务高吞吐流式代理、长连接与内嵌 UI 静态资源分发，具备独立的包安装与升级流水线。

尽管 `crates/lux-plugin-supervisor` 的设计初衷即为 Lux 与 Hexgate 共享底座，但通过实查当前工作区源码，发现实际落地仍存在五处明显割裂：

1. **`lux-plugin-supervisor` 尚未接入 Hexgate**：当前仅 `src/application/plugin_runtime.rs` 依赖 `lux-plugin-supervisor`，`crates/hexgate-server/Cargo.toml` 尚未引入该 crate。
2. **进程监管与退避状态机双份维护**：`crates/hexgate-server/src/pluginhost/manager.rs` 中的 `RestartGuardState`、`wait_plugin_ready_with_poll` 与 `lux-plugin-supervisor` 中的 `RestartBackoff`、`wait_until_healthy` 几乎完全重复（连 200ms 起始退避、10s 上限、30s 窗口、5 次快崩阈值、2s 冷却参数都一致）；但 Hexgate 侧缺少 `0700` 目录权限设置与 macOS/Linux `sun_path` 104 字节安全截断。
3. **日志可观测性不对等且存在无界文件风险**：Lux 侧已将插件 `stderr` 接入有界脱敏环形缓冲（200 行 / 单行 8 KiB）并转发至 `tracing`（`target = "lux::plugin_stderr"`），通过 `/api/v1/admin/plugins/{plugin_id}/logs` 暴露；Hexgate `manager.rs` 则直接把子进程 `stdout`/`stderr` 重定向到 `<state_dir>/<id>/plugin.log`，既无大小轮转上限，也未脱敏、未接入 `tracing` 与 Lux 统一管理端。
4. **出站网络代理注入不一致**：Lux `plugin_runtime.rs` 对子进程执行统一的代理注入与绕过清理（未启用或命中 bypass 时显式 `env_remove` 容器残留 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`）；Hexgate 仅 `PluginInstaller` 持有 `default_proxy_url`，`PluginHostManager::ensure_started` 未向外部插件子进程注入或清理代理环境变量。
5. **二进制架构校验未共享且存在异步阻塞调用**：纯 Rust ELF / Mach-O / Fat / PE 架构校验器（`binfmt.rs`）封在 `hexgate-server` 内部，Lux 插件安装链路无法复用；同时 `manager.rs::ensure_started` 在 `async fn` 内直接执行同步 `std::fs::create_dir_all`、`std::fs::canonicalize`、`open_log_stdio` 与 `std::process::Command`。

## 目标与非目标

### 目标

- **保留双协议、零生态破坏**：保留 `stdio-jsonrpc` 与 `uds-http`（兼容 `lux-uds.v1` 与 `vfs.v1`）两种传输协议，所有已发布 Lux 插件与 Hexgate `hexgate-{driver,source,downloader}-*` 插件零改动继续运行。
- **Stage 1（管理面与运行时治理统一）**：在 Lux 管理端提供统一的只读插件库存、健康状态、脱敏日志与受控重启入口，并统一双宿主对外部插件子进程的出站代理与绕过注入策略。
- **Stage 2（共享 Supervisor 底座收口）**：将 `binfmt`、`RestartBackoff`、有界脱敏 `stderr` 采集、代理环境变量构造、异步进程拉起与 UDS 探活统一收口到 `crates/lux-plugin-supervisor`，消除双份维护和异步阻塞 I/O。
- **零数据库迁移与双形态独立**：不修改 Lux SQLite/PostgreSQL 或 Hexgate SQLite 表结构；保持纯 `lux` 版、融合 `lux-hexgate` 版与独立 `hexgate-rs` 二进制的独立编译与运行边界。
- **严守安全红线**：不泄露凭据、Cookie、Bearer Token 或完整外部 URL；严格校验可执行文件格式与路径安全；不放松 `src/**` 无 `unwrap`/`expect`/`panic!` 约束。

### 非目标

- 不强迫现有 `vfs.v1` 存储驱动/资源源/下载器插件迁移到 stdio JSON-RPC，也不移除既有 `HEXGATE_PLUGIN_MAGIC=hexgate.vfs.v1` 兼容注入。
- 不在本 ADR 内强行合并两套插件包格式（Lux `manifest.json` ZIP 包 vs Hexgate `hexgate.plugin.v1` 制品清单），也不破坏 Hexgate 既有 `/api/plugins/*` 路由（如实例 CRUD、OAuth/QR 认证交互与 `ui-ticket` 端点）。
- 不在本 ADR 提前扩张跨宿主业务 Host RPC（如 Lux 插件调用任意 Hexgate VFS/下载器）；此类 Stage 3 业务能力桥接继续沿用 ADR-060 / ADR-062 模式，按真实需求逐项立项。

---

## 核心架构决策

### 0. 目标分层架构（一套托管底座，双领域编排，双线缆协议）

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│                     Lux 统一管理面（Stage 1：Admin API + Web）                │
│  /api/v1/admin/plugins/*（媒体与扩展）  +  /api/v1/admin/plugins/hexgate/*    │
│  统一只读库存 / 健康状态 / 脱敏日志 / 受控重启 / 代理漂移提示                  │
├─────────────────────────────────────┬────────────────────────────────────────┤
│       Lux 领域插件编排层             │          Hexgate 领域插件编排层         │
│    src/application/plugins/         │   crates/hexgate-server/src/pluginhost │
│  · 能力插槽调度 & 权限审批           │  · VFS / Source / Downloader 适配器   │
│  · Host RPC (kv/p115/hexpool/...)   │  · 实例 CRUD & OAuth/QR 认证流          │
│  · Lux Plugin Store                 │  · hexgate.plugin.v1 安装器与回滚       │
├─────────────────────────────────────┴────────────────────────────────────────┤
│           共享进程托管底座：crates/lux-plugin-supervisor（Stage 2）            │
│  · process : ManagedProcessHandle / 异步 spawn / 优雅停机 / socket 清理       │
│  · uds     : UdsRpcClient / wait_until_healthy (lux-uds.v1 & vfs.v1)         │
│  · backoff : RestartBackoff（指数退避 + 快速崩溃窗口冷却 + 状态快照）          │
│  · stderr  : BoundedLogRingBuffer（200行/8KiB 脱敏 + tracing + 可选轮转落盘） │
│  · env     : PluginProxyEnvPolicy（代理注入 / bypass 清洗 / 目录 0700 权限）  │
│  · binfmt  : ELF / Mach-O / Fat / PE 平台架构校验（跳过合法脚本 shebang）     │
│  · host_rpc: HostCallbackServer（反向 UDS Bearer 鉴权与并发/超时护栏）        │
├─────────────────────────────────────┬────────────────────────────────────────┤
│     传输层 A：stdio JSON-RPC v1/v2   │  传输层 B：UDS HTTP/1.1 (uds.v1/vfs.v1) │
└─────────────────────────────────────┴────────────────────────────────────────┘
```

Workspace 依赖方向保持严格无环：

- `lux-plugin-protocol`（纯协议 DTO 与常量，零业务依赖）
- `lux-plugin-supervisor` → 仅依赖 `lux-plugin-protocol` 与标准基础 crate（**严禁反向依赖 `hexgate-*` 或 `luxd`**）
- `luxd` → 依赖 `lux-plugin-supervisor`
- `hexgate-server` → 依赖 `lux-plugin-supervisor`

---

### 1. Stage 1：统一管理面、脱敏可观测性与出站代理一致注入

#### 1.1 统一管理面路由与只读汇总契约（增量兼容，不破坏旧端点）

保持 Lux 现有 `/api/v1/admin/plugins` 分页接口与 Hexgate 既有 `/api/hexgate/api/plugins/*` 实例管理接口完全向后兼容，新增只读聚合与轻量运维桥接接口（受 `AdminUser` / `AdminCsrfUser` 与 `src/api/` 分层约束保护，全部经 `src/application/hexgate_bridges/` 委托，不直接触碰数据库）：

| 路由 | 方法 | 用途与行为 |
|---|---|---|
| `/api/v1/admin/plugins/hexgate` | `GET` | 返回嵌入式 Hexgate 托管插件列表（含已安装外部二进制槽位与运行态快照）与 `available: bool`；纯 `lux` 版返回 `{ available: false, items: [] }` |
| `/api/v1/admin/plugins/hexgate/{plugin_id}/health` | `GET` | 查询指定 Hexgate 插件的实时健康状态、协议版本、`bootId`、退避冷却剩余时长与代理漂移标记 |
| `/api/v1/admin/plugins/hexgate/{plugin_id}/logs` | `GET` | 读取有界脱敏内存环形缓冲日志（支持 `limit`，上限钳制在 `1..=200`，与 `/api/v1/admin/plugins/{plugin_id}/logs` 返回同构 DTO） |
| `/api/v1/admin/plugins/hexgate/{plugin_id}/restart` | `POST` | 受控优雅重启指定外部插件进程（写管理员审计日志 `HEXGATE_PLUGIN_RESTARTED`） |

管理端统一插件状态摘要字段（Rust `#[ts(export)]` 生成至 `web/src/lib/api/generated/`）：

```json
{
  "pluginId": "p115",
  "runtimeHost": "hexgate",
  "domainGroup": "storage_source_downloader",
  "category": "storage",
  "displayName": "115 Cloud Driver",
  "version": "1.2.0",
  "transport": "uds_http",
  "protocol": "lux-uds.v1",
  "source": "external",
  "running": true,
  "healthStatus": "OK",
  "bootId": "b9f4...",
  "proxyDrift": false,
  "cooldownRemainingMs": 0,
  "lastError": null
}
```

前端管理台插件页据此按两组展示：**「媒体与扩展插件」（Lux）**与**「存储、资源与下载器插件」（Hexgate）**，统一支持健康徽标、查看最近脱敏日志与一键重启，点击实例/认证配置仍跳转至对应配置面板。

#### 1.2 统一有界脱敏日志采集（终结无界 `plugin.log`）

改造 `crates/hexgate-server/src/pluginhost/manager.rs` 的子进程输出处理，废除直接将 `stdout`/`stderr` 重定向到无界文件的 `open_log_stdio(&log_path)`：

1. **管道采集与单行截断**：子进程 `stdout`/`stderr` 均设为 `Stdio::piped()`，由异步读取任务按行消费；单行上限 **8 KiB**，超长行截断并追加 ` ...(truncated)`。
2. **统一脱敏管线**：复用与 Lux `sanitize_stderr_line` + Round 2 `sanitize_hexgate_log_message` 等价的脱敏规则，剥离控制字符、URL 查询参数（`?token=...` / `?key=...`）、`Authorization`/`Cookie` 请求头与内联敏感键值对。
3. **三路受控输出**：
   - **内存环形缓冲**：每插件保留最近 **200 行**（与 Lux `MAX_PLUGIN_STDERR_LINES` 一致），支撑 `/api/v1/admin/plugins/hexgate/{plugin_id}/logs` 秒级查看；
   - **结构化 `tracing` 转发**：以 `target = "hexgate::plugin_stderr"`、`plugin_id = %id`、`stream = "stderr"|"stdout"` 写入 Lux 日志系统；
   - **有界轮转落盘（可选兼容）**：保留 `<state_dir>/<id>/plugin.log` 供独立版与本地排查使用，但通过单文件上限 **5 MiB**、最多保留 1 份 `.1` 备份的方式做写入前轮转，杜绝长期运行撑爆磁盘。

#### 1.3 统一出站网络代理注入与绕过策略

将 Lux `src/application/plugin_runtime.rs` 中经过验证的代理环境变量逻辑抽象为统一策略，双宿主严格执行一致语义：

1. **环境变量集合**：`LUX_PROXY_URL`、`HTTP_PROXY`、`HTTPS_PROXY`、`ALL_PROXY`（及对应小写 `http_proxy`/`https_proxy`/`all_proxy`）与 `NO_PROXY`/`no_proxy`。
2. **确定性覆盖与清理**：
   - 宿主已配置有效代理且插件未命中绕过列表：统一注入代理 URL，并自动在 `NO_PROXY` 中追加 `localhost,127.0.0.1,::1`（确保本地回环与管理回调永不走代理）；
   - 宿主未配置代理或插件命中绕过列表：显式对上述全部代理环境变量执行 `env_remove`，防止 Docker/宿主机环境残留代理变量击穿 Lux 后台网络设置。
3. **嵌入式实时同步与无中断热更新**：
   - 嵌入式启动及管理员在 Lux 后台修改网络代理设置时，通过既有 `HostRuntimeConfigSnapshot` 链路将 `proxy_url` 与 `proxy_bypass` 同步至 Hexgate `PluginHostManager` 和 `PluginInstaller`；
   - 对当前**正在运行**的 VFS/下载器插件，变更代理配置时**不强制立即杀停**（避免中断正在进行的流式播放或下载任务），而是通过比对子进程启动时的 `proxy_fingerprint` 标记 `proxyDrift: true`，由新拉起进程自动生效或由管理员在后台按需点击重启生效。

---

### 2. Stage 2：共享 Supervisor 底座（`crates/lux-plugin-supervisor` 收口）

#### 2.1 模块拆分与迁移映射

将 `crates/lux-plugin-supervisor/src/lib.rs`（当前 1,523 行单文件）拆分为职责清晰的模块，并承接从 `luxd` 与 `hexgate-server` 抽离的公共托管代码：

| 目标模块（`lux-plugin-supervisor`） | 代码来源 | 统一后消除的重复 / 缺陷 |
|---|---|---|
| `src/uds.rs` | 现有 `lib.rs` 中 `UdsRpcClient`、`wait_until_healthy`、`allocate_socket_path_async` | 扩展 `wait_until_healthy` 与健康结构体兼容 `lux-uds.v1` 和 `vfs.v1`；为 Hexgate 引入 `0700` 目录权限与 `sun_path` 104 字节安全截断 |
| `src/host_callback.rs` | 现有 `lib.rs` 中 `HostCallbackServer`、`HostCallbackTokenGuard` | 保持既有 256-bit Bearer 鉴权、8 并发信号量与 10s 超时护栏不变 |
| `src/backoff.rs` | 现有 `lib.rs` 中 `RestartBackoff` | 替换 `hexgate-server` `manager.rs` 的 `RestartGuardState`，新增只读 `RestartBackoffSnapshot` 供健康接口暴露 |
| `src/stderr.rs` | 从 `src/application/plugin_runtime.rs` 下沉 | 统一 `PluginLogEntry`、`PluginLogRingBuffer`、`read_line_bounded`、`sanitize_log_line` 与可选 5 MiB 轮转文件写入器 |
| `src/env.rs` | 从 `src/application/plugin_runtime.rs` 抽离 | 统一 `PluginProxyEnvPolicy`、`apply_proxy_env` 与 `proxy_fingerprint`（SHA-256 脱敏摘要，不存原始带密码 URL） |
| `src/binfmt.rs` | 从 `crates/hexgate-server/src/pluginhost/binfmt.rs` 迁移 | 去除 `HexError` 耦合，改用独立 `BinfmtError`；供 Hexgate `PluginInstaller` 与 Lux `PluginStore`/`PluginCatalog` 共同校验 |
| `src/process.rs` | 新增轻量统一进程句柄 | 提供 `ManagedProcessHandle`、`SpawnSpec`、`TransportKind`、`terminate_gracefully`，统一使用 `tokio::process::Command` 消除同步阻塞 |

#### 2.2 关键技术契约细节

1. **双传输层并存的 `TransportKind`**：
   ```rust
   pub enum TransportKind {
       /// Lux v1/v2 行分隔 JSON-RPC（stdin/stdout 通道）
       StdioJsonRpc,
       /// Lux v3 / Hexgate UDS HTTP/1.1（-socket / -state-dir / -watch-stdin）
       UdsHttp {
           accept_legacy_vfs_v1: bool,
       },
   }
   ```
   - `StdioJsonRpc` 保留 `stdin`/`stdout` 供多路复用 JSON 行协议读写，仅接管 `stderr`；
   - `UdsHttp` 保留 `stdin` 管道作为父进程退出哨兵（`-watch-stdin`），同时接管 `stdout` 与 `stderr` 进入 `PluginLogRingBuffer`，并通过 `allocate_socket_path_async` 分配短路径 Unix Socket。
2. **异步启动与优雅停机序列**：
   - `PluginHostManager::ensure_started` 全面替换同步 `std::fs` 与 `std::process::Command` 为 `tokio::fs`、`allocate_socket_path_async` 与 `tokio::process::Command`（`kill_on_drop(true)` 兜底）；
   - 停机统一顺序：先发送协议层 `shutdown`（支持 `lux-uds.v1` `POST /v1/lifecycle/shutdown` 或关闭 `-watch-stdin` 管道）→ 等待宽限期（默认 3s，探测进程 1.5s）→ 超时后执行 `start_kill()` + `wait()` → 异步清理 `.sock` 文件（外挂 `source == "socket"` 模式不删外部托管的 socket 文件）。
3. **`binfmt` 在 Lux 侧的脚本入口豁免规则**：
   - Hexgate 插件均为编译型原生二进制，安装与加载前强制通过 `validate_binary_file_for_current_platform`；
   - Lux 侧插件允许包含解释型脚本入口（如以 `#!` 开头的 `.sh`/`.py`/Node 入口）或原生二进制入口：当文件头前两字节为 `b"#!"` 时跳过原生二进制头校验；其余原生可执行入口统一走 `binfmt` 校验，在安装阶段即拦截错误 OS/CPU 架构包（如在 `darwin/arm64` 误装 `linux/amd64` 二进制）。
4. **外挂 UDS Socket 模式向后兼容**：
   - `plugin_sockets.json` 允许运维手动挂载独立运行的插件 UDS 路径；`allocate_socket_path_async` 仅用于宿主自行拉起的托管子进程，不影响外挂 `source == "socket"` 条目的连接路径与只读快照语义。
5. **领域层不强行抽象**：
   - `crates/hexgate-server/src/pluginhost/client.rs` 中的 VFS/Source/Downloader 领域请求体与 `adapters.rs` 留在 Hexgate 侧，底层仅复用 `lux-plugin-supervisor` 的连接/探活/超时原语；
   - `src/application/plugins/` 中的能力插槽调度、`PluginHostApiHandler` 与权限审批留在 Lux 侧。

---

## 分期实施路线与验收门禁

为控制变更半径、确保每个增量可独立编译与回滚，拆分为 4 个顺序切片：

| 切片 | 阶段 | 核心交付 | 影响范围 | 关键验证点 |
|---|---|---|---|---|
| **Slice 1A** | Stage 1 | Hexgate `PluginHostManager` 接入有界脱敏日志采集、轮转落盘与代理环境变量策略 | `crates/hexgate-server/src/pluginhost/manager.rs`、`state.rs` | 单测验证日志截断/脱敏/轮转、代理注入与 bypass 清理、代理变更标记 `proxyDrift` |
| **Slice 1B** | Stage 1 | Lux 管理端新增 `/api/v1/admin/plugins/hexgate*` 只读汇总/健康/日志/重启端点及前端分组展示 | `src/application/hexgate_bridges/`、`src/api/admin/admin_plugins.rs`、`web/src/features/admin/plugins/` | 集成测试验证纯 `lux` 空回退、融合版健康/日志/重启审计、`check-api-types.sh`、Web 构建与单测 |
| **Slice 2A** | Stage 2 | 拆分 `lux-plugin-supervisor` 模块，迁入 `binfmt`、`backoff`、`stderr`、`env`；`hexgate-server` 接入依赖并删冗余代码 | `crates/lux-plugin-supervisor/`、`crates/hexgate-server/`、`src/application/plugin_runtime.rs`、`plugin_store.rs` | `lux-plugin-supervisor` 单测（含 ELF/Mach-O/Fat/PE 与 shebang 豁免）、`hexgate-server` 与 `luxd` 回归单测 |
| **Slice 2B** | Stage 2 | `lux-plugin-supervisor` 提供异步 `ManagedProcessHandle` 与兼容 `vfs.v1` 的 `wait_until_healthy`，改造 `manager.rs` 消除同步阻塞调用 | `crates/lux-plugin-supervisor/src/process.rs`、`crates/hexgate-server/src/pluginhost/manager.rs` | 端到端 mock UDS 插件启停/快崩退避/优雅退出/外挂 socket 测试、独立 `hexgate-rs` 二进制构建验证 |

### 统一验收门禁（所有命令均先执行 `source scripts/lux-env.sh`）

1. **Workspace 独立与联调编译测试**：
   - `cargo test --locked -p lux-plugin-protocol -p lux-plugin-supervisor -p hexgate-server`
   - `cargo build --locked -p hexgate-server --bin hexgate-rs`（验证独立版 Hexgate 编译不退化）
   - `cargo test --locked --lib -- application::plugin application::hexgate_bridges::`
   - `cargo test --locked --test admin`（覆盖插件管理端与日志导出回归）
2. **静态检查与边界门禁**：
   - `cargo clippy --workspace --locked --all-targets --all-features -- -D warnings`
   - `cargo fmt --all -- --check`
   - `python3 scripts/check-arch-boundaries.py`
   - `python3 scripts/check-migration-parity.py` & `python3 scripts/check-backend-branches.py`
   - `scripts/check-api-types.sh`（Slice 1B 涉及 `#[ts(export)]` DTO 时必须同步）
3. **Web 端门禁（Slice 1B）**：
   - `pnpm --dir web test` & `pnpm --dir web build`

---

## 风险评估与缓解措施

| 风险点 | 触发条件 | 缓解措施 |
|---|---|---|
| macOS / Linux `sun_path` 超长导致插件无法绑定 UDS | `data_dir` 路径较深且插件 ID 较长 | 统一改用 `allocate_socket_path_async`（12 位短随机后缀 + 20 字符 stem 截断），并将 `run_dir` 权限收紧为 `0700` |
| 修改代理配置时误中断正在播放的 VFS 直链/下载任务 | 管理员在播放期间调整全局网络代理 | 采用 `proxyDrift` 标记而不强杀运行中 VFS 进程，支持新实例生效或管理员主动触发平滑重启 |
| `binfmt` 校验误拒 Lux 脚本类插件 | 第三方插件入口为 `.py` / `.sh` / Node 脚本 | 显式识别 `b"#!"` shebang 跳过原生 ELF/Mach-O/PE 头检查，仅对原生二进制执行平台架构校验 |
| `hexgate-server` 引入新 crate 导致独立版编译失败或依赖膨胀 | `lux-plugin-supervisor` 误引入 `luxd` 或数据库依赖 | 强制 `lux-plugin-supervisor` 仅依赖 `lux-plugin-protocol` 与基础异步/HTTP crate，CI 必跑 `cargo build -p hexgate-server --bin hexgate-rs` |
| Hexgate 外部插件高频率刷屏打满内存或磁盘 | 插件陷入异常死循环输出大量 stderr | 单行 8 KiB 硬截断 + 内存 200 行环形缓冲 + 落盘 5 MiB 单文件轮转（最多保留 1 份备份） |
