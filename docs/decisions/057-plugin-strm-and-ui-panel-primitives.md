# ADR-057：Lux 插件平台扩展原语（插件 STRM、受控写入、元数据检索与 UDS 管理工作台代理）

## 状态

已采纳 / Accepted（Phase 1 实施中）

## 背景

ADR-055 确立了 Lux 插件平台 v2 的两层扩展模型（领域能力插槽 + 通用扩展原语），后续的 `apiVersion: 3` (`lux-uds.v1`) 又引入了基于 Unix Domain Socket 的 HTTP/1.1 进程传输（`--socket`）、独立持久化状态目录（`--state-dir`）与反向 Host Callback 通道（`--host-socket`）。

当外部或官方插件需要实现**高动态、易受上游平台策略影响**的云端媒体源/虚空 STRM/整理工作流时，我们希望将这些业务逻辑 **100% 隔离在可独立安装与卸载的插件中**——一旦上游平台规则失效，管理员直接卸载插件即可零残留，不改动、不污染 Lux 主程序代码与数据库。

核对现有宿主实现后，存在四项与具体网盘/业务无关的**通用平台能力缺口**：

1. **`strm.resolve` 仅限 `smb://` / `ftp://` 且未透传 `User-Agent`**：
   - `classify_strm_target` 不识别插件专属 STRM 命名空间；
   - `StrmResolveRpcRequest` 仅携带 `{ target }`，未透传播放器的 `User-Agent`，导致对 UA 一致性有校验的上游 CDN/直链网关无法正常签发 302 直链。
2. **缺少受控 `.strm` 写入与局部增量扫描原语**：
   - 插件被安全隔离在媒体根目录之外，无法在不破坏路径隔离红线的前提下，将整理后的规范 `.strm` 写入管理员授权的媒体库并触发局部增量扫描。
3. **插件无法复用宿主已配置的元数据刮削源与缓存**：
   - 需要做片名匹配/人工纠偏的插件如果自行对接 TMDB/豆瓣，既要求用户重复配置 API Key，又无法共享 Lux 的 `ProviderResponseCache`。
4. **复杂交互插件缺少受控管理工作台承载能力**：
   - 声明式 `configFields` 适合简单参数配置，但无法承载多步导入向导、目录树预览、置信度分组与人工纠偏等富交互；而 `apiVersion: 3` 插件已经运行在宿主管控的 `0700` Unix Domain Socket HTTP 服务上，天然适合作为受控 UI 代理后端。

## 目标与非目标

### 目标

- **主程序零业务耦合**：Lux 主仓库不引入任何特定网盘或上游平台的协议、表结构、凭据字段或前端页面；所有新增能力均为通用平台原语。
- **卸载即零残留**：插件停用或卸载后，其 `lux-plugin://<id>/...` 路由与 `/api/v1/admin/plugins/{id}/ui/*` 代理入口立即失效，主程序无死代码残留。
- **最小权限与显式授权**：`strm.write` 与 `metadata.read` 均纳入 `permissions.hostApi`，启用时走管理员显式权限审批流程；`.strm` 写入与删除严格限定在插件自有命名空间内。
- **遵守全部 Lux 红线**：`.strm` 维持 Tier-0 Direct-only（302/307 重定向，绝不代转发媒体字节或服务端转码）；不触发全库扫描；后台自动探测绝不对插件 STRM 发起上游调用风暴。

### 非目标

- 不允许插件直接读写宿主机任意路径或直接访问 Lux SQLite/PostgreSQL 数据库。
- 不向插件暴露 Lux 管理员会话 Cookie、Bearer Token、API Key 或其他插件的配置与凭据。
- 不允许插件在 Lux 主 SPA 内注入任意原生 JS；插件工作台通过受控代理与同源 `iframe` 承载。

---

## 核心架构决策

### 1. 插件命名空间 STRM 解析（`lux-plugin://<plugin_id>/...` + `userAgent`）

1. **协议格式**：
   - `StrmTargetKind` 新增 `StrmTargetKind::Plugin`，识别 `lux-plugin://<plugin_id>/<opaque_path_and_query>`（scheme 大小写不敏感）。
   - `<plugin_id>` 必须满足 Lux 插件 ID 校验规则（`[a-zA-Z0-9._-]`，长度 1..=128），`<opaque_path_and_query>` 非空且不含控制字符。
   - **单一目标路由**：解析 `lux-plugin://<plugin_id>/...` 时，宿主**仅**将该请求路由给已安装、已启用且声明 `strm.resolve` 的目标 `<plugin_id>`，不向其他插件广播，彻底消除跨插件 scheme 冲突。`smb://` 与 `ftp://` 保持原有行为不变。
2. **协议扩展（向后兼容）**：
   - `StrmResolveRpcRequest` 增加可选字段：
     ```json
     {
       "target": "lux-plugin://org.example.provider/v1/item/42",
       "userAgent": "Infuse-Direct/8.0"
     }
     ```
   - `userAgent` 仅透传经过基本裁剪的客户端 `User-Agent`（最大 512 字节），**绝不**透传 `Cookie`、`Authorization` 或其他敏感请求头。
   - 插件必须返回合法的 `http://` 或 `https://` 直链（经 `validate_strm_resolver_url` 校验），宿主以 302/307 重定向给播放器直接拉流（Tier-0 Direct-only）。
3. **Web 与 Emby 双端一致**：
   - Emby 播放（`emby_catalog/item_dto.rs`、`api/media/streaming.rs`）与 Lux Web Direct Play（`api/playback/lux_web.rs`、`api/media/streaming.rs`）统一支持 `StrmTargetKind::Plugin`，播放时传入 `client_user_agent(headers)`。
4. **防风控探测护栏**：
   - 后台 STRM 探测与首播自动探测默认跳过 `StrmTargetKind::Plugin`，避免批量扫描或无意探测在上游触发高频接口风控。

---

### 2. 受控 `.strm` 写入与局部增量扫描（`permissions.hostApi: ["strm.write"]`）

新增 Host API 权限 `"strm.write"`，提供 3 个受控双向 Host RPC：

| Host RPC 方法 | 请求参数 | 宿主安全校验与行为 |
|---|---|---|
| `host.strm.upsert` | `{ libraryId, relativePath, content, overwrite?: bool }` | 1. 校验 `libraryId` 存在且解析其媒体库根目录；<br>2. 校验 `relativePath` 为干净的相对路径（禁止 `..`、绝对路径、控制字符、隐藏路径逃逸），且必须以 `.strm` 结尾；<br>3. 校验 `content` 为单行非空文本、≤ 8 KiB，且**必须以 `lux-plugin://<calling_plugin_id>/` 开头**（强约束命名空间归属，禁止写本地路径或任意外链）；<br>4. 在阻塞线程池校验父目录规范化路径不越界出库根，原子落盘（`write_file_atomically`）。 |
| `host.strm.delete` | `{ libraryId, relativePath }` | 1. 校验路径位于 `libraryId` 根目录内且为 `.strm` 普通文件；<br>2. **读取并验证当前文件内容以 `lux-plugin://<calling_plugin_id>/` 开头**，否则拒绝删除（结构化归属证明，无需新增宿主数据库表，绝不误删用户或其他插件的文件）；<br>3. 删除文件并向上清理空目录（严格止步于媒体库根目录）。 |
| `host.strm.triggerScan` | `{ libraryId, paths: string[], deletedPaths?: string[] }` | 校验所有路径为合法相对路径，单次上限 500 条，调用 `ScanJobService::enqueue_incremental_changes` 触发局部增量扫描；**绝不触发全库扫描**。 |

---

### 3. 复用宿主元数据检索（`permissions.hostApi: ["metadata.read"]`）

新增 Host API 权限 `"metadata.read"`，提供 1 个只读 Host RPC：

- **`host.metadata.search`**：
  - 请求：`{ query: string, itemType: "MOVIE" | "SERIES", year?: number, language?: string, limit?: number }`（`limit` 默认 10、上限 25）。
  - 宿主通过 `ScraperResolver` 选择已配置的元数据插件（复用 Lux `ProviderResponseCache` 与代理配置）执行检索。
  - 返回脱敏轻量候选列表：`{ providerKey, items: [{ providerId, title, originalTitle?, year?, overview?, posterUrl?, itemType }] }`。不泄露刮削器配置、API Key 或宿主内部路径。

---

### 4. 受控插件管理工作台代理（`capabilities: ["ui.panel"]`）

复用 `apiVersion: 3` (`lux-uds.v1`) 已有的 Unix Domain Socket HTTP/1.1 传输与独立状态目录（`--state-dir`，同时注入 `LUX_PLUGIN_STATE_DIR` 环境变量），**不开放任何额外本地 TCP 端口**：

1. **Manifest 契约**：
   - 新增能力常量 `UI_PANEL_CAPABILITY = "ui.panel"`，仅允许 `apiVersion >= 3` 且 `runtime` 为 `uds_http` 的插件声明。
   - 新增可选 manifest 字段 `uiPanel?: { title?: string, entryPath?: string }`（`entryPath` 默认 `"/"`，必须为以 `/` 开头的安全相对路径）。
2. **UDS 上游协议**：
   - 插件在其 UDS HTTP 服务上将工作台静态资源与私有接口挂载于 `/ui` 及 `/ui/*`（与 `/v1/health`、`/v1/rpc/*`、`/v1/lifecycle/*` 完全隔离）。
3. **宿主代理路由与安全边界**：
   - 新增管理端路由：
     - `ANY /api/v1/admin/plugins/{plugin_id}/ui`
     - `ANY /api/v1/admin/plugins/{plugin_id}/ui/{*path}`
   - **鉴权与 CSRF**：`GET` / `HEAD` 校验 `AdminUser`；`POST` / `PUT` / `PATCH` / `DELETE` 校验 `AdminCsrfUser`（严格遵循 Lux 同源/CSRF 策略）。
   - **资格校验**：目标插件必须已安装、已启用、为 `uds_http` 运行时且声明 `ui.panel`；否则返回 `404` / `503`。
   - **请求清洗**：剥离 `Cookie`、`Authorization`、`X-Emby-Token`、`X-MediaBrowser-Token`、`X-Api-Key`、`Host` 及 hop-by-hop 头；仅透传安全内容/协商头，并注入 `X-Lux-Plugin-Ui-Base`（`/api/v1/admin/plugins/{plugin_id}/ui`）与脱敏 `X-Lux-Admin-Actor`。请求体上限 4 MiB，响应体上限 16 MiB。
   - **响应安全头**：强制附加 `X-Frame-Options: SAMEORIGIN`、`Content-Security-Policy: frame-ancestors 'self'`、`X-Content-Type-Options: nosniff`，对非静态响应附加 `Cache-Control: no-store`，并禁止上游透传 `Set-Cookie`。
4. **前端通用承载**：
   - 管理端 `AdminPlugin` DTO 暴露 `hasUiPanel` 与可选 `uiPanel` 元信息。
   - `PluginCard` 在插件已安装、已启用且具备 `ui.panel` 时展示通用「工作台」按钮，点击后以弹窗/抽屉内嵌同源 `iframe`（`src="/api/v1/admin/plugins/{plugin_id}/ui{entryPath}"`）加载插件工作台。Lux 前端零业务逻辑耦合。

---

## 实施阶段

- **Phase 1（本 ADR 范围，Lux 主仓库）**：
  1. 扩展 `lux-plugin-protocol`（能力常量、权限常量、RPC DTO、manifest 校验、JSON Schema 与单测）；
  2. 扩展 `lux-plugin-supervisor`（`UdsRpcClient::proxy_ui_request` 与 UDS 代理测试）；
  3. 扩展 Lux 宿主（`StrmTargetKind::Plugin` 全链路、`resolve_strm_target` 透传 `userAgent`、`host.strm.*`、`host.metadata.search`、`LUX_PLUGIN_STATE_DIR`、`admin_plugin_ui_proxy` 路由）；
  4. 扩展 Lux Web 管理端（通用 `PluginWorkbenchDialog` 与 `PluginCard` 入口 + 组件测试）；
  5. 通过全部测试、边界检查与构建门禁。
- **Phase 2（外部插件仓库 `Lux-plugins`）**：
  - 基于本 ADR 提供的通用原语，独立开发、打包和发布具体业务插件（如 115 分享虚空库与整理工作台插件）。
