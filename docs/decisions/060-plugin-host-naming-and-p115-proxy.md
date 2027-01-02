# ADR-060：插件复用宿主命名模板与受控 115 代理原语（支持虚空库自持洗链）

## 状态

已采纳 / Accepted（实施中）

## 背景

ADR-057 确立了 `lux-plugin://` STRM 解析、`host.strm.*`、`host.metadata.search` 与 `ui.panel` 等通用插件原语，官方虚空库插件 `org.lux.p115-void` 基于这些原语实现并声明兼容 `["lux", "lux-hexgate"]`。

在 `lux-hexgate` 融合版（ADR-056）中，宿主已经内置了 `OrganizerConfig` 命名模板（`crates/hexgate-organizer`）与统一的 115 账号池 `Pool115`（`crates/hexgate-p115`）。但因为宿主此前未开放对应受控 Host RPC，导致两个痛点：

1. **配置割裂与风控分散**：管理员需要在 `lux-hexgate` 与 `org.lux.p115-void` 里分别维护命名模板与 115 Cookie；同一账号两端各自直连 115，既不共享 Wave 5 按 UID 限流与 WAF 熔断保护，Cookie 过期时也需改两处。
2. **外部 115 分享易失效**：虚空库最初仅支持「只读引用外部 115 分享」，若原分享主主动取消分享，未缓存在临时目录里的条目将失效。而 115 的分享链接属于独立云端快照——只要将外部资源分批转存到隔离临时目录、生成自己账号的长期分享链接，再删除临时目录源文件，只要自己不主动取消且未触发平台审核封禁，该自持分享即可长期存活且仍保持零常驻网盘空间占用。

## 目标与非目标

### 目标

- **双版兼容、纯 `lux` 零破坏回退**：`org.lux.p115-void` 保持 `compatibleEditions: ["lux", "lux-hexgate"]`。新增 Host RPC 在 `lux-hexgate` 中生效，在纯 `lux` 宿主中统一返回 `HOST_UNAVAILABLE`，插件自动无缝回退到内置模板与私有 Cookie 模式。
- **零凭据泄漏**：严禁向插件暴露 115 Cookie、SEID、CID 原文或完整 `OrganizerConfig` 私有字段；插件仅通过逻辑账号名（`accountName`）或默认主账号委托宿主代调用。
- **统一限流与安全护栏**：所有 115 代理调用均经由 `Driver115` 的 Wave 5 限流与 WAF 熔断器执行，强制禁止操作根目录 `"0"` 并限制分页/批量上限。
- **支持两种入库模式**：虚空库同时支持「直接引用外部链（0 转存）」与「自持洗链（分批转存 → 建长期分享 → 删临时源文件 → 账本切为自持分享码）」，并支持单号自收或双号分治（A 号建分享、B 号播放接收）。
- **零数据库迁移**：不修改 Lux SQLite/PostgreSQL 表结构，插件卸载零残留。

### 非目标

- 不向插件暴露宿主的原始 115 Cookie、CookieCloud 配置或 TMDB API Key。
- 不在 Lux 主程序中添加虚空库业务表或专用 HTTP 业务接口；虚空库账本与洗链流程仍完整隔离在插件私有状态目录内。

---

## 核心架构决策

### 1. 宿主命名配置只读原语（`permissions.hostApi: ["organizer.naming.read"]`）

新增 1 个只读 Host RPC：

| Host RPC 方法 | 请求参数 | 响应结构 |
|---|---|---|
| `host.organizer.getNamingConfig` | `{}` | `{ available: bool, movieTemplate: string, tvTemplate: string, language: string, region: string }` |

- **宿主行为**：
  - 若 `self.plugins.hexgate()` 不可用（纯 `lux` 版），返回 `HOST_UNAVAILABLE`；
  - 从 `hexgate.state().config_snapshot().organizer` 提取 `movie_template`、`tv_template`（经 `normalize_default_tv_template` 规范化）、`tmdb_language` 与 `region`，绝不透出 `tmdb_api_key`、`tasks` 或 `extra`。
- **插件侧适配**：
  - 新增 `namingMode: "HOST" | "CUSTOM"`（默认 `"HOST"`）；
  - 使用宿主模板时，将 `{ext}` 固定映射为 `.strm`，兼容 `{title}`、`{original_title}`、`{year}`、`{season}`、`{season:02}`、`{episode}`、`{episode:02}`、`{resolution}`、`{quality}`、`{edition}`，对虚空库未采集的高级标签（如 `{audio_codec}`、`{release_group}`、`{custom}` 等）替换为空并清理多余括号与分隔符；
  - `special` / `fallback` 模板在宿主无独立配置时保留安全默认值；宿主返回 `HOST_UNAVAILABLE` 或未授予权限时静默回退内置默认模板。

---

### 2. 受控 115 代理原语（`permissions.hostApi: ["p115.proxy"]`）

新增 12 个受控 Host RPC，均在 `lux-hexgate` 中复用 `hexgate.state().pool115` 与 `Driver115`，在纯 `lux` 中返回 `HOST_UNAVAILABLE`：

| Host RPC 方法 | 关键入参 | 返回摘要 | 宿主安全校验与护栏 |
|---|---|---|---|
| `host.p115.listAccounts` | `{}` | `{ accounts: [{ name, uidMasked, enabled, isPrimary, isGuest, vipActive }] }` | 仅返回脱敏摘要，绝不返回 Cookie |
| `host.p115.getAccountProfile` | `{ accountName? }` | `{ accountName, userId, userName, isVip, spaceTotal, spaceUsed }` | 仅返回当前账号公开概况 |
| `host.p115.createDir` | `{ accountName?, parentCid, name }` | `{ cid }` | 校验 `name` 非空/≤128 字符/无路径穿越或控制字符，经 `Driver115` 限流创建 |
| `host.p115.listShareRecursive` | `{ accountName?, shareCode, receiveCode, maxDepth? }` | `{ shareTitle, files: [{ fileId, name, relDir, size, sha1, isDir }] }` | 校验 `shareCode`；`maxDepth` 钳制在 `1..=8`，复用 `Driver115` 目录与页数上限 |
| `host.p115.shareReceive` | `{ accountName?, shareCode, receiveCode, dstDirId, fileIds }` | `{ ok: true }` | **严禁 `dstDirId == "0"`**；`fileIds` 非空且 `≤ 200` 条 |
| `host.p115.shareSend` | `{ accountName?, fileIds, receiveCode?, shareDurationDays? }` | `{ shareCode, receiveCode, shareUrl, shareId }` | `fileIds` 非空且 `≤ 200` 条；`receiveCode` 若指定需为 4 位字母数字；支持长期有效（`-1`） |
| `host.p115.listDirFiles` | `{ accountName?, cid, limit? }` | `{ files: [{ fid, pickCode, name, size, sha1, updatedAt }] }` | **严禁 `cid == "0"`**；`limit` 钳制在 `1..=500` |
| `host.p115.listDirEntries` | `{ accountName?, cid, offset?, limit? }` | `{ entries: [{ fid, cid, pickCode, name, size, sha1, isDir, updatedAt }], total }` | 允许从根目录 `"0"` 只读分页浏览目录与文件；`limit` 钳制在 `1..=500` |
| `host.p115.listDirRecursive` | `{ accountName?, cid, maxDepth?, maxFiles? }` | `{ files: [{ fileId, parentCid, pickCode, name, relDir, size, sha1 }], truncated }` | **严禁 `cid == "0"`**；`maxDepth` 钳制在 `1..=8`，`maxFiles` 钳制在 `1..=5000`，最多遍历 500 子目录 |
| `host.p115.resolveDownloadUrl` | `{ accountName?, pickCode, userAgent? }` | `{ url }` | `pickCode` 非空；`userAgent` 裁剪至 `≤ 512` 字节；校验返回 URL 为合法 `http(s)` |
| `host.p115.deleteFiles` | `{ accountName?, fileIds }` | `{ ok: true, deletedCount }` | `fileIds` 非空且 `≤ 200` 条，拒绝 `"0"` 与非法 ID，走 `Driver115` 限流 |
| `host.p115.cleanRecycleBin` | `{ accountName?, password?, rids? }` | `{ ok: true, cleanedCount }` | 若未传 `rids` 则拉取首批回收站条目（上限 200）清理；不持久化密码、不记日志 |

- **账号解析规则**：`accountName` 为空时默认取 `pool115.primary_driver()`；非空时通过 `pool115.driver_by_name(name)` 解析，未找到则返回 `INVALID_PARAMS`。
- **上游错误分类**：将 115 认证失效、风控限流、资源不存在等错误映射为结构化 RPC 错误码（`P115_AUTH_ERROR`、`P115_RISK_LIMITED`、`P115_NOT_FOUND`、`P115_UPSTREAM_ERROR`），便于插件区分可重试错误与风控错误。

---

### 3. 插件双模适配与「自持洗链（Self-Rehosting）」设计

1. **后端抽象（`HybridP115Backend`）**：
   - 在 `org.lux.p115-void` 内统一以 `AccountRef`（宿主账号别名或插件私有 Cookie）路由调用；
   - `accountMode: "HOST" | "PLUGIN_COOKIE"`（默认 `"HOST"`，当宿主返回 `HOST_UNAVAILABLE` 或未授予 `p115.proxy` 时自动回退 `"PLUGIN_COOKIE"`）；
   - 支持配置 `hostAccountName`（默认主账号，负责浏览与播放时临时接收）与可选的 `shareOwnerAccountName`（自持洗链发分享专用账号，留空则与 `hostAccountName` 相同，兼容单号自收与双号分治）。
   - 切换 `accountMode` 或 `hostAccountName` 时自动清空旧 `temp_cache` 映射与内存直链缓存，避免跨账号 `pick_code` 串号。

2. **自持洗链流程（可选入库模式 + 已有批次一键转自持）**：
   - 导入提交支持 `importMode: "DIRECT_REFERENCE" | "SELF_REHOST"`（并在工作台支持对已有外部链批次触发 `rehostBatch`）；
   - 执行步骤（按 `selfHostBatchSize` 分批，默认每批最多 50 个文件）：
     1. 校验临时目录 CID（禁止 `"0"`）；
     2. 在发分享账号上分批调用 `share_receive` 将目标文件转存至临时目录（或临时子目录）；
     3. 在临时目录定位新转存的 `fid` 集合；
     4. 调用 `share_send`（`shareDurationDays: -1` 长期有效）生成自持 `share_code` / `receive_code`；
     5. 调用 `list_share_recursive` 建立新分享内 `file_id` 与原文件（按 `sha1` / `name` / `size`）的精确映射；
     6. 调用 `delete_files` 清理临时目录源文件（若开启 `cleanRecycleBin` 且配置了密码则顺带清理回收站释放空间）；
     7. 将账本记录的 `shareCode` / `receiveCode` / `fileId` 原子更新为自持分享信息，并保留 `originShareCode` 与 `selfHosted: true` 标记（`.strm` 内的 `lux-plugin://org.lux.p115-void/v1/<record_id>` 路径与 ID 保持不变，无需重写 `.strm` 或重扫媒体库）。

---

## 实施计划与验证门禁

1. **Lux 主仓库**：
   - 扩展 `crates/lux-plugin-protocol`（常量、DTO、权限映射、JSON Schema 与单测）；
   - 扩展 `crates/hexgate-p115`（`Pool115::list_account_summaries`、`Driver115` 的 paced `mkdir` / `share_receive` / `delete_files` / `download_with_ua`）；
   - 扩展 `src/application/plugins/host_api.rs`（11 个新 Host RPC 实现与单测）；
   - 扩展 `web/src/features/admin/plugins/configHelpers.ts`（新增两个权限的中文标签与说明）。
2. **Lux-plugins 仓库**：
   - 更新 `manifests/org.lux.p115-void.json`、`host_client.rs`、`p115_client.rs`、`store.rs`、`template.rs`、`resolver.rs`、`mod.rs`、`ui.rs`、`workbench.html` 与全套单元测试。
3. **质量门禁**：
   - 分别通过 `lux-plugin-protocol`、`hexgate-p115`、`luxd` 相关单测/集成测试、`web` 构建测试、`check-arch-boundaries.py`；
   - 通过 `Lux-plugins` 的 `p115_void` 单元测试、clippy 与编译检查。
