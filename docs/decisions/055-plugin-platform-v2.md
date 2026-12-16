# ADR-055：Lux 插件平台 v2 架构设计（能力开放、通用原语与开发者工具链）

## 状态

已实施 / Implemented（Phase 0、Phase 1、Phase 2 与 Phase 3 已全部落地）

## 背景

Lux 当前的插件体系（ADR-008 / 010 / 011 / 022 / 023）确立了非常扎实的安全底座：插件以独立进程运行，通过 stdin/stdout JSON 行协议与宿主通信，不直接访问 Lux 数据库、媒体根目录或内部任务对象，且支持单进程多路复用。

然而，结合当前代码实现与实际开发体验，现有体系更接近**「第一方功能的进程隔离拆分机制」**，而非**「面向外部开发者的开放插件平台」**。外部开发者想要独立编写一个 Lux 插件时，会遇到以下六类结构性障碍：

1. **封闭插槽、缺少通用扩展原语**：`src/application/plugin_protocol.rs` 将插件 `type` 硬编码限制在 9 个封闭枚举内（`metadata`、`media_probe`、`ip_location`、`strm_resolver`、`chapter_detector`、`notification`、`danmaku`、`data_migration`、`login_background`）。没有事件钩子、没有通用定时任务、没有插件自有状态存储、也没有受控的反向 Host API。任何超出这 9 个插槽的想法（如字幕下载、Trakt/Bangumi 观影进度同步、播放联动、自定义自动化）都必须修改 Lux 宿主代码。
2. **宿主多处写死官方插件 ID**：`src/application/plugins/mod.rs` 与 `service.rs` 中，弹幕（`org.lux.danmaku`）、STRM 媒体探测（`org.lux.strm-media-info`）、Emby 迁移（`org.lux.emby-migration`）、登录背景（`org.lux.login-background`）以及部分代理绕过和默认回退逻辑直接按官方 ID 查找，而不是按 `capability` 发现。第三方即使按文档实现了同类型插件，安装启用后也不会被调度。
3. **配置隔离不彻底且文档与实现矛盾**：`src/application/plugin_runtime.rs` 中仅 `metadata` 与 `login_background` 通过 `LUX_PLUGIN_CONFIG_PATH` 获得专属配置文件；其余类型仍通过 `LUX_CONFIG_DIR` 拿到整个宿主配置目录（内含其他插件配置、Webhook 凭据文件等），且显式移除了 `LUX_PLUGIN_CONFIG_PATH`。这与 `docs/PLUGIN-DEVELOPER-GUIDE.md` 声称的「新插件不要依赖 `LUX_CONFIG_DIR`」相冲突。
4. **生命周期与可观测性黑洞**：
   - 文档声明了 `plugin.hello`、`plugin.health`、`plugin.shutdown`，但运行时从未调用，停止插件时直接强杀进程。
   - `plugin_runtime.rs` 将插件子进程的 `stderr` 直接导入 `tokio::io::sink()` 丢弃。文档要求开发者把日志写到 `stderr`，但实际运行时既不进 Lux 日志、也无法在后台查看，排查故障极难。
5. **协议契约双重维护并已漂移**：`Lux` 与 `Lux-plugins` 各自维护一份手工复制的 `src/application/plugin_protocol.rs`，目前已经出现字段与常量漂移（例如 `scheduled_tasks`、`ratings.*`、`METADATA_*`）。`docs/PLUGIN-SDK.md` 与实现之间也存在多处不一致（如示例将 `apiVersion` 写为字符串 `"1"`，而解析器要求整数 `1`；部分契约散落在 `Lux-plugins/docs/`）。
6. **缺少开发者工具链（DX 断层）**：没有独立发布的 SDK 或 JSON Schema，也没有本地校验与模拟宿主测试工具。外部开发者只能手拼 JSON、打包 ZIP、重启 Lux 试错。

## 目标与非目标

### 目标

- **官方与第三方平权**：所有插件插槽均由 `capability` 驱动，消除运行时对 `org.lux.*` 的特殊路径。
- **能力边界清晰可见**：用「领域插槽 + 通用原语」两层模型明确回答「Lux 向插件提供什么、不提供什么」。
- **零改宿主即可创造新插件**：补齐事件订阅、通用定时任务、受控反向 Host API 与插件自有 KV 存储，让外部开发者能够独立实现观影同步、字幕源、自动化工作流等插件。
- **开发者体验闭环**：协议单源化、导出 JSON Schema、提供校验与模拟调测 CLI、打通插件 `stderr` 日志采集。
- **平滑兼容 v1**：现有 `apiVersion: 1` 插件在不修改代码的前提下继续可用。

### 非目标

- 不引入进程内动态库（`.so`/`.dylib`）或让插件直接访问 SQLite/PostgreSQL 与宿主机媒体文件系统。
- 首阶段不提供任意前端 JS 注入或自由编写后台 React 页面；UI 仍以声明式 `configFields` 与宿主标准入口为主。
- 不替换 `process` 作为默认运行时（未来可将 WASM 作为可选 `runtime.kind`，但不替代原生进程）。

---

## 核心架构决策

### 1. 两层扩展模型：领域插槽 + 通用原语

Lux 插件平台 v2 将能力清晰划分为两层，任何外部插件可以只实现一个领域插槽，也可以声明 `type: "general"` 仅使用通用原语，或组合使用（受 manifest 权限约束）：

```text
┌──────────────────────────────────────────────────────────────────────┐
│                            Lux 宿主（Host）                           │
│  数据库 / 媒体盘 / ACL / 任务调度 / 计划管理 / 事件总线 / 安全边界       │
├──────────────────────────────────┬───────────────────────────────────┤
│      第一层：领域能力插槽          │       第二层：通用扩展原语          │
│      （宿主主动调用插件）          │   （插件订阅事件 / 自驱任务 / 回调）  │
│  · metadata.*     (刮削/评分)     │  · 生命周期: hello / health / stop │
│  · media.probe    (媒体探测)      │  · 日志观测: stderr 采集与环形缓冲   │
│  · strm.resolve   (直链解析)      │  · 事件钩子: event.dispatch        │
│  · chapters.*     (片头片尾)      │  · 通用任务: task.run              │
│  · danmaku.*      (弹幕)          │  · 受控 Host RPC:                  │
│  · subtitle.*     (字幕 · 新增)   │    host.kv.* / host.catalog.* /    │
│  · notification.* (通知投递)      │    host.sidecar.* / host.task.*    │
│  · ip.location    (IP 归属)       │                                   │
│  · login_background / emby.route │                                   │
└──────────────────────────────────┴───────────────────────────────────┘
```

#### 1.1 全面去硬编码（Capability-First Dispatch）

所有领域插槽统一由 `capability` 发现，宿主不再在运行时逻辑里判断 `org.lux.*`：

| 插槽 / 能力 | 选择模式 | 去硬编码改造点 |
|---|---|---|
| `metadata.*` / `ratings.*` | 媒体库多选（已有） | 清理测试外残留的 `org.lux.tmdb` 特判，统一走 `providerKey` |
| `notification.send` | 通知目标按插件 ID 绑定（已有） | 保持现状，作为开放标杆 |
| `chapters.detect` / `chapters.lookup` | 媒体库 `chapterSourceId`（已有） | 代理绕过改为 manifest/管理员策略配置，移除官方 ID 白名单 |
| `danmaku.match` (+ `search`/`fetch`) | 全局或库级选择已启用插件 | 移除 `service.rs` 中所有 `DANMAKU_PLUGIN_ID` 硬编码，支持任意声明 `danmaku.match` 的插件 |
| `media.probe` | 管理员选择启用中的 `media.probe` 插件 | 移除 `service.rs` 与 `admin_plugins.rs` 中 `MEDIA_INFO_PLUGIN_ID` 特判，配置字段与任务绑定改为通用 capability 发现 |
| `ip.location` | 管理员选择或按优先级回退 | 默认顺序改为按已启用能力列表，不再写死 `org.lux.qoo-ip138` / `org.lux.ip-hiofd` |
| `login_background.get` | 管理员单选（已启用插件之一） | 移除 `image` 字段与调用侧对 `org.lux.login-background` ID 的锁定，改为任意 `login_background` 插件可用 |
| `migration.*` | 迁移向导选择已安装的迁移插件 | 移除 `EMBY_MIGRATION_PLUGIN_ID` 硬编码，支持 Emby / Jellyfin / Plex 等多种第三方迁移插件 |

历史兼容（如旧数据库中仅存了默认配置而未显式选择插件 ID）仅在配置读取/迁移层做一次默认回退，不侵入运行时调度。

---

### 2. 统一配置隔离与生命周期协议

#### 2.1 配置路径统一（终结 `LUX_CONFIG_DIR` 泄露）

- **`apiVersion: 2` 插件一律只接收 `LUX_PLUGIN_CONFIG_PATH`**（指向 `<config_dir>/plugin-config/<plugin-id>.json`），**永不注入 `LUX_CONFIG_DIR`**。
- 同时引入可选通知 `plugin.config_changed`（当管理员保存插件配置时由宿主发给存活进程），插件可热重载配置而不必被强杀重启；不支持热重载的插件可忽略或由宿主按 `hello` 能力声明重启进程。
- 对现有 `apiVersion: 1` 非 `metadata`/`login_background` 插件保留过渡期兼容，待官方插件全部迁移至 `LUX_PLUGIN_CONFIG_PATH` 后移除 `PluginConfigAccess::Shared`。

#### 2.2 生命周期与 `stderr` 日志观测

- **启动握手 `plugin.hello`**：进程启动后宿主首先发送 `plugin.hello`（传入 `hostVersion`、`protocolVersion`、`pluginId`、`grantedPermissions`、`hostCapabilities`），插件返回：
  ```json
  {
    "protocolVersion": 2,
    "maxInflight": 16,
    "supportsConfigReload": true,
    "supportsBidirectionalRpc": true
  }
  ```
  对 `apiVersion: 1` 插件跳过强制握手以保持完全向后兼容。
- **健康检查 `plugin.health`**：管理端查看插件状态或定时巡检时调用，返回 `status`（`OK` / `DEGRADED` / `UNAVAILABLE`）与脱敏摘要。
- **优雅退出 `plugin.shutdown`**：停用、升级、重启服务前先发送 `plugin.shutdown`，等待最多 3 秒后若未退出再 `kill`。
- **接管 `stderr` 日志**：将 `plugin_runtime.rs` 中的 `tokio::io::sink()` 替换为有界按行读取器（单行上限 8 KiB、速率限制、脱敏过滤）：
  - 写入 Lux 结构化日志（`target = "plugin"`, `plugin_id = ...`）；
  - 保留每个插件最近 N 行（如 200 行）的内存环形缓冲，通过管理 API 暴露给管理员与开发者排障。

---

### 3. 通用扩展原语设计（`apiVersion: 2`）

#### 3.1 通用插件类型 `type: "general"`

新增 `type: "general"`（`category` 可选 `AUTOMATION` / `UTILITY` / `MEDIA` / `INTEGRATION`），允许插件不绑定任何旧领域插槽，仅通过「事件订阅 + 通用定时任务 + 受控 Host API」运行。

#### 3.2 声明式事件钩子（`events.subscribe`）

直接复用 Lux 现有 `WebhookEventType`（`src/application/webhooks.rs`）已定义的领域事件集合，避免另造一套事件系统：

- 媒体事件：`MEDIA_ADDED`、`MEDIA_REMOVED`、`METADATA_UPDATED`
- 扫描与任务事件：`SCAN_COMPLETED`、`SCAN_FAILED`、`JOB_FAILED`
- 播放事件：`PLAYBACK_STARTED`、`PLAYBACK_PAUSED`、`PLAYBACK_PROGRESS`、`PLAYBACK_STOPPED`

Manifest 声明：
```json
{
  "capabilities": ["events.subscribe"],
  "subscribedEvents": ["PLAYBACK_STOPPED", "MEDIA_ADDED"],
  "permissions": {
    "hostApi": ["kv.self", "catalog.read"],
    "network": ["api.trakt.tv"]
  }
}
```

投递语义：
- 宿主在事件发生后通过异步有界队列向订阅插件发送 `event.dispatch`（含 `eventId`、`eventType`、`timestamp`、脱敏后的 `payload`——例如 `itemId`、`itemType`、`providerIds`、`libraryId`、播放进度百分比与脱敏用户 ID）。
- 投递严格**异步非阻塞**，单次超时短（默认 5 秒），失败按指数退避有限重试（不阻塞播放或扫描主链路）。
- 敏感信息（原始路径、直链 URL、认证 Token、用户密码/邮箱）默认不进入事件负载。

#### 3.3 通用定时任务（`tasks.run`）

将当前仅服务于 `RATINGS_SYNC` 的 `manifest.scheduledTasks` 泛化为通用原语：

```json
{
  "capabilities": ["tasks.run"],
  "scheduledTasks": [
    {
      "id": "sync-watch-history",
      "name": "同步 Trakt 观影记录",
      "description": "定期拉取并双向同步观影状态",
      "defaultCron": "0 */6 * * *",
      "scope": "GLOBAL"
    }
  ]
}
```

- `scope` 支持 `GLOBAL` 或 `LIBRARY`（宿主自动复用现有 `ScheduledTaskPlan` 的媒体库选择、Cron 调度、并发限制、手动执行与任务活动记录）。
- 到点时宿主调用插件的 `task.run`（传入 `runId`、`taskId`、`libraryIds`、`trigger`），不再要求宿主新增 Rust 枚举或代码分支。
- 插件可通过 Host RPC `host.task.reportProgress` 上报进度，并通过 `task.cancel` 接收管理员取消信号。

#### 3.4 双向受控 Host RPC（Bidirectional JSON-RPC over stdio）

沿用现有基于 `stdin`/`stdout` 的单行 JSON 帧与 request ID 多路复用（ADR-023），仅扩展消息判别规则即可实现全双工双向 RPC，无需引入第二条 IPC 通道或 HTTP 端口：

- **含 `method` 字段的 JSON 行** → 请求（宿主 → 插件，或插件 → 宿主）；
- **含 `result` 或 `error` 字段的 JSON 行** → 响应（按 `id` 路由回对应 pending channel）。

为防止互锁，宿主对「插件发起的 Host RPC」设置独立并发上限（如 `MAX_HOST_RPC_INFLIGHT = 8`）与短超时（如 10 秒），且插件在 `plugin.hello` 中显式宣告 `supportsBidirectionalRpc: true` 才会启用。

#### 3.5 最小权限 Host API 列表（`permissions.hostApi`）

插件只能在 manifest 的 `permissions.hostApi` 中按需声明以下受控能力；安装与启用界面向管理员清晰展示权限清单，未声明的调用由宿主直接返回 `HOST_PERMISSION_DENIED`：

| 权限标识 | 提供的 Host RPC 方法 | 安全边界与约束 |
|---|---|---|
| `kv.self`（默认） | `host.kv.get` / `set` / `delete` / `list` | 严格按 `plugin_id` 隔离命名空间；单键 ≤ 64 KiB、单插件总容量 ≤ 16 MiB；用于保存同步游标、缓存与加密态状态 |
| `catalog.read` | `host.library.list` / `host.item.get` / `host.item.list` | 分页（每页上限 100）、字段投影；返回 `itemId`、标题、年份、`itemType`、`providerIds`、媒体技术摘要；**不返回物理路径与上游直链** |
| `playback.read` | `host.playback.userState` | 仅返回已授权用户的观看进度、已看标记与收藏状态（脱敏用户 ID，不含凭据） |
| `playback.write` | `host.playback.markPlayed` / `updateProgress` | 仅允许更新受控观看状态，经宿主统一审计与幂等校验 |
| `sidecar.subtitle.write` | `host.sidecar.writeSubtitle` | 插件传 `itemId` + 语言/格式 + 文本内容，宿主校验编码/大小/格式后原子写入旁车并登记索引，插件不碰路径 |
| `sidecar.danmaku.write` | `host.sidecar.writeDanmaku` | 插件传 `itemId` + XML 内容，宿主执行 `validate_danmaku_xml` 后原子落盘 |
| `metadata.chapters.write` | `host.item.upsertChapters` | 写入受限章节标记（`IntroStart`/`IntroEnd`/`CreditsStart`），宿主校验边界 |
| `metadata.ratings.write` | `host.item.upsertRatings` | 写入结构化评分，由宿主统一决定是否同步写回 NFO |
| `task.progress` | `host.task.reportProgress` | 仅允许在活跃 `task.run` 上下文内上报当前 `runId` 的进度与摘要 |

> **不可逾越的红线**：宿主永不向插件暴露数据库文件/连接串、原始媒体文件路径（除非显式特许的本地探测契约）、用户密码/会话 Token、其他插件的配置或任意管理员 API。

---

### 4. 协议单源化与开发者工具链（DX）

要让外部开发者「30 分钟内写出并验证第一个插件」，必须把协议与工具链作为一等公民交付：

1. **单一协议事实源（Single Source of Truth）**：
   - 将 `plugin_protocol` 拆为独立 Rust crate `lux-plugin-protocol`（放在 `Lux` workspace 内或独立仓库并发布版本），`Lux` 服务端与 `Lux-plugins` 共同依赖，彻底消除手工复制导致的漂移。
   - 在 Rust 协议类型上接入 `schemars`，CI 自动生成并发布 `schemas/manifest.v2.schema.json` 与 `schemas/rpc.v2.schema.json`，供 Python / TypeScript / Go 外部开发者直接做 IDE 补全与类型生成。
2. **官方开发者 SDK 与最小模板**：
   - 提供轻量 Rust SDK（封装 stdio 双向多路复用、配置读取、stderr 日志、错误码与 SSRF 出站守卫，直接提炼自 `Lux-plugins/src/application/notifier_plugin_sdk.rs`）。
   - 提供 Python 与 Go 的零依赖/少依赖最小模板仓库（含 GitHub Actions 跨架构 `linux-x86_64` + `linux-aarch64` 打包与 `index.json` 发布模板）。
3. **本地开发与一致性校验 CLI（`lux-plugin`）**：
   - `lux-plugin init --lang rust|python|go --template general|danmaku|metadata|subtitle`：一键生成可运行骨架。
   - `lux-plugin validate ./my-plugin`：离线执行与 Lux 服务端完全一致的 manifest 校验、ZIP 大小/文件数/SHA-256 校验。
   - `lux-plugin dev ./my-plugin --call event.dispatch --params ...`：内置 mock 宿主（含内存 KV、mock catalog 与 stderr 实时打印），无需启动完整 Lux 即可完成端到端调测。
   - `lux-plugin conformance ./my-plugin`：针对声明的 capability 运行标准协议一致性测试（畸形输入、4 MiB 边界、stdout 洁净度、错误码规范、超时与关闭行为）。
4. **文档重组**：
   - 以一页清晰的「能力与权限总览矩阵」作为入口，把 `PLUGIN-SDK.md` 与 `PLUGIN-DEVELOPER-GUIDE.md` 中的重复与冲突全部收敛；契约示例由测试自动校验，避免再次出现 `apiVersion: "1"` 这类文档错误。

---

## 分阶段演进路线

| 阶段 | 核心交付 | 风险与兼容性 |
|---|---|---|
| **Phase 0：止血与解耦** | 1. 清理 `service.rs` 中 `danmaku` / `media_probe` / `login_background` / `emby_migration` 的 `org.lux.*` 硬编码，全部改为按 capability 发现与选择；<br>2. 接管插件 `stderr` 到 Lux 结构化日志与环形缓冲；<br>3. 修复 `docs/PLUGIN-SDK.md` 与实现落差（`apiVersion`、配置路径说明等）。 | 低风险，不改现有 RPC 协议，v1 插件零破坏 |
| **Phase 1：协议单源化与生命周期闭环** | 1. 抽离 `lux-plugin-protocol` crate 并产出 JSON Schema；`Lux` 与 `Lux-plugins` 切换共用；<br>2. 实现 `plugin.hello` / `plugin.health` / `plugin.shutdown`；<br>3. 推出 `lux-plugin` 校验与 mock 宿主调测 CLI；<br>4. 全量官方插件迁至 `LUX_PLUGIN_CONFIG_PATH`，为淘汰 `LUX_CONFIG_DIR` 做好准备。 | 低风险，v1 插件通过版本判别保持兼容 |
| **Phase 2：通用原语 MVP（v2 核心）** | 1. 支持 `apiVersion: 2` 与 `type: "general"`；<br>2. 实现双向 stdio RPC 传输层；<br>3. 落地 `events.subscribe`（复用 `WebhookEventType`）、通用 `tasks.run`、`host.kv.*` 与 `host.catalog.*`；<br>4. 用一个官方标杆插件（如 Trakt 观影记录同步或自定义通知自动化）端到端验证。 | 中等复杂度；新增协议路径，不影响 v1 稳定路径 |
| **Phase 3：受控写回与生态扩展** | 1. 开放 `host.sidecar.*` 与 `subtitle` 插槽；<br>2. 管理端上线「插件权限审查确认」与「实时插件日志查看」；<br>3. 发布第三方开发者模板仓库与自建插件源发布指南。 | 中等复杂度，按实际生态诉求渐进开放权限 |

---

## 未采用的方案

1. **以 WASM/WASI 取代原生进程**：音视频探测（`ffprobe`/`ffmpeg`）、部分加密与网络库、以及 Python/Go 社区开发者在 WASM 下门槛高且受限。`process` 运行时语言完全无关、隔离边界清晰；未来可将 `wasm` 作为额外 `runtime.kind` 引入，而非替代。
2. **进程内动态库插件（类似 Jellyfin .NET Assembly）**：Rust 无稳定 ABI，插件 panic 或内存错误会直接拖垮主服务，且强绑定语言与编译版本，与 Lux 的最小权限和可靠性理念冲突。
3. **向插件下发 Lux Admin HTTP Token 调 `/api/v1/*`**：Admin API 权限过宽，难以做到按能力粒度的字段脱敏与媒体路径隔离；通过双向 stdio Host RPC 实现窄接口受控回调，安全审计边界清晰得多。

---

## 已拍板的关键决策

以下四项平台边界已明确，作为 Phase 1–3 的实施基线：

1. **生态定位优先级**：优先面向**「观影同步与自动化」**（Trakt / Bangumi 观影进度同步、自定义通知/脚本，依托 `events.subscribe` + `host.kv.*` + `host.catalog.read` + `tasks.run`）与**「第三方弹幕 / 字幕源」**（依托去硬编码的 `danmaku.*` 以及后续新增的 `subtitle.*` 插槽）。
2. **协议 Crate 仓库归属**：先将 `lux-plugin-protocol`（及 `lux-plugin` CLI）作为 `Lux` 仓库的 workspace 子 crate 维护，确保协议与宿主服务端原子同步、`Lux-plugins` 与外部 Rust 插件在 v2 早期通过 git 引用对接；待 v2 协议稳定后再同步发布到 `crates.io`。
3. **配置隔离收敛策略**：在 `Lux-plugins` 官方插件全部迁至 `LUX_PLUGIN_CONFIG_PATH` 后，直接移除 `PluginConfigAccess::Shared` 与默认向插件注入 `LUX_CONFIG_DIR` 的行为，彻底消除跨插件配置/凭据泄露面。
4. **管理端权限授权交互**：当插件在 manifest 中声明 `hostApi`（如 `catalog.read`、`playback.write`、`sidecar.*.write` 等）时，管理员启用插件必须显式确认权限清单（服务端同步校验，未声明 `hostApi` 的现有 v1 插件不受影响）。
