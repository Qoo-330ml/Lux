# ADR-062：SHA1 媒体信息缓存插件原语与受控 HexPool FFprobe 代理

## 状态

已采纳 / Accepted

## 背景

在 STRM 与虚空库（如 `org.lux.p115-void`）场景下，海量媒体文件通常在入库或整理时已具备确定性的 40 位内容 SHA-1 与文件字节数。重复对远程网盘直链发起 Range 探测既耗时又容易触发上游网盘风控；而直接将云端缓存逻辑耦合进 Lux 核心，会破坏主库零迁移与插件解耦原则。

与此同时，在 `lux-hexgate` 融合版中，宿主已经内置了 HexPool 云端共享池配置（`hexpool.pool_url`、`hexpool.node_token` 与审批态），HexPool 服务端亦在同一地址下挂载了与秒传索引完全解耦的 `/hexpool/v1/ffprobe/*` 共享缓存接口。

为使外部 `media_probe` 缓存插件（如 `org.lux.sha1-probe-cache`）能够零凭据泄露地复用宿主 HexPool 连接、实现「未命中回退内置探测后自动脱敏反哺」的闭环，并安全解锁虚空库纯缓存媒体信息补全，本 ADR 定义一组最小、通用的宿主插件原语。

## 目标与非目标

### 目标

- **双版兼容、零破坏回退**：新增 Host RPC 在 `lux-hexgate` 中生效；在纯 `lux` 宿主中统一返回 `HOST_UNAVAILABLE`，插件无缝回退至独立配置的外部缓存节点。
- **零凭据泄露**：严禁向插件暴露 `hexpool.node_token`、`apply_secret` 或 `callback_secret` 原文；状态接口仅返回脱敏后的池地址（scheme + host）。
- **与秒传业务开关解耦**：即使 `hexpool.assist_enabled == false`，只要 `hexpool.pool_url` 与 `hexpool.node_token` 已配置，宿主即可代理 `/hexpool/v1/ffprobe/*` 查询与反哺。
- **未命中回退与异步反哺闭环**：当外部 `media_probe` 插件返回 `MEDIA_PROBE_CACHE_MISS` 且宿主内置 Range 探测成功时，若插件声明 `media.probe.report` 能力且源具备合法 40 位 `content_sha1`，宿主以有界 fire-and-forget 异步回传纯技术规格（不含 URL、路径、凭据或缩略图）。
- **虚空库零风控纯缓存恢复**：支持 `media.probe` 请求中的 `cacheOnly: true` 标志；对 `StrmTargetKind::Plugin`（`lux-plugin://`）在具备 `content_sha1` 且启用了外部 `media_probe` 插件时，允许执行纯缓存探测，命中即写库，未命中静默跳过，绝不回退内置拉流探测。
- **零主库迁移**：不修改 Lux SQLite/PostgreSQL 表结构，所有插件本地缓存、反哺队列与节点配置均隔离在插件 `--state-dir` 内。

### 非目标

- 不改变 `.strm` Tier-0 直连边界，不代理媒体字节，不对远程 `.strm` 在用户播放热路径触发 `ffprobe`。
- 不在 Lux 主程序内内置 FFprobe 云端缓存表、竞速器或上传队列。

---

## 核心架构决策

### 1. 异步探测结果反哺能力：`media.probe.report`

- 新增可选能力常量 `MEDIA_PROBE_REPORT_CAPABILITY = "media.probe.report"` 与 RPC 方法常量 `MEDIA_PROBE_REPORT_METHOD = "media.probe.report"`。
- 请求载荷 `MediaProbeReportRpcRequest`：
  - `sha1`: 40 位十六进制内容指纹
  - `fileSize`: 正整数文件字节数
  - `media`: 规范化 `MediaProbeRpcResult`（`thumbnailJpegBase64` 强制置空，绝不含 URL、物理路径、User-Agent 或用户 ID）
- 宿主仅在非 `cacheOnly` 模式下、外部插件返回 `MEDIA_PROBE_CACHE_MISS` 并由内置探测成功返回有效流信息后触发；调用受有界并发信号量与 3 秒硬超时保护，失败仅记 debug 日志，绝不阻塞主探测流程。

### 2. 纯缓存探测标志：`media.probe` 的 `cacheOnly`

- 宿主在调用外部 `media_probe` 插件的 `media.probe` RPC 时，可附加布尔字段 `cacheOnly`（默认省略/视为 `false`）。
- 当 `cacheOnly == true` 时：
  - 插件仅允许查询本地缓存与云端元数据缓存，严禁触碰任何视频流或网盘文件下载接口；
  - 若返回 `MEDIA_PROBE_CACHE_MISS`，宿主严禁回退至内置 Range 探测。
- 对 `StrmTargetKind::Plugin`（如 `org.lux.p115-void`）：当源包含合法 `content_sha1` 且当前启用的 `media_probe` 插件为外部插件时，`StrmProbeService` 通过 `probe_media_cache_only` 发起一次纯缓存查询；命中则按标准流程持久化媒体流信息与旁车，未命中则标记跳过（不产生错误告警与冷却惩罚）。

### 3. 受控 HexPool FFprobe 代理原语（`permissions.hostApi: ["hexpool.probe.proxy"]`）

新增 5 个 Host RPC 方法，映射至 `HOST_API_HEXPOOL_PROBE_PROXY = "hexpool.probe.proxy"`：

| Host RPC 方法 | 对应 HexPool 路由 | 宿主超时与安全护栏 |
|---|---|---|
| `host.hexpool.probeStatus` | 本地配置只读摘要 | 脱敏 `poolUrlMasked`（仅保留 scheme+host+port），绝不暴露 `node_token` / `apply_secret` / `callback_secret` |
| `host.hexpool.probeStats` | `GET /hexpool/v1/ffprobe/stats` | 硬超时 3s，返回在线状态、RTT 延迟、样本总量与协议版本 |
| `host.hexpool.probeLookup` | `GET /hexpool/v1/ffprobe/lookup` | 硬超时 2s；校验 40 位 hex `sha1`（转大写）与正整数 `fileSize`；HTTP 404 归一为 `{ hit: false }` |
| `host.hexpool.probeBatchLookup` | `POST /hexpool/v1/ffprobe/batch-lookup` | 硬超时 5s；限制 `1..=100` 条并校验全部 `sha1` |
| `host.hexpool.probeSubmit` | `POST /hexpool/v1/ffprobe/submit` | 硬超时 5s；限制 `1..=20` 条，逐条校验 `sha1`、`fileSize > 0`、`streams` 非空且拒绝 `thumbnailJpegBase64` |

- 纯 `lux` 版（`self.hexgate` 未挂载）统一返回 `HOST_UNAVAILABLE`。
- 融合版未配置 `pool_url` 或 `node_token` 时：`probeStatus` 返回 `{ available: true, configured: false, ... }`，其余方法返回 `HEXPOOL_NOT_CONFIGURED`。
- 上游鉴权与限流错误结构化映射为 `HEXPOOL_AUTH_ERROR`、`HEXPOOL_RATE_LIMITED` 与 `HEXPOOL_UPSTREAM_ERROR`。

---

## 实施范围与验证门禁

1. **Lux 主仓库**：
   - `crates/lux-plugin-protocol/src/lib.rs`：新增常量、权限映射、DTO 与单测；
   - `src/application/plugins/host_api.rs`：实现 5 个 `host.hexpool.probe*` RPC 与单测；
   - `src/application/plugins/mod.rs`、`media_capabilities.rs`、`strm_probe.rs`：实现 `cacheOnly`、`media.probe.report` 有界异步反哺与虚空库纯缓存探测；
   - `web/src/features/admin/plugins/configHelpers.ts`：补充 `hexpool.probe.proxy` 权限中文标签与说明。
2. **Lux-plugins 仓库**：
   - 新增 `org.lux.sha1-probe-cache`（`apiVersion: 3`、`uds_http`、`ui.panel`）：L0 内存 LRU + L1 SQLite + L2 混合多节点竞速/降级与熔断 + 持久化异步反哺队列 + 嵌入式管理工作台。
