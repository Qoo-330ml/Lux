# Lux Plugin SDK v1（历史首版字段参考）

> **版本提示（Plugin Platform v2 / v3 已上线）**：当前现行插件平台已升级至 **Plugin Platform v2 / v3**（支持 `stdio-jsonrpc` v1/v2 与 `uds-http` v3 双传输、反向 Host Callback、14 种插件类型、15 项最小权限、4 类内嵌 UI 挂载、公开 Webhook 网关、`lux-plugin://` STRM 与 `lux-plugin` CLI 脚手架）。
> - 面向第三方开发者的完整最新文档见 [PLUGIN-DEVELOPER-GUIDE.md](PLUGIN-DEVELOPER-GUIDE.md)
> - 架构决策与协议源码见 [ADR-055](decisions/055-plugin-platform-v2.md)、[ADR-057](decisions/057-plugin-strm-and-ui-panel-primitives.md)、[ADR-059](decisions/059-payment-and-economy-plugin-decoupling.md) 与 `crates/lux-plugin-protocol`
> - 本文件保留作为 SDK v1 字段级兼容合同参考。

## 目标

Lux 插件是放在 `/config/plugins` 中、由服务重启后发现的独立插件包。首版使用 `.zip` 包格式和独立进程运行时。插件不直接访问 Lux 数据库、媒体根目录或内部任务对象。除元数据插件外，SDK v1 也支持由 Lux 宿主调度的媒体探测、IP 归属地、通知和弹幕插件；任务、媒体库选择、通知队列、结果持久化和旁车写入仍由宿主负责。

弹幕插件使用 `type: "danmaku"`、`category: "MEDIA"`，并且必须声明 `danmaku.match` 能力。
Lux 只向插件发送不含路径和上游地址的文件名：

```json
{"fileName":"Show.S01E02.1080p.mkv"}
```

插件通过 `danmaku.match` 返回 `MATCHED` 或 `NO_MATCH`；匹配成功时返回 `episodeId`、可选的
`animeId`/`provider` 和受大小限制的 `xmlBase64`。插件负责上游请求、匹配回退、超时、响应
限制和 XML 校验，宿主负责最终 XML 校验、原子写入同名 `.xml` 旁车、任务进度和 ACL。弹幕
插件配置由 manifest 的 `configFields` 声明，不能通过普通服务器设置保存。

### 弹幕手动匹配合同（可选能力，ADR-052 P4）

弹幕插件可以额外声明两个可选能力，用于管理员“先搜索、再按集取弹幕”的手动匹配：

- 能力名与方法名相同：`danmaku.search`、`danmaku.fetch`。
- 两个能力必须**同时声明或同时不声明**；只声明其中一个的 manifest 无效。声明其他未知
  `danmaku.*` 能力同样无效。`danmaku.match` 仍然必需，旧插件继续只走自动匹配。
- 只有两个能力都声明、且插件已安装/启用/配置完成时，宿主才暴露手动匹配入口；否则宿主 API
  返回明确错误（未安装 → `UnknownPlugin`、未启用/不可用 → `Unavailable`、未声明能力 →
  `Unsupported`、配置未完成 → `InvalidConfig`），不 panic、不降级为通用内部错误。

`danmaku.search` 请求（宿主已 trim，`deny_unknown_fields`）：

```json
{"query":"Show","limit":20}
```

- 宿主在发送前校验：`query` trim 后 1–200 个字符且不含控制字符，`limit` 为 1–50。
- 结果：

```json
{"candidates":[{"provider":"dandanplay","animeId":"anime-1","animeTitle":"Show",
  "episodes":[{"episodeId":"ep-1","title":"第 1 集"}]}]}
```

- 插件应只返回**不超过请求 `limit`** 的候选，且单条响应必须 ≤ 4 MiB（插件 RPC 的单行上限）。
  宿主仍会裁剪：候选超过请求的 `limit`（本身上限 50）时按顺序截断，每个候选的 `episodes`
  超过 180 时截断，因此插件多返回的部分不会让整次搜索失败。
- 宿主对**保留下来**的候选做严格校验：`animeId`/`episodeId` 超过 128 字符、`provider` 超过
  64 字符、标题超过 300 字符，或任一字符串 trim 后为空／含控制字符，都视为插件返回无效
  （`PluginInvalidResponse`）。
- 这份页内裁剪只覆盖“语义上坏掉的候选”：保留页之外的坏候选（空/超长/控制字符）会被直接丢弃，
  不会毁掉整次搜索。但**形状**错误不在此列——未知字段、多余字段或类型错误在反序列化阶段就使
  整个响应无效（`deny_unknown_fields`），裁剪发生在此之前。
- 响应体超过 4 MiB 时传输层先拒绝，宿主按无效响应处理（`PLUGIN_INVALID_RESPONSE`），不会报成
  插件不可用（503）。50 个候选 × 180 集 × 各字段取上限的形状仍在 4 MiB 以内，因此文档化的
  上限是插件可实际交付的。

`danmaku.fetch` 请求：

```json
{"provider":"dandanplay","episodeId":"ep-1"}
```

- `provider` 可选：缺省、空串或纯空白都表示“未设置”（不发送该字段），非空时 1–64 字符；
  `episodeId` 1–128 字符。两者都不得包含控制字符。
- 结果：

```json
{"xmlBase64":"PGk+PGQgcD0iMSwxLDI1LDE2Nzc3MjE1LDAsMCwwLDAiPmhlbGxvPC9kPjwvaT4="}
```

- `xmlBase64` 不得为空，响应体沿用同样的 4 MiB 上限（超限同样是 `PLUGIN_INVALID_RESPONSE`）。
  宿主在返回结果前解码并按 `danmaku.match`
  的规则执行 `validate_danmaku_xml`（Bilibili/Dandanplay 结构校验）与 50 MiB XML 上限，因此
  调用方拿到的一定是结构合法的弹幕文档；该层不写盘，写旁车仍由宿主的调用方负责。
- 宿主仍不向插件传路径、上游地址或用户信息，插件也不能写文件。

版本兼容：旧宿主不会因为 manifest 多出 `danmaku.search`/`danmaku.fetch` 而拒绝升级后的插件
（旧版只校验必需能力），只是永远不会调用这两个方法；新宿主对未声明这两个能力的旧插件保持
完全相同的自动匹配行为，并在 UI 中隐藏手动匹配入口。

## 包格式

示例：

```text
org.lux.tmdb-1.0.0.zip
├── manifest.json
├── binaries/
│   ├── linux-x86_64/lux-plugin-tmdb
│   ├── linux-aarch64/lux-plugin-tmdb
│   ├── darwin-arm64/lux-plugin-tmdb
│   └── windows-x86_64/lux-plugin-tmdb.exe
├── assets/icon.png
└── signature.json       # 仅历史包兼容
```

开发时可以把同样的内容解压为 `/config/plugins/org.lux.tmdb/`。生产包的入口必须是 manifest 中的相对路径，禁止绝对路径和 `..` 路径。

## 插件商店目录

Lux 默认从 `https://github.com/Qoo-330ml/Lux-plugins` 读取插件目录；GitHub 仓库地址解析为
`main/index.json`。管理员也可以配置最多 10 个其他 HTTPS `index.json` 地址。多个目录合并时按插件
ID 去重，同一 ID 以最高 SemVer 版本为准。目录使用以下 v1 格式：

```json
{
  "formatVersion": 1,
  "plugins": [{
    "id": "org.lux.example",
    "name": "Example",
    "description": "Example plugin",
    "category": "UTILITY",
    "version": "1.0.0",
    "runtime": "process",
    "capabilities": ["utility.example"],
    "packages": [{
      "platform": "linux",
      "arch": "x86_64",
      "url": "https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-1/org.lux.example-1.0.0-linux-x86_64.zip",
      "sha256": "<64 lowercase hexadecimal characters>"
    }, {
      "platform": "linux",
      "arch": "aarch64",
      "url": "https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-1/org.lux.example-1.0.0-linux-aarch64.zip",
      "sha256": "<64 lowercase hexadecimal characters>"
    }]
  }]
}
```

插件仓库只提交源码和 manifest；workflow 分别在 AMD/x86 与 ARM runner 编译，并把带版本和架构的 ZIP
上传到 GitHub Release，再将 Release 地址和 SHA-256 写入 `packages`。Lux 按当前运行平台选择对应包，
只下载目录声明的 ZIP，并在安装前执行包大小、路径、manifest、平台入口和 SHA-256 校验。目录项的插件 ID、
版本、目标平台和包哈希必须唯一且符合格式限制。旧目录也可以继续使用单个 `package` 字段作为兼容格式。

## Manifest

```json
{
  "formatVersion": 1,
  "id": "org.lux.tmdb",
  "name": "TMDb Metadata",
  "description": "TMDb metadata and image provider",
  "version": "1.0.0",
  "apiVersion": 1,
  "runtime": {
    "kind": "process",
    "entrypoint": "binaries/${platform}-${arch}/lux-plugin-tmdb"
  },
  "type": "metadata",
  "category": "SCRAPER",
  "supportedItemTypes": ["Movie", "Series", "Season", "Episode", "Person", "BoxSet"],
  "capabilities": [
    "metadata.search",
    "metadata.get",
    "metadata.images",
    "metadata.credits",
    "metadata.externalIds",
    "metadata.trailers"
  ],
  "configFields": [{
    "key": "preferredLanguage",
    "label": "首选语言",
    "type": "select",
    "required": true,
    "options": [{"value": "zh-CN", "label": "简体中文"}]
  }, {
    "key": "alternateApiEnabled",
    "label": "替代 API 地址",
    "type": "toggle",
    "required": false
  }, {
    "key": "apiBaseUrl",
    "label": "TMDb API 地址",
    "type": "select",
    "required": true,
    "options": [
      {"value": "official", "label": "https://api.themoviedb.org"},
      {"value": "alternate", "label": "https://api.tmdb.org"},
      {"value": "custom", "label": "自定义"}
    ]
  }],
  "permissions": {
    "network": [],
    "filesystem": ["plugin-cache"]
  },
  "files": []
}
```

`formatVersion` 是包格式；`apiVersion` 是 RPC 契约；`version` 是插件自身版本。三者不能混用。

metadata 插件还应声明稳定的 `providerKey`，并可声明用于旧配置兼容的 `aliases`：

```json
{
  "id": "org.lux.tmdb",
  "type": "metadata",
  "category": "SCRAPER",
  "providerKey": "tmdb",
  "aliases": ["tmdb"]
}
```

`pluginId` 只表示安装/运行时实现身份，不能代替 provider namespace。provider ID 是不透明字符串，不能
要求所有 provider 都使用数字 ID。Lux 主程序只实现 metadata RPC v1，不编译上游 provider 的 HTTP client。

所有需要读取配置的插件（除 `notification` 外）启动时统一只通过 `LUX_PLUGIN_CONFIG_PATH` 获得自己的专属配置文件绝对路径，进程不再收到 `LUX_CONFIG_DIR`。`notification` 插件凭据由 RPC 参数下发，两者均不注入。缺少专属配置文件时，插件应使用自身默认值。

协议类型单一事实源位于 workspace 子 crate `crates/lux-plugin-protocol`，对应的 Draft 2020-12 JSON Schema 位于 `schemas/plugin-manifest.v1.schema.json` 与 `schemas/plugin-rpc.v1.schema.json`。本地开发可使用 `cargo run -p lux-plugin-cli -- validate|dev|conformance|schema` 执行离线校验、mock 宿主单步调用与协议一致性检查。

`type` 当前允许 `metadata`、`media_probe`、`ip_location`、`strm_resolver`、`chapter_detector`、
`notification`、`data_migration`、`danmaku` 和 `login_background`。`danmaku`、`media_probe`、`data_migration`
和 `chapter_detector` 均按能力（`capabilities`）发现，不再绑定 `org.lux.*` 官方插件 ID。媒体探测插件必须同时声明
`category: "MEDIA"` 和 `capabilities: ["media.probe"]`。例如商店中的
`org.lux.strm-media-info` 使用以下 manifest 核心字段：

```json
{
  "id": "org.lux.strm-media-info",
  "type": "media_probe",
  "category": "MEDIA",
  "capabilities": ["media.probe"],
  "configFields": [
    {
      "key": "libraryIds",
      "label": "媒体库",
      "type": "select",
      "multiple": true,
      "required": true,
      "optionsSource": "media-libraries"
    },
    {
      "key": "concurrency",
      "label": "并发数",
      "type": "number",
      "defaultValue": 2,
      "minimum": 1,
      "maximum": 64
    },
    {
      "key": "existingInfoPolicy",
      "label": "已有媒体信息处理方式",
      "type": "select",
      "defaultValue": "SKIP",
      "options": [
        {"value": "SKIP", "label": "跳过已有媒体信息"},
        {"value": "OVERWRITE", "label": "覆盖已有媒体信息"}
      ]
    },
    {"key": "mediaInfoEnabled", "label": "提取媒体信息", "type": "toggle", "defaultValue": true},
    {"key": "thumbnailEnabled", "label": "补全 STRM 缩略图", "type": "toggle", "defaultValue": false},
    {"key": "thumbnailPositionPercent", "label": "缩略图位置", "type": "number", "required": true, "defaultValue": 30, "minimum": 1, "maximum": 99},
    {"key": "writeSidecars", "label": "写入 mediainfo.json", "type": "toggle", "defaultValue": true}
  ],
  "permissions": {
    "network": ["media-source"],
    "filesystem": []
  }
}
```

Lux 不再要求插件包使用 Lux Ed25519 签名。运行时仅兼容读取历史签名字段，签名不会作为插件发现
或启动的阻断条件；外部插件仓库的构建流程生成普通包。插件仍必须通过 ZIP 大小、文件数量、路径、
manifest、格式版本、协议版本、平台入口和声明文件 SHA-256 校验；插件继续在独立进程中运行。

Lux 主仓库不再包含插件实现或打包脚本。插件源码、manifest 模板和构建脚本位于
[Lux-plugins](https://github.com/Qoo-330ml/Lux-plugins)，向其 `main` 分支提交后由 GitHub
Actions 在 `ubuntu-24.04` 与 `ubuntu-24.04-arm` runner 上分别构建。Release 资产命名为
`<plugin-id>-<version>-linux-x86_64.zip` 或 `<plugin-id>-<version>-linux-aarch64.zip`；商店
`index.json` 按平台列出 Release URL 和 SHA-256。Lux 选择当前平台的资产，校验后自动保存为
`/config/plugins/<plugin-id>-<version>.zip`，插件目录只在 Lux 重启时扫描，升级包后需要重启。

## RPC 方法

消息使用 JSON-RPC 风格的 `id`、`method`、`params`、`result` 和 `error` 字段，通过插件进程 stdin/stdout 传输。插件 stdout 只允许输出协议消息，诊断日志写 stderr。宿主会按行采集插件 `stderr`（单行截断上限 8 KiB、每插件内存环形缓冲保留最近 200 行），同时写入 Lux 结构化日志并可通过管理员接口 `GET /api/v1/admin/plugins/{plugin_id}/logs` 查询。

方法：

- `plugin.hello`：可选生命周期握手，返回插件 ID / 版本 / `apiVersion` / 能力摘要；未实现时返回 `METHOD_NOT_FOUND` / `PLUGIN_UNSUPPORTED_METHOD` 会被宿主平滑降级，不记为故障。
- `plugin.health`：可选健康检查，返回 `{"status": "ok"|"degraded"|"error", "message"?: ...}`（同时向后兼容 `{"available": true, "configured": true}`），不返回凭据；管理员可通过 `GET /api/v1/admin/plugins/{plugin_id}/health` 探测。
- `metadata.search`：返回 Emby 风格 `RemoteSearchResult` 列表。
- `metadata.get`：返回 `MetadataResult<T>`。
- `metadata.images`：返回 `RemoteImageInfo` 列表。
- `metadata.credits`：返回演员/人物的 provider-neutral cast 列表。
- `metadata.externalIds`：返回 `ProviderIds`。
- `metadata.trailers`：返回预告片候选。
- `ratings.lookup` / `ratings.batch` / `ratings.search`：只读评分查询，只由声明 `ratings.*` 的 `metadata`
  插件提供，见下文“评分查询调用约定”。
- `media.probe`：接收一个已由 Lux 宿主校验的媒体地址，以及 `includeMediaInfo`、
  `includeThumbnail`、`thumbnailPositionPercent` 和可选的 `userAgent`。`userAgent` 只在播放触发的探测中出现，
  是客户端请求媒体时使用的 User-Agent 原文：宿主不裁剪、不改写、不归一化，插件必须把它逐字节用于直链请求和
  `ffprobe`/`ffmpeg` 的 `-user_agent`，因为部分网盘会把短期直链绑定到该 UA，换成默认 UA 会取链失败。缺省时
  插件使用自己的默认 UA（定时/增量探测）。宿主拒绝空值、超过 1024 字节或含控制字符的值，且不记录该值。媒体信息由 `ffprobe` 返回受限的 format/stream 信息；
  缩略图由 `ffmpeg` 在 duration 的 `thumbnailPositionPercent` 百分比位置生成 JPEG（缺省为 30），并通过受限的
  `thumbnailJpegBase64` 返回。宿主可以把成功截图以同一文件同时登记为 `POSTER` 和 `THUMB`。插件不解析 `.strm` 内容，也不因地址类型拒绝输入。
- `emby.route`：由插件 manifest 的 `embyRoutes` 声明精确的 Emby 方法和路径。宿主只向已安装、已启用且
  声明匹配路由的插件转发请求；请求只包含方法、路径、原始 query、脱敏后的非认证头和有界 Base64 body。
  插件返回状态码、受限头和有界 Base64 body。认证头、Cookie、完整 URL 和 Lux 内部身份不会传给插件。
  首个兼容路由是 `POST /Items/SyncMediaInfo`；神医兼容插件在宿主声明 `media.info.import` 时可返回受限的
  `mediaInfoImport` Bundle，宿主负责校验目标并把媒体流、格式、时长、码率和章节写入已索引的 STRM 媒体源。
  未安装或未启用插件时返回 404；插件或 Bundle 不满足能力和大小边界时拒绝请求。该路由不触发远程媒体读取或
  SHA1 计算，SHA1、FF 缓存和远程缓存仍由 MediaTidy 负责。
- `danmaku.match`：接收不含路径和上游地址的文件名（可带少量备选文件名），返回 `MATCHED`/`NO_MATCH` 和受大小限制的 `xmlBase64`；仅声明了 `danmaku.search` 与 `danmaku.fetch` 的插件才额外提供下面两个方法。
- `danmaku.search`：接收 `{ "query": string, "limit": number }`（query 1–200 字符、limit 1–50，均经宿主校验），返回候选动画与分集列表；插件应只返回不超过 `limit` 的候选且整条响应 ≤ 4 MiB，宿主仍按 `limit`/50 与每候选 180 集裁剪，并拒绝空或超长（animeId/episodeId 128、provider 64、标题 300）字段，超限响应按 `PLUGIN_INVALID_RESPONSE` 处理。
- `danmaku.fetch`：接收 `{ "provider"?: string, "episodeId": string }`，返回 `{ "xmlBase64": string }`；与 `danmaku.match` 使用同一响应上限，XML 结构与大小校验仍由宿主执行。
- `ip.location`：接收一个已由 Lux 宿主校验的公网 IP，返回统一的归属地字段；第三方供应商协议只存在于插件进程。
- `chapters.detect`：接收同一季度至少两个分集的有界 Chromaprint 指纹序列。每个分集只包含请求内临时 `key`、固定 `sampleRate: 11025`、`fingerprintPointDurationTicks: 1238095`、指纹 Base64、窗口起点和窗口时长；宿主对每个文件固定取第一个音频流并让 FFmpeg chromaprint muxer 输出 raw `uint32` 点序列，按 little-endian 编码，不能把 Base64 字节索引当作时间。插件不得接收路径、URL、媒体源 ID 或任务对象。结果只能返回 `IntroStart`、`IntroEnd` 和 `CreditsStart`，时间必须落在对应窗口内，置信度为 0-1。
- `chapters.lookup`：接收请求内临时 `key`、TMDb/TVDb/IMDb ID、季号、集号和可选时长；插件不得接收路径、URL、媒体源 ID、音频指纹或任务对象。插件只能访问 manifest 声明的固定网络主机，返回 `IntroStart`、`IntroEnd` 和 `CreditsStart`；无数据时返回空标记，宿主不会因空响应删除已有标记。
- `migration.test`：接收管理员提交的 Emby 基础地址、API key 和明确的局域网访问许可，返回脱敏服务器信息及
  `historyCapability`。较新的插件可以额外返回可选布尔值 `supportsFilteredReads: true`，表示插件能够在发起
  Emby 请求前执行宿主传入的用户、来源库和字段投影；缺省或 `false` 表示不支持。基础地址不得含凭据、查询参数或片段；
  API key 不得出现在结果、日志或错误消息中。
- `migration.list_users`：宿主可传入有界的 `startIndex`、`limit` 和可选 `search`，插件应在 Emby 用户查询阶段执行
  分页和名称筛选，并在结果中返回可选的 `startIndex`、`totalRecordCount`、`nextStartIndex` 元数据。插件调用 Emby 用户
  接口并返回用户名、显示名、启用状态、管理员标记、远程访问/内容下载策略、媒体库文件夹策略和头像标签；同时返回
  Emby 虚拟媒体库文件夹的稳定 ID、名称和位置，用于将受限用户的库权限映射到 Lux；不返回 Emby token、密码或完整
  原始响应。支持过滤的插件可接收可选 `userIds` 数组，只读取这些用户；未提供时保持列出全部用户的兼容行为。旧插件
  忽略分页字段并返回完整列表时，宿主会在本地执行搜索和切页。支持过滤的插件还可接收可选 `userFields` 字符串数组，
  宿主在执行迁移时始终请求 `id`、`name`，并按范围追加 `hasPassword`、`isDisabled`、`enableRemoteAccess`、
  `enableContentDownloading`（用户资料）或 `enableAllFolders`、`enabledFolders`、`libraryFolders`（媒体库权限/媒体
  状态）。插件必须在发起 Emby 用户请求前应用字段投影；未请求的字段不得读取。配置页的用户预览不使用该投影，以保留
  完整摘要；旧插件不接收 `userFields`，继续按原有完整读取语义工作。
- `migration.list_items`：接收一个 Emby 用户 ID 和有界分页参数，返回 Movie、Series、Season、Episode 的稳定 ID、
  ProviderIds、层级字段和可选的用户状态；未知条目类型不得被伪造成支持类型。
- `migration.user_state`：接收一个 Emby 用户 ID、有界分页参数和必填的 `stateFilter`；筛选值为
  `PLAYED`、`FAVORITE` 或 `RESUMABLE`，分别只返回已看、收藏或存在可继续播放位置的媒体。支持过滤的插件还会收到可选
  `stateFields`（分别为 `played`/`playCount`/`lastPlayedDate`、`isFavorite` 或 `playbackPositionTicks`）以及
  `sourceLibraryIds`，插件必须在 Emby 请求前应用这些投影和来源虚拟库限制。若一次迁移选择多个筛选项，宿主会在每个
  筛选请求中发送所选字段的并集，以便按 Emby 条目 ID 去重时不丢失其他已选字段；未选择的字段仍不会发送或写入。
  宿主应分别请求三种筛选并按 Emby 条目 ID 去重；
  空的已确认来源库范围表示无需发起该用户的状态请求。当前 `historyCapability: "ITEM_STATE"` 只表示条目聚合状态，不得生成假的历史事件。
- `migration.authenticate_user`：仅在 Lux 用户首次登录迁移账户时接收一次用户名和密码，向 Emby 验证后只返回成功及
  脱敏用户身份；插件不得返回或持久化 Emby access token、密码或完整认证响应。
- `login_background.get`：使用空对象参数获取登录页背景数据；不得接收媒体库 ID、媒体标题、路径、URL、用户数据或任务对象。
- 迁移插件必须声明 `type: "data_migration"`、`category: "MIGRATION"` 和 `capabilities: ["migration.emby"]`。
  宿主负责迁移任务、映射、导入、幂等、恢复和历史事件落库；插件不能访问 Lux 数据库、媒体目录或任务对象。
- `plugin.shutdown`：正常停用、重启、卸载或服务关闭时由宿主发送（500ms 宽限窗口）；插件可返回 `{"ok": true}`（兼容 `{"accepted": true}`）并优雅退出，未实现或超时则宿主降级强制终止进程。

配置字段支持 text、textarea、password、select、toggle、number 和 `login_background` 专用的 `image`；select 可通过 multiple: true 声明多选，选项使用
`{ "value": "...", "label": "..." }`。`number` 可以声明 `minimum`、`maximum` 和
`defaultValue`。select 可以声明 `optionsSource`，当前支持 `media-libraries`，由 Lux 根据当前
媒体库动态填充选项，不把媒体库 ID 或路径写死在插件包中。管理 API 返回的 `configValues` 只允许包含非敏感当前值。
`image` 字段必须可选、非敏感且无 defaultValue，且只允许 `org.lux.login-background` 在 `login_background` manifest 中声明一个。它表示 Lux 宿主托管的单个图片资产，不是普通文件路径或图片 URL 输入框。其配置值只能是 `sha256:<64 位小写十六进制>` opaque asset ID；只通过管理员图片上传 API 创建/替换，插件不会收到本地路径或图片字节。
媒体库动态填充选项，不把媒体库 ID 或路径写死在插件包中。片头片尾插件不得用 `libraryIds` 配置媒体库归属；
媒体库通过 Lux API 的 `chapterSourceId` 选择数据源。管理 API 返回的 `configValues` 只允许包含非敏感当前值。

### 登录页背景数据合同（API v1）

登录背景提供者必须声明 `type: "login_background"`、`category: "UTILITY"` 和唯一能力
`login_background.get`。该能力不能附加到 metadata 刮削器或其他插件类型。manifest 用
`permissions.imageHosts` 单独声明浏览器将直接请求的 HTTPS 图片域名；它与插件进程的
`permissions.network` 出站主机列表用途不同。图片主机必须是精确 DNS 域名，不支持通配符、IP
字面量、本地域名或端口。

版本化 manifest 示例：

```json
{
  "formatVersion": 1,
  "id": "org.lux.example-login-background",
  "name": "Example login background",
  "version": "1.0.0",
  "apiVersion": 1,
  "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
  "type": "login_background",
  "category": "UTILITY",
  "capabilities": ["login_background.get"],
  "permissions": {
    "network": ["api.example.com", "commons.wikimedia.org", "creativecommons.org"],
    "imageHosts": ["images.example.com", "thumb.wikimedia.org"],
    "filesystem": []
  },
  "files": []
}
```

宿主以空对象作为方法参数调用 `login_background.get`。其 `result` 示例：

```json
{
  "contentKind": "POSTER_FEED",
  "sourceName": "Example catalog",
  "copyrightNotice": "Example catalog image attribution",
  "items": [{
    "imageUrl": "https://images.example.com/posters/example.jpg",
    "title": "Example film",
    "copyrightNotice": "© Example rights holder"
  }]
}
```

每日单图来源可返回 `SINGLE_IMAGE`，署名与许可证链接必须由插件列入 `permissions.network`：

```json
{
  "contentKind": "SINGLE_IMAGE",
  "sourceName": "Wikimedia Commons · Picture of the Day",
  "items": [{
    "imageUrl": "https://thumb.wikimedia.org/example.jpg",
    "title": "Example photograph",
    "copyrightNotice": "By Example Photographer · CC BY-SA 4.0",
    "attributionUrl": "https://commons.wikimedia.org/wiki/File:Example.jpg",
    "licenseUrl": "https://creativecommons.org/licenses/by-sa/4.0/"
  }]
}
```

`contentKind` 只允许 `POSTER_FEED`（0–40 项）、`HERO_IMAGE`（恰好 1 项）、`SINGLE_POSTER` 或 `SINGLE_IMAGE`（后两者恰好 1 项）。响应 JSON 最大
256 KiB，每条图片 URL 最大 2048 字节。图片 URL 通常必须是无凭据、无片段的 HTTPS URL，且主机必须与
`permissions.imageHosts` 中某一域名精确匹配；拒绝 localhost、本地域名和 IP 字面量。唯一例外是
`org.lux.login-background` manifest 声明 `type: "image"` 配置字段时，可返回精确固定路径
`/api/v1/auth/login-background/custom-image`。该能力不接受其他相对路径、查询参数或前缀匹配；Lux
仅在该插件为当前启用来源且 `source` 为 `CUSTOM_IMAGE` 时公开服务校验后的资产。未知字段、
超量条目、含控制字符或超长的署名文本会被拒绝。`sourceName` 为必填纯文本；版权字段及每项
`title`/`copyrightNotice` 为可选纯文本。每项也可带 `attributionUrl` 和 `licenseUrl`：两者必须为
HTTPS、无凭据/片段/端口的 URL，主机必须与 `permissions.network` 中某一域名精确匹配；宿主只按文本链接显示，永不将其作为服务端请求目标。
空 `POSTER_FEED` 不代表可展示内容，宿主应按背景来源的
降级策略处理。`SINGLE_POSTER` 用于原比例完整呈现一张海报；`SINGLE_IMAGE` 用于原比例完整呈现带署名的单张图片。两种单图布局均不得裁切、旋转、拼贴、压暗或在图像上叠加遮罩；署名与许可链接作为独立宿主文字呈现。插件只能提供数据，所有文字呈现、海报瀑布流、图像布局和鸣谢交互均由 Lux 实现。

所选登录背景插件只由 Lux 后台 worker 调用：首次选择、安装/启用或配置更新后会异步刷新，之后至少每日检查一次；失败采用有界退避。Lux 持久化经校验的响应 JSON（每个插件缓存条目不超过 256 KiB），不下载或复制图片字节；登录页公开接口仅读缓存，缓存超过 48 小时、插件未安装/启用/可用或刷新失败且无有效缓存时回退固定背景。刷新期间仍可使用 48 小时内的旧缓存。管理员可见稳定的来源状态，但不会收到插件内部错误详情。插件卸载时其缓存随安装记录一并删除。

插件配置通过 `PUT /api/v1/admin/plugins/{pluginId}/config` 保存。媒体探测插件通过
`POST /api/v1/admin/plugins/org.lux.strm-media-info/run` 按已保存配置创建后台任务；旧的
`POST /api/v1/admin/strm-probe-jobs` 也只读取该插件配置。插件进程仍只收到单个 `media.probe`
请求，配置 schema 和任务执行不意味着插件可以访问 Lux 数据库或媒体根目录。

请求和返回数据使用以下稳定名称：

```text
BaseItem
Movie
Series
Season
Episode
Person
BoxSet
MetadataResult
RemoteSearchResult
RemoteImageInfo
ProviderIds
ImageType
```

### 刮削器调用约定

媒体库保存的 `scraperId` 是插件的稳定 ID。Lux 不会根据插件名称或上游服务写死调用路径，所有
媒体库级刮削都通过以下 provider-neutral 请求字段发送：

```json
{
  "itemType": "Movie",
  "name": "片名",
  "year": 2019,
  "language": "zh-CN",
  "providerId": "provider-specific-id"
}
```

搜索返回 `items`，详情返回 `metadata`，图片返回 `images`，演员返回 `cast`。`ProviderIds` 的
值必须是字符串，键由插件定义（例如 `Tmdb`、`Douban`）；Lux 只把它当作不透明 ID 保存，不能
假设是数字或 TMDb URL。图片必须返回完整 HTTPS `Url`，并声明 `Type`、语言和可选尺寸。
插件缺少某种媒体类型或能力时，应返回 `PLUGIN_PROVIDER_NOT_FOUND`，不能伪造空的 TMDb 数据。
详情中的 `BelongsToCollection.Id` 可返回 JSON 整数或字符串；Lux 会将其规范化为字符串 ID。此兼容
不改变 `ProviderIds` 映射值必须为字符串的约定。

图片请求的 `language` 为空字符串时表示手动搜索的“不限语言”模式；插件此时不得套用管理员的
元数据首选/备选语言，也不得添加 `language` 或 `include_image_language` 过滤条件，应返回上游可用的
所有语言图片。非空 `language` 仍按普通请求处理，批量刮削的语言策略不变。

TMDb 插件的首选语言由管理员配置覆盖请求中的默认语言。语言回退开关开启后，电影、剧集、
季和集详情会按配置的备选语言顺序逐字段补全；默认首选语言为 zh-CN，默认备选语言为
zh-SG、zh-HK、zh-TW，开关默认关闭。替代 API 地址开关默认关闭；开启后可选择官方地址、
`https://api.tmdb.org` 或填写自定义 HTTP(S) 基础地址。地址由宿主校验，不得包含凭据、查询参数
或片段。

### 评分查询调用约定

评分查询插件（`org.lux.trakt-ratings`）是只读的 `type: "metadata"`、`category: "SCRAPER"` 插件，只实现
`ratings.lookup`、`ratings.batch` 和 `ratings.search`，**不实现** `metadata.search`。因此它不能充当媒体库
刮削器：清单校验只允许 `metadata` 类型的插件声明 `ratings.*`，且未知的 `ratings.*` 能力名（例如
`ratings.foo`）会被拒绝；声明了 `metadata` 类型却没有声明 `metadata.search` 的插件不会被选为
`metadata.search` 的调用目标。已经声明 `metadata.search` 的刮削器行为不变。

本节的依据是 ADR-053 与 `src/application/ratings_sync/output.rs`，描述的是宿主**实际读取**的结构。宿主只读
以下字段：`traktId`、`matchedBy`、`lowConfidence`、`writeback.confident`，以及 `writeback.nfo.ratings`
（其中的 `rating`、`votes`、`criticRating`）。`stats`、`distribution`、`sources`、`minVotes`、`primary` 与
`nfo.xml` 宿主一律忽略：插件可以返回它们，但宿主不会据此写盘或展示，`nfo.xml` 也不会被读取。

#### 请求

`ratings.lookup` 的请求就是一个查询对象；`ratings.batch` 把同样的对象放进 `items`：

```json
{"items": [{"kind": "movie", "imdb": "tt0111161"}]}
```

```json
{"items": [
  {"kind": "movie", "title": "片名", "tmdb": "278", "year": 1994},
  {"kind": "show", "imdb": "tt0903747"},
  {"kind": "episode", "show": "tt0903747", "season": 5, "episode": 14}
]}
```

`kind` 只能是 `movie`、`show` 或 `episode`。宿主只使用可靠标识：IMDb ID，或 TMDb ID 加标题和年份，绝不只靠
标题；分集复用剧集的 IMDb ID，或先前剧集查询返回的 Trakt ID。宿主每批最多发送 50 个查询，单批超时 120 秒；
批级失败按 5 秒、30 秒退避重试两次后中止本次运行。`ratings.search` 接收
`{"query": string, "kind"?: "movie"|"show", "year"?: number, "limit"?: number}` 并返回候选列表，它不参与
写回。

#### 响应

`ratings.batch` 返回 `results` 数组，每个成员回显它对应的请求元素，并用 `ok` 区分成功与失败。回显数量不得
超过请求数量，也不得超过 200 个。违反这些信封规则（缺 `input` 或 `ok`、`ok: true` 缺 `result`、`ok: false` 缺字符串
`code`）时，宿主视为整批响应无效并**中止整次运行**，不会只跳过单个条目。下面是合法示例：

```json
{"results": [
  {"input": {"kind": "movie", "imdb": "tt0111161"}, "ok": true, "result": {"traktId": 129}}
]}
```

```json
{"results": [
  {"input": {"kind": "movie", "imdb": "tt0111161"}, "ok": false,
   "error": {"code": "TRAKT_NOT_FOUND", "message": "no match"}}
]}
```

成功结果的宿主契约（`nfo.xml` 是插件序列化好的旁车片段，宿主不读取）：

```json
{
  "traktId": 129,
  "matchedBy": "imdb",
  "lowConfidence": false,
  "writeback": {
    "confident": true,
    "source": "trakt",
    "rating": 6.564,
    "votes": 280,
    "criticRating": 7.2,
    "nfo": {
      "ratings": [
        {"name": "tmdb", "value": 7.4, "votes": 1200, "max": 10, "default": false},
        {"name": "trakt", "value": 6.564, "votes": 280, "max": 10, "default": true}
      ],
      "xml": "<nfo/>",
      "rating": 6.564,
      "votes": 280,
      "criticRating": 7.2
    }
  }
}
```

`traktId` 是数字 Trakt ID，供同一剧集的分集查询复用。

宿主只接受同时满足以下全部条件的结果；任何一项不满足就跳过该条目，不写任何文件：

- `writeback.nfo` 必须是对象，`null` 或缺省表示插件没有可写内容；
- `writeback.confident` 必须为 `true`；
- `lowConfidence` 不得为 `true`；
- `matchedBy` 不得为 `title+year`（比较时忽略大小写和首尾空白）；
- `nfo.rating` 必填，且是 0–10 的有限数；
- `nfo.votes` 可选，存在时必须是非负整数；
- `nfo.criticRating` 可选，`null` 表示没有影评人评分；存在时必须是 0–10 的有限数；
- `nfo.ratings` 可选，`null` 视为空数组；最多 64 项，每项约束如下。

| `ratings` 项字段 | 约束 |
|---|---|
| `name` | 必填；去掉首尾空白后 1–64 个字符，只允许 ASCII 小写字母、数字和下划线 |
| `value` | 必填；0–10 的有限数 |
| `votes` | 可选；非负整数 |
| `max` | 必填；必须等于 `10` |
| `default` | 可选布尔值，缺省为 `false` |

票数上限为 10^15，更大的值按解析错误处理。分数必须是有限数：`NaN`、`Infinity` 和越界值一律丢弃，宿主不会
修正或截断后写入。`ratings` 的容器顺序原样保留，因为 Jellyfin 取最后一个非 `tomato` 条目，插件应把主来源
排在最后。

`writeback` 是唯一的写回入口：**`confident: false` 时宿主不得覆盖用户原有评分**，即使对象里仍带有分数；
`lowConfidence: true` 或 `matchedBy: "title+year"` 的匹配同样不写盘。写回只替换旁车里的 `<ratings>` 容器和
扁平的 `<rating>`、`<votes>`、`<criticrating>`；没有旁车的条目直接跳过，宿主不会新建旁车。

错误码只出现在 `error.code`；`message` 仅供人阅读，不得包含凭据、访问令牌或完整上游 URL。

| 错误码 | 宿主处理 |
|---|---|
| `TRAKT_NOT_FOUND` | 跳过该条目，不重试 |
| `TRAKT_RATE_LIMITED` | 本轮分页全部结束后等待 60 秒，统一重试该条目一轮（仅一轮） |
| `TRAKT_UPSTREAM_ERROR` | 与限流相同：本轮结束后等待 60 秒，统一重试一轮（仅一轮） |
| `TRAKT_INVALID_REQUEST` | 不重试，计为失败 |
| `TRAKT_UNAUTHORIZED` | 中止整次运行 |
| `TRAKT_NOT_CONFIGURED` | 中止整次运行 |

宿主未分类的错误码（包括 `TRAKT_BATCH_TOO_LARGE`）计为失败，不盲目重试。日志只包含运行 id、媒体库 id、
插件 id、条目 id、计数和耗时，不记录 `clientId`、完整 URL 或查询串。

### IP 归属地调用约定

IP 归属地插件必须声明 `type: "ip_location"`、`category: "NETWORK"` 和
`capabilities: ["ip.location"]`。请求格式为 `{"ip":"8.8.8.8"}`，返回格式为：

`{"ip":"8.8.8.8","country":"美国","province":null,"city":null,"district":null,"street":null,"isp":"示例运营商","latitude":null,"longitude":null}`

`ip` 必须与查询地址相同；Lux 会再次校验 IP、字段长度和响应大小，并把无效结果视为插件失败。
默认使用已安装的 `org.lux.qoo-ip138`（显示名称“ip138 IP归属地查询”）。如果安装了其他
`ip_location` 插件，Lux 会停用 ip138，并只使用其他已安装的归属地插件；Hiofd 显示名称为“IP归属地查询增强”。
成功结果只放在进程内 24 小时缓存，失败结果只放 5 分钟；不写入 SQLite、不提供公开查询接口。
插件负责第三方 HTTP/HTML/JSON 解析，不得返回凭据、完整第三方响应、签名字段或完整上游 URL。

### `.strm` 目标解析调用约定

`.strm` 协议解析插件必须声明 `type: "strm_resolver"`、`category: "MEDIA"` 和
`capabilities: ["strm.resolve"]`。Lux 只把 SMB/FTP 原始目标发送给该能力，
请求格式为：

```json
{"target":"smb://nas/media/movie.mkv"}
```

插件成功时返回 `{"status":"RESOLVED","url":"https://media.example.invalid/movie.mkv"}`；
不支持该目标时返回 `{"status":"UNSUPPORTED"}`。Lux 按插件 ID 稳定顺序尝试已安装、启用且
配置有效的解析器，插件可以自行判断目标是否适用。宿主会再次校验返回地址必须是无凭据、无
fragment、无控制字符且长度受限的 HTTP(S) URL；不合格结果不会下发给客户端。播放请求只在
解析成功后临时重定向到结果地址，Lux 不代理媒体字节，插件也不能访问 Lux 数据库或媒体根目录。

### 媒体探测调用约定

媒体探测插件只处理单个请求，不拥有媒体库扫描权限。请求格式为：

```json
{
  "url": "https://media.example.invalid/video.mkv"
}
```

返回结果只包含 Lux 允许写入 `media_sources` 和 `media_streams` 的字段：

```json
{
  "container": "matroska",
  "sourceSize": 1234,
  "durationTicks": 125000000,
  "bitrate": 500000,
  "streams": [
    {
      "streamIndex": 0,
      "streamType": "VIDEO",
      "codec": "h264",
      "language": null,
      "title": null,
      "isDefault": false,
      "isForced": false,
      "details": {}
    }
  ]
}
```

Lux 在发送请求前执行协议、主机和地址策略校验，并在收到结果后再次校验字段数量、大小、索引、枚举和数值范围。插件不得返回完整 URL、认证信息或原始 `ffprobe` JSON。插件错误使用稳定代码，例如
`MEDIA_PROBE_INVALID_URL`、`MEDIA_PROBE_TIMEOUT`、`MEDIA_PROBE_PROCESS_FAILED` 和
`MEDIA_PROBE_INVALID_OUTPUT`；错误消息不能包含完整 URL 或 stderr。

媒体探测 RPC 只能由后台 STRM 探测任务执行，不得在播放、PlaybackInfo 或普通用户请求处理器中同步调用。PlaybackInfo 与媒体浏览不触发探测；仅 LUX-840 条件满足时，实际播放可排入有界的单来源后台任务。Lux 宿主负责并发、超时、取消、重启恢复、任务状态、数据库写入和可选的
`*-mediainfo.json` 原子写入。写入已有 sidecar 时只更新宿主管理的媒体信息字段，并保留未知字段、章节及外部扩展；`existingInfoPolicy=OVERWRITE`
表示重新探测并更新这些宿主字段，不表示删除未知字段。已有 sidecar 无法解析时不得覆盖原文件。Lux 不生成或修改 `.strm` 内容，也不在该 RPC 中计算 SHA1。
`permissions.network` 是能力声明，不替代宿主的出站 URL 安全策略。

### 通知器调用约定

通知器必须声明 `type: "notification"`、`category: "NOTIFICATION"` 和
`capabilities: ["notification.send"]`。宿主通过 `notification.send` 发送：

```json
{
  "event": {
    "schemaVersion": 1,
    "eventId": "event-1",
    "eventType": "MEDIA_ADDED",
    "occurredAt": 1700000000,
    "serverId": "server-1",
    "data": {
      "libraryId": "library-1",
      "addedCount": 1,
      "source": "lux",
      "title": "媒体新增",
      "content": "新增媒体：1 个\n媒体库：library-1",
      "body": "新增媒体：1 个\n媒体库：library-1",
      "timestamp": "2023-11-14T22:13:20Z"
    }
  },
  "target": {
    "url": "https://example.com/lux-hook",
    "allowPrivateNetwork": false
  },
  "config": {"payloadFormat": "LUX"},
  "secret": "provider-specific-secret"
}
```

`event.data` 只包含 Lux 事件白名单字段，不包含本地绝对路径、`.strm` 原始目标、令牌或不必要的用户
隐私字段。`target` 是通知器投递所需的目标信息，`url` 为空时由通知器根据自身配置决定目标；
`allowPrivateNetwork` 是 Lux 已批准的私网策略，通知器必须继续执行危险保留地址检查且不得自行放宽策略。
`config` 只能保存非秘密目标设置；密码、Token、API Key 等必须放入受控的 `secret` 字段。

通知器把需要管理员填写的凭据声明为唯一的 `secret` 配置字段：

```json
{
  "key": "secret",
  "label": "设备密钥",
  "type": "password",
  "required": true,
  "sensitive": true,
  "description": "在 Bark App 首页查看"
}
```

约束与宿主语义：

- 只有 `type: "notification"` 插件可以声明 `secret` 字段，且最多一个；该字段必须是 `sensitive: true` 的
  `password` 字段，不能声明 `defaultValue`。
- 声明后，创建通知目标必须由管理员提交 `secret`，更新时留空表示不修改，`rotate-secret` 用请求体里的新值
  覆盖旧值。宿主不会为第三方渠道生成随机凭据。
- 该值走通知目标 secret 存储：不进入 `config`/`providerConfig`，不出现在普通列表、事件 payload、投递记录或
  日志中，只在创建和轮换的响应里返回一次。
- 凭据属于一个 provider：更换通知器时宿主不会沿用旧凭据。新 provider 声明了 `secret` 字段时必须在同一次更新
  里重新提交，否则返回校验错误；切换到 `builtin.webhook` 由宿主重新生成 HMAC secret；切换到未声明该字段的
  provider 时旧值会被清除。
- 通知器的其它 `configFields` 属于**每条通知目标**，不是插件安装级配置；`required` 由创建/更新目标时校验，
  未创建任何目标不会让 provider 变成不可用。除 `secret` 外，通知器不得把任何字段声明为 `sensitive: true` 或
  `type: "password"`：这些字段走非秘密 `providerConfig`，声明成秘密字段会承诺宿主并未提供的保护。
- 目标 `providerConfig` 由宿主按 manifest 的 `configFields` 校验：未知键、缺少 required 值、类型不匹配、
  非法选项和超出范围的数值都在创建/更新时返回 400，不会原样转发给插件。
- 宿主把凭据声明通过 `GET /api/v1/admin/notification-providers` 的 `secretField` 元数据交给 Web 控制台，
  插件自身不需要读取任何配置文件。

### 通知器 SDK

通知器插件的共享 SDK（stdio 循环、出站客户端、目的地守卫、状态分类）以及 Bark、企业微信应用、飞书/Lark、邮件
四个通知器插件的源码和说明在插件仓库 [Lux-plugins](https://github.com/Qoo-330ml/Lux-plugins)，见其
`docs/NOTIFIER-PLUGINS.md`。宿主只负责本节上文的 `secret` 字段契约、`providerConfig` 校验和 `target.allowPrivateNetwork`
策略下发；插件必须在连接前执行私网/保留地址检查。

## 错误码

```text
PLUGIN_INVALID_REQUEST
PLUGIN_TIMEOUT
PLUGIN_UNAVAILABLE
PLUGIN_RATE_LIMITED
PLUGIN_AUTH_FAILED
PLUGIN_PROVIDER_NOT_FOUND
PLUGIN_INVALID_RESPONSE
PLUGIN_INTERNAL_ERROR
```

插件返回的元数据是不可信输入。Lux 必须验证字段大小、枚举、URL、Provider ID 和图片类型，之后才允许写入数据库、NFO 或 Emby API 响应。

## TMDb 插件

`org.lux.tmdb` 是对 Emby `MovieDb.dll` 行为的独立重写，不加载原始 DLL。功能范围包括电影、剧集、季、集、人物、合集、图片、外部 ID、预告片、语言、缓存、限流、重试和 TMDb v3 API Key。插件使用自己的缓存目录；Lux 负责最终元数据持久化、NFO/图片回写和 Emby DTO 映射。

---

## Plugin Platform v2 通用原语合同（`apiVersion: 2`，ADR-055 Phase 2）

在完全兼容 `apiVersion: 1` 的基础上，Lux 现已支持 `apiVersion: 2` 通用扩展原语（Schema 见 `schemas/plugin-manifest.v2.schema.json` 与 `schemas/plugin-rpc.v2.schema.json`，可通过 `lux-plugin schema --out-dir ...` 导出）：

### 1. 通用插件类型 `type: "general"`
- 允许分类：`AUTOMATION`、`UTILITY`、`MEDIA`、`INTEGRATION`。
- 必须声明至少一个能力（如 `events.subscribe`、`tasks.run`）。

### 2. 启动握手与热配置通知
- v2 插件进程启动后宿主首先发送 `plugin.hello`（携带 `hostVersion`、`protocolVersion: 2`、`pluginId`、`grantedPermissions`、`hostCapabilities`）。
- 插件返回 `{"protocolVersion": 2, "supportsBidirectionalRpc": true, "supportsConfigReload": true, "maxInflight": 16}` 即可开启双向 Host RPC 与配置热通知（`plugin.config_changed`）。

### 3. 声明式事件钩子（`events.subscribe`）
- 需要在 `capabilities` 中声明 `"events.subscribe"` 并在 `subscribedEvents` 中列出订阅的事件（`MEDIA_ADDED`、`MEDIA_REMOVED`、`METADATA_UPDATED`、`SCAN_COMPLETED`、`SCAN_FAILED`、`JOB_FAILED`、`PLAYBACK_STARTED`、`PLAYBACK_PAUSED`、`PLAYBACK_PROGRESS`、`PLAYBACK_STOPPED`）。
- 事件通过 `event.dispatch` 异步非阻塞投递（5 秒超时 + 有界指数退避重试），宿主会在投递前递归剔除路径、直链、凭据与邮箱等敏感字段。

### 4. 通用插件定时任务（`tasks.run`）
- 需要在 `capabilities` 中声明 `"tasks.run"` 并在 `scheduledTasks` 中声明 `taskType: "PLUGIN_TASK:<slug>"`（`<slug>` 为 1–64 字符的小写字母/数字/`-`/`_`；`scheduleConfigKey` 可省略以直接使用 `defaultSchedule`）。
- 到点或管理员手动触发时宿主通过 `task.run` 调用插件，并支持 `task.cancel` 取消及 `host.task.reportProgress` 进度上报。

### 5. 双向受控 Host RPC 与权限确认门禁（`permissions.hostApi`）
- 同一条 stdin/stdout JSON 行通道上，含 `method` 字段的行视为请求，含 `result`/`error` 的行视为响应；单插件进程最多并发 8 个 Host RPC（单次超时 10 秒）。
- 声明了 `permissions.hostApi` 的插件在安装后默认处于禁用状态；管理员通过 `PATCH /api/v1/admin/plugins/{plugin_id}/enabled` 启用时必须显式提交 `approveHostApi` 确认完整权限清单（管理后台 Web UI 会自动弹出权限审查确认窗），否则返回 `409 Conflict`（`PLUGIN_PERMISSION_APPROVAL_REQUIRED`）。
- 当前支持的全部 9 项 Host API 权限与方法（ADR-055 Phase 2 + Phase 3）：
  - `kv.self`：`host.kv.get`、`host.kv.set`、`host.kv.delete`、`host.kv.list`（单键 ≤ 64 KiB、单插件总额 ≤ 16 MiB，超限返回 `HOST_QUOTA_EXCEEDED`）
  - `catalog.read`：`host.library.list`、`host.item.get`、`host.item.list`（严格只读投影，永不暴露物理路径与 STRM 直链）
  - `playback.read`：`host.playback.userState`（按不透明 `userId` + `itemIds` 返回观看状态，不含用户凭据）
  - `playback.write`：`host.playback.markPlayed`、`host.playback.updateProgress`（校验用户与条目存在，幂等写回观看状态并记录审计日志）
  - `sidecar.subtitle.write`：`host.sidecar.writeSubtitle`（校验语言/格式 `srt`/`ass`/`ssa`/`vtt` 与 10 MiB 上限，在规范化媒体根内原子落盘并索引至 `media_streams`，不向插件返回本地路径）
  - `sidecar.danmaku.write`：`host.sidecar.writeDanmaku`（执行 `validate_danmaku_xml` 后原子落盘并登记 `danmaku_tracks`，不向插件返回本地路径）
  - `metadata.chapters.write`：`host.item.upsertChapters`（仅允许 `IntroStart` / `IntroEnd` / `CreditsStart` 标记，按 `provider_id = plugin_id` 隔离写入）
  - `metadata.ratings.write`：`host.item.upsertRatings`（校验 `0.0..=10.0` 区间并更新影片评分与来源）
  - `task.progress`：`host.task.reportProgress`（仅允许向自身活跃 `runId` 上报进度）
- 未声明或未获管理员确认的 Host API 调用将由宿主直接返回 `HOST_PERMISSION_DENIED`。

### 6. 字幕插件插槽（`type: "subtitle"`，`apiVersion: 2`，ADR-055 Phase 3）
- 必须声明 `apiVersion: 2`、`type: "subtitle"`、`category: "MEDIA"`，并同时声明 `capabilities: ["subtitle.search", "subtitle.download"]`。
- 宿主方法：
  - `subtitle.search`：传入 `itemId`、`itemType`、`title`、`originalTitle`、`year`、`seasonNumber`、`episodeNumber`、`languages`、`providerIds`、`durationSeconds`，返回 `candidates` 列表。
  - `subtitle.download`：传入 `candidateId`、可选 `language` / `format`，返回经校验的字幕文本（格式限 `srt`/`ass`/`ssa`/`vtt`，大小 ≤ 10 MiB，不含 NUL 字节）。
- 字幕插件可配合 `sidecar.subtitle.write` Host API 或由宿主统一落盘索引。

### 7. 开发者 CLI 与自建插件源
- 使用 `lux-plugin init --lang rust|python|go --template general|danmaku|metadata|subtitle` 快速生成可运行项目骨架。
- 完整的 ZIP 打包规范、SHA-256 校验与自建 `index.json` 发布流程见 [PLUGIN-STORE-PUBLISHING.md](PLUGIN-STORE-PUBLISHING.md)。
