# Lux 客户端兼容性矩阵

## Emby P2 兼容接口批次（筛选闭环、多版本管理、外链/分类详情、系统日志、任务控制与 API 密钥）

分级：**服务端合同由本地 `arm64` 端到端集成测试固定；未在真机第三方客户端上复测**。本批次零新表、零迁移、零新增后端分支，复用现有 `CatalogService`、`ItemMergeService`、`CollectionService`、`LogStore`、`ScanJobService` 与 `AdminApiKeyService`。

- **Slice 1（`/Items` 与 `/Users/{Id}/Items` 筛选闭环）**：补齐 `Tags` / `TagIds`、`OfficialRatings`、`GenreIds` / `StudioIds`、`PersonIds` / `Person`、`NameStartsWith`（含 `#` 非 A–Z 字母桶）/ `NameStartsWithOrGreater` / `NameLessThan`（同时支持 PascalCase 与 camelCase 别名）。全无效 `GenreIds`/`StudioIds` 返回空集合而非静默跳过过滤；完整复用库 ACL、内容分级限制与分页缓存键。
- **Slice 2（合集删除与多版本合并/拆分）**：
  - `DELETE /Collections/{Id}/Items` 复用既有 `emby_remove_collection_items` 语义（管理员 `204`，非管理员 `403`）。
  - `POST /Videos/MergeVersions`（`Ids` 查询参数或 JSON 体，2–32 个 ID）与 `DELETE /Videos/{Id}/AlternateSources`（含 `POST .../AlternateSources/Delete` 别名）均为管理员接口，经 `ItemMergeService` 执行并写审计日志；ADR-058 `VirtualItemId` 拒绝返回 `422`。
- **Slice 3（外部链接与单分类详情）**：
  - `GET /Items/{Id}/ExternalIdInfos` 按条目可见性与类型（电影 / 剧集 / 虚拟条目）返回 IMDb / TheMovieDb / TheTVDB 外部链接模板；不可见条目返回 `404`。
  - `GET /Genres/{Name}`、`GET /Studios/{Name}`、`GET /Tags/{Name}`、`GET /Years/{Year}` 在当前用户库 ACL 与内容限制范围内返回分类详情与 `ChildCount`（可见数为 0 时返回 `404`）。
- **Slice 4（系统日志与活动日志）**：
  - `GET /System/Logs`、`GET /System/Logs/{Name}`、`GET /System/Logs/{Name}/Lines`（管理员只读，`Cache-Control: no-store`）：提供 `embyserver.txt` 虚拟别名指向最新按日日志，严格校验文件名白名单拒绝路径穿越（`400`），所有读取在 `spawn_blocking` 中执行并逐行脱敏敏感字段与 URL（文本上限 2 MiB，`/Lines` 单页上限 1000 行）。
  - `GET /System/ActivityLog/Entries`（管理员只读）：基于 `LogStore` 审计事件提供 `StartIndex`/`Limit`（上限 200）、`MinDate`（RFC3339）与 `HasUserId` 过滤。
- **Slice 5（定时任务控制与 API 密钥管理）**：
  - `GET /ScheduledTasks/{Id}` 与 `DELETE /ScheduledTasks/Running/{Id}`（管理员接口，未知任务 `404`，空闲停止幂等 `204`，运行中则取消活跃扫描任务）。
  - `GET /Auth/Keys` 对普通用户与 playback-only token 保持向后兼容的空列表 `{"Items":[],"TotalRecordCount":0}`；管理员则列出 `Admin` 作用域密钥，并支持 `POST /Auth/Keys`（`App` 参数）与 `DELETE /Auth/Keys/{Key}`（含 `POST .../Delete` 别名，常量时间匹配，审计日志不记录明文密钥）。
- 自动化：`cargo test --locked --test emby emby_p2_compat::`（5 例覆盖全部 5 个切片）。

## LUX-916/LUX-917 Emby 管理员端点（2026-11-18）

分级：**请求形态来自静态反编译 + 服务端合同由自动化测试固定；未在 Yamby/Hills 真机复测**。请求形态来自
Yamby 2.1.0.11（`ScheduledTasksInfo.m4370()`、`gb/C2482.java`、`ic/C3003.java`、`dd/C1544.java`）与
Hills 1.11.0 的 `libapp.so` 字符串表；所有响应只按 Emby 公开 DTO 形状实现，不代表任一客户端的管理菜单已经
在真机上跑通。

背景：两家客户端都没有自带刮削器，管理员登录后只是替用户点服务器上的管理端点。Yamby 的“扫描/刷新元数据/
识别/编辑图片/任务面板”分别落在 `POST /Items/{id}/Refresh`、`POST /Items/RemoteSearch/*`、
`GET /Items/{id}/RemoteImages`、`GET+POST /ScheduledTasks*` 上。此前 Lux 只实现了其中一部分，且两处语义
不成立：普通条目的 `/Items/{id}/Refresh` 返回 404，`MetadataRefreshMode` 被丢弃。

### 任务与扫描

- `GET /ScheduledTasks`（含 `/emby` 前缀）返回的单个任务 `Key` 由 `RefreshMediaLibrary` 改为
  **`RefreshLibrary`**。依据：Yamby 的 `ScheduledTasksInfo.m4370()` 用 `Collection.contains` 精确比对
  `markers`/`RefreshLibrary`/`RefreshChapterImages`/`RestartPlugins` 四个键，其余键一律丢弃；旧键名会让
  管理员的任务面板为空列表。`Id` 保持 `lux-refresh-media-library`（客户端只把它当作不透明句柄）。
- 新增 `POST /ScheduledTasks/Running/{taskId}`：管理员 token/API key 启动唯一的扫描任务，行为与
  `POST /Library/Refresh` 相同（为每个启用库排队或复用全库校验任务），成功返回 **204**（与 Emby 一致，
  不返回 Lux 的 202 body）；未知任务 404；普通用户 403；服务未就绪 503。任务 id 接受 `lux-refresh-media-library`
  或 `RefreshLibrary`，大小写不敏感。

### 条目刷新与删除

- `POST /Items/{id}/Refresh` 现在按客户端意图分流（`Recursive=false` 仍为 422）：
  - `MetadataRefreshMode=FullRefresh` 或 `ImageRefreshMode=FullRefresh` 或 `ReplaceAllMetadata=true` /
    `ReplaceAllImages=true` → 入队条目元数据刷新（`FULL_REFRESH`），返回 202 与
    `scope: "ITEM_METADATA"`，不在请求内扫描或调用刮削器；条目不存在 404，视频/家庭视频条目 422。
  - 其余（含 Yamby 的“扫描”`MetadataRefreshMode=Default`）→ 文件系统扫描：已登记 `FOLDER` 返回
    `scope: "FOLDER"`（既有行为不变），普通条目按媒体源所在文件夹返回 `scope: "ITEM_FOLDER"`，媒体库 id
    返回 `scope: "LIBRARY_ROOT"`。三者都只入队增量扫描，不做在线刮削。
  - 有意忽略 Hills 字符串表里的 `RefreshMetadataMode=FullRefresh`：该名不是 Emby 参数，且抓包无法证明它
    属于“刷新元数据”还是“扫描媒体库”，按它分流会把扫描静默升级成刮削。
- `DELETE /Items/{id}/Delete` 与既有 `DELETE /Items/{id}` 等价（Yamby 用带 `/Delete` 后缀的写法）。同时修正
  一个既有缺陷：删除处理器此前把 DTO 的公共 id（十进制 u128）直接交给删除服务，导致合法请求返回
  `400`；现在条目 id 与 `MediaSourceId`（STRM 的 32 位十六进制）都会先还原成内部标识。成功 204，未知条目
  404，非管理员 403。

### 识别（RemoteSearch）

- `POST /Items/RemoteSearch/{Movie|Series}`：管理员请求体按 Emby `RemoteSearchQuery` 解析（PascalCase，
  兼容 camelCase），`ItemId` + `SearchInfo.Name/Year/ProviderIds` 驱动现有的候选搜索服务，返回
  `RemoteSearchResult[]`：`Id`（Lux 候选行 id，供 Apply 回传）、`Name`、`OriginalTitle`、`Overview`、
  `ProductionYear`、`PremiereDate`、`ImageUrl`、`ProviderIds`、`SearchProviderName`、`SearchProviderId`。
  请求带 `ProviderIds` 时，provider id 匹配的候选排在最前。
  - 错误：未知条目 404；空标题或非法类型 400；`VIDEO`/家庭视频条目 422；库没有可用刮削器 409；刮削器全部
    失败 503。空列表只表示“搜到了但没有候选”，配置问题绝不伪装成空结果。
- `POST /Items/RemoteSearch/Apply/{ItemId}`：客户端回传的 `RemoteSearchResult` 先按 `Id`，再按
  `ProviderIds` 的值匹配该条目的 pending 候选；候选已过期时用 body 里的 `Name`/`ProductionYear` 重新搜一次
  并选中首个候选；仍无匹配则 404。选中走与 Lux 管理 API 相同的用例（NFO/图片写回、锁定字段、低置信度
  规则完全一致），成功 **204**。

### 远程图片

- `GET /Items/{id}/RemoteImages`：`Type` 接受 Emby 的 Primary/Backdrop/Logo/Thumb/Banner/Disc/Art（大小写
  不敏感，映射到 Lux 的 POSTER/BACKDROP/LOGO/THUMB/BANNER/DISC/ART），返回
  `{Images: [{Url, Type, Language, ProviderName, Width, Height, ImageIndex}], TotalRecordCount}`；
  `StartIndex`/`Limit` 在服务端限幅（默认 100，上限 1000）。非法类型 400；条目不存在 404；条目尚未完成
  元数据匹配或库没有刮削器时沿用图片搜索服务的 409。`IncludeAllLanguages` 被忽略：Lux 的图片语言来自
  媒体库策略，客户端提示不改变结果。
- `POST /Items/{id}/RemoteImages/Download`：body `{Type, ImageUrl}`（`Url` 亦可），写入该条目并返回 204；
  缺 URL 或非法类型 400。
- `DELETE /Items/{id}/Images/{Type}/{Index}/Delete`：按类型与序号定位已存储图片并删除，返回 204；类型无法
  映射或序号非数字 400；没有对应图片 404。

### 未实现（本任务范围外）

- `POST /Items/{id}` 对电影/剧集的自由字段编辑当时尚未实现（只处理 `Person`，已于 2026-11-23 补齐局部元数据编辑：`Name`/`OriginalTitle`/`Overview`/`ProductionYear`/`LockData`/`LockedFields`，含只增不减字段锁、未改动字段 `provenance` 保留、`METADATA_EDITED` 审计与 NFO 写回；未建模字段 `Genres`/`Studios`/`Tags` 等仍忽略）。
- `POST /System/Restart`、`GET /System/Logs/...`、`GET /System/ActivityLog/Entries`、
  `DELETE /Library/VirtualFolders`：Lux 有等价的 `/api/v1/admin/*`（任务日志、审计、异步删库）但没有 Emby
  形状，且重启与删库是破坏性运维动作，需要单独设计后再补。

自动化：`cargo test --locked --test emby emby_admin_tasks::` 5/5、
`cargo test --locked --test emby emby_admin_media::` 6/6、`cargo test --locked --lib emby_admin_media` 3/3，
整组 `cargo test --locked --test emby` 111/111；`cargo fmt --all -- --check` 与
`cargo clippy --locked --all-targets --all-features -- -D warnings` 通过。

## 网易爆米花演员署名与背景图（2026-11-16）

分级：**静态确认 + 隔离实例回归**。客户端侧证据来自 iOS 2.15.14 的 `MediaServerAPI` 导出符号，
以及 macOS 2.9.0 未加密构建的反汇编（两者 DTO 属性逐字段一致）；本机以真实条目对照线上 Lux 响应，
**未**在 iOS 真机复测。

爆米花详情页的 `backdropImageTag` 与 `primaryImageTag` 都是计算属性，读的是 `imageTags["Backdrop"]`
和 `imageTags["Primary"]`（`MediaItemDetailResult` 0x37c70 / `MediaResumeItem` 0x3335c），
不是 JSON 顶层的 `PrimaryImageTag` / `BackdropImageTag`。据此修两处 DTO：

- 条目内 `People[].Type` 由 `Person` 改为 `Actor`。Emby 的 `BaseItemPerson.Type` 是条目里的**署名类型**，
  不是人物条目类型；`/Persons` 列表、`/Persons/{id}` 和 `/Users/{id}/Items/{personId}` 仍返回 `Person`，
  NFO crew 仍为 `Director` / `Writer`。此前所有演员都是 `Person`，只认 `Actor`/`Director` 的客户端
  因此拿不到演员区块。
- `ImageTags` 增加 `Backdrop`，取第一张背景图的 tag；`BackdropImageTags` 保持原样（全部背景图）。
  之前只有 `BackdropImageTags`，客户端拼不出带 `tag=` 的背景图 URL，详情页与继续观看的背景条为空。
  `/Items/{id}/Similar` 的 `EnableImageTypes` / `ImageTypeLimit` 过滤仍会移除或清空该键。

未修（缺数据面，不是 DTO 投影问题）：

- `ProductionLocations`：条目级没有存储制作地区（只有人物 DTO 有），要补得改刮削与 schema。
- `Chapters`（片头/片尾标记）：依赖章节检测插件产出 `INTRO_START`/`INTRO_END`；没有检测结果时为空。
- 详情接口的 `MediaSources[].MediaStreams`：首次播放前未探测媒体信息时为空，属既有的“按需探测”设计；
  播放过一次后同一请求会带上流信息。

自动化：`cargo test --locked --test library catalog::` 6/6、`cargo test --locked --test metadata people_api::`
10/10、`cargo test --locked --lib emby_catalog` 48/48；`cargo fmt --all -- --check` 与
`cargo clippy --locked --all-targets --all-features -- -D warnings` 通过。

## LUX-915 `Shows/{seriesId}/Episodes` 的季作用域（2026-11-16）

分级：**隔离实例核实 + 回归固定**。在自建「两季各两集」的剧上逐条核对；**未**在真机 APK 上复测。

这条复核纠正了 LUX-914 记录里的一句错误推断。上一轮实测到的「`SeasonId=deadbeef` 仍返回 2 集」不是季
过滤失效，而是 `emby_show_episodes` 的既有 VidHub 兼容分支：季 id 解析不到时
（`Err(CatalogError::LibraryNotFound) if season_id.is_some()`）去掉季选择器重取整剧，理由是「库重扫后
客户端可能留着旧选择器，不该把页面清空」。季过滤本身一直在（`mi.parent_id = ?`），真正缺的只有 camelCase
别名，已由 LUX-914 补上。

- 合法季 id：`SeasonId` 与 `seasonId` 都把结果缩到该季，`TotalRecordCount` 是该季的集数，分页在季内生效。
- 空/占位值：`SeasonId=`、`seasonId=`、`null`、`undefined` 都按「没选季」返回整剧（与既有行为一致）。
- 失效或跨剧的季 id：维持 VidHub 兼容回退——返回本剧全集，不 404，也不会把另一个季的集带进来。
- 根路径与 `/emby` 前缀行为一致。
- 自动化：`cargo test --locked --test emby emby_season_scope::`（8 例）固定上述六种情形，其中
  `stale_season_id_falls_back_to_the_whole_show` 明确把兼容回退写成合同，避免以后被当成 bug 改掉。
- 未验证：Entryway 真机上传的 `seasonId` 到底是季条目 id 还是季号。静态看它是 `px5.K` 的 `str2`
  位置参数（来自季列表对象）；若某些路径传的是季号，Lux 会走回退分支返回整剧，客户端需自行按条目的
  `SeasonId` 过滤。

## LUX-914 Emby 查询参数大小写（2026-11-16）

分级：**请求形态静态确认 + 隔离实例复现**。请求形态来自 Entryway 1.0.18 反编译的 Emby 适配层
（`02-反编译/entryway-phone/1.0.18/jadx/sources/defpackage/zy5.java` 的 31 个 `@jx7` 参数名，浏览入口是
`defpackage/px5.java` 的 `zy5.c0(userId, parentId, …, includeItemTypes, recursive, …, limit, startIndex,
fields, …)`）；复现与回归在项目内起了一次隔离 `luxd`（`LUX_CONFIG_DIR` 指向 `.tmp/`，自建电影/剧集夹具），
**尚未**在 Entryway 真机 APK 上复测。

标准 Emby 服务端是 ASP.NET，查询字符串绑定不区分大小写；Lux 的 Emby 适配层用 serde `rename` 逐字段命名，
因此只接受那一种拼写，其余拼写被**静默丢弃**（既不 400 也不生效）。Hills/Yamby 发 PascalCase，所以此前
没有暴露；Entryway 发 camelCase，于是 `/Users/{userId}/Items` 的 `parentId`、`includeItemTypes`、`limit`、
`startIndex`、`fields` 全部失效：媒体库页退化成「全服所有库混在一起、电影格里混进剧集、翻页无效」，
而且响应仍是 200，客户端无从判断。

- 范围（只加 camelCase 别名，不改既有拼写，不改路由）：
  - `EmbyItemsQuery`（`src/api/emby_catalog.rs`）：`parentId`、`ids`、`includeItemTypes`、`excludeItemTypes`、
    `seasonId`、`startIndex`、`limit`、`isPlayed`、`isFavorite`、`years`、`genres`、`studios`、`fields`、
    `groupItems`、`enableTotalRecordCount`、`recursive`。该结构体是 `/Items`、`/Users/{id}/Items` 及
    `Resume`/`Latest`/`NextUp`、`/Shows/{id}/Episodes`、`/Shows/{id}/Seasons`、`/Items/{id}/Children` 共用的
    查询类型，因此这一处改动覆盖上述全部列表端点。
  - `EmbySimilarQuery`（`src/api/emby_similar.rs`）：`fields`、`limit`、`imageTypeLimit`、`enableImageTypes`。
    Entryway 的 `Items/{id}/Similar` 带 `limit`/`fields`；此前 `limit` 被忽略，`limit=-1` 不再是 400。
  - `EmbyTokenQuery`（`src/api/emby_handlers.rs`）：`fields`，用于 `GET /Items/{id}` 与
    `GET /Users/{userId}/Items/{id}` 的详情投影（此前 camelCase 的 `fields` 退化成「不带 Fields」）。
  - `ResumeVisibilityQuery`（`src/api/emby_resume_visibility.rs`）：`hide`；此前只认 `Hide=`，小写 `hide=`
    被当成「没给」，直接 400。
- 语义不变：别名只影响「能不能读到这个值」。校验规则、默认值、上限与错误码逐端点保持原样——`limit=0`
  的计数语义、`limit>1000`/`startIndex=-1`/`startIndex=abc` 的 400、空 `Limit=`（LUX-888）按「未提供」处理
  都和 PascalCase 完全一致，两种拼写对同一请求必须返回逐字节相同的响应。
- 未覆盖：**任意大小写**仍不识别（例如全大写 `PARENTID`）；serde 别名只能枚举拼写，本任务只补客户端实际
  会发的 camelCase。JSON 请求体（`Username`/`Pw`/`Hide` 等）不在本次范围，客户端发的就是 PascalCase。
- 剩余缺口（当时未改；注：`POST /Items/{id}` 与 `Items/{id}/Refresh` 后续均已补齐对普通条目的支持）：`Items/{id}/Refresh` 与 `POST /Items/{id}` 对普通条目当时返回 404（编辑/刷新入口）。`/Shows/{id}/Episodes` 的季作用域在 LUX-915 核实**本来就生效**，本任务那条「两种拼写都被
  忽略」的推断是错的，详见上方的 LUX-915 小节。
- 自动化：`cargo test --locked --test emby query_case::`（7 例）覆盖「16 组 camelCase/PascalCase 响应逐字节
  相等（根路径与 `/emby` 前缀）」、按库/按类型的范围收缩、三页分页覆盖全集、非法分页仍 400、`fields` 投影
  生效、详情投影等价、`Similar` 的 `limit`/`fields`、`hide=` 隐藏。整组 `cargo test --locked --test emby`
  为 92 passed、0 failed。

## LUX-897 SSE 端点删除（2026-11-06）

分级：**服务端 404 由自动化测试固定；未在真实第三方客户端上复测**。

`GET /api/v1/events` 与 `GET /api/v1/admin/events` 已由 LUX-897 在同一发布版本删除（ADR-054 硬切），现在
两者都返回 `404`：未登录与被登录管理员完全一致，不再有 `401`、`200`、ready 帧或 `text/event-stream`。
实时失效通知只剩 `GET /api/v1/ws`（同一条连接承载用户/管理频道）。Lux Web 已由 LUX-895 切到该端点，
`web/src` 没有 SSE/EventSource 引用，因此浏览器端不受影响；仍连接旧路径的第三方页面或脚本会拿到 `404`，
必须改接 `GET /api/v1/ws`。断线时的轮询兜底不变（用户面 30 秒，管理面 2/5/15 秒）。REST/Emby DTO、数据库
schema、`/embywebsocket` 与播放协议均未改。自动化：`cargo test --locked --test admin removed_event_streams::`
（未登录/管理员各 1 例）、`user_event_scoping::`/`user_query_events::` 改经 WebSocket 验证，
`grep -rn "text/event-stream\|EventSource" src/ web/src` 为空。历史小节（LUX-555–560、LUX-894/895/896）
保留当时的 SSE 描述作历史参考。

## LUX-890 Emby `GET /Tags` 与 `GET /OfficialRatings`（2026-11-06）

证据等级：**请求形态为真机抓包确认，响应形态为静态推断**。Hills 1.11.0 打开媒体库筛选面板时实抓
`GET /Tags`、`GET /OfficialRatings`，当时 Lux 对两者都返回 404 空响应，筛选列表为空
（`docs/reviews/2026-11-06-hills-yamby-capture.md`）。本次修复后的响应**没有**在 Hills 或任何第三方
Emby 客户端上复测；`Items[]` 的 `Name`/`Id` 形状按 Emby `NameIdPair` 约定推断，Lux 侧只用自动化测试
固定服务端合同。Yamby 本次抓包未观察到这两个请求。

- `GET /OfficialRatings`：从 `media_content_restriction_index.certification_code` 聚合当前用户可见范围内
  去重后的**归一化分级码子集**（内容限制索引识别的 MPA/TVPG/BBFC 码），按分级代码升序返回。
  `ParentId`（媒体库）、`StartIndex`/`Limit` 与服务端上限与其他 facet 端点一致，`ParentId` 是不可见
  媒体库时返回 404。`IncludeItemTypes` 与其他 facet 端点**不同**：本端点整组无法识别时返回空列表（与
  `/Items` 一致），而 `/Genres`、`/Studios`、`/Years` 仍用旧的内联解析、全无效时会退化成“不过滤”，
  待后续任务对齐。响应信封与 `/Genres` 相同：
  `{"Items":[{"Name":"PG-13","Id":"PG-13","ServerId":…}],"TotalRecordCount":n,"StartIndex":n}`；`Id` 就是
  分级值。
- 与 `OfficialRating` 字段的关系：**不是同一份值**。条目 `OfficialRating` 输出 NFO 原文（可能是
  `Rated R`、`FSK 16`、`US:PG-13`），而这个列表只包含被内容限制索引识别的归一化码：无法识别的分级不
  出现，识别出的分级也可能与原文写法不同（例如 NFO 的 `Rated R` 在这里是 `R`）。没有 NFO 分级的条目
  不会贡献 facet。这不是本任务新增的过滤，是既有投影的取值范围的直接结果。
- 内容限制：非管理员用户的分级列表与 `/Items` 使用同一条内容限制谓词，超出 `maximum_rating` 的条目连同
  其分级一起被排除；管理员不受内容限制（与既有列表一致）。库 ACL 与内容限制同时生效。
- `GET /Tags`（LUX-900 起）：读取 `TAG` 投影（`media_item_facets`，迁移 0249 新增的 kind），调用与原生
  `GET /api/v1/tags` 相同的 `CatalogService::list_tags`，所以同一媒体库、同一用户下两个端点返回的标签名称
  集合与顺序一致，只有信封不同。标签按不区分大小写的 `name_key` 去重（`Star Wars` 与 `star wars` 只算
  一项，显示名取字节序最小的写法）并按该键升序排列。可见范围与 `/OfficialRatings` 相同：非空 `ParentId`
  指向未知或用户不可见的媒体库时返回 404，空 `ParentId=` 按“不限媒体库”处理；管理员跳过内容限制，其他
  用户只看到内容限制后仍可见条目上的标签。`IncludeItemTypes`、`StartIndex`/`Limit` 同样复用
  `/OfficialRatings` 的解析与分页（默认 50、上限 1000、非法 400）。响应信封为
  `{"Items":[{"Name":…,"Id":…,"ServerId":…}],"TotalRecordCount":n,"StartIndex":n}`，`Id` 就是标签名
  （与 `OfficialRatings` 的 `Id = Name` 一致），不返回 facet `Id`、条目数或 `name_key`。请求只读投影表，
  不解析 NFO、不扫库。**存量库需要等待回填**：0249 迁移把所有可见条目重新入队并清掉 NFO 指纹，worker 分批
  补写 `TAG` 行；回填完成前这些条目上的标签不会出现在筛选面板里（面板暂时仍是空列表）。
  `Fields=TagItems` 的现有行为不变。
- 鉴权与路径：两个端点都要求 Emby token/API key（未鉴权 401），同时支持根路径与 `/emby` 前缀；路由走
  既有 `EmbyRouteBuilder`，因此 `/emby` 前缀与路径大小写不敏感的行为自动一致
  （`/EMBY/officialratings` 有测试覆盖）。
- 分页：`Limit` 默认 50（`Limit<=0` 也按默认 50 处理，与 `/Genres` 一致）、服务端上限 1000；
  `Limit>1000` 或 `StartIndex<0` 返回 400；空的 `StartIndex=`/`Limit=` 按未提供处理（Hills 的筛选面板
  会带空 `Limit=`；与 LUX-888 的共享 `deserialize_optional_i64` 同一实现），空的 `ParentId=` 按
  “不限媒体库”处理。
- `IncludeItemTypes`：与 `/Items` 使用同一份解析规则（`emby_item_types_from_value`）。整组都无法识别时
  返回空列表（200 空信封），不会退化成“不过滤”的全量结果；混合有效与无效类型时只按有效类型过滤。
  `/Genres`、`/Studios`、`/Years` 仍是旧的内联解析，全无效时会退化成不过滤，待后续任务对齐。
- `Recursive` 被接受但不改变结果：与其他 facet 端点一样，分级聚合始终覆盖所选库/类型的全部可见条目。
- **剩余缺口（分级）**：分级目前只能列出，不能用于 `/Items` 筛选——`/Items` 不接受 `OfficialRatings=` 参数，
  所以在筛选面板里选中某个分级不会改变列表。对应后续任务待立项，本任务没有改 `/Items` 过滤。
- **剩余缺口（标签）**：标签同样只能列出，不能用于 `/Items` 筛选。`EmbyItemsQuery` 与
  `catalog_filter_from_values` 都没有标签字段（`CatalogFilter` 的 facet 键只有 `genre_keys`/`studio_keys`），
  `/Items?Tags=…`、`/Items?TagIds=…` 目前被静默忽略：既不返回 400，也不改变结果，客户端无从得知过滤没有
  生效。条目 DTO 的 `TagItems` 仍恒为 `[]`（`src/api/emby_catalog.rs` 固定输出空数组，`tests/library/catalog.rs`
  有对应断言），Emby 详情响应也不会因此多出标签。对应后续任务待立项，本任务没有改 `/Items` 过滤，也没有改
  条目 DTO 形状。
- **目录并发闸门的取舍（有意）**：`GET /api/v1/tags` 是 Lux 原生目录聚合，计入目录并发闸门
  （`is_catalog_aggregation_path` 匹配 `["api","v1","tags"]`），饱和时排队超过 2 秒返回 503
  `CATALOG_BUSY` 并附 `Retry-After`；Emby `/Tags` 与 `/Genres`、`/OfficialRatings` 一样只是 Emby 兼容
  适配层，不在该闸门的路径表里，因此不进闸门——与 LUX-899 对 Emby `Items/{id}/Similar` 的处理一致
  （`similar_endpoints_use_the_catalog_aggregation_guard` 断言 Lux 的 `similar` 与 `/api/v1/tags` 计入、
  Emby `Items/{id}/Similar` 不计入；Emby `/Tags` 没有单独的断言，行为由同一张路径表保证）。这是有意的
  兼容取舍：Emby 端点保持接入前的失败语义，不会因为 Lux 侧排队就被改写成 503。风险在于闸门只保护 Lux 一侧：
  Emby 筛选面板的 `/Tags` 与闸门互不影响，客户端并发或失败重试时会绕过 2 秒准入，继续占用连接池与 CPU 执行
  同一份 `GROUP BY name_key` + `COUNT(DISTINCT name_key)` 聚合，可能拖慢已经排队的 Lux 目录请求甚至让连接池
  饱和；单次请求的返回行数由 `Limit`（默认 50、上限 1000）与服务端 400 约束，但 `COUNT(DISTINCT name_key)`
  仍要扫描所选可见范围内的 TAG 行，成本随范围增长而不是随页大小增长。后续若要收紧，需要为 Emby 适配层另加
  一条有界队列并同步补测试，不能只靠把 Emby 路径塞进现有闸门。
- 自动化：`cargo test --locked --test emby emby_filter_metadata::`（5 例）覆盖去重、库 ACL、内容限制、
  `ParentId`、`IncludeItemTypes`（有效/全无效/混合）、分页与上限、空 `Limit=` 与 `Limit=0`、未鉴权 401、
  根路径/`/emby`/大小写混用，以及 `Tags` 的真实标签列表、类型过滤/分页与 `/api/v1/tags` 的名称一致性。

## LUX-888 Emby 查询端点容忍空的可选数值/布尔参数（2026-11-06）

分级：**真机抓包确认（仅“空 `Limit=` 会 400”这一条）+ 其余静态推断**。

真机依据只有一条：Hills 打开媒体库筛选面板时对 `/Genres`、`/Years`、`/Studios` 发送了**空的 `Limit=`**，
Lux 返回 `400`（`Failed to deserialize query string: Limit: cannot parse integer from empty string`），把
`Limit=` 去掉后 `/Genres` 返回 `200`（`docs/reviews/2026-11-06-hills-yamby-capture.md` §2 问题 3）。该报告
没有保留完整查询串（原始 `.tmp/capture/proxy.log` 未提交），因此**空的 `StartIndex=` 与其它端点是否也发
空值没有实抓证据**，属于静态推断：它们与 `Limit` 走同一套 `Option<i64>` 查询反序列化，客户端只要按同一
模板拼参数就会同样 400。**本修复尚未部署，也没有在 Hills/Yamby 真机上复测修复后的筛选面板。**

- 规则：Emby 查询端点里可选数值/布尔参数，**空串或纯空白按“未提供”处理**；这与 2026-08-23 AfuseKt 空的
  `IsFavorite=` 条目是同一套做法。实现上只有一份判定逻辑：私有 `blank_optional_value<T>` 供
  `deserialize_optional_bool`、`deserialize_optional_i64`、`deserialize_optional_i32` 三个适配器共用，
  没有按结构体各写一份。
- 非空值的校验基本不变：`Limit=abc`、`Limit=1.5`、`StartIndex=abc`、`Index=abc`、`Hide=abc` 仍在反序列化
  阶段 `400`；`StartIndex=-1` 仍因负偏移 `400`；超过服务端上限仍 `400`（列表端点 `Limit` 上限 1000、
  `Users/Query` 为 100、`Sessions` 的 `ActiveWithinSeconds` 为 30 天即 2592000 秒）；各端点对 `Limit=0` 的
  既有规则**逐端点保持原样**（例如 `/Library/MediaFolders` 的 `Limit=0` 仍是 `400`，其他端点各按自己的默认值
  或纯计数语义）；`Hide` 空值只表示“没提供”，查询与 JSON body 都没给出时仍然是 `400`。
- 唯一的放宽之外的小差异：共享判定先 `trim()` 再解析，所以带前后空白的数值（如 `Limit=%2010`、
  `StartIndex=%201`、`Hide=%20true`）此前会 `400`，现在按去空白后的值解析并生效。这是本次引入的行为变化，
  与“空值按未提供”出自同一处实现；该放宽没有专门的回归测试，也未评估其对其他客户端的影响。

### 穷尽检查清单：Emby 路由用到的查询类型

逐个核对 `src/api/` 下所有 Emby 查询类型（包含 `flatten` 的共享鉴权结构体）的可选数值/布尔字段：

| 查询类型 | 覆盖路由 | 可选数值/布尔参数 | 处理 |
|---|---|---|---|
| `EmbyItemsQuery` | `/Items`、`/Users/{userId}/Items` 及其 `Resume`/`Latest`/`NextUp`/`FavoriteItems`、`Shows/NextUp`、`Shows/{seriesId}/Seasons`、`Shows/{seriesId}/Episodes`、`Items/{itemId}/Children` | `StartIndex`、`Limit` | **改**：空值等价未传 |
| `EmbyMediaFoldersQuery` | `/Library/MediaFolders` | `StartIndex`、`Limit` | **改** |
| `EmbyFacetsQuery` | `/Genres`、`/Studios`、`/Years` | `StartIndex`、`Limit` | **改**（真机证据所在端点） |
| `EmbyPersonsQuery` | `/Persons` | `StartIndex`、`Limit` | **改** |
| `EmbyUsersQuery` | `/Users/Query` | `StartIndex`、`Limit` | **改** |
| `EmbyTokenQuery` | `/Sessions` 以及所有 `flatten` 它的 Emby 查询 | `ActiveWithinSeconds` | **改** |
| `EmbySearchQuery` | `/Search/Hints` | `StartIndex`、`Limit` | **改**（返工补：字段原先没有 `default`，已补上并用测试证明不传参数仍 `200`） |
| `EmbyUserImageQuery` | `/Users/{userId}/Images/{imageType}`（GET/HEAD/POST/DELETE）与带索引变体 | `Index` | **改**（返工补：新增 `deserialize_optional_i32`） |
| `ResumeVisibilityQuery` | `POST /Users/{userId}/Items/{itemId}/HideFromResume` | `Hide` | **改**（返工补：改用共享的 `deserialize_optional_bool`，不再手写解析） |
| `EmbyImageDisplayQuery` | 条目/人物/用户图片路由 | `maxWidth`、`maxHeight`、`width`、`height`、`quality` | **不改**：这些参数由 `RawQuery` 手写解析，非数字、空值与 `0` 本来就按“未提供”处理，从不返回 `400` |
| `EmbyStreamQuery` | `/Videos/.../stream*`、`original.strm` | `luxPlaybackExpires`（签名票据里的过期时间） | **不改**：`value.parse().ok()`，空值/非法值都落成 `None`；票据缺失或不匹配走既有的鉴权失败分支，不是 `400` |
| `EmbyTranscodingQuery` | `/Videos/{itemId}/master.m3u8`、`/Videos/{itemId}/transcoding/{sessionId}/{asset}` | `luxPlaybackExpires` | **不改**：同上，`parse().ok()` |
| `EmbyPlaybackInfoRequest` 的查询合并 | `GET`/`POST /Items/{itemId}/PlaybackInfo` 上的查询参数 | `MaxStreamingBitrate`、`StartTimeTicks`、`EnableDirectPlay`、`EnableDirectStream`、`EnableTranscoding`、`AllowVideoStreamCopy`、`AllowAudioStreamCopy` | **不改**：`apply_query_parameters` 用 `if let Ok(value) = value.parse::<i64>()` 与 `parse_emby_bool` 逐个判断，空值直接被忽略 |
| `EmbyItemCountsQuery`、`EmbyDeleteItemQuery`、`EmbyPersonQuery`、`EmbyRefreshQuery`、`EmbyDisplayPreferencesQuery`、`EmbyCreateUserQuery`、`EmbyCollectionMutationQuery`、`DanmakuQuery` | 各自路由 | 没有自己的可选数值字段 | **不改**：无该问题；`flatten` 进来的 `ActiveWithinSeconds` 随 `EmbyTokenQuery` 一起容错 |
| （未声明） | 任意 Emby 路由 | `ImageTypeLimit` | **不改**：Lux 的 Emby 查询类型根本没有声明这个键，`Query` 反序列化会忽略未知参数，因此空值与非空值都不会 `400` |

边界：本次只改 Emby 兼容层；Lux `/api/v1` 的 `LuxPageQuery`/`LuxSearchQuery` 等查询类型保持原有严格解析。
`/Items` 的 `Limit`/`StartIndex` 依旧不声明 camelCase 别名（既有行为，与本次空值问题无关）。

- 自动化：`cargo test --locked --test emby emby_empty_numeric_params::` 7/7，逐端点覆盖“不传参数仍 200”
  “空值等价未传”“非法值仍 400”“超过上限仍 400”，根路径与 `/emby` 前缀各一遍。该测试只证明 Lux 服务端
  合同，不代表任何真实客户端已确认。

## LUX-887 Emby `Filters=IsResumable` / `Filters=IsFavorite`（2026-11-06）

分级：**推断**。依据只有两条：Hills 1.8.0 的二进制里存在 `IsResumable` 字符串，以及标准 Emby 的
`Filters` 参数接受 `IsResumable`/`IsFavorite`。本任务只在 Lux 服务端按该语义实现并用自动化测试覆盖，
**没有**在 Hills 或任何第三方 Emby 客户端真机上复测列表结果。

- `Filters` 仍是逗号分隔、大小写不敏感，未知值继续忽略。此前 Lux 只读取 `IsPlayed`/`IsUnplayed`，
  `IsResumable` 与 `Filters` 里的 `IsFavorite` 被静默丢弃：前者返回完整列表，后者只有独立的
  `IsFavorite=true` 参数才生效。
- `Filters=IsResumable` 复用 `GET /Users/{userId}/Items/Resume` 的“继续观看”判定：当前用户
  `user_item_state` 未标记已看、未设置 `HideFromResume`、播放位置达到 `resume_min_ticks`（默认 120 秒）、
  条目有已知时长且播放位置低于该用户的已看百分比（`played_percent`，默认 95%）。所以它不是字面意义上的
  `PlaybackPositionTicks > 0`：刚开始播放（低于最小时长）和接近看完（超过已看百分比）的条目不会返回。
  阈值与 Resume 端点读取同一份设置（`home_resume_settings`），没有新增配置项。
- `Filters=IsFavorite` 等价于查询参数 `IsFavorite=true`；两者同时出现时以显式参数为准。
- 组合规则：所有过滤器按 AND 组合。`IsResumable` 隐含未看完，因此 `Filters=IsResumable,IsPlayed`
  返回空页，不会让其中一个值静默覆盖另一个；`Filters=IsResumable,IsUnplayed` 等价于只有 `IsResumable`。
  `Filters` 内 `IsUnplayed` 优先于 `IsPlayed` 的旧规则保持不变。
- 覆盖范围：`/Users/{userId}/Items` 与带 `UserId` 的 `/Items`，根路径与 `/emby` 前缀一致；过滤发生在分页
  之前，`TotalRecordCount` 是过滤后的总数，`StartIndex`/`Limit` 与服务端上限不变；进度严格按请求的目标
  用户读取，其他用户的进度不会泄漏，也不影响当前用户的过滤结果。
- 未覆盖（与既有 `IsPlayed`/`IsUnplayed` 一致）：带 `SearchTerm` 的搜索分支、`Ids` 单条查找分支，以及
  `ParentId` 指向具体条目时走系列分集/集合子项的分支都不应用 `Filters`；媒体库范围
  （`ParentId=<libraryId>`）与全库根列表已覆盖。
- 库范围列表复用 15 秒 TTL 的库页缓存；播放进度写入不会主动失效该缓存，因此刚续播后的下一次
  `IsResumable` 列表最多可能滞后约 15 秒（与既有 `IsPlayed` 过滤相同）。
- 自动化：`cargo test --locked --test emby emby_item_filters::` 覆盖有进度/已看完/无进度/接近看完/低于
  最小时长/隐藏续播/其他用户进度的隔离、分页与总数、`IsFavorite` 等价、组合值、大小写与两种路径。
  该记录只证明 Lux 服务端合同，不代表 Hills 或其他客户端已确认该过滤行为。

## LUX-886 已有光盘图不再被海报覆盖（2026-11-05）

- 行为变化：候选 JSON 里 `Primary`/`Poster` 类型的图会同时进入 `POSTER` 和 `DISC` 两个类型。
  完整刷新（`FULL_REFRESH`）此前把这条 `DISC` 当作普通候选，按覆盖策略复用同名文件，媒体目录里
  已有的 `disc.jpg` 会被写成海报的字节。现在先按既有覆盖策略写上游明确给出的 `Disc` 候选；只有它
  全部下载失败、并且条目确实没有光盘图（`item_images` 记录与文件、`/config/metadata` 旁车和媒体
  目录都没有）时，才用海报兜底填充 `DISC`。已有光盘图时海报永远不覆盖，显式候选成功时也不会追加
  一次海报写入。
- 探测错误：判断“是否已有光盘图”时若路径不可读（例如媒体目录里的 `disc.jpg` 是符号链接，或
  `/config/metadata` 被替换成符号链接），只跳过这条可选兜底并记一条不含路径/URL 的 warn 日志，
  不会让整次元数据选择或后台刷新失败；NFO 与 `POSTER` 等其他图片照常写回。
- 不变：上游明确给出的 `Disc`/`DISC` 类型候选仍按既有覆盖策略处理（`KEEP`/`FILL`/`OVERWRITE`
  与完整刷新的 `replace` 语义不变）；`POSTER` 本身、图片策略开关、媒体库设置、数据库 schema 和
  插件协议都不变。
- 判定方式：候选 JSON 形状没有改变。写入时把同时出现在 `POSTER` 桶里的 `DISC` URL 视为海报派生
  兜底，其余 `DISC` URL 视为显式光盘候选，两组 URL 都保留：显式候选先写，兜底只在本次没有写出
  `DISC` 时以“仅补缺”方式写入。升级前已入库的待选候选按同一规则处理，不需要迁移或重新刮削。若某个
  上游把显式光盘图和海报给成完全相同的 URL，会被保守地当成兜底（已有光盘图时不覆盖）。
- 未验证：未在真实网盘/Emby 客户端上复测 `disc` 图片的显示，只覆盖了元数据选择服务与图片写回路径
  的集成测试。

## LUX-884 移除服务端最小下载宽度（2026-11-05）

- 行为变化：候选图不再按上游报告的宽度过滤，宽度选择完全由刮削器插件负责。主程序设置里不再有全局
  `images.minDownloadWidth` 与层级单元格的 `minWidth`。
- 设置兼容：旧设置 JSON 里的这两个键仍能读取并被忽略，下一次保存后消失。`ArtworkPolicySettings`
  使用 `deny_unknown_fields`，为此保留了只反序列化、不序列化的 `legacy_min_width`，否则旧设置会整份
  解析失败（全局策略退回默认值、媒体库覆盖退回全局值）。旧版 Web 页面或脚本提交带这些键的请求仍然成功。
- Emby 兼容：`GET /Library/VirtualFolders` 及其 `/emby` 别名返回的
  `LibraryOptions.TypeOptions[].ImageOptions[].MinWidth` 仍然存在，值固定为 `0`；本任务不改动媒体流
  分辨率分档（`emby_video_resolution_label`）与插件协议。
- 客户端可见行为不变：手动候选搜索对软删除条目、已停用媒体库中的条目仍返回 `ItemNotFound`（404），
  且不会调用上游或写入候选；该 404 此前搭在宽度策略的媒体库查询上，现由
  `ensure_candidate_item_available` 单独承担，携带已解析策略的自动匹配计划仍跳过这次读取；完整刷新（`FULL_REFRESH`）的自动匹配不带已解析策略，与以前一样会执行该查询。
- 不需要数据库迁移：`media_strategy` 仍是同一列上的 JSON。
- 未验证：未在真实第三方 Emby 客户端上复测 `MinWidth: 0` 的显示或抓图行为，只用 `emby_catalog`
  单测与 `--test admin admin_api_key::` 覆盖响应形状；旧设置的实际升级路径用单测与
  `--test auth_users resume_favorites::` 覆盖。

## LUX-878 Emby MediaStream 显示字段与 Hills 读取行为（2026-11-03）

来源：对 Hills 1.8.0（`com.mountains.hills`，Flutter release AOT，已混淆）的只读静态逆向分析，以及在
Android 真机上对 Lux 详情页的截图核对。以下标注“确认”的结论有反汇编/交叉引用证据，“推断”的没有直接验证。

- 确认：音频/字幕选择器条目文字取 `DisplayTitle → Title → DisplayLanguage → Language → "und"`；Hills
  不自己拼“语言 + 编码 + 声道”。详情页“版本”行 = 视频流 `DisplayTitle` + ` / ` + `MediaSource.Size` +
  ` / ` + `MediaSource.Bitrate`。因此客户端显示的信息量取决于服务端输出的 `DisplayTitle`/`Title`/`Language`。
- 确认：“媒体信息”面板显示 17 项：Type、DisplayTitle、Title、DisplayLanguage、Language、Codec、
  VideoRange、Profile、BitRate、BitDepth、PixelFormat、Width、Height、AspectRatio、AverageFrameRate、
  IsDefault、IsExternal。`Channels`、`ChannelLayout`、`SampleRate`、`Level`、`RefFrames`、`TimeBase`、
  `NalLengthSize` 被解析但不显示；`ColorSpace`、`VideoRangeType`、`IsHearingImpaired`、`CodecTag`、
  `Comment`、`IsAVC` 完全不读取。
- 确认：Hills 不读取 `DefaultAudioStreamIndex`/`DefaultSubtitleStreamIndex`，默认轨道按它自己的
  偏好语言逻辑选择。
- 推断：外挂字幕可能依赖 `DeliveryUrl`/`DeliveryMethod`/`IsExternalUrl`/`SubtitleLocationType`/流级
  `Path`（Hills 解析这些键，且二进制里没有自己的字幕端点字面量）；本任务不输出它们，由 LUX-879 先确认。

Lux 侧改动（`src/api/emby_catalog.rs`、`src/application/probe.rs`，无迁移、无新路由、不改 `/api/v1`）：

- `DisplayTitle` 更有描述性：视频固定按 `分辨率 编码 动态范围 位深` 排列，有哪项显示哪项；分辨率优先取探测到的
  `Width`/`Height`（宽屏裁切按所属档位，如 1920×800 → `1080p`、3840×1636 → `2160p`），没有探测值时回退到文件名里的
  质量标签，且不重复叠加，音频 `语言 编码 声道`，
  字幕 `语言 (编码)` 并带 forced/SDH 标记；旧数据里已含完整描述的旧标题保持原样，不再叠加默认标记或
  `Unknown`/`und` 占位。
- 新增流级 `Title`：优先使用探测保存的原始轨道名；旧数据回退为旧 `DisplayTitle` 基础部分；缺失时省略键。
- `VideoRange` 规范化为 `SDR`/`HDR10`/`HDR10+`/`HLG`/`Dolby Vision`，无法识别的值保持原值。
- `VideoRange`/`VideoRangeType`（LUX-908）：`ffprobe -show_streams` 不提供这两个键，宿主按流级数据推导，
  只作用于视频流：存在 `DOVI configuration record` 时为 `Dolby Vision`，`VideoRangeType` 按
  `dv_bl_signal_compatibility_id` 取 `DOVIWithHDR10`/`DOVIWithSDR`/`DOVIWithHLG`，其他取 `DOVI`；否则
  `color_transfer` 为 `smpte2084` 取 `HDR10`、`arib-std-b67` 取 `HLG`、已知 SDR 传递函数取 `SDR`；缺失或未知时
  不输出。HDR10+ 不做识别（需要逐帧动态元数据），PQ 流统一输出 `HDR10`。`VideoRangeType` 取值为 Emby 习惯写法，
  尚未与真实 Emby 客户端对照，也未用真实杜比视界文件验证。
- 语言：`chs`/`cht`/`zh-cn`/`zh-tw`/`zh-hk`/`zh-hans`/`zh-hant`/`cmn`/`yue` 输出 `Language: chi`，
  `DisplayLanguage` 区分简体、繁体与粤语；补充 `fin`、`swe`、`dan`、`gre`/`ell`、`heb`、`hun`、
  `cze`/`ces`、`rum`/`ron`、`ukr`、`nor`/`nob`、`hrv`、`may`/`msa`、`fil`、`slo`/`slk`。
- 空白字符串详情字段不再输出。

未验证：升级后 Hills 的实际显示未在真机复测；本地为 ARM64 宿主，不外推到 NAS/x86_64。

### LUX-879 外挂字幕 Delivery 字段（2026-11-04）

- 字幕流新增 `DeliveryMethod`（外挂 `External` / 内嵌 `Embed`）、`SubtitleLocationType`
  （`ExternalFile` / `InternalStream`）、`IsExternalUrl: false`；外挂字幕另有相对 `DeliveryUrl`
  `/Videos/<item>/<source>/Subtitles/<index>/Stream.<srt|ass|vtt>`（未知编码用无后缀路由），不含 token。
- 新增带格式后缀的字幕路由 `…/Subtitles/{index}/Stream.{format}`，与无后缀路由共用处理与 ACL。
- 推断：Hills 解析这些键；它是否用 `DeliveryUrl` 加载外挂字幕未确认。流级 `Path` 未输出。

## Emby 筛选辅助端点：Genres、Studios、Years（2026-11-02）

- 新增 `GET /Genres`、`/Studios`、`/Years`（同样挂在 `/emby` 前缀下，路径大小写不敏感）。需要 Emby token，按用户的媒体库权限和内容限制收窄；支持 `UserId`、`ParentId`（仅媒体库 ID，未授权或未知返回 404）、`IncludeItemTypes`、`StartIndex`、`Limit`（上限与 `/Persons` 相同，超限 400）。返回 `{ Items, TotalRecordCount, StartIndex }`，每项含 `Name`、不透明的 `Id`、`Type`（`Genre`/`Studio`/`Year`）和 `ChildCount`（可见条目数）；`Genres`、`Studios` 按名称排序，`Years` 由新到旧。
- `GET /Items`、`/Users/{id}/Items` 新增 `Genres`、`Studios` 筛选，值用 `|` 分隔、任一命中即匹配，大小写不敏感，最多 32 个值。`Years` 参数原本就支持。
- **后续修订（LUX-890）**：`/Tags` 已不再是空列表——LUX-900 起改为读取 `TAG` 投影（与 `/api/v1/tags` 同一服务）；`/OfficialRatings` 已实现（归一化分级码子集）。仍**未实现**：`GenreIds`、`StudioIds` 按 ID 筛选（`Id` 仅是稳定的不透明值，客户端请用 `Genres`/`Studios` 名称筛选）；Genres/Studios 的图片。
- 数据来源：迁移 `0245`/`0247` 新增 `media_item_facets(item_id, kind, name_key, name)`，由内容限制索引 worker 从同一份 NFO 快照写入，NFO 变化后经既有队列重建。请求路径只读该表，不解析 NFO、不扫库。升级时迁移会把所有存量条目重新入队，回填在后台分批完成；回填完成前 `/Genres`、`/Studios` 与 `Genres`/`Studios` 筛选只覆盖已索引的条目。回填会重写内容限制索引行，并触发一次 catalog outbox 更新。
- 验证：`cargo test --locked --test emby emby_facets::`；`cargo test --locked --lib content_restriction_index`。

## Web HLS 音频转码输出 AAC 声道布局规范化（2026-11-02）

- 根因：AC-3 / E-AC-3 / DTS / TrueHD 的 5.1 音轨解码后是 `5.1(side)` 声道掩码，FFmpeg 的 AAC
  编码器只对 `mono/stereo/3.0/4.0/5.0/5.1` 等「MPEG-4 `channelConfiguration` 表内」的布局写 5 字节
  `AudioSpecificConfig`；表外布局（`5.1(side)`、`5.0(side)`、`quad`、`6.1`、`7.1(wide)`、`7.1.4`）
  退化为 25 字节 `channelConfig=0` + Program Config Element，Chromium 的 MSE 在 append
  init 段时直接失败（`CHUNK_DEMUXER_ERROR_APPEND_FAILED`，播放器显示“播放器引擎失败”）。
  实测 FFmpeg 9.0.2 对 `5.1(side)` 输出
  `11 80 04 c8 05 00 01 08 80 0c 4c61766336332e312e313032 56 e5 00`（25 字节，含 `Lavc` 注释）；
  标准 `5.1` 布局的 ASC 只有 5 字节 `11 b0 56 e5 00`。
- 修复：Web HLS 的三条重编码音频的档位（音频转码、硬件视频转码、软件视频转码）在 `-c:a aac` 之外
  追加 `-af aformat=channel_layouts=mono|stereo|3.0|4.0|5.0|5.1`。mono/stereo/3.0/4.0/5.0/5.1
  这类表内布局原样通过，其余布局（`5.1(side)`、`5.0(side)`、`quad`、`6.0`、`6.1`、`7.0`、`7.1`、
  `7.1(wide)`、`7.1.4`、`octagonal`、`22.2` 等）被并到 ≤5.1 的表内布局，输出始终是浏览器可放的
  标准 `channelConfiguration`。个别罕见布局会掉声道（实测 `6.0`/`octagonal`→5.0、`2.1`→stereo），
  这些布局本来就不在浏览器能描述的范围内。源布局未知时同样安全，因为该过滤器对表内布局是 no-op。
- 声道数 > 5.1 的音轨统一降到 5.1，而不是保留 6.1 / 7.1：FFmpeg 9.0 对 6.1 / 7.1 会写**扩展**
  `channelConfiguration` 11 / 12（实测 `11 e0 56 e5 00`），Chromium 是否接受这些扩展值未经验证，
  而 5.1（config 6）在所有浏览器 AAC 解码器上都可用。音频转码档位默认 192 kbps，7.1 也放不下。
- 同一组实验里，未加过滤器的路径对 `7.1.4`（12 声道）与 `22.2`（24 声道）直接让 AAC 编码失败、
  会话无法起播；加了规范化后它们能降到 5.1 正常输出。表外布局未规范化时一律落成 PCE（7.1 则是
  扩展配置 12）。
- 复制音频的档位（Remux，`-c:a copy`）不能加音频过滤器，保持现状。Emby 路径（`start_emby_vod`）
  的 FFmpeg 参数**完全不变**：Emby 客户端接受 PCE 形式，本修复只影响 Lux Web。
- 回归：`web_audio_transcoding_normalises_the_aac_channel_layout`、
  `emby_audio_transcoding_keeps_the_ffmpeg_default_audio_layout`、`a_copied_audio_track_is_never_filtered`
  断言参数构造；`five_point_one_side_audio_encodes_a_standard_aac_channel_configuration`
  （`#[ignore]`，需要本机 FFmpeg）真转码 `5.1(side)` AC-3 并解析 `init.mp4` 的 esds
  `DecoderSpecificInfo`，断言 5 字节 / `channelConfiguration=6`，同时用 Emby 形态的参数做反向对照
  （仍是 `channelConfiguration=0`）。
- 待真机复测：Chromium 156 上的 8 个 ❌ 样本（AC-3/E-AC-3/DTS/TrueHD 6 声道 `5.1(side)`，
  档位 2 与 4）应能正常起播；7.1 / 7.1.4 源现在按 5.1 输出，需要确认听感与音轨切换。

## gzip 压缩与搜索总数快路径（2026-10-29）

- JSON 响应可能带 `Content-Encoding: gzip`：只压缩“成功、`application/json`、已知长度 ≤4 MiB”的响应；
  媒体流、图片、SPA 回退、SSE 与 Range 请求不受影响。ETag 仍基于**未压缩** body，`If-None-Match` 命中
  返回 304 且不压缩；响应同时带 `Cache-Control: private, no-cache`。`tower-http` 的 `compression-gzip`
  及三个纯 Rust 传递依赖（`async-compression` / `compression-codecs` / `compression-core`）已由所有者批准。
- 搜索新增 `count=false`（Lux `/api/v1/search`）与 Emby `EnableTotalRecordCount=false`：返回的条目与排序
  不变，`total` / `TotalRecordCount` 报 0，后端跳过总数计算。默认（不传）仍返回精确总数与现有排序。
## W4 PostgreSQL 搜索入队（2026-10-29）

PostgreSQL 的 `media_search` 派生索引不再在写语句里同步维护：迁移 `0239_search_reindex_outbox.sql`
把 `media_items` / `item_aliases` 的刷新触发器换成语句级入队触发器，只向
`catalog_outbox(kind='search')` 追加，由 `search_reindex@1` 消费者重建（迁移 `0243`/`0245` 之后改为独立的 `search_outbox` 表与 `search_reindex@2` 消费者，见下方“search_outbox 拆表”）。Lux/Emby API、DTO 与数据库对外
模型不变；差异只在“写入后到消费者运行之间”的索引可见性：搜索请求进入匹配前仍会做一次有界排空
（每请求最多 200 条），读己之写保持；后台 worker 每拍 500 条处理扫描积压。升级时为没有 `media_search`
行的条目补一次入队，不会留下永久未索引的尾巴。SQLite 侧行为不变。
## PostgreSQL 迁移 208 启动修复（2026-10-22）

`0208_content_restriction_index_queue.sql` 删除旧触发器时缺少 PostgreSQL 必需的
`ON media_items`，导致启动报告 `42601`、迁移版本 `208`、位置 `1443` 的分号语法错误。
修复直接补全该语句；新增后续 migration 无法修复一个尚未通过的 208。SQLite migration 不变。
原语句不能在 PostgreSQL 成功执行，SQLx 会回滚该迁移及其版本记录；因此正常受此错误阻塞的
实例更新到含修复的构建后可重启重试，无需删除数据库、改迁移记录或跳过 208。

本机 macOS `arm64` / PostgreSQL 16.15 在隔离事务中复现原始错误。真实 PostgreSQL
定向回归验证从 207 升级至完整迁移集、仅回填未删除且缺失索引的条目、无变化 NFO 保留索引、
NFO 改变后清理索引和标签并去重入队、新条目自动入队、删除级联及重复启动的迁移校验；
既有空库启动与内容索引触发器用例也通过。两项命令均使用
`CARGO_TARGET_DIR=/Volumes/Toshiba/mywork/Lux/target cargo test --locked --test postgres_database`，
分别追加 `postgres_content_restriction_queue_migration_upgrades_v207_and_preserves_triggers -- --ignored --exact`
和 `postgres_media_content_restriction_index_migration -- --ignored --exact`。
本记录不代表线上镜像已更新或部署后验证通过。

## LUX-826 图片缓存与全局开关修订（2026-10-22）

- 图片变体改为 `/config/image-cache/v1/<SHA256(item_id)前两位>/<item_id>/<content_tag>-w<width>.jpg`，与 `metadata/library` 共用条目分片算法。`content_tag` 保留以区分多图和原图更新；URL、ETag、尺寸规则与原图回退保持原有合同。
- 启动扫描仅清理旧版 `<content_tag前两位>/<content_tag>-w<width>.jpg` 变体与缓存临时文件；新布局恢复 LRU，旧变体按需重新生成。媒体目录与 metadata 原图不受影响。
- 管理员全局 `variantCache.enabled` 开启即对所有已认证用户生效；不再提供用户优化图片偏好。Web 保存全局策略后刷新 `auth/me`，当前页面无需手动刷新。
- `auth/me` 删除 `imageVariantsAvailable`，保留全局语义的 `imageVariantsEnabled`。账户偏好与复制快照删除 `optimizedImages`；旧客户端 PATCH 此字段按未知字段返回 400，需刷新 Web 资源。
- 新增 SQLite/PostgreSQL `0207_remove_user_optimized_images.sql` 删除存储列，保留其他偏好、CAS 版本和时间戳；历史 0204 migration 不修改。数据库升级后回退旧程序应使用升级前备份，以同时恢复列与迁移记录。

## LUX-758 PostgreSQL 黑名单查询与登录修复（2026-10-21）

设备/客户端黑名单的命中结果及启用规则摘要统一通过 `CASE` 和 `CAST(... AS BIGINT)` 返回
0/1。PostgreSQL 的裸 `EXISTS` 返回 `BOOLEAN`，原实现按 `i64` 读取时会 panic，导致正常
Web 登录在空黑名单下也无法完成；相同查询还用于 Emby 身份验证和播放票据检查。
三处结果解码改用 `try_get`，解码错误通过 storage 错误返回，调用方继续按原有规则拒绝授权。

本机 macOS `arm64` / PostgreSQL 16 回归先复现 `users.rs:1976` 的 `matched` 类型解码
panic，修复后正常登录和命中全局客户端规则后的拒绝均通过。同一组 SQLite/PostgreSQL
storage 断言覆盖全局/用户范围、启用状态、设备/客户端精确匹配、IP 规则隔离，以及启用规则
摘要的四种布尔组合。定向 library 回归 3/3 通过，PostgreSQL 使用独立临时测试库。
`users`、`web_auth`、`emby_auth`、`web_playback` 四个 HTTP 集成目标共 55/55 通过。
PostgreSQL 定向命令为 `cargo test --locked --lib postgres_user_access_blacklist_queries_and_web_login_are_portable -- --ignored`。

Rust build、fmt 与 diff check 通过。完整 Rust 检查未全绿：`cargo test --locked --all-targets -- --test-threads=1`
在 library 阶段为 1158 通过、4 失败、32 忽略，后续 integration targets 未继续执行。四项失败为
`scan_local_nfo_page_flushes_actor_credits_and_isolates_invalid_nfo`、
`automatic_and_explicit_fill_missing_jobs_keep_dispatch_sources_separate`、
`automatic_fill_missing_retry_backoff_excludes_manual_modes_and_cancelled_failures`、
`changed_local_fill_request_during_running_item_is_not_lost`；均在干净基线 `bcc7d3f3` 逐项复现。
全目标/全特性 Clippy 报告 `emby_catalog.rs`、`media.rs`、`playback/session.rs` 中四处
`too_many_arguments`，相同错误也在该基线复现。这些元数据/播放函数问题未纳入本次登录修复。

线上容器仍需更新到包含本修复的构建并进行部署后验证。

## LUX-616 管理员用户播放策略 API（2026-10-19）

管理员可通过 `GET /api/v1/admin/users/{userId}/playback-policy` 读取用户的 `canPlay`、
`maxSimultaneousPlaybacks`、`allowRemux`、`allowAudioTranscode` 和 `allowVideoTranscode`；
使用 `PUT` 提交完整策略。并发上限 `0` 表示不限，负值返回 `400`；未知或已回收站用户
返回 `404`。写入要求管理员会话及 CSRF token，并记录 `USER_PLAYBACK_POLICY_UPDATED`。
该设置接口不表示播放准入或转码限制已经实施；对应实施任务另行记录。

## LUX-592 反向代理客户端 IP（2026-10-19）

播放会话、设备和登录/播放活动中展示的客户端 IP 按有效 `X-Forwarded-For`、`X-Real-IP`、
`Forwarded` 顺序回退。`X-Forwarded-For` 沿用首个地址规则；`X-Real-IP` 接受单个
IPv4/IPv6；`Forwarded` 按 [RFC 7239](https://www.rfc-editor.org/rfc/rfc7239.html)
读取首个代理元素中的 `for`，支持引号、大小写不敏感参数名、IPv6 方括号和可选端口。
`unknown`、混淆节点、重复 `for` 或异常地址不作为展示 IP；首个元素不可用时不采用后续代理 IP。

访问控制使用独立的可信来源解析：从服务端中间件附加的连接对端地址开始，只有对端属于管理员配置的
`trustedProxyCidrs` 时才解析完整 `X-Forwarded-For` 链，并从右向左跳过可信代理。未配置可信代理或连接对端不可信时，
转发头不改变 ACL 使用的 IP；`X-Real-IP`、`Forwarded` 和 `X-Forwarded-Proto` 不参与 IP 黑名单判定。
因此展示的 `remoteIp` 与 IP/CIDR 封禁所用访问 IP 可能不同，显示为真实地址本身不能证明黑名单已命中。
反向代理未传递可验证的对端/转发链时，Lux 无法恢复未提供的客户端地址。

容器部署例外（隐式可信代理）：Docker 桥接网络下发布端口会改写源地址，连接对端恒为网桥网关
（`172.17.0.1`、`172.18.0.1`、`172.31.0.1` …，随地址池变化）。Lux 在检测到自身运行于容器
（`/.dockerenv`、`/run/.containerenv` 或 cgroup 容器标记）时，把 `/proc/net/route` /
`/proc/net/ipv6_route` 中的默认网关作为单个 `/32` 或 `/128` 隐式可信代理并入解析列表。
该信任只覆盖网关主机地址，不覆盖整个网桥网段，管理员配置的 `trustedProxyCidrs` 仍是叠加项；
非容器部署不启用该逻辑，行为与之前完全一致。因此 Docker 部署无需再手工填写网段配置。
网关自身无法区分的场景（客户端直接连接发布端口、不经任何反代）仍只能显示网关地址。

自动化验证范围：本机 ARM64/SQLite，真实回环 HTTP 的根路径及 `/emby` 播放回调、
数据库 `playback_sessions.remote_ip` 和 `/Sessions` 的 `RemoteEndPoint`；可信代理链、伪造头和 IP 黑名单另有解析/认证/播放回归，
具体见开发规格 LUX-592、LUX-761–772、LUX-818–820。真实 Lucky、FNOS/x86_64 及第三方播放器部署验证仍未进行；
本机结果不能替代目标反向代理拓扑的验收。

## LUX-146 STRM 媒体源探测状态

媒体源 API 的 `probeStatus` 现在可能为 `NOT_CONFIGURED`，表示该 STRM 来源当前没有被启用插件的媒体库选择
覆盖，也没有等待运行的探测作业。此状态不会触发普通本地 `ffprobe`。插件库选择保存或插件重新启用后，
宿主为所选库创建持久化 STRM 作业，来源只有在作业成功落库后才转为 `PENDING`；作业处理结束后转为
`READY`、`FAILED` 或 `TIMEOUT`。本变更保留原有 API 字段形状，不改变播放或 PlaybackInfo 的行为。

## LUX-561 后台预算与本地 ffprobe 调度兼容性（2026-10-16）

扫描指纹的 stat 命中和 v2 编码不改变 API/Emby DTO、数据库对外模型或扫描完成合同。后台预算只控制 Lux 进程内重工作片段的准入；Discovery/Manifest preparation、扫描指纹、本地 NFO/图片计算、ffprobe 与缩略图共享进程级 CPU 名额，原有每管线和子进程上限继续生效。LUX_BACKGROUND_CPU_BUDGET 留空时按 CPU/cgroup 推导，显式整数夹到 1–32，并在进程初始化时读取。ffprobe 自适应调度只调整内置本地 ffprobe；不读取 CPU 使用率，远程 STRM 插件调度独立。

.strm 的 mediainfo/NFO 旁车仍独立读取，不启动或计入本地 ffprobe；本地视频内容变化仍派生对应探测目标，未变化视频不会因扫描附件变化而重探测。服务关停等待探测会话与活动子进程回收后，再完成后台 worker 关停。

分支合并前的本机定向 Rust 回归覆盖预算原语 9/9、probe 20/20、thumbnails 18/18、跨服务/跨库混合用例 1/1、metadata 21/21、scanned_series_metadata 3/3，混合用例还验证后台预算占用期间前台 metadata 可继续完成。scanned_metadata 22/23，唯一失败也在干净基线 1e7c2ea8 复现。ffprobe 分支的自动化与探测器定向检查记录在开发文档及性能记录中。按项目所有者要求不执行后台混合负载性能 A/B；本任务未部署到 FNOS，这些功能测试不能证明 NAS CPU 降幅或第三方客户端体验变化。

### Manifest 删除差异查询（2026-10-16）

此项只改变内部 Manifest 查询和候选分页方式，不改变 Lux/Emby API、Manifest 格式、客户端请求/响应或数据库 schema。`format 3/LITE`、`PERSISTED v3`、workflow 1/2/3 与 legacy 的删除候选边界继续由完整复合键 seen/delta 反连接保护；分页固定在 COMPLETE root 内按相对路径 keyset 推进。

本机 macOS `arm64` / SQLite 3.51.3：storage 删除候选分页测试、`scanning_jobs` 88/88、build、fmt 和全目标 Clippy 通过。EXPLAIN 使用已有 `(library_root_id, relative_path)` 唯一索引范围，不再为候选排序建立临时 B-tree；未新增索引或 migration。LUX-270 60k/600 fixture 的 8 轮交错首扫、重扫与前台/catalog/batch p95 中位数变化均在 5% 门内，详细样本见 `PERFORMANCE.md`。这不是生产 CPU 或 NAS 性能结论。

完整 Rust 测试门未通过：未修改的 `tests/scanned_metadata.rs::failed_local_poster_insert_does_not_mark_image_stage_complete` 在本分支和干净基线 `1e7c2ea8` 都以实际插入 2 张海报、预期 1 张失败；合并参数对象后的全目标串行重跑还遇到一个 `login_background` 15 秒超时，该精确用例单独重跑通过（1/1）。并行期间另一次 `libraries_api` 503 在隔离及串行目标重跑通过。Web 冻结安装与 production build 通过；当前 `pnpm test` 的静态部分为 145/148，独立 Vitest 为 650/655，失败都在未修改的 Web 页面/CSS/组件查询用例，本任务未修改这些行为或断言。未取得 PostgreSQL、FNOS/x86_64 或部署后验证证据。

## LUX-552 Web 媒体库虚拟化（2026-10-15）

Web 库页仅挂载窗口可见行、上下各两行缓冲及聚焦卡片所在行。列数沿用现有 CSS 网格，行高含待确认徽章与操作提示并动态测量；窗口缩放保留聚焦卡片和未保存的编辑草稿。分页仍由原 `useInfiniteQuery` 和列表底部 sentinel 驱动，选择状态仍由库页持有。文件夹、只读合集、排序、元数据筛选、分页失败重试及批量操作由 19 个库页测试覆盖。

本机 arm64 / Headless Chrome 155 的 Playwright 检查覆盖 320、768、1024、1440px、504 项首尾访问、跨屏多选、24 项起步连续分页，以及实际元数据编辑器缩放后的草稿保留；没有 pageerror。504 项桌面首屏的卡片节点从 504 降至 28。测试数据和 API 返回值为本地模拟，未访问 FNOS；Safari、iOS 与真实大库网络体验仍待实测。

相关定向测试 24/24、冻结依赖安装、TypeScript、production build 与 fmt 通过；全量 Web 检查的 2 个静态失败和 4 个 Vitest 失败均在原始基线复现，详见 LUX-DEVELOPMENT.md 的 LUX-552 验收记录。新增依赖 `@tanstack/react-virtual` 使用独立库页 chunk（约 8.42KB gzip）。

## LUX-555–560 Web 用户事件与查询策略（2026-10-15）

> **后续修订（LUX-897，2026-11-06）**：本节描述的 `/api/v1/events` 已随两条 SSE 端点删除（`404`），实时
> 通道改为 `GET /api/v1/ws`，详见文首 LUX-897 条目。以下内容保留当时的兼容性记录。

同源、已登录 `/api/v1/events` 继续以 version 1 ready 帧开始，失效 scope 扩展为
home/item/library/favorites。服务端只广播作用域，不包含用户、媒体、媒体库 ID 或业务数据；
客户端收到 home 或丢帧恢复通知时重新读取全部媒体展示缓存，响应仍执行原有鉴权和 ACL。
可选 itemId/libraryId 仅作为客户端收窄能力，当前服务器不发送它们。播放 bootstrap 和 session
不在失效范围内，避免正在播放的会话被重建。

Web 与通知服务端应一起发布：元数据/图像/媒体库/权限/设置、任务关键状态和收藏/已看/播放进度
等成功修改会发送用户失效；高频 jobs progress 不转发。SSE 在线时首页/详情无周期请求；
连接错误或 EventSource 不可用时前台 30 秒兜底，原生重连后全量同步并停止轮询。
首页四区块仍独立加载，30 秒内回访复用缓存。Emby DTO、数据库 schema、播放票据与认证未变。

macOS arm64 自动化：事件中心库测试 7/7、HTTP/SSE `admin_events` 3/3、用户状态/继续观看/
Web 播放相关目标 6/6、定向 Web 64/64 通过。Chromium 本地固定 API/SSE fixture 验证在线停轮询、
断线约 30 秒刷新、事件更新、原生重连和首页快速回访；前后请求计数见 `PERFORMANCE.md`。
该浏览器 fixture 与 Rust HTTP/SSE 合同测试是独立证据，不代表 FNOS 或真实媒体库已部署验证。

Web 全量存在基线已有的 2 项静态布局断言和 4 项组件断言失败；相同用例在原始基线复现。
Rust 完整检查最终结果见 `LUX-DEVELOPMENT.md` 的 LUX-560 实施记录。

## LUX-195 元数据刮削器边界

元数据插件通过 `providerKey` 声明身份命名空间，`pluginId` 只表示安装/运行时实现。应用层统一调用
`metadata.search/get/bundle/images/credits/externalIds/trailers`，provider ID 按不透明字符串处理；因此
`tmdb:123`、`imdb:tt1234567`、`imdb:nm123` 和 `douban:douban-456` 不需要共享数字 ID 解析路径。

TMDb 和豆瓣的 typed endpoint、语言回退、合集、图片 URL 转换、凭据和配置解释全部由各自外置插件负责；
Lux 主程序统一走 `ScraperPluginClient`，不再编译 TMDb client/adapter 或按 TMDb 插件 ID 特判。metadata
插件只收到自己的 `LUX_PLUGIN_CONFIG_PATH`，不能继承整个 `LUX_CONFIG_DIR`。manifest 未声明所需 capability
时，宿主在发起 RPC 前返回稳定的 `scraper capability unavailable: <capability>` 错误，既不回退到 TMDb，
也不把缺失能力报告为 TMDb 故障。`tmdb`、`douban` 仍是兼容 namespace/alias；此变更不新增数据库 migration。

本文档是目标客户端兼容性的唯一事实来源。未填入实测版本和证据前，不得宣称兼容。

## LUX-550 Web 详情页查询与渲染隔离（2026-10-16）

代码 `5c5661ab` 将详情页拆为 Hero、操作区、版本/轨道、剧集、演员、剧照与 NFO，保留原 API、15 秒刷新和布局。父剧与剧集列表查询各共享一个 observer；五个编辑器仅在打开时动态导入。共享媒体卡片入口也改为动态导入，避免静态引用把编辑器带回应用入口。

本机 macOS `arm64`：详情功能 34/34、性能隔离 7/7、编辑器加载边界 2/2，以及相关 Node 布局/导入检查 35/35 通过。回归覆盖电影、视频、剧集、季度、单集、季海报回退、版本/音频/字幕、收藏/已看、确认与下一个待确认、编辑和删除行为；冻结安装、TypeScript 和生产构建通过。

Playwright Chrome `155.0.8059.41` 对本分支 production bundle 使用合成 API，1440 和 390 px 均无横向溢出。验证首屏不请求编辑器、五编辑器分别按需请求并在关闭后卸载、指定版本播放/删除、音轨、收藏/已看、元数据保存、删除失败提示、单季展开、分集分页、下一集与季海报回退。另模拟编辑器 JS 延迟及失败，详情保持可见，错误可关闭，未出现未捕获页面错误。主流程无非预期控制台错误；刻意返回的删除 HTTP 409 单独计为预期。

复现入口为 `scripts/detail-browser-smoke.mjs` 和同一 Playwright session 中随后执行的 `scripts/detail-editor-failure-smoke.mjs`，使用本地 `vite preview` 的 5199 端口。该结果不代表真实后端、生产库、移动设备或其他客户端兼容性；尚无线上帧率或交互延迟测量。

完整 Web 门禁尚未全绿：`pnpm --dir web test` 静态阶段 142 passed、2 failed；另行完整 Vitest 608 passed、4 failed。失败均在干净 `8c8d5c13` 基线上复现，涉及 `home-media-layout.test.mjs`、`responsive-layout.test.mjs`，及 `home-media.test.tsx` 一项评分、`home-page.test.tsx` 一项预取、`library-card.test.tsx` 两项预取/虚拟合集旧链接断言。本任务未调整这些既有行为或断言。

## LUX-548 iOS 爆米花继续观看（2026-10-15）

本机 Reqable 抓包显示 iOS 爆米花能从 `/emby/Users/{UserId}/Items/Resume` 收到
`200` 和有效播放进度，随后向 `POST /emby/Users/{UserId}/Items/{Id}/HideFromResume`
发送 JSON `{"Hide": false}`。原 Lux 未注册该接口，抓包中相应请求返回 `405`
（另一次为 `502`）。这些证据不能将其他服务端的 `Hide must be true or false`
错误归因于 Lux，也不能证明该缺口是客户端未显示整个区块的唯一原因。

Lux 现支持有无 `/emby` 前缀的该接口、数字及 UUID 条目 ID，并同时接受
Emby 文档规定的 query `Hide=true/false` 和抓包中的 JSON 布尔值。成功返回 `200`
与 `UserItemDataDto`，包括 `HideFromResume`、原进度、已看及收藏状态；缺失、非法
或互相冲突的 Hide 值返回 `400`。沿用 Emby 鉴权、目标用户和媒体库访问控制。

SQLite/PostgreSQL 新增前向迁移 `0177_user_item_resume_visibility.sql`，两者当前
schema version 均为 `177`。隐藏标记按用户和条目持久化，默认不隐藏；在继续观看的
剧集聚合、计数与分页前过滤。`Hide=false` 恢复显示，不清空进度，不改变已看、收藏、
播放次数或最近播放时间；重复请求不递增状态版本。只有显式 Hide 请求改变此标记。
旧二进制可能不接受新迁移版本，不能把更换旧镜像视为数据库回滚。

自动化证据（macOS `arm64`）：`resume_favorites` 4/4、SQLite `storage` 60/60、
临时 PostgreSQL 16 的 `postgres_database --include-ignored` 18/18 通过；覆盖 JSON/query、
两种路由前缀、数字/UUID ID、权限、非法输入、重复请求、按用户隔离、剧集聚合与空页总数。
旧库升级测试确认原播放状态保留。`cargo build --locked`、`cargo fmt --all -- --check`、
`cargo clippy --locked --all-targets --all-features -- -D warnings` 通过；为静态资源测试在
隔离工作区执行的冻结锁文件安装和 Web production build 通过，Web 源码未改动。

全量检查不能记录为通过：默认 `cargo test --locked --all-targets --no-fail-fast --quiet`
运行期间，共享 target 中部分二进制被其他工作区构建覆盖，因此该轮不作为本分支的完整证据。
随后使用继承 dev 的专用 `ios-resume-20261015` profile，仍将所有 Cargo 输出置于指定的
`/Volumes/Toshiba/mywork/Lux/target`；`cargo test --locked --all-targets --no-run` 编译
112 个测试目标，再运行这些固定来源的测试产物。库测试 875 passed、23 ignored，零失败。
集成目标并行运行出现后台任务/子进程超时等失败；通过 Cargo 对 14 个失败目标及
`resume_favorites` 串行复跑后为 179 passed、1 failed。静态资源用例在使用本分支自己的
Web 构建后通过。唯一仍失败的是 `scanned_metadata` 的
`failed_local_poster_insert_does_not_mark_image_stage_complete`（预期 1 张、实际 2 张）；
在修复前的干净基线 `b5cbab81` 上定向复测得到相同失败，未在本任务中修改该行为。

部署后的 iOS 爆米花页面尚未复测，客户端版本也未在本次记录中确认，不能将真实
客户端兼容性标记为通过。

## LUX-178 PostgreSQL 人物匹配决定补充迁移（2026-10-15）

PostgreSQL 新增前向迁移 `0176_person_match_decisions.sql`，补齐 SQLite 0076 已有的
`person_match_candidates.target_person_id`、`previous_person_id` 和目标人物索引。
两个字段均可空，旧候选记录和已应用迁移校验和保留。PostgreSQL schema version 为 176，
SQLite 仍为 175；两套迁移的编号不要求逐项对应。

补齐结构后，现有人物索引重建流程会再次尝试恢复配置卷上的匹配快照。恢复按媒体条目、
provider 和 provider ID 合并记录；重复恢复不新增重复候选。该修复不自动确认待处理候选，
不要求重新刮削，也不改变 Emby 或 Lux API 的请求和响应格式。部署前应备份数据库和
`metadata/people/matches`；部署后核对恢复日志、候选状态及缺列警告。升级到 176 后不能直接
换回不包含此迁移的旧镜像，旧 SQLx migrator 可能报 `VersionMissing(176)`。

本地 ARM64 / PostgreSQL 16.15 的 `postgres_database` 17/17 通过，覆盖空库初始化、0175
升级和旧记录/校验和保留，以及人物确认、快照重复恢复和撤销。此为本地后端运行时证据，
FNOS 部署后的实际恢复日志和候选状态尚未验证。

## LUX-532 在线 FILL_MISSING 并发配置

服务启动时读取 `LUX_METADATA_CONCURRENCY`，仅控制在线 `FILL_MISSING`。默认值为 4，硬上限为 12；可用范围是 1–12。未设置或空字符串使用默认值，0 和负数夹到 1，超过 12 夹到 12，非整数回退到默认值。无效或越界配置会记录有效 worker 数和硬上限，不记录原始环境变量值。该值在进程内只解析一次，并同时决定全局 semaphore 容量与 worker 请求上限；重启服务后才会采用新值。

所有媒体库和 FILL_MISSING job 共用此进程级上限；同库 dispatcher 仍按原规则串行。ResourceMetrics 可在 configured limit 内动态降档，并在压力缓解后重新升档。其它 metadata 模式仍沿用 SQLite/PostgreSQL 各自的既有 worker 建议值与 16 路进程级 semaphore。

LUX-531 目前只完成 SQLite 固定延迟矩阵，PostgreSQL 路径尚未实测，因此默认保留 4；12 是支持的硬上限，不代表已批准把默认调高，也不代表 TMDb 允许的请求速率。后续调整默认值前需完成 PostgreSQL 对照测量。

## LUX-534 管理员库级入库阶段 API

Lux 管理 API 新增 `GET /api/v1/admin/library-pipeline-activity`，沿用现有管理员鉴权。查询参数 `page` 默认 `1`，`pageSize` 默认 `20`；页码从 1 开始，页大小仅接受 1–50。无效页码、页大小或 offset 溢出返回 `400`；合法的空页返回 `200`、空 `libraries` 和真实 `totalLibraries`。数据库不可用时返回 `503`。

成功响应顶层包含 `page`、`pageSize`、`totalLibraries` 和 `libraries`。每个库包含 `libraryId`、`libraryName` 与按固定顺序排列的五个 `stages`：`INDEX`、`LOCAL_METADATA`、`PROBE`、`THUMBNAIL`、`AUTOMATIC_METADATA`。每个阶段包含 `planned`、`statusCounts`（`queued`、`running`、`completed`、`failed`、`cancelled`）和 `recentActivityAt`。时间为 Unix epoch 秒；无持久化活动时返回 `null`。阶段计数使用各自底层作业/批次/target 的持久化单位，不能跨阶段求和或换算为整体百分比/ETA。

聚合只返回当前页启用媒体库的阶段摘要；响应不包含媒体标题、文件路径、凭据、上游错误文本或 scan activity 的 `currentItem`。本接口独立于已有 `/api/v1/admin/task-activity`，不改变 Emby、ScanCompleted 或 Webhook DTO。

## LUX-538–543 入库后文件变化同步（2026-10-15）

入库后的文件变化以独立 `scan_job_file_changes` 队列持久化，按 root 与相对路径合并 ADD、CHANGE、REMOVE；事件不复用媒体项 metadata、媒体源 probe 或 thumbnail 状态。增量扫描、Manifest 全量扫描和持久 reconciliation 使用相同分类与 change kind。外挂字幕只更新对应外部轨道；`*-mediainfo.json` 只更新其 STRM 媒体源；NFO、图片和 danmaku XML 各自更新对应本地结果。视频文件 fingerprint 未变时保留内嵌轨道及技术信息；EDL 目前无消费者，作为 no-op 完成，不生成 metadata/thumbnail 任务。

自动化证据：`tests/scanning_jobs.rs` 87/87、`tests/storage.rs` 54/54、`tests/ready_version.rs` 2/2 通过，覆盖扫描发现、确认删除、局部结果同步、不探测未变化视频、队列 revision CAS、合并、稳定分页和运行项恢复。SQLite 与 PostgreSQL 0170 migrations 的结构合同测试通过；另有 PostgreSQL 队列 revision/恢复合同测试，但它标记为需要 disposable local PostgreSQL，本次没有运行，因为本机 PostgreSQL/OrbStack Docker daemon 不可用。最终全量 `cargo test --locked --all-targets` 的 lib target 为 855 passed、2 failed、23 ignored：未修改的 NFO actor-credit 时序用例与 HLS `Superseded` 竞争用例失败；NFO 隔离重跑通过，HLS 隔离运行结果有通过和失败两种。全量命令因此未运行后续 integration targets；上述相关 integration targets 已分别通过。不能据此记录完整 Rust gate 通过，也不代表部署后媒体库或 PostgreSQL runtime 已验证。

## LUX-382 已有 STRM 的 MediaTidy/StrmAssistant 兼容边界（2026-10-03）

Lux 不生成 `.strm`，只读取外部已有文件并把首个非空目标映射到 Emby 媒体源。现有
`org.lux.strm-media-info` 负责后台媒体探测和可选 `*-mediainfo.json` 写回；MediaTidy
负责 SHA1、FF 缓存、远程缓存和同步。Lux 不向 STRM 写入 SHA1，也不新增 MediaTidy 专用
缓存接口。

LUX-382 已实现 sidecar 写回只更新 Lux 管理的 `MediaSourceInfo` 和当前媒体流字段，
保留已有未知字段、章节和扩展字段；损坏 sidecar 不会被覆盖，新旁车包含兼容的空
`Chapters` 数组。自动化回归证明 STRM 内容不变、Emby 条目/媒体源/播放合同保持不变。
这只证明 Lux 侧兼容基线，不能宣称真实 MediaTidy 缓存命中；实际请求路径、payload 和
远程缓存命中仍需在取得授权的可控实例后记录。

## LUX-383 StrmAssistant 播放源旁车字段（2026-10-03）

`org.lux.strm-media-info` 把已有 STRM 目标的 Emby 播放源语义投影到新生成的
`MediaSourceInfo`，包括协议、远程标志和能力位。投影只使用已读取的 STRM 文本，不读取远程
媒体、不生成 SHA1，不写入内部 ID、原始路径或认证信息。已有旁车的这些字段只在缺失时补齐，
保留 StrmAssistant/MediaTidy 已经写入的值。

单独运行的 `strm_probe` 回归证明 URL 型目标生成 HTTP/远程语义，File 型目标生成 File/本地
语义，且既有字段、损坏文件保护和 STRM 字节不变。真实 MediaTidy 请求路径已在本机授权实例
和隔离假 Emby 上记录；假 Emby 未实现神医插件专用响应，因此没有宣称真实缓存命中。

## LUX-384 MediaTidy 神医探测路由（2026-10-04）

Lux 不在主程序中实现神医、SHA1、FF 缓存或远程缓存。`org.lux.strm-media-info` 通过
Plugin SDK 的 `embyRoutes` 注册精确的 `POST /Items/SyncMediaInfo`，宿主同时提供根路径和
`/emby` 前缀。宿主向插件声明 `media.info.import` 后，插件可以返回受限的
`mediaInfoImport` Bundle；Lux 会按 `itemId`、`mediaSourceId` 或 STRM 绝对路径定位已索引媒体源，
并在事务中写入格式、大小、时长、码率、媒体流和普通章节。插件未安装或被禁用时返回 404；
没有导入能力或 Bundle 校验失败时拒绝请求。路由请求只传递有界 body、脱敏后的非认证头和去除认证参数的
query，不把 Emby token、Authorization、Cookie 或完整 URL 交给插件。

自动化证据：`tests/plugin_protocol.rs` 38 项、`tests/plugins.rs` 9 项和
`tests/storage.rs` 45 项通过；协议测试覆盖双向能力声明、Bundle 大小/路径/字段校验和认证字段脱敏。
Lux-plugins 的 STRM 插件库测试 43 项、构建和直接 `emby.sync_media_info` RPC 也通过。
当前本地源码已实现 Bundle 导入；FNOS 镜像重新构建和 MediaTidy 真实恢复仍需部署后验证。
该兼容层不计算 SHA1、不读取远程视频、不实现 FF 缓存或远程缓存上传，这些仍由 MediaTidy 负责。

## Emby 用户列表与登录兼容（2026-09-29）

Lux 保持 Emby `UserDto.Name` 为账户显示名。`POST /Users/AuthenticateByName` 首先按规范登录用户名验证；若该用户名
不存在，则允许用与 `Users/Public.Name` 完全相同且唯一的显示名登录。规范用户名优先；若多个账户有相同显示名则拒绝该别名，
避免把凭据匹配到不确定的账户。登录会话的 `SessionInfo.UserName` 仍是显示名。

`tests/emby_auth.rs` 覆盖从用户列表读取 `Name` 并将其原样提交登录，显示名和登录名不同仍返回 200；两个用户显示名相同时
该别名返回 401。这个别名兼容不等于 AVdb 实际采用该用户名登录，AVdb 源码核查确认它使用用户 ID 登录。

AVdb `20260909-1521` 镜像的设置保存代码实际调用 `POST /Users/{userId}/Authenticate`，发送 JSON `{"Pw": ...}`，并在
请求头携带服务器 API Key。Lux 新增根路径和 `/emby` 前缀的同一端点，按路径中的用户 ID 验证密码并返回该用户的 Emby 登录响应。
`tests/emby_auth.rs::emby_user_id_authentication_matches_avdb_request` 覆盖 AVdb 的请求头/请求体形状、两种路径及错误密码拒绝。Docker
端到端验证使用 AVdb 镜像 `20260909-1521` 的实际设置页，用户和媒体库读取成功，旧 Lux 端点保存时显示密码验证失败；启用新端点后
同一设置流程保存成功，页面显示 Emby API 连接正常和用户已登录。测试 Lux 为 `0.5.5`；未使用生产服务器或数据。

## Lux API 用户令牌与首页（2026-09-15）

Lux 自有 API 的媒体、搜索、首页、图片、播放和用户状态接口接受用户级 Emby AccessToken。客户端可发送
`X-Lux-Token`，也可兼容发送同一令牌的 `X-Emby-Token`、`X-MediaBrowser-Token` 或
`Authorization: Bearer`。`GET /api/v1/home` 返回继续观看、推荐、可见媒体库和每库最新资源，并继续执行
当前用户的媒体库 ACL；Web Cookie 和 LUX-182 共享管理员 API Key 的边界保持不变。
LUX-182 共享管理员 API Key 作为独立服务器主体授权，具有服务器级媒体库访问权，不绑定到某个 Emby 用户；Emby 路由中的 `UserId` 仅作为明确且经过验证的目标用户上下文，不能改变审计 actor。服务器级会话列表和会话停止操作按共享服务器主体权限执行；需要当前登录用户身份或未指定目标用户的个人播放进度接口，继续要求 Web session 或用户级 Emby AccessToken。
Lux Web 首页已改为独立读取轮播、继续观看、媒体库和每库最新资源；`/api/v1/home` 仍保留原完整响应。新
`/api/v1/home/carousel`、`/api/v1/continue-watching` 和 `/api/v1/libraries/{libraryId}/latest` 接口复用
相同用户认证与媒体库 ACL。sessionStorage 仅缓存轮播推荐，home SSE 失效事件会刷新轮播和可见区块，包含刮削后的新图片标签。

自动化覆盖已加入 `tests/lux_api_auth.rs`，覆盖无凭证 401、`X-Lux-Token`、`X-Emby-Token` 和 Bearer
调用 `/api/v1/home`/媒体库接口；本轮 `cargo test --locked --all-targets` 为 443 passed、4 ignored、0
failed，`cargo fmt --all -- --check` 与 `git diff --check` 也通过。该证据只证明 Lux 服务端协议，不代表
VidHub、SenPlayer、Infuse 或其他第三方客户端已经完成真实客户端兼容性验证。

## Emby Resume 同剧单集聚合

`GET /Users/{userId}/Items/Resume`（包括 `/emby` 前缀）对同一剧只返回一条符合继续观看条件的单集：先按季号、再按集号取最大值；季集号相同时按最近播放时间决胜。电影仍逐条返回。若最近播放的单集已看，且没有更靠后的合格未完成进度，Resume 会返回其后的第一集未看且可播放单集，`UserData.PlaybackPositionTicks` 为 `0`、`Played` 为 `false`。`TotalRecordCount` 和分页都在同剧单集收敛后计算。

`tests/resume_favorites.rs` 覆盖根路径和 `/emby` 路径的协议响应，包括零进度下一集；自动化结果证明服务端合同，不替代 SenPlayer、VidHub、Infuse 或其他客户端部署环境的 UI 实测。

## LUX-234 URL 型 `.strm` 容器名兼容（2026-09-22）

ffprobe 对 Matroska 媒体可能返回内部容器名 `matroska,webm`；Emby 兼容 DTO 不直接暴露这个复合值，
而是使用 `mkv`，并生成 `/Videos/{itemId}/stream.mkv` 形式的直放入口。Lux 保留数据库中的原始探测值，
仅在 Emby 输出边界将 `matroska,webm` 规范化为 `mkv`，同时应用于媒体源 `Container` 和播放 URL 后缀。
这样需要依据容器后缀选择播放分支的外部 Emby 代理不会把该媒体降级为无后缀 `/stream` 请求。

`src/api/legacy.rs` 的 Emby 媒体源回归测试覆盖该字段与 URL 形状；这证明 Lux 服务端兼容合同，仍需在
FNOS 部署新镜像后用 FileBar 的普通用户 115 秒传场景验证实际播放和后续 302。

## LUX-247 Emby 局域网发现（2026-09-09）

Lux 服务端监听 UDP `7359`，对大小写不敏感的 `who is EmbyServer?` UTF-8/UTF-16LE 请求返回 Emby 兼容的
`Address`、`Id`、`Name` JSON。`LUX_DISCOVERY_ADVERTISE_URL` 可为 Docker、反向代理和多网卡部署指定客户端可达的
HTTP(S) 基地址；未设置时服务端按请求来源选择本机接口和 HTTP 端口。协议、地址校验、无关包过滤和关闭生命周期已有
`tests/discovery.rs` 与 `discovery` 模块单测覆盖。该记录只证明 Lux 服务端协议，不宣称第三方客户端已完成真实
局域网发现；Docker 多网卡/广播验证和客户端以 `Id` 去重、并行探测两个地址的行为待客户端实机验证。

## LUX-254 Emby 客户端服务端转码（2026-09-15）

Lux 现已把本地媒体的服务端 HLS 能力接入 Emby `PlaybackInfo` POST：当客户端明确发送
`EnableTranscoding=true` 且 `EnableDirectPlay` 未设置或为 `false` 时，服务端按 `EnableDirectStream`、
`AllowVideoStreamCopy` 和 `AllowAudioStreamCopy` 选择最低成本的 Remux、音频转码、硬件转码或软件转码。
上述播放开关兼容放在 POST URL 查询参数中，`DeviceProfile` 可放在 JSON body；这是部分第三方客户端的实际请求形式。
兼容 Emby 标准 `DeviceProfile` 时，Lux 会用 `DirectPlayProfiles` 匹配媒体源的容器/音视频编码；当源媒体信息已知且
确认直放 profile 不匹配，或 `MaxStreamingBitrate`（顶层或 `DeviceProfile` 内）低于已知源码率，且客户端允许转码并存在
HLS `TranscodingProfiles` 时，才选择服务端转码。容器/codec/码率信息缺失或仍待探测时按“未知”处理，不会仅因元数据不足而
触发转码；顶层布尔值全部省略时也按此规则协商，并按 Emby 约定将省略的开关视为启用。存在 HLS 转码 profile 的本地 source 会公开 `SupportsTranscoding=true`；实际返回
`TranscodingUrl` 时同时将 `SupportsDirectPlay` 和 `SupportsDirectStream` 置为 `false`，避免客户端选择直放 URL。
HLS profile 限定视频或音频 codec 时，Lux 只复制兼容的流，否则升级到视频或音频转码档位。
服务端返回带短期 HMAC 票据的 `TranscodingUrl`。POST 查询参数 `forceTranscode=true` 可覆盖 `EnableDirectPlay=true`；GET
不因该参数创建转码会话。HLS 清单通过标准 `master.m3u8` 入口返回，fMP4 的 init/m4s 或 MPEG-TS 的 ts 片段使用同一转码会话的
签名 URL；转码 URL 同时带有 Emby 客户端通常依赖的 `DeviceId`、输出 codec、码率、轨道索引和会话容器分片参数，实际
转码 offer 将 `DirectStreamUrl` 与 `TranscodingUrl` 指向同一个签名 HLS 清单，同时保持不可直放能力位；Emby 播放回调会刷新会话，`Stopped`
会回收 FFmpeg 和临时目录。为避免播放器把动态 HLS 清单当前已生成的片段长度当作完整片长，`PlaybackInfo` 响应顶层和每个
`MediaSources[]` 都返回完整的 `RunTimeTicks`，优先使用选中 source 时长并回退到条目时长；Emby HLS 清单按完整时长立即返回从 `MEDIA-SEQUENCE:0` 开始的 VOD 时间轴、完整分片列表和 `ENDLIST`。`PlaybackInfo` 和已知总时长的 master 清单只登记并保留会话，不占用 FFmpeg 并发名额，也不替换同一 source 正在播放的旧会话；首个 init 或媒体分片请求才替换旧会话、取得名额并启动 generation 0，首个媒体分片可直接决定起点，避免先启动第 `0` 段再被 Harbor 的中段请求立即取消。总时长未知而无法合成完整清单时，物理 `index.m3u8` 请求本身作为首个资源启动 FFmpeg。若 init 先到，合法范围内的 `StartTimeTicks` 只作为首选起点；已知总时长下等于或超过总时长的提示会被忽略。Emby HLS 不把中段物理分片映射为逻辑第 `0` 段；缺失且远离当前输出窗口的分片会按逻辑编号对应的媒体位置重启 FFmpeg。视频转码档位使用四秒关键帧节奏，复制视频流时实际边界仍可落在源关键帧；`-copyts -avoid_negative_ts disabled` 的合同是保留源时间线并避免每次重启从零计时，不承诺任意源文件的绝对 PTS 必然等于 `分片号 × 4 秒`。后续重启使用独立的内部 generation 清单和 init 文件；init 与媒体分片并发请求会跟随当前 generation，旧的并发媒体分片请求不会反向覆盖更新的 seek。重启前重新检查磁盘水位和会话配额，重启失败会终止会话并释放转码名额。客户端省略 `StartTimeTicks` 时，Lux 仍会把未标记为已播放的保存进度作为转码 URL 兼容提示，客户端显式发送的有效值（包括 `0`）优先；实际媒体内容由客户端请求的逻辑分片决定。Lux 自有签名参数仍保留，长期 API token 不写入转码 URL。

用户的转码策略会与 Emby 客户端和服务端能力共同决定本次可用的 HLS 档位：Remux 受 `allow_remux` 控制，音频转码受 `allow_audio_transcode` 控制；当前硬件/软件视频转码输出也会转码音频，因此需要同时允许 `allow_video_transcode` 和 `allow_audio_transcode`。当 POST `PlaybackInfo` 明确需要服务端 HLS、但没有任何策略允许且服务器可用的档位时，返回 `403 Forbidden`，不创建 HLS 会话。仅被动能力协商仍不创建会话；`SupportsTranscoding` 表示客户端与服务端的能力，不代表该用户已获准每种转码档位，具体播放请求仍执行策略检查。每次签名 HLS manifest、初始化文件或分片请求（包含 HEAD）都会复核当前策略；撤销当前会话所需权限时，本次请求返回 403 并停止会话、释放播放准入及清理临时目录。后续重用同一票据返回 `410 Gone`。Web 签名 HLS 资源遵守相同的逐次策略复核。策略变化不会改变直放的转码权限边界；`.strm` 仍只走外部直放/交接，不增加 HLS 或媒体字节代理。

`tests/playback.rs` 已覆盖 Direct Play 优先、本地转码 PlaybackInfo 协商、保存进度对应的第 `1230` 段作为首个请求、随后回到第 `0` 段，以及 manifest/init/segment 实际读取；播放模块测试另覆盖登记会话后不预启动或占用 FFmpeg、未消费的新 offer 不停止旧播放、首个中段请求直接启动 generation 0、init 与 seek 分片并发时跟随当前 generation、越界起点拒绝、真实后向 generation 重启、并发 seek 取代、重启配额和失败清理，
跨条目和篡改签名拒绝、播放回调刷新/停止清理，以及 URL/路径型 `.strm` 对外声明转码能力但不创建 HLS 会话。该自动化证据
只证明服务端协议和资源边界；截至本记录，尚未用 VidHub、SenPlayer、Infuse 或其他第三方 Emby 客户端在
部署实例上实测转码首帧、seek、暂停、停止和断线回收，不能据此宣称客户端已完成兼容。

## LUX-544 Emby 跨库合集版本播放（2026-10-15）

合集逻辑电影的 `PlaybackInfo` 以标准 `MediaSources[]` 返回当前用户可访问的原电影副本和版本。每个媒体源的 `ItemId`、直放/转码 URL、媒体流与字幕均指向该 source 所属的原电影；默认 source 使用用户已保存的副本/版本偏好，其后按默认版本和媒体库顺序排列。显式撤销媒体库权限后，合集 `PlaybackInfo` 不再提供该 source；已签名的原 source 播放 URL 也会在媒体入口重新执行 ACL/source 授权。

使用合集逻辑 `ItemId` 的播放回调按登录用户可见的原副本和 `MediaSourceId` 解析后，只更新原电影的播放会话和进度。缺少 source 时仅在原副本/已有会话能唯一定位时接受；多个可见副本无法唯一定位时返回 `400`。已有合集播放会话还绑定原电影、source 和设备，错配回调或撤权后的旧回调返回 `404`。

`tests/emby_global_collection_playback.rs` 验证了两份跨库原件的 DTO 和真实直放字节、外置字幕路由、显式 source 选择、单副本 source 缺省回调、歧义回调拒绝、不同设备并发会话、暂停/停止、source/device/会话错配拒绝及撤权后旧流和回调拒绝。Rust 自动化结果只证明服务端合同。该记录未进行 VidHub、SenPlayer 或 Infuse 的合集真实 UI/source 切换测试，不能据此声明这些客户端能浏览合集、选择版本或回写对应原电影进度；这些实机结果留待 LUX-545 阶段门逐项记录。

## LUX-545 合集阶段门（2026-10-15）

本机为 macOS `arm64`（`uname -m`）；所有 Cargo 构建和测试均将 `CARGO_TARGET_DIR` 指向项目共享目录 `/Volumes/Toshiba/mywork/Lux/target`。SQLite 存储目标从空库和已有 schema 迁移的检查通过（`cargo test --locked --test storage`：56 passed）；合集逻辑、NFO 修复及 Emby 播放测试包含在全量 Rust 门禁中。最终代码的 `cargo build --locked --target aarch64-apple-darwin`、`cargo fmt --all -- --check`、`cargo clippy --locked --target aarch64-apple-darwin --all-targets --all-features -- -D warnings` 和 `git diff --check` 通过。

PostgreSQL 16 运行时补测：使用临时 PostgreSQL 16 实例运行 `cargo test --locked --target aarch64-apple-darwin --test postgres_database -- --include-ignored`，16 passed、0 failed。空库启动测试实际应用全部迁移到 v173，并断言六张合集表、无根路径系统合集库和 `media_items.nfo_collection_reference_key` 列存在。该结果验证 PostgreSQL 16 的迁移和 schema，不代表生产数据库实例或其他 PostgreSQL 版本。

Rust 全量门禁通过：设置 `RUST_TEST_THREADS=4` 后运行 `cargo test --locked --target aarch64-apple-darwin --all-targets`，库测试为 872 passed、22 ignored、0 failed，所有可运行的 integration targets 均通过。为让 shutdown 子进程不与本机常驻 Lux 的 UDP 7359 发现端口冲突，该测试使用临时发现端口；插件查询计数测试使用不启动周期 worker 的测试构造器，避免无关查询污染计数。该全量运行按设计忽略 PostgreSQL 专用用例；上述 PostgreSQL 16 补测单独提供了数据库运行时证据。

Web 检查通过：冻结依赖安装、Web 测试（Node 139/139，Vitest 600/600，77 个文件）和生产构建均通过。Playwright 浏览器流程打开 `/libraries` 的“合集”，进入“飞驰人生”，选择 4K 来源，随后链接包含 `collectionId`/`sourceId`，并发出来源偏好写入请求；浏览器控制台 0 errors、0 warnings。该流程的 API 路由使用 mock，因此只作为真实浏览器 UI 流程证据；服务端接口由 Rust 集成测试覆盖。

| 客户端 | 合集浏览 | 来源选择 | 进度回写 | 结果 |
|---|---|---|---|---|
| VidHub | 未实测 | 未实测 | 未实测 | VidHub 2.1.8 已安装并启动；CUA 绑定原生窗口返回 `cgWindowNotFound` |
| SenPlayer | 未实测 | 未实测 | 未实测 | SenPlayer 6.0.6 已安装并启动；CUA 绑定原生窗口返回 `cgWindowNotFound` |
| Infuse | 未实测 | 未实测 | 未实测 | Infuse 8.5.1 已安装并启动；CUA 绑定原生窗口返回 `cgWindowNotFound` |

阶段风险：VidHub、SenPlayer、Infuse 的合集 UI、跨库来源选择和原电影进度回写仍缺少实机证据。PostgreSQL 迁移已在临时 PostgreSQL 16 实例验证，但没有生产实例或其他 PostgreSQL 版本的证据。LUX-545 阶段门未完成，停在项目所有者确认点。

2026-10-15 续查：三款客户端均可在本机启动，系统窗口枚举也能找到各自窗口，但 CUA 对三个应用的原生窗口绑定均返回 `-10005 cgWindowNotFound`，因此无法可靠完成客户端交互。隔离浏览器访问本机 `127.0.0.1:8097` 只显示登录页，`127.0.0.1:5173` 当前没有监听；未使用已有个人浏览器登录态，也未对现有本地数据库写入测试用户或媒体。客户端兼容性验收仍未完成。

2026-09-20 播放状态兼容：Emby `GET /Sessions` 和 Lux 管理仪表盘现在根据活动 HLS 会话报告
`DirectStream` 或 `Transcode`，不再把服务端转码固定报告为 `DirectPlay`；可用时同时返回/展示 HLS 容器、视频/音频输出 codec
及目标码率。该状态信息来自 Lux 的实际播放会话和 FFmpeg 输出档位，不代表 Harbor 等第三方客户端已完成部署环境实测。

2026-09-22 Emby 会话元数据兼容：`GET /Sessions` 现在为每个会话返回对应用户的 `UserName`，并统一从 catalog
补齐 `NowPlayingItem.Name` 及可用的剧集/集数字段，包括已经保存有效时长的直播放会话。管理员令牌查询多个用户的会话时按
`UserId` 映射用户名，不会把所有会话显示成管理员。`tests/sessions.rs` 已覆盖 Emby 播放会话和独立直播放会话的用户名、标题及停止后移除；
该自动化证据不替代 FNOS 部署后的 nextEmby 轮询和真实客户端停止事件复测。

同日会话数值兼容：`TranscodingInfo` 的码率字段在直播放、未知探针结果和服务端 HLS 会话中统一返回非空整数，未知值为 `0`；
这样依赖数值比较的第三方会话卡片不会因 `None > 0` 失败。空的 codec/container 也返回空字符串，不影响 `PlayMethod` 和真实转码码率。

同日会话条目兼容：`NowPlayingItem.ProductionYear` 对所有 `/Sessions` 会话都返回数值；条目没有年份元数据时使用 `0`，避免 nextEmby 等会话卡片把缺失年份当作 `null` 后进行数值比较。

同日会话条目完整性兼容：`NowPlayingItem` 现在补齐已有 catalog 中的简介、原标题、层级 ID、季名称、图片标签和 ProviderIds；缺失的文本、对象和数组使用稳定的空值形状。会话顶层的 `LastActivityDate` 使用 UTC RFC3339 字符串，减少依赖 Emby 日期字段解析的客户端把 Unix 整数误当作无效日期。

同日播放停止兼容：Emby `Sessions/Playing/Stopped` 回调缺少 `PlaySessionId` 时，Lux 会按认证用户、条目和媒体源匹配近期活动会话；
回调带有可信 `DeviceId` 时还会按设备过滤，缺少设备 ID 或设备值为 `unknown` 时仅在候选唯一的情况下停止，并将该会话标记为 `STOPPED`。
因此依赖轮询 `GET /Sessions` 的 nextEmby 能在这类客户端回调中移除虚拟会话卡片。若存在多个无法唯一判断的候选会话，Lux 不会误停其中一个，
仍依赖客户端补发 `PlaySessionId` 或活动会话自然过期。该自动化回归不替代 FNOS 部署后真实播放、停止回调和 nextEmby 卡片生命周期复测。

2026-09-20 容器兼容修复：Emby HLS 会话现在默认使用 MPEG-TS，`TranscodingContainer=ts`、
`TranscodingMimeType=video/mp2t`，清单直接列出 `.ts` 分片且不生成 `EXT-X-MAP`；只有客户端明确声明
`mp4`/`fmp4` 时才使用 `TranscodingContainer=mp4` 的 fMP4/CMAF 和对应 init 分片。master、逻辑分片和
资源签名都绑定同一个会话容器，TS 与 fMP4 不可混用。服务端回归已覆盖无容器默认 TS、显式 mp4 fMP4、
中段启动/回到开头、分片 Content-Type 和容器篡改拒绝；这仍不替代 FNOS 部署后的 Harbor 真机首帧、seek、
音画和进度验证。

## LUX-144 TMDb 语言组与详情回退（2026-09-08）

TMDb 语言配置由外置 `Lux-plugins` 的 `org.lux.tmdb` 提供 73 个 canonical 语言组；`zh-CN`/`zh-SG`、
`zh-TW`/`zh-HK` 以及英语等地区变体不再作为重复选项暴露。宿主和插件都会把旧配置归一化为语言组，默认回退组为
`zh-TW`，并自动移除与首选组重复的回退项。

详情请求只携带一个首选 `language`，同时 append `translations`；回退开启时插件在本地按精确 locale、同语言组和配置顺序
逐字段补空，关闭时不读取翻译回退。搜索仍只使用单个首选 locale，图片使用 `include_image_language` 并保留英文/无语言兜底，
因此不会因为地区变体数量产生并发请求扇出。

验证证据：Lux 主仓库 `cargo test --locked --test plugins`、`plugin_update_tests` 和 Web `plugin-library.test.ts` 通过；
外置插件的 settings、TMDb client、插件 metadata 单元测试及发布 manifest 测试通过。该记录证明请求/配置行为，不替代 TMDb
真实账号数据覆盖率或第三方客户端 UI 兼容性实测。

## LUX-249 TMDb 原语言模式（2026-09-09）

TMDb 插件的 `originalLanguageEnabled` 默认关闭。启用后，电影/剧集标题优先使用 TMDb 原标题，其他文字字段从同一详情
响应的 `translations` 中选择原语言，图片按原语言、无语言、英语优先；缺少原语言翻译时回退当前首选语言。详情已携带的
`images` 不重复请求，独立图片候选最多一次上游请求；季/集在插件冷缓存时最多补一次父剧详情来获得原语言。该记录只证明
插件配置和请求策略，不宣称所有 TMDb 资源都提供完整的原语言翻译或图片覆盖。

## Emby 媒体删除兼容合同

Emby 兼容层提供 `DELETE /Items/{itemId}`。拥有服务器管理权限的 Emby token/API key 可删除媒体源；
`MediaSourceId` 用于选择版本，省略时沿用 Lux 管理删除服务的整条目语义，成功返回 `204`。普通用户
返回 `403`，未知条目或媒体源返回 `404`。媒体详情 DTO 的 `CanDelete` 与该服务器管理权限保持一致，
不会再固定返回 `false`。删除会清理同目录同 basename 的 NFO、字幕和弹幕 XML，以及 `.strm` 的
`-mediainfo.json` 旁车；即使媒体文件已被外部删除，仍会在根路径校验通过后清理这些旁车。这只是协议回归证据，
尚未据此宣称任一目标客户端的真实删除 UI 已实测。

## Emby 增量同步状态兼容合同

Lux 兼容 `GET /ScheduledTasks` 和 `/emby/ScheduledTasks`，返回标准的 `RefreshLibrary` 任务项（LUX-916 由 `RefreshMediaLibrary` 更名，原因见上）。
排队或运行中的非 `INCREMENTAL_SCAN` 任务报告为 `Running`，没有全库扫描任务时报告为 `Idle`；增量扫描本身不会
阻塞该全库状态判断。该接口只提供状态观察，不会因为查询而启动扫描。

自动化回归覆盖 `/emby/ScheduledTasks` 的管理员 API Key 调用、`RefreshLibrary` 任务形状和排队全库扫描的
`Running` 状态；这证明 Lux 服务端协议，不代表 Nextfind 已在 FNOS 部署实例上重新验证。

## Qmby 使用的 Emby 接口补齐（2026-09-23）

针对 Qmby 的请求序列，Lux 兼容层补齐了以下行为；每条路径同时支持根路径和 `/emby` 前缀：

| 请求 | 成功行为 | 主要错误行为 |
|---|---|---|
| `POST /Library/Media/Updated` | 管理员 token/API key。按 `Updates[].Path`（Lux 视角的绝对路径）入队局部增量扫描，返回 `202`、`scope: "PATH"`。`UpdateType: "Modified"` 时，额外对该目录（路径是文件时取其父目录）精确重新索引 NFO 与图片，用于外部工具改写旁车文件而视频未变的场景，响应的 `localMetadataEntries` 为受影响的条目数；`Created` 等其他类型只入队扫描 | 普通用户 `403`；路径不属于任何媒体库 `404`；服务未就绪 `503` |
| `POST /Library/Refresh` | 管理员 token/API key 使用空 body 触发所有启用媒体库的异步全量校验，返回 `202` 和 `scope: "ALL"`、`jobs`；已有活动任务直接复用 | 普通用户 `403`；服务未就绪 `503` |
| `POST /Users/New?Name=...` | 允许空 body、无 `Content-Type`；从查询参数读取名称，返回创建用户 DTO `200`；原有 JSON/XML body 仍保留 | 缺少/非法名称 `400`；重复用户名 `409`；非管理员 `403` |
| `POST /Sessions/{sessionId}/Playing/Stop` | `sessionId` 使用 `GET /Sessions` 返回的 `Id`；会话所有者或管理员可停止，停止 HLS 资源并返回 `204`；已停止会话重复请求仍为 `204` | 未知或非本人会话 `404`；服务未就绪 `503` |

媒体条目 DTO 的 `DateCreated` 来自 `media_items.added_at`，`DateLastSaved` 和 `DateModified` 来自
`media_items.updated_at`；带 `Fields` 时仍遵循字段选择。数据库迁移 `0126_emby_item_timestamps` 为旧库补充
`updated_at` 和索引。SQLite 的 `ALTER TABLE ... ADD COLUMN` 不允许动态默认表达式，因此迁移使用常量哨兵值、
回填既有媒体行，并通过插入触发器为省略时间戳的新行设置当前 Unix 时间；元数据/NFO 写入、扫描恢复/移除、
层级修复及合集/版本关系更新会同步刷新该值。

自动化证据：`tests/emby_incremental_refresh.rs`、`tests/emby_auth.rs`、`tests/sessions.rs`、
`tests/catalog.rs`，以及存储层 `recommended_catalog_rows_use_rating_median_for_missing_ratings` 回归。
这些测试证明 Lux 服务端的请求路径、权限、状态码、响应字段和资源清理，不替代 Qmby 在 FNOS 部署实例上的完整
登录、首页、详情、播放、进度和停止请求序列复测。

## LUX-057 多版本重扫保持元数据身份

电影文件名的通用连字符后缀仍要求同目录存在唯一匹配的基础视频。重新扫描已入库版本时，
以基础视频当前关联的电影条目 ID 确定归属，包含其管理员合并后的主条目；NFO 或在线元数据
修改标题、年份不会使版本脱离原条目。稳定全量扫描保留媒体源 ID 和 READY 探测状态；
视频内容变化或目录重扫仍更新文件索引，已拆分的旧版本可在重扫时归回基础视频的条目。

自动化覆盖：`tests/scanned_metadata.rs::movie_variant_rescan_preserves_nfo_identity_and_filename_poster`
使用 `ABS-123.mp4`、`ABS-123-C.mp4`、本地 NFO 和 `ABS-123-poster.jpg`，
验证元数据改写后的连续全量扫描、文件变化、目录重扫和旧拆分修复；
`tests/scanner.rs::movie_full_scan_groups_generic_trailing_suffixes_with_sibling_bases`
覆盖通用多段后缀、不同扩展名、旧拆分修复和稳定重扫。验证环境为本机 ARM64/SQLite，
不代表已部署实例或第三方客户端验证。

验证记录（2026-10-10）：相关 `scanner`、`scanning_jobs`、`scanned_metadata` 和 `item_merge`
目标共 122 项通过；build、fmt、Clippy 全目标/全特性零警告、Web 561 项测试和构建、
5 项 Python 工具测试及 `git diff --check` 通过。`check-all.sh` 的库测试阶段出现两项失败：
NFO 人物关系故障注入断言和插件迁移查询计数；插件计数失败在修复前的 `21782159` 定向复现，
NFO 测试在该基线定向和整组运行通过。基线整组另出现弹幕查询计数失败。
后续完整集成运行受其他 Cargo 任务覆盖共享 target 二进制影响，出现新增回归缺失，不能作为本次完整门禁证据；
相关目标重新编译后复制测试二进制、确认包含新增回归再运行。完整 Rust 门禁未全绿。

## LUX-266 全量扫描 Manifest 存储兼容

新建全量扫描时，job、Manifest、root 状态和目录 frontier 同事务创建；扫描发现将文件/目录 stat 与 fingerprint 作为追加式 observation 持久化，目录 frontier 不再写入 `reconciliation_scan_entries`。Unix 扫描逐段从 root directory handle 打开路径组件并拒绝符号链接，再通过已打开目录 handle 枚举，避免目录在校验与打开之间被替换后越出 library root；发现 chunk 与收尾事务都检查取消标记，取消任务不能进入 `READY_TO_DIFF`。已发现的文件索引工作暂由旧表的 FILE 行承接，直到 LUX-267 将差异应用切换到 Manifest。此内部存储变化不改变 Lux、Webhook 或 Emby 公共合同。

SQLite 与 PostgreSQL 共用有界 `INSERT`/`SELECT`/`UNION ALL`/`ON CONFLICT` 写入，不依赖 COPY、临时表或 PostgreSQL 专属核心 SQL。LUX-266 阶段仅完成 SQLite runtime 与 PostgreSQL migration 结构检查；LUX-270 的 PostgreSQL runtime 结果和两后端语义验证见下节。

## LUX-270 全量扫描 Manifest 兼容合同

Migration 0135 新增 discovery format 3 的紧凑存在性 ledger；后续 additive migration 为 v3 正向索引记录 `last_seen_change_kind` 并增加可恢复的 postprocessing-target cursor/readiness。Format 1/2 及其活动执行器保持不变，现存任务按 ready 默认值跳过新 target 阶段；新任务显式启用 v3 target checkpoint。成功正向索引和稳定 unchanged path 都由 `filesystem_entries.last_seen_generation` 表示；v3 ledger 只保存 `(manifest_id, library_root_id, relative_path)` 且只用于未能安全推进 generation 的观察路径，例如准备不稳定或 CAS 冲突。root/目录身份 observation 仍保留在 `scan_manifest_entries`，ledger、generation 标记、正向索引、目录 frontier 和进度原子提交。SOURCE/ITEM targets 在索引完成事件与首页切换后，按每根路径游标分批物化；全局 ready barrier 与最后一个 root 的完成状态原子提交，所有 metadata/probe/thumbnail worker 等待该 barrier。重试保持已有 target 状态且从已提交游标继续。

SQLite 与 PostgreSQL 均使用同一套 Manifest 状态与安全合同：只对完整且身份未变化的 root 确认缺失；差异按 `library_root_id + relative_path` 与 `filesystem_entries` 比较；应用时按基线 ID/fingerprint 做 CAS；取消/失败保留已提交 checkpoint，新 Manifest 可从 checkpoint 重试。升级不会把旧 `reconciliation_scan_entries` 伪装成完整 Manifest，也不会在 migration 中扫描文件系统或回填全库；没有 Manifest 的旧活动全量任务安全取消，用户重试时创建新 Manifest。SQLite 与 PostgreSQL 集成测试覆盖 root 替换保护、增量扫描竞争、delta 冲突、取消/恢复、旧 schema 升级以及完成状态。

Migration 0134 在 SQLite 与 PostgreSQL 同步删除 `idx_scan_manifest_entries_path`：其列序与 `scan_manifest_entries` 主键完全一致，主键索引继续覆盖 root/path/最新 observation 查询。SQLite `EXPLAIN QUERY PLAN` 回归确认查询仍使用主键索引；PostgreSQL migration 文本与 SQLite 一致。Migration 0135 增加紧凑 v3 presence ledger；Migration 0136 追加 target change kind、每根路径阶段/cursor 和全局 ready barrier。当前 schema version 为 **136**。0136 将旧 Manifest 和 root 的 target 状态默认设为 ready/DONE；新建 format 3 Manifest 显式从未就绪开始，不重建旧表或回填用户数据。

完成时序对两后端相同，且不改变 API、Webhook DTO 或 Emby 合同：扫描期间首页继续读取旧快照；Manifest 索引与缺失确认提交后，任务进入 `status=COMPLETED, scan_phase=POSTPROCESSING`，刷新首页快照并发布一次 `home`，同时按既有时点发出 `ScanCompleted` webhook 和 `JOB_COMPLETED` INFO 运行事件。新 v3 Manifest 随后在后台分批物化 SOURCE/ITEM targets；所有 root cursor 完成的 ready barrier 提交后才启动 NFO、probe、封面和缩略图 worker，全部完成后阶段转为 `IDLE`。format 1/2 活动任务保留原执行器和已创建的 targets。target 物化/处理失败不撤销索引或重发索引完成事件，可从持久游标与未完成 target 状态恢复。INFO 运行事件按现有策略不写入 `scan_job_events` 表；PostgreSQL 根路径/CAS/取消恢复/旧版本升级由 `tests/postgres_database.rs` 覆盖。

验证：0136 完成后 `cargo test --locked --test postgres_database -- --ignored --nocapture --test-threads=1`（8/8），包括 PostgreSQL format 3 根目录恢复、checkpoint 重试和升级扫描；SQLite `scanning_jobs` 69/69、`scanner` 16/16、`storage` 28/28。`cargo test --locked --test webhooks --test catalog` 为 8/8。首页时序用例在 SQLite 与 PostgreSQL 各通过 1/1；阶段门 `cargo build --locked`、`cargo fmt --all -- --check`、`cargo clippy --locked --all-targets --all-features -- -D warnings`、`cargo test --locked --all-targets` 均通过，机器 `uname -m=arm64`、Rust 1.97.1。两后端 60,000 文件 release 指标见 [`docs/PERFORMANCE.md`](PERFORMANCE.md)。PostgreSQL 测试使用本机 ARM64 临时容器和专用空库，不代表生产 NAS/远程磁盘性能。

## LUX-561 Manifest 删除候选兼容

Manifest 删除候选仍只针对 COMPLETE 且身份复核通过的 root；每页保留 generation/最新 observation、seen-path、已存在 delta、目录直接子项/uncovered 判断和原有基线 ID/fingerprint CAS。固定 root 的 path cursor 仅存在于单次执行内；取消、数据库失败或重启仍从头枚举，并依靠已提交的 delta 幂等跳过。完成检查改为存在性判断，报表和应用使用的精确计数没有改变。该优化无 schema migration，不改变 Lux API、Webhook、Emby 或 Manifest 持久格式。

SQLite 语义验证：storage 候选集合回归和 `tests/scanning_jobs.rs` 88/88 通过，覆盖格式分支、目录边界、跨 root 同名路径、特殊路径、uncovered、取消恢复、root 替换与 CAS。SQLx SQLite 3.51.3 计划复用现有 `(library_root_id, relative_path)` 唯一索引范围；性能样本见 [`docs/PERFORMANCE.md`](PERFORMANCE.md)。本次没有 PostgreSQL runtime、FNOS/NAS 或 x86 验证；不得将 SQLite 结果外推。

## LUX-288 渐进扫描与在线补缺兼容边界（规格）

新建扫描 workflow 3 的目标行为是：已提交的正向索引按批次向 Lux Web 目录/首页可见；本地 NFO/图片读取由独立有界 worker 早于全库遍历结束启动；本地检查确认的缺失才进入独立 FILL_MISSING 作业。`ScanCompleted` 与 `JOB_COMPLETED` 仍表示索引完成，不等待在线补缺；Emby 路由、DTO、图片标签与授权合同不变。删除仍要求根路径完整、二次文件状态确认和基线 CAS。

运行复核（2026-10-10）：冻结 `32c158ec` 的本机 SQLite 故障/竞态回归通过：scanned_metadata 22/22、scanned_series_metadata 3/3、scanning_jobs 81/81；专门断言空 provider 后 `COMPLETED/LOW_CONFIDENCE`、retry=0、retry_after=NULL。1k 自动补缺在 SQLite/PostgreSQL 16.15 各真实处理 10 jobs/1000 items，provider 被阻塞时 scan/local 均完成；每 job 最多 100 项。此前零候选 REIDENTIFY 阻止备用 provider 接管的回归已在 `0f6d8a9c` 修复。

**阶段 23 仍开放。** 10k SQLite online fixture 达到容量 32 dispatcher 后反向阻塞本地 worker，600 秒等待失败；10k PG 未运行。LUX-424 背压条款与 LUX-303 不阻塞本地 worker 的合同冲突，等待所有者选择后再修订调度/存储边界。性能记录有逐请求公平计时，但两组 SQLite poster 尚不足三轮，基线/候选默认并发分别 16/2，相同配置最终复测未完成；不能认定回退或达标。详见 [阶段 23 复核](STAGE-23-GATE-REVIEW-2026-10-09.md) 与 [性能记录](PERFORMANCE.md)。

另一个会话已将冻结提交链集成到 `test=0980dd36` 并增加后续修改。基于该 revision 的 `18b88888` 的组件回归验证 mock 空首页收到 home 通知后出现电影标题和 poster URL；Web 冻结安装、Node134、Vitest570、build 通过。该测试未建模 scan lifecycle、未请求/解码 poster，不是浏览器/真实扫描端到端验证，`32c158ec` 的 Rust/性能门不覆盖新的 test。既有 workflow 1/2 保留原合同；上述结果不证明 FNOS/NAS、部署或第三方客户端行为。

最终远端刷新又观察到 `origin/test=b4635ee3`（PR #43 PostgreSQL movie merge 修复）；该后续 revision 的 Rust/性能验收也未由本轮记录覆盖。

## 目标矩阵

| 客户端 | 版本 | 平台/设备 | 添加服务器 | 登录 | 浏览/详情 | 播放 | 进度/收藏 | 字幕/多版本 | 证据/备注 |
|---|---|---|---|---|---|---|---|---|---|
| Infuse | 未测试 | 未测试 | 未测试 | 未测试 | 未测试 | 未测试 | 未测试 | 未测试 | 待 LUX-025 |
| VidHub | 2.1.8 | macOS arm64 | 通过 | 通过 | 媒体库浏览、条目详情通过 | 通过 | 通过 | 未测试 | 2026-08-05 本机 ARM64 真实 UI 播放本地 MKV，Playing/Progress/Stopped 回传和 Resume 读回通过；收藏/已观看状态另有 2026-08-03 证据 |
| SenPlayer | 6.0.6 | macOS arm64 | 通过 | 通过 | 首页、电影列表通过 | 通过 | 未测试 | 未测试 | 2026-08-07 本机 ARM64 真实 UI 播放 `.strm` 电影通过；服务端兼容客户端生成的小写 `/emby/videos` 和路径内编码查询参数，并对远程源返回 307 直连重定向 |
| Harbor | 1.4.6 | macOS arm64 | 通过 | 通过 | 媒体库浏览、条目列表通过 | 未测试 | 未测试 | 未测试 | 2026-08-09 本机 Harbor 连接本机 Lux 后，媒体库详情请求 `/Users/:userId/Items/:libraryId` 从 404 修复为 200，并进入电影库显示条目 |
| Yamby | 2.0.5.5 | Android 17，23127PN0CC，arm64-v8a；宿主 macOS arm64 | 未单独验证（已有连接） | 未单独验证（已有会话） | 通过 | 通过 | 进度/继续播放/收藏通过 | 轨道枚举通过；字幕渲染和多版本未测 | 2026-08-28 adb/scrcpy 真机实测《飞驰人生》；详情显示 1080p H264、DTS-HD MA 5.1 和 PGSSUB，播放器实际出画面并读回进度 |
| CapyPlayer | 1.1.3 | Android 17，23127PN0CC，arm64-v8a；宿主 macOS arm64 | 通过（隔离测试服务器） | 通过 | 媒体库、条目详情通过 | 通过 | 进度通过；收藏/已观看另有实测 | 未测试 | 2026-08-28 使用独立临时媒体 `CapyPlayer Blue Compatibility` 进入 Exo 播放器并出画面；12 秒媒体退出后进度回传为约 12.091 秒 |
| Hills | 1.8.0 | Android 17，23127PN0CC，arm64-v8a；宿主 macOS arm64 | 未单独验证（已有连接） | 未单独验证（已有会话） | 通过 | 通过；NextEmby `.strm` 代理场景需使用本次第三方播放器 token URL 兼容修复 | 未单独验证 | 未测试 | 2026-08-28 使用独立资源《7天》进入 Hills MPV 播放器并稳定出画面；2026-09-05 HAR 复现 Hills 丢失独立媒体请求鉴权导致 NextEmby `User: unknown`，Lux 已在 URL/路径型 `.strm` 签名播放 URL 写入 `api_key`；需部署后复测 |
| VidHub | 3.0.1 | Android 17，23127PN0CC，arm64-v8a；宿主 macOS arm64 | 通过（隔离测试服务器） | 通过 | 媒体库、条目详情通过 | 通过 | 进度/已观看通过；收藏另有实测 | 未测试 | 2026-08-28 使用独立临时媒体 `VidHub Green Compatibility` 进入 VideoPlayActivity；DirectPlay 会话播放完成，进度约 20 秒且 `Played=true` |
| 网易爆米花 | 2.12.5 | Android 17，23127PN0CC，arm64-v8a；宿主 macOS arm64 | 未单独验证（已有远程连接） | 未单独验证（已有会话） | 通过 | 通过（资源差异） | 进度通过；收藏未测试 | 未测试 | 2026-08-28 使用现有远程 Lux 服务器播放《黑色月光》第 1 集；画面稳定，进度由约 00:56 推进至 02:00，退出后详情页读回约 03:14，未出现网络错误提示。此前《风柜来的人》和另一资源曾出现网络提示，暂按资源相关风险记录 |
| Lux Web | Chrome 151 smoke | macOS arm64 | 通过 | 通过 | 基础浏览/详情/筛选/账户会话通过 | Direct、服务器 HLS、客户端 HEVC fallback 通过 | 进度/收藏接口与收藏浏览器 smoke 通过 | 多版本 source 切换、SRT 字幕、已登记 Bilibili XML 弹幕和可见性开关通过 | Chrome headless：普通用户无管理入口、Direct Range、HLS manifest/init/segment、HEVC Worker/WASM/MSE、390/768/1440 viewport、键盘/触摸 seek、覆盖层和会话清理通过；播放器联合 smoke 为 0 error / 0 warning、无外部请求；`scripts/browser-smoke.mjs`、`scripts/admin-smoke.mjs` 和 `scripts/player-danmaku-smoke.mjs` 已固化 |

## LUX-114 iOS 输入框聚焦缩放修复（2026-10-10）

- 原触屏规则使用零优先级的 `:where(...)`，被登录框的 `13px` 和管理页的局部字号覆盖。触屏文本输入框、文本域和原生选择框现以 `!important` 保证至少 `16px`，避免小字号触发 iOS 聚焦自动放大。
- 大字号输入框通过 `--lux-input-font-size` 保留字号；已有的大字号继承也保留。复选框、单选框、滑块、文件/颜色选择和输入按钮不应用字号下限。viewport 继续允许手动缩放。
- macOS arm64 Chromium 的 iPhone 15 触屏模拟中，登录框实际字号由 `13px` 变为 `16px`；聚焦后模拟 viewport scale 为 `1`，无横向溢出。加载真实样式的 24 个合成文本控件在 `320`、`393`、`844`、`768`、`1024px` 下均不小于 `16px`，包括横屏、文本域和原生选择框；人物标题保持大字号，滑块/复选框尺寸保持 `18px`。桌面 `1440px` 登录框保持 `13px`。
- 自动化证据为响应式样式回归、Web 全量测试和构建，以及 Playwright 的 computed-style/聚焦检查。Chromium 触屏模拟不能证明 iOS 软件键盘和 Safari 真机缩放行为；仍需部署后在真实 iPhone/iPad 上复测。

## Android 真机实测（2026-08-28）

本次使用 Android 17（SDK 37）、设备 `23127PN0CC`、`arm64-v8a`，通过 adb/scrcpy 操作，宿主机
`uname -m=arm64`；记录基准为工作树提交 `12bd91ac20e5`。播放测试使用同一设备上的不同媒体资源，避免
客户端之间因复用播放缓存或进度状态造成误判；临时测试服务、媒体和 adb reverse 映射在测试后已清理。

| 客户端 | 最终播放资源 | 现场结果 |
|---|---|---|
| Yamby 2.0.5.5 | 《飞驰人生》 | 已有 Lux 连接下进入详情和播放器，1080p H264 画面正常；继续播放位置从约 05:02 推进到 05:35，详情页保留继续播放状态；收藏开关可用，测试后恢复原状态 |
| CapyPlayer 1.1.3 | `CapyPlayer Blue Compatibility` | 添加隔离测试服务器并登录后进入 Exo 播放器，画面正常；退出后服务端读到约 12.091 秒播放位置 |
| Hills 1.8.0 | 《7天》 | 已有 Lux 连接下进入详情，由 Hills 内置 MPV 播放器出画面；本次未单独验收进度和收藏 |
| VidHub 3.0.1 | `VidHub Green Compatibility` | 添加隔离测试服务器并登录后进入播放页；服务端会话为 `DirectPlay`，播放约 20 秒完成，进度和 `Played=true` 均回传 |
| 网易爆米花 2.12.5 | 《黑色月光》第 1 集 | 使用已有远程 Lux 服务器直接播放；播放器稳定显示画面，时间从约 00:56 推进到 02:00，退出后详情页读回约 03:14；本次未出现网络错误提示 |

本次实测确认：Yamby、CapyPlayer、Hills、VidHub 和网易爆米花均能完成至少一条本地/远程 Lux 媒体的
基础播放链路。网易爆米花此前在《风柜来的人》和另一条资源上出现过“网络异常，请确保网络正常后重试”提示，
但画面仍曾推进；本次《黑色月光》第 1 集未复现，因此当前将其记录为资源相关风险，而不是整体播放不兼容。

Yamby、Hills 和网易爆米花在本次测试中沿用应用已有的 Lux 服务器配置，没有清除数据重新添加服务器；因此
矩阵中的添加服务器/登录字段仅表示已有连接状态，不等同于全新配置流程验收。字幕、多版本和特定编码的支持
仍需按客户端分别补充实测。以上结果来自本机 ARM64 宿主，不外推为 NAS/x86_64 性能或所有 Android 设备兼容性。

## Lux Web 4K 媒体能力探针

LUX-184 已加入独立探针页面 `/media-capability-probe.html`，用于记录真实媒体样本在原生 `video`、
MediaCapabilities 和 WebCodecs 下的能力。探针能力声明和 LUX-185 客户端 fallback 性能记录分开维护；
fallback 的 4K 实时能力不因探针返回 `supported` 而自动宣称。

2026-08-17 的本机探针记录：Playwright HeadlessChrome 151、macOS `arm64` 对 4K HEVC Main、HEVC Main10/HDR10
和 H.264 的 3840×2160 配置均报告原生 `probably`、MediaCapabilities `supported/smooth/powerEfficient` 和
WebCodecs `supported`。这只是浏览器能力声明，不是实际 4K 文件播放证据。

同次使用公开 Sintel 片段生成的临时 12 秒 HEVC MP4 做解码链路烟测，浏览器实际识别为 854×480，metadata、
播放位置和 5 秒播放均正常；该文件不是 4K 样本，不能用于 4K 性能结论。

## Lux Web LUX-185 客户端 fallback 实测

2026-08-17，提交 `1233ec95`（包含性能状态提交 `fa39190a`），Playwright HeadlessChrome 151.0.0.0，macOS
`arm64`（`uname -m=arm64`）。
样本均为临时、本地、无个人数据文件，完整 URL 不写入记录：

| 样本 | SHA-256 | 结果 | 性能与质量 |
|---|---|---|---|
| 3840×2160 HEVC Main 8-bit + AAC、MP4、8 秒、9.4 MiB | `cbfad82624c6578ea9ce5f2a0f5e229d0230745d7cfa84eb9b5d457b57920ce1` | Worker/WASM 解码、H.264 编码、视频/音频缓冲、播放、暂停、seek、destroy 通过 | Worker 累计处理 21,558.7 ms，媒体时长 8,000 ms，`speedX=0.371`，低于实时；播放 2 秒窗口 50 帧/0 丢帧，漂移约 30 ms；seek 到 4 秒后漂移约 36 ms |
| 3840×2160 HEVC Main10 10-bit HDR10、MP4、约 4.13 秒、21 MiB，无音频 | `88b238b05eca4de87548f5d2b022ddf1daa2e60d4f0218e65ae04db770d1d2da` | WASM 解码、H.264 编码、播放、seek、destroy 通过 | Worker 累计处理 18,929.3 ms，媒体时长 4,086 ms，`speedX=0.216`，低于实时；播放窗口 24 帧/0 丢帧；seek 通过。原始样本音轨为 DTS，测试文件主动去除音频，不代表 AAC 兼容 |

`43a7b8e6` 的流式增量复测确认：`setSource()` 在完整转码完成前即可返回。HEVC Main 在 4,537 ms 返回首段并在
17,665 ms 完成全片，HEVC Main10 在 9,606 ms 返回首段并在 18,577 ms 完成全片；两者首段均收到首帧，seek
误差为 0 ms，`requestVideoFrameCallback` 的 `presentedFrames` 序列没有 gap，Main + AAC 的播放末段音画差约
44 ms。HeadlessChrome 的 `getVideoPlaybackQuality().droppedVideoFrames` 在该测试中与 presented-frame 序列不一致，
因此以 presented-frame gap 作为丢帧判断，并保留该 API 差异作为测试注意事项。

`79035ba7` 另以真实 `PlayerPage` 集成路径复测 4K Main：在新鲜 HeadlessChrome 151 中模拟原生 HEVC 不可用，
浏览器实际选择客户端 fallback，首帧约 11,493 ms，页面显示 `speedX≈0.37` 的低于实时提示；播放和暂停分别
上报 `PLAYING`/`PAUSED` 进度，浏览器控制台无播放相关错误。4K 选择器使用与 `@hevcjs/core` 一致的 H.264
High@5.1 (`avc1.640033`) 探测，避免 4K 错误使用 High@4.0 (`avc1.640028`) 而被 WebCodecs 拒绝。

因此当前这台 ARM64/HeadlessChrome 设备可以完成 4K HEVC 客户端 fallback，但 4K Main 和 Main10 均未通过实时
转码性能门。播放器会显示“客户端解码速度低于实时”的降级提示，并建议使用原生客户端或降低清晰度；不能把
本次结果外推到其他浏览器、硬件或目标 x86_64 NAS。

记录探针结果时必须包含浏览器版本、平台/设备、Lux 提交、`uname -m`、样本校验值、metadata 结果、实际
播放时长、VideoFrame 数量、丢帧和音画同步观察。不得写入完整媒体 URL、令牌、Cookie 或用户数据。

## Lux Web LUX-198 网页播放实测（2026-08-26）

本次验证使用本地临时媒体和隔离容器；没有把密码、Cookie、签名 URL 或用户数据写入记录。宿主机
`uname -m=arm64`，因此以下 ARM 结果不外推为 NAS/x86_64 性能结论。

| 路径 | 结果 | 证据 |
|---|---|---|
| Direct | 通过 | 本地有效媒体的签名 Direct 请求支持 Range 并返回 206；篡改签名、停止会话后的旧 URL 均被拒绝 |
| 服务端 HLS | 通过 | 本地媒体在服务端取得 `index.m3u8`、`init.mp4` 和多个 `.m4s`；首个分片生成前无需等待整部媒体完成，seek/暂停可用 |
| 会话事件 | 通过 | `PLAYING`、`PAUSED`、`STOPPED` 上报可用；重复 `eventId` 返回 `duplicate`，旧 `sequence` 返回 `stale`，播放位置不倒退 |
| 生命周期 | 通过 | 页面关闭、自然结束、心跳超时和服务重启后的孤儿目录均完成 HLS 进程/临时目录回收 |
| `.strm` | 通过 | 不支持 Direct 时响应为 `tier=0`、`UNSUPPORTED`、`STRM_REQUIRES_DIRECT_PLAY`；未创建 HLS 目录或 FFmpeg 进程，Lux 不代理媒体字节 |
| 浏览器引擎 | 通过 | Direct 原生 video、HLS.js/MSE 和 Safari 原生 HLS 路径均有单测；真实浏览器验证了 manifest、init、segment、seek、暂停和停止 |

运行时使用官方 [jellyfin-ffmpeg `v7.1.4-3`](https://github.com/jellyfin/jellyfin-ffmpeg/releases/tag/v7.1.4-3)
正式版。ARM64 与 AMD64 runtime/application 镜像均按固定 SHA-256 构建；容器内 `ffmpeg`、`ffprobe` 来自
`/usr/lib/jellyfin-ffmpeg`，未安装普通 Debian `ffmpeg`。该记录只证明构建与版本选择，不代表 AMD64/NAS 的转码性能。

## LuxPlayer LUX-203 至 LUX-208 Web 播放器阶段验证（2026-08-27）

本阶段的 LuxPlayer 使用 Lux 自己的 Controller、Engine contract、React UI 和播放会话接口；运行时和业务代码
不依赖 `artplayer` 包。ArtPlayer 仅作为可追溯的 MIT 实现参考，来源状态见
`docs/THIRD-PARTY-NOTICES.md`。本机宿主 `uname -m=arm64`；以下浏览器验证不能外推为飞牛 NAS 的
x86_64 性能或真实 iOS/Android 设备兼容性。

| 浏览器/平台 | 媒体样本 | 已验证能力 | 结果与边界 |
|---|---|---|---|
| Playwright Chromium 152.0.7977.8，Android 16 / Pixel 10 mobile emulation，宿主 macOS arm64 | 无个人数据的公开短 H.264/AAC MP4 夹具；播放会话 API 为本地 mock | Lux 播放会话创建、原生 video Direct 加载、Media Session metadata/playback state、播放/暂停 UI、进度事件与 heartbeat | 通过；真实视频请求返回两个 `206` Range 响应，最终 console 为 0 error / 0 warning，所有 Lux mock API 均为 2xx/204。离开播放页后 Media Session 变为 `none` 并清空 metadata；action handler 的 play/pause/seek 参数由组件与页面测试覆盖。未以系统锁屏/耳机按键实测。 |
| 同上 | 同一短夹具 | 触摸 pointer seek、safe-area/dvh 布局、320×700 / 768×1024 / 1440×900 viewport | 通过；从 0 秒水平触摸 seek 到约 2.53 秒（媒体时长 5.055 秒），三个 viewport 均无横向溢出且控制栏存在。真实刘海设备、横竖屏切换和浏览器全屏的物理 safe-area 仍待真机复测。 |
| 同上 | 不支持播放计划 mock | 可诊断失败状态 | 通过；显示“浏览器不支持此媒体”及 Lux 恢复建议，不回显后端计划原因、签名 URL 或引擎异常详情。资源过期、引擎失败和服务端计划失败的分类由单元/组件测试覆盖。 |

本阶段没有以本次短夹具宣称 4K、HDR、HEVC、服务端 HLS 或客户端 fallback 的实时播放能力；这些结论继续以各自
LUX-184、LUX-185 与 LUX-198 的样本和记录为准。页面可见性恢复、方向变化和 Media Session 不可用降级已有
Web 组件测试；仍需在至少一台真实 iOS 和一台真实 Android 设备上验证系统媒体控件、safe-area 与横竖屏行为。

## LuxPlayer LUX-209 控制层视觉回归（2026-08-27）

LUX-209 以 ArtPlayer 首页默认控制层和弹幕演示页的可见布局为参考，重新实现 Lux 自有 React 控制层；没有加入
`artplayer` 依赖，也没有复制其代码、DOM、CSS、图标或演示资源。验证使用无个人数据的本地 API fixture、公开短 MP4
媒体夹具和 Codex 内置 Chromium（宿主 `uname -m=arm64`）；结论不外推为 NAS/x86_64 性能或真实 iOS/Android 设备兼容性。

| viewport / 平台 | 已验证能力 | 结果与边界 |
|---|---|---|
| 1440×900，macOS arm64 | 46px 透明底部控制层、4px 基础时间轴/6px hover 时间轴、底部渐变、中心播放、版本选择、设置、画中画与原生全屏入口 | 通过；暂停和设置状态均可见，所有控件拥有可访问名称。独立 Lux 播放路由默认已占满视觉 viewport，因此没有无效的重复“网页全屏”按钮。 |
| 768×1024、390×844，macOS arm64 | safe-area、动态 viewport、中心播放、窄屏控制栏 | 通过；播放器自身没有横向溢出。窄屏将右侧非核心控制保留在可横向滚动的控制组中，键盘焦点可将目标带入视图；真实刘海设备仍待复测。 |
| 1440×900，Chromium DevTools 网络观察 | 弹幕显示开关 | 通过；`aria-pressed` 从 `true` 切换为 `false`，观察窗口内 `Network.requestWillBeSent` 为 0，console 为 0 error / 0 warning。没有输入框、发送动作、弹幕加载/渲染或热力图。 |
| Web 组件回归 | 本地 PNG 截图 | 通过；模拟已就绪视频帧后创建 canvas PNG 下载并清理 object URL，文件名剔除路径分隔符。跨域媒体不能导出帧时仅显示通用失败状态，不回显播放 URL。 |

## LuxPlayer LUX-212 至 LUX-214 弹幕阶段验证（2026-08-27）

本次使用单独的临时 SQLite 配置、无个人数据的短 H.264/AAC MP4 和已登记的 Bilibili XML 旁车；没有把
密码、Cookie、签名 URL 或完整播放地址写入记录。宿主机 `uname -m=arm64`，浏览器为
Chrome/Chromium `151.0.7922.174`；结论不外推为飞牛 NAS/x86_64 性能、真实 iOS/Android 设备或所有浏览器。

样本 SHA-256：MP4 `0cd83d944a6ca7822b4a8306cecc60a36e859b041f6702c6a1ad9ead78924451`（1,128,375 bytes，
时长 5.055 秒），XML `34a00dfa18be71bceec4c723290ba5403dda0a99a0b9558ab1992eb69de9306e`（104 bytes）。解析/调度
上限为 16 MiB（客户端缓冲/解码预算，服务端仍可提供 50 MiB）、50,000 条（超出按均匀抽样并在播放器提示
“已截断”）、单条 200 字、时间 24 小时、字号 12-64px、同时渲染最多 80 条；支持滚动、顶部、底部三种模式，
文本以文本节点渲染。该阶段门当时实测的是 4 MiB / 5,000 条上限，2026-09 返工后调整为上述值，见下方
“2026-09 Web 弹幕解析/渲染返工”。

| 浏览器/viewport | 已验证能力 | 结果与边界 |
|---|---|---|
| Chrome 151，macOS arm64，390×844 | Direct 播放、弹幕元数据/raw 读取、Worker 解析、seek、顶部/滚动弹幕安全区、控制栏 | 通过；元数据和 raw 均为 200，媒体 Range 为 206；seek 从 0 秒到约 60% 位置成功。弹幕层位于标题栏下方和控制栏上方，390 viewport 无横向溢出。 |
| Chrome 151，macOS arm64，768×1024 与 1440×900 | 控制栏、版本选择、截图、设置、画中画、全屏和弹幕开关的可访问名称 | 通过；三个 viewport 均无横向溢出，默认按钮均存在。 |
| Chrome 151，macOS arm64，390×844 | 关闭/开启弹幕及会话内生命周期 | 通过；`aria-pressed` 在 `true/false` 间切换，关闭时 overlay 被销毁且不创建新请求；开启后只读取 `/api/v1/items/{itemId}/danmaku`、`/danmaku/raw` 和同源 Worker。未请求 Emby `/api/danmu/*`，无外部请求、输入框、发送按钮、热力图或实时推送。 |
| Web 单测与 Rust 全量测试 | 恶意 XML/有界解析、lane 调度、source 生命周期、ACL/raw 合同 | 通过；Web 343 tests、Rust 273 passed/1 ignored，fmt、clippy、build 均通过。 |

2026-08-31 补充回归：Web 解析器现在接受 Lux 下载链路和 Rust 校验器均支持的标准
`<?xml version="1.0" encoding="UTF-8"?>` 声明，同时继续拒绝畸形声明、DOCTYPE/ENTITY、嵌套根节点与超限输入。
Chromium 隔离 smoke 已实际加载声明形式的 XML、启动同源 module Worker 并渲染文本，console 为 0 error / 0 warning；
Web 104 个静态规则测试和 433 个 Vitest 测试通过，生产构建通过。

2026-08-31 真实弹幕回归：生产站点的认证播放 smoke 观察到同源弹幕元数据/raw 请求均为 200，raw
响应为 2,937,001 bytes 的合法 Bilibili XML，包含 30,271 条 `<d>`；当时部署的 Worker 使用 5,000 条上限，
因此解析结果为空、DOM 中没有弹幕元素。修复把 Web 解析条目上限提高到 50,000 条（超出按均匀抽样并在播放器
显示“已截断”）；2026-09 返工进一步把客户端字节上限从 4 MiB 调整为 16 MiB（服务端上限仍为 50 MiB，浏览器不再
整段缓冲/解码服务端允许的最大文件），单条 200 字、24 小时时间上限和最多同时渲染 80 条保持不变；本次记录
不包含账户、凭据、Cookie、签名 URL 或弹幕文本。

2026-09 Web 弹幕解析/渲染返工：解析、调度、渲染和数据加载拆为
`web/src/features/player/danmaku/parse.ts`（纯解析）、`schedule.ts`（按播放窗口增量分配轨道）、
`engine.ts`（`requestAnimationFrame` + `transform: translate3d` 渲染）、`load.ts` 与
`useDanmakuTrack.ts`；`PlayerDanmakuOverlay` 的既有 props 保持兼容。现行边界为客户端 16 MiB
（服务端仍允许 50 MiB）、50,000 条（超出按均匀抽样并提示“已截断”）、单条 200 字、24 小时时间上限、
字号 12-64px、同时最多渲染 80 条；响应字节以 Transferable 交给同源 Worker，在 Worker 内用 fatal
UTF-8 解码，无 Worker 环境保留主线程回退。该返工后的浏览器 smoke、低内存设备表现与性能数字待重测，
本记录不包含账户、凭据、Cookie、签名 URL 或弹幕文本。

## LuxPlayer LUX-215 字幕/弹幕联合阶段门（2026-08-27）

本次在 Lux `4a7c3193` 上使用隔离 SQLite 配置、固定本地夹具和 Chrome `151.0.7922.174`。宿主为
macOS `arm64`（`uname -m=arm64`）。浏览器运行未记录密码、Cookie、签名 URL、完整播放地址或用户数据。

固定夹具及 SHA-256：

| 夹具 | SHA-256 | 大小/媒体信息 | 可见文本 |
|---|---|---|---|
| H.264 High/AAC | `0cd83d944a6ca7822b4a8306cecc60a36e859b041f6702c6a1ad9ead78924451` | 1,128,375 bytes；960×540；5.055 秒 | Direct 与服务器 HLS 媒体源 |
| H.264 SRT | `3ffa23c6797bddf9b2bc52a9daa77d92d58da5b469153c356d3865bf4340f686` | 55 bytes | `LuxPlayer 字幕夹具` |
| H.264 Bilibili XML | `34a00dfa18be71bceec4c723290ba5403dda0a99a0b9558ab1992eb69de9306e` | 104 bytes | `Stage 17 fixture`、`Top fixture` |
| HEVC Main/AAC | `7bb8cea1db72a27e39b7c4d0b574880b0cb9399865b32df4109acfdc960831a6` | 108,302 bytes；960×540；5.056 秒 | 客户端 fallback 媒体源 |
| HEVC SRT | `09975e9f8968df16f35fdd7d01e46eb9ef75978d524dc2f171ea73e97068b6d7` | 61 bytes | `LuxPlayer 切换字幕夹具` |
| HEVC Bilibili XML | `070a5865046cf3f704aa858ffa6288ddc5ff3f7cf475a27010fe217d435a28f8` | 117 bytes | `HEVC switched fixture`、`HEVC fixed fixture` |

解析/调度沿用 LUX-212 至 LUX-214 的边界：字幕 1 MiB/5,000 cue、单条 200 字、最多同时渲染 80 条；
弹幕条目上限在 2026-09 返工中由 4 MiB/5,000 条调整为 16 MiB/50,000 条（超出均匀抽样并提示“已截断”）。
本阶段门自身没有新增解码引擎。

| 路径/场景 | 结果 | 证据 |
|---|---|---|
| Direct | 通过 | 最终播放计划为 `DIRECT`；媒体 Range、SRT 字幕、弹幕元数据/raw 和覆盖层渲染均成功。 |
| 服务器 HLS | 通过 | 浏览器从 Direct 降级到最终 `SERVER_HLS`，实际读取 `index.m3u8`、`init.mp4` 和 `.m4s` 分片；字幕与弹幕保持可见。 |
| 客户端 HEVC fallback/source 切换 | 通过 | 同页从 H.264 source 切换到 HEVC source；实际读取 `/hevc/transcode-worker.js`、`/hevc/hevc-decode.js`、`/hevc/hevc-decode.wasm`，最终 video 使用 `blob:` MSE。旧会话先停止，H.264 字幕/弹幕文本消失，HEVC 的不同文本出现，字幕和弹幕覆盖层各不超过一个。 |
| 390×844、768×1024、1440×900 | 通过 | 三条播放路径均检查字幕、弹幕、标题栏和控制栏几何关系；无相互重叠、无横向溢出。设置、截图、画中画、全屏具有可访问名称，时间轴可获得键盘焦点。 |
| 输入与生命周期 | 通过 | 键盘 seek 和 CDP 触摸 seek 成功；离开播放页后活动会话停止，字幕/弹幕 DOM 清空。source/engine 迟到错误、请求/解析失败和重复 destroy 另由 Web 回归覆盖。 |
| 网络与控制台 | 通过 | 三次运行只出现声明的同源 Lux 页面、静态资源、HEVC 资源、认证、条目、字幕、弹幕、播放会话、Direct/HLS 端点；无 Emby 弹幕请求、无外部请求，console 为 0 error / 0 warning，page error 为 0。 |

2026-08-28 质量门：`pnpm --dir web install --frozen-lockfile`、83 个 Node 检查、344 个 Vitest 测试、
TypeScript/Vite 生产构建、`cargo build --locked`、完整 `cargo test --locked --all-targets`、rustfmt 和
clippy `-D warnings` 全部成功。Rust 主库为 273 passed / 1 ignored；另有 3 个显式性能探针和 4 个需要本机
PostgreSQL 的集成测试按测试声明保持 ignored，不属于本阶段浏览器播放器验收。

上述证据只验证 Chrome 151、macOS arm64 和 960×540 固定夹具，不代表真实 iOS/Android 的刘海安全区、
横竖屏、系统锁屏/耳机按键，也不代表飞牛 NAS/x86_64、4K/HDR 或其他浏览器的性能。真机差异仍需单独记录；
本机结果不得外推。

## LuxPlayer LUX-217 循环、比例与镜像（2026-08-28）

本次在 Lux `8247db44` 的当前 Web 产物上使用隔离 Docker fixture、一次性测试账号和 Playwright Chrome
`151.0.7922.174`。宿主为 macOS `arm64`（`uname -m=arm64`）；测试密码、Cookie、签名 URL、完整播放地址和
用户数据未写入输出。Chrome DevTools MCP 未配置，因此使用仓库既有 Playwright smoke 所采用的隔离浏览器方式，
并在播放器媒体就绪后检查 DOM、实际盒子尺寸、网络计数、console 和 page error。

| 播放路径 | 结果 | 证据 |
|---|---|---|
| Direct | 通过 | 最终计划为 `DIRECT`；开启循环、`4:3`、水平镜像后 video 的实际盒子比例为 `1.3333333333`，`loop` 属性和 `scaleX(-1)` 生效。 |
| 服务器 HLS | 通过 | 计划由 `DIRECT` 降级为 `SERVER_HLS`；同一设置操作和几何断言通过，未产生外部请求或播放器错误。 |
| 客户端 HEVC fallback | 通过 | 强制原生 HEVC 不可用后出现 Lux 客户端解码准备态；同一循环、比例和镜像合同通过，默认/正常切换清除动态样式。 |
| 设置副作用 | 通过 | 三条路径在设置操作前后播放会话/事件请求计数不变；切换比例与镜像只更新当前 video 呈现，不创建会话、不上报进度。 |
| 可访问性与布局 | 通过 | `循环播放` 使用 `role=switch`/`aria-checked`，比例和镜像使用原生按钮/`aria-pressed`；390×844 截图中设置面板无横向溢出，三个路径均有截图留档。 |

页面媒体就绪前的未认证 `/api/v1/auth/me` 和无头像 fixture 的 `/api/v1/auth/avatar` 404 属于夹具启动噪声，未计入
播放器交互窗口；媒体就绪后的 console、page error 和外部请求均为 0。Web 质量门为 `pnpm --dir web test`
（83 个 Node 检查、347 个 Vitest 测试）和 `pnpm --dir web build`，均通过。该记录证明 LUX-217 行为，不代表
Safari AirPlay、真实 iOS/Android 或其他浏览器的性能兼容性。

## LuxPlayer LUX-222 阶段 18阶段门（2026-08-28）

本次阶段门使用当前提交 `19a785cb` 的 LuxPlayer、Chrome `151.0.7922.174`、macOS `arm64`（`uname -m=arm64`）和
隔离 Playwright Chromium。播放器页面和媒体响应使用本地 Vite 与一次性无个人数据夹具；没有连接真实账户，不记录
密码、Cookie、签名 URL 或用户数据。Rust Direct、服务器 HLS、客户端 HEVC fallback 的媒体/会话真实性证据沿用
LUX-215 的固定夹具和记录；本次只增加阶段 18的播放器交互断言，不改变播放计划或运行时行为。

| 场景 | 结果 | 证据与边界 |
|---|---|---|
| 390×844、768×1024、1440×900 | 通过 | 标题栏、字幕和控制层保持安全间距；页面无横向溢出；控制层盒子完整位于 viewport；390px 下右侧控件组使用受限横向滚动；设置、章节、播放进度、弹幕开关、截图、画中画、全屏和版本控件有可访问名称。 |
| 设置与章节 | 通过 | 循环、`4:3`、水平镜像和 `+1.2s` 字幕偏移应用到当前 video，设置操作前后 session 创建数不变；章节按钮可 focus、带标题和时间，点击 seek 到开场；`CREDITS_START` 可见；片头区间只显示“跳过片头”并 seek 到结束。 |
| 字幕、弹幕和隐藏态 mini progress | 通过 | SRT 文本覆盖层和 Bilibili XML 弹幕均可见且不进入标题/控制安全区；控制层自动隐藏后 mini progress 显示 played/buffered 比例，`aria-hidden=true`、`pointer-events:none`，重新活动后移除。没有弹幕输入/发送器或热力图。 |
| AirPlay 能力门 | 通过 | 隔离浏览器分别模拟 WebKit 播放目标 `available` 与缺失能力；可用时 AirPlay 控件出现并调用当前 video picker，不创建 session；不可用时控件不出现且无错误。该模拟不等价于真实 Safari/AirPlay 设备。 |
| source 生命周期 | 通过 | 从主 source 切到备用 source 后，旧章节、旧片头跳过按钮和旧字幕/弹幕不残留；新 source 章节出现；页面离开后会话清理。Direct/HLS/fallback 引擎销毁和会话事件继续由 LUX-215 与 Web 生命周期测试覆盖。 |
| 网络与控制台 | 通过 | 当前 fixture 运行的请求均为声明的同源 Lux/Vite/媒体/播放会话路径；无外部请求、无 Emby 弹幕路径；console error/warning、page error 均为 0。正式脚本通过 `LUX_E2E_STAGE18=1`、`LUX_E2E_AIRPLAY_MODE=available|unavailable` 和可选截图目录复现这些断言。 |

本次阶段门没有验证真实 Safari 的 AirPlay picker、iOS/Android 刘海安全区、系统锁屏/耳机按键，也没有把 Chrome 模拟结果
外推为飞牛 NAS/x86_64 性能。当前没有新增 ArtPlayer 运行时、依赖、代码复制或衍生 notice；ArtPlayer 仍仅按
`docs/THIRD-PARTY-NOTICES.md` 固定 commit 台账作为交互和生命周期参考。

## LUX-229 本地与远程 `.strm` 字幕兼容性阶段门（2026-08-29）

本阶段使用当前 Lux 工作树中的固定、无个人数据元数据夹具和 Rust/Web 回归；代码夹具提交为 `24730578`，宿主机
`uname -m=arm64`，本机可用 Chrome 基线为 `151.0.7922.175`。本次 LUX-229 定向证据实际使用 jsdom 和 Rust HTTP 集成，
没有使用真实一次性 UA/令牌网盘资源进行浏览器实测。哈希是对应测试对象经稳定 JSON 序列化后的 SHA-256，不是远程媒体
内容哈希；夹具不包含真实网盘地址、凭据、Cookie 或媒体字节。

| 固定夹具 | SHA-256 | 内容边界 |
|---|---|---|
| 本地 `LOCAL_FILE` MKV 字幕轨记录 | `f35df8cb0d5254e4756430d50f7b4653039c46df0da7289b7d78f65998c2decf` | 视频轨 `h264`；内嵌 `subrip`、`ass`、`ssa`、`hdmv_pgs_subtitle`、`sup` 五轨；SRT 默认；所有字幕轨 `isExternal=false` |
| URL 型 `.strm` 字幕轨记录 | `d3db0f84d9ed407c9405108f1f58235006867908343fc3c2620644823873ea42` | 远程文本轨元数据仅用于验证 native-track 映射；URL 目标为合成地址，未由测试访问 |
| Path 型 `.strm` 字幕轨记录 | `d2478122ca885f9ca87fdbe86dc28ef48a4aad249947f1f350df11fc47ac5110` | 与 URL 型相同的文本/PGS 元数据，目标为合成路径；未由 Lux 读取 |

| 路径/能力 | 结果 | 请求边界与证据 |
|---|---|---|
| 本地内嵌 SRT/ASS/SSA | 通过 | `playerCaptionOptions` 将三种文本轨标为可选；只有选择后才请求 source-scoped 字幕端点，交给现有 Worker/overlay；seek、source 切换、fallback 和离开页面清理旧 cue/Worker/AbortController |
| 本地 PGS/SUP | 明确不支持 | 两种轨道显示“当前不支持此字幕格式”，不生成字幕请求；视频播放路径不受影响，不实现烧录或图形字幕解析 |
| URL/Path `.strm` 无 native track | 通过 | 两种 `.strm` 均不创建 Lux 字幕 URL，不调用字幕 `fetch`；视频继续走既有 Direct Play/外部代理路径 |
| URL/Path `.strm` 有 native track | 通过 | 只有当前 `video.textTracks` 实际暴露的轨道可选；只切换 track mode，不改媒体 URL、播放会话、tier、进度或心跳 |
| 单次媒体读取实验关闭/失败 | 通过 | 默认关闭；失败回归只消费调用方提供的同一 `ReadableStream`，不在实验内 `fetch`、不重试第二条连接、不切换 HLS/媒体代理；视频保持原 Direct Play |
| Rust 播放边界 | 通过 | `cargo test --locked --test web_playback` 验证固定本地字幕轨从 Web item 合同读回；`tests/strm_resolver_playback.rs` 验证远程解析响应为 307 且响应体为空，未携带媒体字节 |

Web 定向证据为 LUX-229、字幕实验和字幕选择共 18 个 Vitest 测试通过；最终 Web 全量为 Node 88/88、Vitest 401/401，
TypeScript 检查和生产构建通过；Rust 定向播放测试 1 个通过，Rust all-targets 为 297 个主库测试通过、1 个按约定忽略，
所有集成目标通过。现有 Chrome 151
播放器阶段门已验证 Direct/HLS/fallback 的控制台和请求清洁度，但本次没有真实一次性 UA/令牌网盘资源可供安全复测，因此
没有把合成夹具升级为真实远程 `.strm` 兼容声明。Chrome/Playwright 真实浏览器的通用播放、字幕 overlay 生命周期和请求观察
结果继续以 LUX-215/LUX-222 记录为准；真实 Safari、Firefox、移动端浏览器，以及远程资源是否暴露 native Matroska 文本轨，
仍未验证。

`cargo fmt --all -- --check` 通过；在干净的 LUX-229 修订 `1ef52303` 工作树中，`cargo clippy --locked --all-targets
--all-features -- -D warnings` 通过。当前共享分支后续无关扫描批处理代码另有两处 clippy lint，未纳入本任务修复。

本阶段没有新增字幕专用 302/Redia 接口、远程媒体代理、ffmpeg/ffprobe 读取、PGS/SUP 支持或 ArtPlayer 运行时依赖。Rust
测试和本机 `arm64` 结果不外推为 NAS/x86_64 性能；发布前仍需项目所有者确认后关闭阶段。

## 远程 HTTP(S) `.strm` 播放回归与字幕管线修复（历史记录，2026-09-07）

本节记录旧部署和旧播放器实现的回归，已由 LUX-245 与 ADR-040 取代。下方“当前”结果只适用于当时的旧 Relay
合同；当前远程 HTTP(S) `.strm` 必须直接使用 `MediaSources[].externalUrl`，详见下一节。

本次线上检查使用 Chrome 151、macOS arm64 和用户提供的 Lux 站点账号。线上当前部署的旧版播放器在远程
`.strm` 页面请求了未签名的 `/Videos/.../stream?MediaSourceId=...`，实际响应为 `401`，随后页面显示“播放器引擎失败”。
这不是 CDN CORS：请求在 Lux 入口处已经被拒绝，且该页面加载的是字幕管线改动前的旧 `PlayerPage.js`。修复后远程 HTTP(S)
`.strm` 默认恢复到播放会话签名的 `/api/v1/playback/sessions/{id}/direct`，原生 `<video>` 继续负责最终媒体播放。

| 场景 | 结果 | 证据与边界 |
|---|---|---|
| 无字幕选择的远程 HTTP(S) STRM | 自动化通过 | Web 回归断言远程源保持原生播放计划并沿用 `proxyUrl`（代理失败才回退签名 Direct）；不启动客户端 MKV/HEVC fallback、Worker、Range 或 MSE |
| 远程 Matroska SRT/ASS/SSA 无 native track | 自动化通过 | 字幕项仍可主动选择；选择后使用签名 `rangeUrl` 进入客户端 Matroska 管线，不创建 `/subtitles/...` 或外部 CDN JavaScript 请求 |
| 远程 Matroska 实际暴露 native `TextTrack` | 代码路径通过 | 优先使用原生 track；不启动客户端解封装，不重建播放会话、不改变媒体 URL/tier/进度 |
| 线上旧部署回归 | 已定位，待重新部署验证 | Chrome 抓包记录了 `/Videos/.../stream` 的 `401`；修复提交后尚未把新前端/服务端部署回公网站点，因此不宣称线上已恢复 |

本地验证：Web 全量 Node 104/104、Vitest 451/451，`pnpm --dir web build` 通过；Rust `cargo build --locked`、
`cargo test --locked --all-targets`、`cargo clippy --locked --all-targets --all-features -- -D warnings` 和格式检查通过，
本机架构为 `arm64`。真实站点重新部署后，必须复查无字幕请求保持既有 proxy/签名 Direct 顺序；显式字幕只出现同源 `/range` 请求，不出现
`/subtitles/...` 或并行原生远程媒体连接，
以及 seek/切换/关闭字幕不重建播放会话。上述结果不外推为 Safari、Firefox 或 NAS/x86_64 性能。

## LUX-245 远程 STRM 浏览器直连与客户端解码 fallback（2026-09-08）

本次验证针对远程 HTTP(S) `.strm` 的 Web 播放边界。自动化夹具只使用合成的 `https://media.example.test/...` 地址，未访问真实
网盘资源，也没有把凭据、Cookie、完整远程地址或媒体字节写入仓库。宿主机 `uname -m=arm64`；真实远程浏览器 CORS/Range
smoke test 仍需在部署环境使用一次性测试资源完成。

| 路径/能力 | 结果 | 请求边界与证据 |
|---|---|---|
| 远程 HTTP(S) `.strm` 原生播放 | 自动化通过 | `<video>` 的 `src` 使用 `externalUrl`；忽略 `proxyUrl`、`rangeUrl` 和 Lux Direct，媒体错误不会切换到 Lux Relay/HLS |
| 远程 HEVC/MKV 客户端 fallback | 自动化通过 | `ClientHevcEngine`、`ClientMkvEngine` 输入 `externalUrl`；已有 Worker/WASM/WebCodecs 路径保留，CORS/Range 或 codec 不满足时只报告能力错误 |
| 远程内嵌 SRT/ASS/SSA | 自动化通过 | `RemoteMkvCaptionReader` 的有限 Range 请求直接发往 `externalUrl`；不请求 Lux `/range` 或 `/subtitles`，字幕失败不停止音视频 |
| 本地媒体与路径型 `.strm` | 自动化通过 | 相关源继续使用原有 Lux 受保护播放、代理兼容和字幕端点；本次没有改 Rust 播放合同 |

相关 Web 定向回归为 5 个 Vitest 文件、56 个测试通过；完整 `pnpm --dir web test`、生产构建和项目 Rust 质量门结果以本次任务最终命令输出为准。
尚未完成真实远程资源的浏览器 network smoke，因此不宣称所有上游 CORS/Range 配置、浏览器、codec 或 4K 设备兼容；本机 ARM64
结果不外推为 NAS/x86_64 性能。

## Lux Web Chrome 隐私浏览模式 CSRF 兼容性（2026-08-31）

本次回归针对经 NextEmby 代理访问 Lux、且 Chrome 隐私浏览模式无法读取或写入客户端 Cookie/Web Storage 的场景。
登录响应中的 CSRF nonce 现在同时保留在当前页面内存中；若浏览器允许，则继续写入同源 Cookie 和 Web Storage。当前页面
在客户端存储不可用时仍可为收藏、已看、播放会话和退出请求发送 `X-CSRF-Token`，会话认证仍只依赖 HttpOnly 的
`lux_session` Cookie。

| 场景 | 结果 | 证据与边界 |
|---|---|---|
| React Web API 客户端 | 通过 | Vitest 覆盖登录响应保存 nonce、客户端 Cookie/Storage 同时阻断，以及收藏、已看、播放会话和退出请求继续携带 CSRF 请求头 |
| 旧版静态 Web 入口 | 通过 | Node 测试覆盖 Cookie/Storage 同时阻断时的 nonce 读取、写请求请求头和退出清理 |
| 真实 Chrome 隐私窗口 | 未在本次本机回归中单独宣称 | 当前证据是浏览器存储阻断模拟；真实 Chrome、扩展和代理组合仍需在部署后的 8098 现场复测 |

该修复不保存会话令牌、不改变服务端 CSRF 校验或 NextEmby 行为；隐私模式关闭页面后，内存 nonce 会随页面销毁，用户需重新登录。

## 记录格式

每次探针或回归测试至少记录：客户端版本、平台版本、Lux 提交、请求路径序列、脱敏请求参数、状态码、关键响应字段、结果和已知差异。密码、token、Cookie、真实 `.strm` URL 和用户数据不得进入 fixture 或文档。

## 当前状态

### Emby 迁移插件（LUX-190 / LUX-191+）

`org.lux.emby-migration` 已实现为独立进程插件，Lux 宿主已实现后台任务、用户映射、媒体匹配、UserData
导入、首次登录密码验证、幂等记录和管理员报告接口。当前仍未在本机连接到受控 Emby 实例，因此真实
版本字段和完整事件端点尚未完成现场验证；不把本地 fixture 或聚合 UserData 当作真实事件证据。

用户状态迁移按 `PLAYED`、`FAVORITE` 和 `RESUMABLE` 三种 Emby 查询筛选读取，只对返回的有状态媒体执行
Lux 匹配；重叠结果按 Emby 条目 ID 去重。该优化不改变 `ITEM_STATE` 的字段范围，也不把聚合 UserData
升级为播放事件历史。

迁移宿主对旧版插件返回的 `PLUGIN_INVALID_RESPONSE` 做分页二分恢复：当单页中某个媒体条目导致整页
响应无法解析时，先拆分请求定位该条目，无法恢复的单条会以 `SKIPPED` 状态写入媒体匹配报告、计入
`failedCount`，然后继续后续页面。已成功解析的用户/媒体名称会把控制字符规范化为空格并裁剪首尾空白，
不修改 Emby 源数据。该兼容兜底不吞掉网络、认证、插件进程或数据库错误；这些错误仍会暂停任务并保留
失败阶段，便于修复后恢复。

2026-08-29 的迁移范围与吞吐优化将 Web 配置收敛为三个明确步骤：选择来源用户、选择迁移类别/目标 Lux
媒体库、确认启动。新流程默认不勾选任何类别；服务端也拒绝空范围，因而不会创建任务或保存 secret。未选择
的媒体状态、人物收藏不会发起对应 Emby RPC，也不会加载相应身份索引。涉及媒体状态或媒体库权限的新请求必须
选择目标库；历史请求没有该字段时继续按全部启用库处理。

目标库白名单以“禁止写入”为边界：白名单外条目仍保留匹配方法和 `TARGET_LIBRARY_EXCLUDED` 跳过报告，方便
管理员复核，但绝不写 `user_item_state`、导入记录或媒体库 ACL。来源用户没有访问权、或来源目录映射不唯一时也
只跳过，不能静默撤销 Lux 中已有的权限。为了保留这些可解释的跨库跳过报告，媒体状态迁移会在首个有效状态页
出现后按需加载只读的、分页的媒体身份索引；它不触发扫描、NFO、`ffprobe` 或写入，且只在选择媒体状态时加载。

支持 `supportsFilteredReads` 的新插件会进一步在来源端限制已选用户、来源虚拟媒体库和 UserData 字段；宿主在
`migration.list_users` 支持可选 `startIndex`、`limit`、`search` 及分页元数据；旧插件返回完整列表时宿主本地切页并
保留兼容行为。宿主转发已选用户 ID，在 `migration.user_state` 转发 `stateFilter`、`stateFields` 和
`sourceLibraryIds`。多个状态筛选同时启用时，`stateFields` 是已选字段并集，跨筛选按 Emby 条目 ID 去重仍能完整
保留已选状态；未选字段不会发送或写入。执行阶段还会在 `migration.list_users` 转发按范围计算的 `userFields`，只
读取用户资料或库权限所需字段；配置页用户预览只投影 ID、名称和状态字段，不读取虚拟媒体库目录。旧插件缺少该可选能力时不会收到新字段，可能仍读取较大范围，但宿主仍严格
禁止未选目标库的状态、导入记录和 ACL 写入。按页 Provider 候选查询使用 schema 107 的 `media_item_provider_ids` 索引，
不再加载全量媒体身份；异常页恢复最多 32 次来源 RPC，超出范围会记录 `sourceRangeLimit` 并推进游标。
同一迁移运行内跨用户重复的媒体候选页可复用固定容量的只读缓存，缓存键包含目标库白名单，不缓存用户状态或写入结果。

当前 `Lux-plugins` 的 `org.lux.emby-migration` 0.1.5 已实现该能力，并对多个已选用户使用固定上限 8 的并发读取；本仓库的
宿主和插件本地 HTTP fixture 均已验证过滤字段、空来源库短路、请求取消和并发上限。真实 Emby 版本对投影参数的实际执行仍需
受控实例复测，旧插件仍按兼容路径处理。

每 500 个来源条目在一个数据库事务中提交匹配报告、状态、导入记录、已处理条目与恢复游标；每类多行写入再按
100 条拆分，避免 SQLite 参数上限。相同状态或权限不会产生无意义更新；同一任务和不同迁移任务均通过单执行者
闸门串行，避免对 Emby 和 SQLite 施加无界并发。合成页面测量、硬件与不外推限制记录在
`docs/EMBY-MIGRATION-PERFORMANCE.md`；尚未连接受控 Emby 实例，因此这些数据不声明真实 Emby 版本或 NAS/x86
性能。

本轮按需优化还包括：新任务不查询空的已处理标记表，只有恢复中的用户才启用持久化去重；来源没有有效状态时不
加载完整媒体身份索引；来源没有有效人物收藏时不加载人物身份索引；用户资料字段没有变化时跳过用户更新事务；Web
只有在选择媒体状态或库权限后才加载目标库。

| 能力 | 当前状态 | 说明 |
|---|---|---|
| `ITEM_STATE` | 已实现，真实版本待验证 | 已看、播放位置、播放次数、最近播放时间和收藏 |
| `EVENT_HISTORY` | 未声明 | 当前插件不伪造事件；只有公开 API 返回真实事件时才允许升级 |
| 用户资料/权限 | 已实现，真实版本待验证 | 用户名、显示名、启用状态、远程访问、内容下载和按 Emby 虚拟媒体库 ID/名称/路径映射的媒体库访问权限；空的显式媒体库选择范围表示允许访问全部已启用库，有选择项时仅允许访问所选库；Emby 管理员不会自动成为 Lux 管理员 |
| 密码迁移 | 已实现，真实版本待验证 | 不读取密码哈希；首次 Lux 登录时向 Emby 验证一次原密码 |

Emby 用户管理接口已按当前官方 OpenAPI 的 `UserDto`、`UserPolicy`、`CreateUserByName`、`UpdateUserPassword`
形态实现：`POST /Users/New` 接受 `Name` 创建无密码用户并返回 `200 UserDto`；同时兼容 NextEmby 实际发送的
`CopyFromUserId` 和 `UserCopyOptions`，可真实复制模板的策略、用户配置、媒体库权限和媒体库顺序。`POST /Users/{Id}`
会持久化 `Name`、`Configuration` 和支持的策略字段；`POST /Users/{Id}/Policy` 映射管理员、禁用、远程访问和内容下载权限；
`POST /Users/{Id}/Password` 使用 `NewPw` 更新密码并使 `HasPassword`/`HasConfiguredPassword` 变为 true，成功均返回
`200` 空响应。`DELETE /Users/{Id}` 成功返回 `200` 空响应，删除会级联撤销该用户的 Emby token 和设置；删除最后一个活动服务器管理员返回
`409 Conflict`。用户 DTO 的 `HasPassword`、登录时间、活动时间和 `Configuration` 不再是固定假值，而是从持久化用户/令牌状态读取。
`GET /Users/Query` 现已按 Emby 的 `QueryResult<UserDto>` 形状返回分页用户列表，支持管理员 API Key/Emby token、`IsDisabled`、`IsHidden`、`NameStartsWithOrGreater` 和 `SortOrder`；根路径及 `/emby` 前缀均可用。
用户头像实现 `GET/HEAD/POST/DELETE /Users/{Id}/Images/{Type}` 及带 `Index` 的路径；读取无需认证，写入/删除需要认证，且只实现
`Primary` 类型。官方 Emby 的 `application/octet-stream` 二进制上传保持支持；实测 NextEmby v4.6.3 会发送
`Content-Type: image/png`，但请求体是未带 Data URL 前缀的标准 Base64 PNG 文本。Lux 仅对声明为 JPEG、PNG 或 WebP
的请求尝试解码该兼容形态，随后仍按解码后的实际图片签名和 5 MiB 上限校验，并保存为图片二进制。Policy、Password、用户删除和头像写入成功均返回
`200` 空响应；其中 NextEmby v4.6.3 会把 Policy 的合法 `200` 空响应记录成客户端侧警告，但不影响策略写入。
`GET /Sessions` 保留无参数时的 90 秒活动窗口，并兼容 NextEmby 使用的 `ActiveWithinSeconds` 扩展参数；显式值按 1 秒至 30 天校验，
但实际活动窗口不会超过服务端 90 秒失活阈值，避免请求 `ActiveWithinSeconds=300` 重新暴露已失活会话；非法值返回 `400 Bad Request`。
官方来源：https://swagger.emby.media/openapi.json 。

Emby 官方源码中的 `SqliteUserDataRepository` 只持久化 `played`、`playCount`、`isFavorite`、
`playbackPositionTicks` 和 `lastPlayedDate` 等条目聚合状态，没有公开事件流字段；官方 Session API
描述的是当前会话列表，不是历史播放事件。因此当前能力保持 `ITEM_STATE`，直到受控实例证明存在可用的
公开原始事件端点：

- https://github.com/MediaBrowser/Emby/blob/master/Emby.Server.Implementations/Data/SqliteUserDataRepository.cs
- https://github.com/MediaBrowser/Emby/blob/master/MediaBrowser.Api/Session/SessionsService.cs

迁移插件不属于 Emby 客户端兼容承诺，不改变 Emby 兼容 DTO 或目标客户端矩阵。

### Lux 原生出站 Webhook

Lux 当前提供一个版本化的原生 Webhook 合同（`schemaVersion: 1`），用于发送媒体、扫描、元数据、后台任务
和播放事件。请求使用 `X-Lux-Event-Id`、时间戳和 HMAC-SHA256 签名，投递为至少一次语义，接收方应按
`eventId` 幂等。Webhook 目标可以选择 Lux 原生或 Emby 风格的有限 DTO payload；两者均经过字段白名单和脱敏
处理。Lux 核心统一生成可读通知字段；内置 Webhook 和已安装的通知器插件都转发同一份通知内容。
`org.lux.webhook` 的 URL 模板只影响目标地址，不改变正文；这仍不是 Emby Webhooks 插件的完整兼容实现。
Lux 原生 `PLAYBACK_*` 事件保留原始 `itemTitle`，并提供可空的 `seriesTitle`、`seasonNumber` 和
`seriesSeasonCount`。剧集通知标题按剧名、（总季数大于一季时）季号、集名排列；第 0 季显示“特别篇”。
电影和缺少剧集关联的事件继续使用 `itemTitle`。这些新增展示字段不会加入 Emby 风格 payload。

Emby 风格 payload 已按 Emby Webhooks 1.0.39 的字段结构对齐（2026-11-02，依据 `docs/EMBY-WEBHOOK-PAYLOAD.md` 中的真实样例）：
顶层增加 `Title`、`Description`、`Date`（RFC 3339，7 位小数）、`Severity`；`Server` 增加 `Name`、`Version`；
新增 `User`（`Name`、`Id`）、`Session`（`Client`、`DeviceName`、`ApplicationVersion`、`RemoteEndPoint`）和
`PlaybackInfo`（`PositionTicks`、`PlaySessionId`）；`Item` 增加 `Type`（Emby 名称，如 `Movie`、`Episode`）、
`MediaType`、`Overview`、`ProductionYear`、`RunTimeTicks`、`ProviderIds`。播放开始、停止、暂停的 `Title` 使用 Emby 服务端中文资源文案（暂停文案按资源键名推断，尚未抓包证实）。
远程 IP 在所有播放事件的 `Session.RemoteEndPoint` 中提供，不再只限停止事件。这是负责人的决定：Emby 风格目标的
用户 ID、用户名和远程 IP 会进入该目标的 outbox 与请求正文，覆盖 LUX-183 中关于不包含用户 ID 与仅停止事件携带远程 IP 的限制。
Lux 原生 `schemaVersion: 1` 合同不变，原生白名单仍生效。

`Item.Path` 为库根与库内相对路径拼接出的本地绝对路径，`Item.FileName` 为其文件名；`.strm` 条目给出本地 `.strm` 文件路径。
`Item.MediaStreams` 与 `PlaybackInfo.MediaSource`（含 `Container`、`Size`、`Bitrate`、`RunTimeTicks`、`Path` 与流详情）来自与 Emby API 相同的流 DTO，不含任何外部地址或签名 URL。
Emby 风格 `Item.ProviderIds` 统一输出 Emby 约定大小写（`Tmdb`、`Imdb`、`Tvdb`、`Douban`）。对于订阅了 `MEDIA_ADDED` 的 Emby 格式目标（内置 Webhook `EMBY` 与 `org.lux.webhook` 的 `EMBY` 模式），扫描完成后单次新增不超过 50 个可播放条目时逐条发送带 `Item`、`ProviderIds`、`Path`（`.strm` 仍仅给本地路径）以及剧集 `SeriesId`/`SeasonId`/`SeriesName`/季集号的 `library.new`（单集自身缺少 `ProviderIds` 时回退父剧集的 `ProviderIds`）；超过 50 条的大批量导入回退为 1 条汇总 `library.new`，而 `LUX` 格式与其他通知插件始终保持扫描级汇总。自动化测试已在本机覆盖电影、`.strm`、剧集回退、受众隔离与防洪回退；真实 MoviePilot 部署联调待后续实测。
仍未对齐：播放进度的 `Title` 文案；扫描、元数据和后台任务事件的 Emby 文案。`.strm` 的外部 URL 不发送。

渠道以插件形式提供，见 docs/PLUGIN-SDK.md。

- 媒体库实时监听默认开启，也可通过 `realtimeWatchEnabled` 关闭。关闭后不会为该库根路径创建实时 watcher，但手动扫描、调和和外部刷新仍可用；开启时复制到已配置根路径中的新视频会进入局部 `INCREMENTAL_SCAN`，只处理该事件路径，通常在几秒内进入索引。
- 2026-09-19 Symedia 媒体库发现兼容：Emby 兼容层新增管理员 `GET /Library/SelectableMediaFolders`（支持 `/emby` 前缀），按真实 Emby 的顶层数组结构返回媒体库及其 `SubFolders` 根目录，避免 Symedia 将 404 错误对象当作目录数组解析。自动化覆盖共享 API Key、两种路由形式以及媒体库和根目录字段；尚未在真实 Symedia 部署中复测。
- 2026-09-18 局部媒体刷新兼容：Emby 兼容层新增管理员 `GET /Library/MediaFolders`（支持 `/emby` 前缀、媒体库筛选和分页），返回 Lux 已登记的具体 `FOLDER` 条目及路径；`POST /Items/{folderId}/Refresh` 会把该 FOLDER 映射到对应媒体库根目录和相对路径，只入队局部 `INCREMENTAL_SCAN` 并返回 202。媒体库 ID 仍提供根目录级增量兜底；Lux 原生 `POST /api/v1/admin/libraries/{libraryId}/scan-path` 用于没有 FOLDER 身份的新目录。自动化覆盖具体目录 ID、空 body、普通用户 403、路径校验和不创建整库任务；尚未在真实 Symedia 部署中复测。
- LUX-000 至 LUX-003：仅完成仓库工程检查，尚未连接任何真实客户端。
- LUX-023：已完成根路径/`/emby` 前缀的 System/Ping 本地协议 shape 测试；`GET/POST /System/Ping` 按 Emby OpenAPI 兼容为无需认证的空 200，并完成 VidHub/SenPlayer 真实登录前置探针。
- 2026-08-23 Infuse 8.5.5726（macOS arm64）连接探针发现：登录成功后请求 `/DisplayPreferences/usersettings?userId=:userId&client=:client`，此前因路由缺失落入 Web 首页 HTML，导致 JSON 解码失败；现已补齐带认证的 `GET /DisplayPreferences/{displayPreferencesId}`，根路径和 `/emby` 前缀均有自动协议回归。完整 Infuse 媒体库、播放和状态流程仍待部署后复测。
- LUX-024：已完成 Users/Public、AuthenticateByName、Sessions/Logout 的本地协议 shape 和 token 脱敏测试；VidHub 真实登录通过；SenPlayer 认证响应解析失败的历史缺口已补充更完整的 `User`/`SessionInfo` shape，并补齐认证后 `GET /Users/:userId` 用户详情路由；P0 真实 UI 复测已通过。
- Emby `GET /Items/Counts` 现已支持根路径和 `/emby` 前缀，执行 Emby token/API key 鉴权、用户媒体库 ACL，并支持 `UserId` 与 `IsFavorite` 过滤；`tests/emby_counts.rs` 覆盖协议响应。尚未以 Filmly 或 CapyPlayer 真实 UI 复测，不据此宣称客户端兼容。
- Emby 与 Lux 媒体库列表的 `SortBy=PremiereDate`/`sortBy=PremiereDate` 在条目没有完整发行日期时回退到 `ProductionYear`，并将两者都缺少的条目稳定放在最后；发行日期新旧两个方向均有服务端回归覆盖。
- Emby 媒体库列表接受大小写驼峰和 PascalCase 排序参数；`SortBy=ProductionYear` 按年份排序，`SortBy` 多字段列表按首个字段排序，文件夹子项也在分页前应用排序。真实 VidHub UI 行为需部署后复测。
- 2026-09-23 Hills 1.8.0 Android 集详情媒体信息抓包：同一分集的 `GET /Users/{userId}/Items/{itemId}?Fields=ProviderIds,ExternalUrls,Trickplay` 和 `POST /Items/{itemId}/PlaybackInfo` 均返回 200。Emby 的详情响应即使 `Fields` 未请求，也包含 `MediaSources`、顶层 `RunTimeTicks` 和 `Container`；Lux 详情响应含顶层 `MediaStreams`，但缺少 `MediaSources`、`RunTimeTicks`、`Container`、`Size` 和 `Bitrate`。Lux 的 `PlaybackInfo` 已返回媒体源和流信息，但源 `Name` 是质量标签，Emby 使用文件名。Lux 现已在 Emby 单条详情 DTO 中补齐媒体源、源内媒体流及上述媒体摘要字段，目录列表仍尊重 `Fields`。这与 Hills 详情页媒体信息区为空的表现吻合；补丁尚未部署，页面显示效果尚未复验。Lux 当前目录投影没有逐媒体源的原始文件名，故 `PlaybackInfo.Name` 差异仍待有可靠文件名来源后处理。
- 2026-08-23 AfuseKt `2.9.8.6-fix`（Android）HAR 显示其媒体库首页请求会发送空值 `IsFavorite=`；此前 `/Users/{userId}/Items` 和 `/Items/Latest` 因此返回 400，导致库条目与最新资源不显示。Emby 查询现在将空的可选布尔值按未提供处理，`tests/catalog.rs` 已加入 Items/Latest 回归；修复后的真实客户端复测待部署后进行。该客户端请求的 `/Genres` 仍属于规范明确未实现的端点。
- 2026-08-11 服务器名称兼容修复：第三方客户端添加服务器时可从 `GET /System/Info/Public` 的 `ServerName` 读取名称；认证后的 `GET /System/Info`、`Users/Public`、`AuthenticateByName` 返回的 `User.ServerName` 也统一读取管理员设置的 `serverName`。官方 Emby 文档将 `ServerName` 定义为服务器名称字段；本次加入 `tests/emby_system.rs` 协议回归，尚未在当前环境重新进行 VidHub UI 点选复测。
- SenPlayer 列表兼容修复：当请求的 `Fields` 未包含 `MediaSources` 或 `MediaStreams` 时，Emby 列表响应不再携带这些字段；详情和 `PlaybackInfo` 仍返回完整媒体源。自动化回归已覆盖，真实客户端需要清理缓存或重新进入库后复测。
- 2026-09-02 SenPlayer 海报集数兼容修复：对比本机 SenPlayer 中 Emby「皮蛋粥电视机」与 Lux「Lux home」的 Reqable 脱敏抓包，确认海报右上角的未看集数读取自剧集/季度 `UserData.UnplayedItemCount`，不是 `ChildCount`。Lux 现按当前用户统计可播放且未标记已看的分集（无用户状态也算未看），并在 Emby 列表、季度列表和详情 DTO 返回该字段；`tests/series_api.rs` 已覆盖 3 集中 2 集未看的回归。Reqable 证书和抓包仅用于本机验证，不写入仓库；部署后需在 SenPlayer 清缓存或重新进入媒体库复测。
- 2026-08-17 SenPlayer `.strm` 直放地址编码修复：HTTP(S) 目标包含 Unicode 路径或查询参数时，Emby 视频端点现在先将 URL 规范化为合法的百分号编码 `Location`，再返回原有 307 直连；数据库仍保留原始目标，不代理媒体字节。新增 API 单测和 `.strm` 集成回归，真实 SenPlayer UI 需重新部署后复测。
- LUX-196 有序媒体库刮削器：Lux 管理 API 和 Web 管理页支持按顺序配置多个 metadata 插件；首位固定为主刮削器，后续项可设为补充、备用或两者兼具。Emby 兼容 DTO 不变。自动化测试覆盖旧单值 `scraperId` 兼容、角色排序、不可用已选插件、实际命中来源记录和补充元数据保护；真实第三方客户端尚未因该管理配置变化重新实测。
- 2026-08-24 STRM 播放请求归属修复：HTTP(S) `.strm` 的 `DirectStreamUrl` 返回 Lux 的受保护播放入口；入口由 Lux 直连请求上游并转发 VidHub/SenPlayer 等实际播放器的 User-Agent，有限解析 302 后向播放器返回最终地址的 307。Lux 不代理媒体字节，也不经过全局出站代理。真实客户端播放需重新部署后复测。
- Emby `GET /Items` 对标准 ItemId 仍按逗号分隔的 `Ids` 严格过滤；不存在的 ItemId 或 UUID 返回空 `Items` 和 `TotalRecordCount: 0`。针对 Redia 的兼容兜底见下一条。
- Redia 兼容兜底：`GET /Items?Ids=<MediaSourceId>` 在没有同名 ItemId 时会解析到该媒体源所属条目；未知 ID 仍返回空结果，不会回退到媒体库第一条。`/Videos/{ItemId}/original.strm`（含 `/emby` 和大小写路径变体）复用 Emby 播放逻辑并对 STRM 返回 307 直连；其他未注册 `/Videos/...` 路径返回 404，不再落入 Web 前端 fallback 返回 HTML。标准客户端仍应使用 ItemId 和 `/Items/{ItemId}/PlaybackInfo`。
- 2026-08-28 Yamby 2.0.5.5 HAR 兼容修复：客户端请求 `PlaybackInfo` 时带有 Emby 鉴权头，但随后独立的媒体请求没有转发任何鉴权头，导致 Lux 视频入口返回 401。Emby `MediaSources[].AddApiKeyToDirectStreamUrl` 仍声明为 `true`，但新 HAR 证明该版本 Yamby 忽略此字段，因此 Yamby 专用 `DirectStreamUrl` 现在额外携带绑定用户、条目和媒体源的短期 HMAC 播放票据；服务端验证票据后允许无请求头直放，长期 Emby token 不进入 URL。`tests/playback.rs` 已覆盖无头播放和篡改票据拒绝。该 HAR 还显示 Yamby 进入季度后以季 ID 同时作为 `/Shows/{id}/Episodes` 的路径参数和 `SeasonId`，现已兼容解析到父系列并返回该季度的集；`tests/series_api.rs` 已加入回归。远端部署需更新后重新播放验证。
- 2026-08-28 通用 Emby 无头播放兼容：发现 HILLS 等 Android 播放器也可能在独立媒体请求中丢失 Emby 鉴权头。`PlaybackInfo` 现在对所有可播放媒体源生成绑定用户、条目和媒体源的短期 HMAC `DirectStreamUrl`；URL/路径型 `.strm` 额外携带当前标准 Emby token 的 `api_key` 并将 `AddApiKeyToDirectStreamUrl` 设为 `true`，本地文件和 SMB/FTP 解析源不把长期 token 写入 URL。标准 `X-Emby-Token`、`X-Emby-Authorization` 和 `api_key` 仍继续接受。`.strm` 播放入口继续使用媒体请求中的播放器 User-Agent 解析有限重定向；自动化回归已覆盖无头本地播放、远程 307 和协议解析器路径。第三方播放器需在远端部署后重新复测。
- 2026-08-30 Lux Web 远程 HTTP(S) `.strm` 307 直放：播放器请求 Lux 的短期签名播放入口，由 Lux 使用入站播放器 User-Agent 解析上游有限重定向并返回 307；媒体字节仍由浏览器直连最终地址。远程 `.strm` 保持原生直放，不进入需要 CORS `fetch` 的客户端 HEVC/MKV fallback；复杂格式兼容性按浏览器原生能力和现有客户端单独判断。
- 2026-08-26 LUX-199 Redia 兼容：`MediaSource.DirectStreamUrl` 现在使用标准 Emby 的 `/Videos/{ItemId}/stream[.Container]?MediaSourceId={MediaSourceId}`，旧的媒体源路径入口继续保留；`GET /Items/{MediaSourceId}` 及 `/emby` 前缀可返回所属可见条目的 `MediaSources[].Path`。路径型 `.strm` 仍保持 `Protocol=File`、`IsRemote=false`，Lux 不访问或代理云盘媒体。自动化测试已覆盖标准查询播放、历史 URL、编码查询参数和媒体源 ID 详情；真实 Redia 联调需远端重新部署后复测。
- 2026-08-26 Redia 起播性能定位与优化：发现 Redia 在标准视频入口前会发起单个 `GET /Items?Ids=...` 查询，远端冷请求约 9–12 秒，而直接 `GET /Items/{id}` 约 0.3–0.4 秒。Lux 现对无冲突过滤条件的单个 `Ids` 查询直接按条目或媒体源 ID 查找，保留多 ID、筛选和分页请求的原有分页语义；之前的本机 VidHub 日志显示已预热源可在约 4 秒内开始回报进度，未预热源的等待仍属于 Redia/115 直链生成。补充实测：本机 VidHub 当前连接的远程 Luxx/Redia 实例，冷起播两次从 `MPVPlayerManager init` 到首帧相关的 `Has end credit time` 事件分别约 23.1 秒和 22.0 秒；工作树尚未部署到该远程实例，因此这不是本次代码优化后的结果。
- 2026-08-26 LUX-199 Web/Redia 补充：`/api/v1/playback/sessions` 对路径型 `.strm` 的 Direct Play 计划额外返回标准 `/Videos/{ItemId}/stream?MediaSourceId={MediaSourceId}` `proxyUrl`，Web 播放器优先使用该地址，因此 Redia 代理 Lux Web 页面时也能接管并映射到云盘直链；代理请求失败时回退到原有 Lux 短期签名 `url`，普通本地源和 URL 型 `.strm` 继续只使用签名地址。媒体源 ID 详情查询改为轻量路径，避免为 Redia 读取演员、NFO 和图片比例。自动化回归已覆盖，真实 Redia/Web 联调需部署后复测。
- 2026-09-02 LUX-234 通用 `.strm` 外部代理交接：URL 型和路径型 `.strm` 的 Emby 条目 `Path`、`MediaSources[].Path` 均保留原始目标，`PlaybackInfo` 中的 `MediaSources[].DirectStreamUrl` 也保留原始目标并将 `AddApiKeyToDirectStreamUrl` 设为 `false`，代理兼容字段统一为 `Protocol=File`、`IsRemote=false`；Lux Web Direct Play 均提供标准 `proxyUrl`，Web 行为不变。SMB/FTP 继续使用 Lux 协议解析器和受保护播放入口。Lux 直接收到播放请求时仍保留 URL 型 307 和路径型本地 Range 回退。`tests/strm.rs`、`tests/web_playback.rs` 和 `tests/strm_resolver_playback.rs` 已通过；真实外部代理部署联调尚未完成。
- 2026-09-04 LUX-234 Emby 数字条目 ID：Emby 兼容层将内部 UUID 无状态编码为稳定纯数字媒体条目 ID，对已有数据库条目立即生效，不改数据库 UUID、Lux `/api/v1` ID 或媒体源 ID；输入边界同时接受数字 ID 和历史 UUID。详情、父子目录、标准视频 URL、PlaybackInfo、视频/字幕/图片/下载入口、进度回调及已看/收藏接口均使用同一还原规则；URL/Path STRM 的原始 `Path` 和 SMB/FTP 解析行为不变。自动化回归覆盖数字 ID 与历史 UUID 的详情、播放及状态路径；真实 NextEmby 公网联调仍需部署后复测。
- 2026-09-04 LUX-234 公网外部代理播放修正：HAR 证据显示公网客户端会直接请求 URL 型 `.strm` 原始 `DirectStreamUrl` 中的内网 302 地址，因而没有发出代理可接管的 `/Videos/.../stream` 请求。Lux 现在继续在 `Path`/`MediaSources[].Path` 保留原始目标，同时让 URL/Path `.strm` 的 `PlaybackInfo.DirectStreamUrl` 使用标准带短期票据的 `/Videos/{数字ItemId}/stream` 入口；Qmby 等外部代理可从 `Path` 提取自己的映射，客户端请求也会回到当前公网代理域名。SMB/FTP 仍走 Lux 受保护解析入口；自动化回归覆盖标准入口、数字 ID、无头票据播放和原始目标不被 PlaybackInfo 读取。
- 2026-09-23 LUX-234 Emby 条目路径兼容修正：URL/路径型 `.strm` 的 Emby item DTO `Path` 现在返回已索引的 `.strm` 文件实际路径，以匹配旧 Emby；`MediaSources[].Path` 仍是 STRM 原始目标，其他播放字段不变。路径从授权条目选中媒体源关联的库根目录和相对路径构造，并拒绝绝对路径或含 `..` 的相对路径。`tests/strm.rs` 覆盖详情和列表 DTO；NextEmby/FNOS 的实际播放结果仍需部署后复测。
- 2026-09-23 NextEmby 播放交接复核：旧 Emby 抓包的 URL 型 `.strm` 流交接使用 302，并在直放 URL 中携带 `DeviceId`；Lux 原先返回 307 且漏带已从 PlaybackInfo 请求识别的 `DeviceId`。Lux 的 Emby 标准流入口现返回 302，签名 `DirectStreamUrl` 携带已知设备 ID；Lux 自有播放回退仍为 307。Reqable/FNOS 记录中的首次 403 后续有 302 与媒体 206，但 403 的具体发出层尚未由服务端日志确认，因此需部署后再次用 NextEmby 验证首帧与连续播放；自动化回归覆盖 302 和 DeviceId。
- 2026-09-05 Hills 1.8.0 Android HAR 兼容修复：Hills 在 `Sessions/Playing`、`Progress` 和 `Stopped` 请求中发送 JSON body，但错误声明 `Content-Type: text/plain`，导致播放回调返回 415。Lux 现在仅对这三个 Emby 播放回调按 JSON body 兼容解析，非 JSON body 仍返回 400；远端部署和 Hills 真机复测待完成。
- 2026-09-05 第三方播放器/NextEmby 播放身份兼容修复：Hills 1.8.0 的独立媒体请求只携带 Lux 短期 `luxPlayback...` 票据，且实测忽略 `AddApiKeyToDirectStreamUrl`，NextEmby 无法用自定义参数识别播放用户，因而在回源前记录 `User: unknown` 并拦截。Lux 现在对所有 URL/路径型 `.strm` 播放器在同一签名 URL 中补充标准 `UserId` 身份关联提示和本次标准 Emby token 的 `api_key`，并将 `AddApiKeyToDirectStreamUrl` 设为 `true`；该 `UserId` 提示使用 Lux 登录用户名，以兼容将无头媒体请求映射到本地用户名的代理，Lux UUID 仍只用于 `luxPlaybackUserId` HMAC 绑定。真正授权仍由 Lux 绑定条目、媒体源和用户的 HMAC 票据完成，不开放匿名媒体访问。本地文件和 SMB/FTP 解析源仍不携带长期 token。远端部署后需用 Hills 及其他目标播放器重新验证独立媒体请求。
- `cargo` 验证是在本机 `arm64` 上完成，不代表目标 x86_64 飞牛 NAS 性能或客户端兼容性。
- Web 的“已实现”仅表示代码路径和服务端静态集成已完成；当前 Chrome smoke 覆盖登录、筛选、播放、收藏、账户会话和管理流程，不等同于所有浏览器/编码格式兼容。
- LUX-193 的演员收藏属于 Lux Web 自有 API 和人物详情能力，不扩展 Emby `Persons` DTO 或 Emby `FavoriteItems` 语义；演员收藏的目标客户端兼容性尚未单独实测。
- LUX-121 兼容补齐：Emby `Views` 返回媒体库类型、`ChildCount` 和标准 `ImageTags.Primary`；条目详情同时返回本地徽标的 `ImageTags.Logo`，并通过 `/Items/{itemId}/Images/Logo` 提供标准图片读取；媒体库封面支持 `/Items/{libraryId}/Images/Primary` 及带索引、HEAD、ETag 和 ACL。尚待 VidHub UI 重新实测确认。
- 2026-09-28 LUX-281 HomeVideos Emby 契约：Emby `Views` 和 `Library/VirtualFolders` 将其他视频库报告为 `CollectionType=homevideos`；视图 `ChildCount` 只计算该库的 VIDEO。普通视频条目返回 `Type=Video`、`MediaType=Video`，`IncludeItemTypes=Video` 和未指定类型的库搜索可见视频；库根和父目录浏览可混合返回 FOLDER/VIDEO。Emby `Sessions/Playing/Progress` 保存 VIDEO 进度，`Users/{userId}/Items/Resume` 返回未看完视频。`tests/mixed_library_api.rs` 与 `tests/resume_favorites.rs` 覆盖协议行为；尚未用 VidHub、SenPlayer 等真实客户端 UI 单独复测 HomeVideos。
- 2026-08-28 混合媒体库兼容修复：所有 Emby 客户端在混合库 DTO 中统一收到 `CollectionType: null`，并通过 `TypeOptions` 表示电影和剧集类型；这是 Emby 兼容的历史返回形状，避免 Yamby、VidHub 等客户端丢弃混合库。服务端不再按客户端名称分流；`tests/mixed_library_api.rs` 覆盖普通 Emby、VidHub 和 Yamby。
- Emby `GET /Library/VirtualFolders` 现返回接近官方 `VirtualFolderInfo` 的完整结构：`Id`、`Guid`、`ItemId` 使用同一个稳定媒体库 ID，`LibraryOptions` 包含 `PathInfos`、按电影/剧集类型拆分的 `TypeOptions`、Lux 当前图片策略、NFO 本地元数据策略、字幕语言和播放恢复阈值。Lux 没有等价 Emby 刮削器时，metadata/image fetcher 数组保持为空；尚未以目标第三方客户端真实 UI 复测该管理端点。
- Emby `GET /Persons` 已支持 `Recursive`、`Fields`、`SortBy=Name|SortName|DateCreated`（`SortName` 按人物姓名排序）、`SortOrder` 和任意正整数 `Limit`；返回去重后的演员 `Items`、`TotalRecordCount` 及 `DateCreated`，顶层结构与 Emby 一致且不额外返回 `StartIndex`。人物 DTO 使用 Emby 的 `Type: "Person"`，并补齐 `ServerId`、`ImageTags` 和 `BackdropImageTags`。支持根路径和 `/emby` 前缀、Emby token/API Key、媒体库 ACL，并在服务启动后台回填已有 `people.json` 关系到人物索引。`tests/people_api.rs` 已覆盖共享 API Key、跨条目聚合、字段投影、排序、超大 Limit、前缀和回填；尚未以目标第三方客户端真实 UI 复测。
- 2026-10-01 AVdb 兼容请求复核：AVdb 对 `GET /Persons` 发送 `SortBy=SortName`，并对 `GET /Users/{userId}/Items` 发送 `Limit=0&EnableTotalRecordCount=true` 读取媒体库总数。Lux 将 `SortName` 作为人物姓名排序别名；计数请求返回空 `Items` 和完整 `TotalRecordCount`。当时该 Items 路由未启用总数时的零 Limit 仍返回 400；后续 CineChill 兼容记录补充了另一种零 Limit 用法。`tests/people_api.rs` 与 `tests/catalog.rs` 覆盖 AVdb 请求。报错环境当时运行 Lux 0.5.10；部署后的 AVdb 页面复测待完成。
- 2026-10-01 CineChill 1.0.0.75 Emby 兼容：观察到 `GET /emby/Items?Recursive=true&IncludeItemTypes=Series&Limit=0&UserId=...` 未携带 `EnableTotalRecordCount`，Lux 0.5.11 此前因此返回 400。普通 `/Items` 列表现在将这种零 Limit 按最多 1000 条的首个分页处理；`EnableTotalRecordCount=true` 仍返回空 `Items` 和完整总数。`tests/catalog.rs` 覆盖根 `/emby/Items` 与 `UserId` 查询形状。
- 人物关系快照恢复若无法唯一匹配当前媒体源，不再每次启动重复告警；快照会原子移动到 `/config/metadata/quarantine/people-relations/`，对应 `person_credits` 运行时索引会被清理。后续媒体源路径或指纹恢复后，人物索引重建会重新匹配并将快照回迁到活动 metadata 目录；多候选或仍无候选时继续保留在隔离目录，不会强行关联。
- Emby `GET /Persons/{personIdOrName}` 已与人物列表 DTO 对齐，优先按人物 ID、未匹配时按精确姓名查询，并支持 `/emby` 前缀、`Fields`、共享 API Key、用户媒体库 ACL 和人物图片标签；为兼容 MDC，`GET/HEAD /Items/{personId}` 也返回相同人物 DTO，`POST /Items/{personId}` 接收 MDC 提交的演员元数据并更新可访问媒体库中的人物关系后返回相同 DTO，`POST /Items/{personId}/Images/Primary` 接收 MDC 的 Base64 演员头像（也兼容 Emby 原始图片二进制，并按解码后的实际 JPEG/PNG/WebP 签名识别格式，即使 Content-Type 声明不准确）并返回 `204 No Content`，已鉴权的无 tag `Primary` 人物图片请求同样受支持。Lux Web 提供受 session/API Key 保护的 `GET /api/v1/people/{personId}` 人物详情，供人物详情页读取。人物详情不因缺少简介或头像而返回空响应；MDC 元数据和头像 POST 兼容已由 `tests/people_api.rs` 覆盖，尚未以目标第三方客户端真实演员刮削流程复测。
- Harbor 1.4.6 兼容修复：Emby 媒体库自身的 `/Users/{userId}/Items/{libraryId}` 详情现在返回 `CollectionFolder`，并复用媒体库启用状态和 ACL 校验；本机 Harbor 真实 UI 已验证可进入库并显示条目。
- 2026-08-10 Emby 目录兼容修复：`Items/Latest` 默认按 `GroupItems=true` 返回电影/剧集根条目，剧集与季度 DTO 补充 `ChildCount`/`RecursiveItemCount`；`ParentId` 现在支持媒体库、剧集和季度，并覆盖剧集单集查询。`tests/series_api.rs` 已加入协议回归覆盖；网易爆米花真实设备复测仍待完成。
- 2026-08-11 网易爆米花 2.15.3 DTO 兼容修复：已观察到客户端可登录并加载部分首页，但尚未进入播放会话。Emby 条目现补齐 `SortName`、`SeasonId`、`IndexNumber`、`PremiereDate` 和 `ProviderIds`，季/集层级的标准字段已有协议回归覆盖；完整首页、详情页和播放仍待重启服务后的真实设备复测，不据此宣称完全兼容。
- 2026-08-11 网易爆米花首页链路修复：补齐 Emby 用户虚拟根目录 `/Users/{userId}/Items/Root`、`/Items/Root?userId=...` 和 `CollectionFolder` 子项，修正媒体库范围 `Items/Latest` 将季/集误当成最新根条目的问题；协议回归已覆盖，真实设备首页复测仍待完成。
- 2026-08-14 网易爆米花 2.15.3 搜索兼容修复：客户端通过 Emby `/Users/{userId}/Items?SearchTerm=...` 搜索时，服务端此前忽略 `SearchTerm` 并返回未过滤目录，导致搜索页显示无关条目；现已接入标题、原始标题和别名搜索并执行 ACL。重启本机 ARM64 服务后，爆米花 macOS UI 搜索“鬼吹灯之南海归墟”返回匹配条目，不再返回未过滤目录。
- 2026-08-12 网易爆米花媒体库列表 DTO 对齐：针对其实际请求的 `SortBy=DateCreated,SortName`、`Fields=BasicSyncInfo,ChildCount,RunTimeTicks,CommunityRating,PremiereDate,ProductionYear,CanDownload`，列表响应现在省略未请求字段和空值，返回 `SupportsSync`、UTC ISO `PremiereDate`、无播放位置时不返回 `PlayedPercentage`，并批量返回 `Logo`、`Thumb`、`Banner`、`Disc` 与全部背景图标签；电影 `ParentId` 由扫描建立的物理目录条目提供。脱敏协议回归已覆盖，网易爆米花真实设备刷新复测仍待完成，不据此宣称完全兼容。
- 2026-08-14 Filmly 2.12.3 剧集详情集列表 DTO 对齐：针对真实请求 `Fields=BasicSyncInfo,Overview,ProviderIds,Path,Size,People,RuntimeTicks,Chapters,MediaSources,CanDownload`，剧集单集在没有独立海报时将本地 `-thumb` 映射为 `ImageTags.Primary`，补齐 `SupportsSync`、Overview、ProviderIds、SeasonName、ParentThumbItemId、Size/Container/Bitrate、People 空集合，并在 `MediaSources` 内返回 `MediaStreams`。`tests/series_api.rs` 已覆盖脱敏请求和关键字段；真实安卓设备复测仍待完成，不据此宣称完全兼容。
- 2026-08-14 Filmly Episode 媒体流 shape 进一步对齐参考 Emby：集列表在请求媒体源时保留 `PremiereDate`，媒体源补齐 `SupportsProbing`，媒体流补齐 `AttachmentSize`、`IsAnamorphic`、`Protocol` 和 `SupportsExternalStream`，并由剧集协议回归锁定；远端设备仍需重新部署后复测。
- 2026-08-14 Filmly 图片兼容修复：实测 Android/Filmly 图片加载不携带 Emby token，且部分集只有 `THUMB` 图片却在 DTO 中作为 `ImageTags.Primary` 使用，导致 `/Items/{id}/Images/Primary` 返回 401/404。Emby 图片端点现在在 Primary 无 Poster 时回退到 Thumb，覆盖带 tag、无 tag 和已认证请求；`tests/series_api.rs` 已加入三种路径回归，真实设备需部署后复测。
- STRM 兜底图片兼容修复：没有刮削器、刮削器无候选或候选没有主图时，启用 STRM 截图会生成同一文件并同时登记为 `POSTER` 与 `THUMB`，因此 Emby `ImageTags.Primary`、`Thumb` 和 Lux Web 海报入口都能读取；相关数据库迁移、无刮削器集成回归和共享文件删除保护已覆盖，目标第三方客户端需部署后复测。
- 2026-08-14 Filmly 详情状态请求补齐：`Shows/NextUp` 现在按请求的 `SeriesId` 过滤，并遵守 `EnableTotalRecordCount=false` 的分页 shape；季度列表请求 `Genres` 时补齐 `Genres`/`GenreItems` 空集合，避免客户端收到错误剧集状态或不完整季度 DTO。
- 2026-08-14 Filmly Android 详情页根因定位：部分媒体源的 `MediaStreams[].Language` 为 JSON `null` 时，爆米花详情页显示“尝试连接时发生错误”；该日期的临时方案曾仅将剧集分集接口对 Filmly User-Agent 的空语言规范化为 `"und"`。该方案已由 2026-08-28 的统一媒体流序列化修复取代。
- 2026-08-28 Filmly Android 详情页兼容修复：媒体探测结果中的空白/缺失流语言统一输出为 `"und"`，缺失/空白 `DisplayTitle` 按流类型输出 `Video`、`Audio`、`Subtitle` 或 `Unknown`；规则位于统一 Emby `MediaStream` 序列化入口，覆盖分集列表、详情和媒体源响应，不再依赖客户端 User-Agent 后处理。`tests/series_api.rs` 已覆盖空标题的 Filmly 与 VidHub 分集响应。
- 2026-09-23 Hills Android 媒体轨道细节补齐：Emby `MediaStreams[].DisplayTitle` 在可用时组合语言、编码、声道布局及字幕 SDH 等原始标题；ffprobe 的 `hearing_impaired` disposition 写入 `IsHearingImpaired`，其他已解析音频字段继续作为结构化字段返回。DTO 与 probe 回归已覆盖；部署后的 Hills 真机复测待完成。
- 2026-09-24 Hills Android 视频源名称对齐：Emby `MediaSources[].Name` 现在优先使用该源文件的 basename，完整媒体库路径不进入 DTO；`MediaStreams[].DisplayTitle` 在视频标题为空或仅为 `Video` 时显示媒体源质量标签（如 `2160p`），已有标题未包含该标签时也会前置补上。DTO 回归已覆盖；部署后的 Hills 真机复测待完成。
- 2026-08-11 Filmly 2.12.3 首页请求修复：`/Users/{userId}/Items` 现在支持 `ExcludeItemTypes`，未指定递归和类型时按 Emby 根层级返回电影/剧集，列表 DTO 补充用户 `CanDownload` 和请求的 `Chapters` 字段；已用真实请求参数加入剧集层级协议回归，真实设备刷新复测仍待完成。
- 播放兼容修复：本地源的 Emby `Container` 使用真实文件扩展名，播放 URL 由 `MediaSourceId` 定位文件并兼容复合容器旧后缀；`attached_pic` 不再暴露为视频轨。自动化播放/探测回归已覆盖 MKV 和 MP4 路径，VidHub 已实测本地 MKV 直放。
- 播放会话失活保护：若第三方客户端异常退出、网络中断或未发送 `Stopped`，`PLAYING`/`PAUSED` 会话在连续 90 秒没有事件后从 Emby `GET /Sessions`、管理员控制台和 Web 播放状态中隐藏；显式 `Stopped` 仍立即清理活动会话。
- LUX-091 下载回归已覆盖 Lux/Emby 的 GET/HEAD 单资源响应、Range/文件名响应，以及 `.strm` 远程资源流式转发；尚未完成第三方客户端的真实下载 UI 实测，因此不据此宣称 Infuse、VidHub 或 SenPlayer 下载兼容。
- LUX-160 通用 `.strm` 解析回归已覆盖路径目标的 `PlaybackInfo` Lux 入口、受监督解析器 RPC 和 307 转发；尚未完成目标客户端现场配置与播放实测，不据此宣称客户端兼容。
- LUX-161 允许本地绝对路径型 `.strm` 直接指向媒体库根目录之外的可读普通文件，无需额外配置；专项回归覆盖 Web/Emby 视频入口的 Range 响应和原始 `.strm` 内容保持不变。本机 ARM 架构验证为 `arm64`；部署后仍需用实际 Web、Emby 和第三方播放器复测，不能仅凭服务端测试宣称客户端兼容。
- LUX-151 IP 归属地只扩展 Lux 管理员 Web 仪表盘的 `nowPlaying` 数据，不改变 VidHub、SenPlayer 或 Infuse 的 Emby 兼容接口；Hiofd 出站可用性和归属地准确性尚未做目标 NAS 现场验证。
- LUX-165 图片资源布局回归：Rust 集成测试已验证新下载图片写入 `/config/metadata/library/<shard>/<item-id>/`，Lux/Emby 图片端点可读取该路径，媒体目录本地图片仍可读取，且删除仅允许两类受保护根目录；这属于服务端协议回归，不替代 VidHub、SenPlayer 或 Infuse 的真实客户端复测。
- 2026-09-10 分集 FANART 图片兼容修复：分集剧照历史上使用 `*-thumb` 旁车名以兼容 Emby，但不得与 FFmpeg 的 THUMB 索引共享文件所有权。新 FANART 写回统一使用 `*-fanart`，FFmpeg 新生成的缩略图使用 `*-thumbnail.jpg`，历史 `*-thumb` 仍可读取。启动迁移会将已有分集 FANART 的稀疏索引压缩为从 0 开始，启动修复会为已有的 FANART/THUMB 同路径记录创建独立 THUMB 副本并更新索引，不删除原图。`tests/image_writer.rs`、`tests/metadata_selection.rs` 和 `tests/thumbnails.rs` 已覆盖路径保护、元数据选择、历史冲突修复及迁移回归；这属于服务端图片存储行为，部署后需重新打开受影响剧集确认客户端缓存已刷新。
- LUX-202 元数据资源布局回归：新生成或回写的电影、剧集、季、集 NFO 和 Lux 管理图片默认写入媒体目录旁车；策略开启时同一份 NFO/图片额外原子镜像到 `/config/metadata/library/<shard>/<item-id>/`，图片数据库路径仍指向媒体目录，删除图片会清理镜像。全局和媒体库覆盖的策略 API 与 Web 管理开关已有回归测试；这属于服务端存储行为，不改变主刮削器、备用刮削器或补充刮削器的选择逻辑。
- 本地 NFO 派生缓存回归：详情接口只读取数据库快照；快照损坏或过大时会清理该派生行并继续返回基础条目，演员关系或人物头像损坏时保留演员文字信息并由 Web 使用人物占位图标。该行为已由 `tests/catalog.rs`、`tests/metadata.rs` 和人物单元测试覆盖，尚未替代第三方客户端现场复测。
- LUX-166 元数据对象路径回归：Rust 路径契约测试已验证 `collections`、`genres`、`studios`、`tags` 的展示名桶、provider/object ID 身份和越界拒绝；本任务不改变客户端 API 行为。
- LUX-167 元数据对象快照回归：合集刷新协议测试已验证数据库关系更新后生成 `collection.json`，快照写入失败映射为可重试的服务错误；genres、studios、tags 尚无在线对象数据源，因此仅验证共用存储能力。
- 2026-08-28 VidHub 长时间播放恢复兼容：Emby 直放入口的短期 HMAC 票据有效期延长至 12 小时，覆盖 VidHub 暂停、切后台或网络恢复后复用播放地址的场景；该期限只保护重新进入 Lux 播放入口的请求，不限制已建立的上游直连播放时长。`src/application/playback/session.rs` 增加了有效期回归测试，远端实例需重新部署后复测。
- 2026-12-06 Lux 客户端平台身份识别修复：`/api/v1/playback/sessions/{id}/events` 与 `/api/v1/items/{id}/progress` 在携带客户端令牌（`X-Lux-Token` / `X-Emby-Token` / `Bearer`）时不再硬编码 `"Lux"` / `"Web"`，而是结合 `access_tokens` 设备信息与 `User-Agent`（`LuxPlayer/<ver> (<platform>)`，含 `AndroidTV` → `Android TV`）记录真实设备与细分平台客户端名（`Lux iOS` / `Lux iPadOS` / `Lux Android` / `Lux Android TV`）；登录与设备清单同步按上述规则识别 `deviceType`（非 Lux 客户端仍回退 `EMBY`），浏览器 `lux_session` Cookie 请求保持原有 `"Lux"` / `"Web"` 标识。`tests/api_web/web_playback.rs` 与 `src/auth/emby.rs` 已加入自动化回归覆盖，真机联调待客户端同步改造后复测。

## LUX-025 本机探针进度（2026-08-02）

| 客户端 | 本机发现 | 已观察到的流程 | 当前结果 |
|---|---|---|---|
| VidHub 2.1.8 | 已安装并运行 | 已完成 Emby 添加服务器、登录并进入 Lux 空媒体库 | 添加服务器/登录通过；旧探针发生在 `Views/Resume` 实现前，当前服务端已有对应路径和自动化测试 |
| SenPlayer 6.0.6 | 已安装 | 修复后已完成服务器加载、认证、`Users/:userId`、Views、Resume 和 Items 请求；电影页已显示 16 个条目（服务端总数 22） | P0 连接/登录和电影列表浏览通过；详情、播放、进度、收藏、字幕和多版本尚未实测 |
| Infuse | 未发现已安装应用 | 无法开始本机 UI 探针 | 未测试，需安装后再测 |

本次 VidHub 探针使用临时本机 ARM 服务 `127.0.0.1:18099`，未记录密码、token、Cookie、用户 ID 或真实媒体数据。

## VidHub 最新 ARM64 实测（2026-08-03）

VidHub 2.1.8（macOS arm64）连接本机独立 ARM64 实例 `http://127.0.0.1:18612`，服务端镜像为 `lux:arm64-local`（revision `83b5977`），使用临时媒体库和有效 MP4 夹具。真实 UI 流程如下：

| 流程 | 结果 | 证据 |
|---|---|---|
| 添加服务器并登录 | 通过 | VidHub 显示 `Lux ARM64 Full Smoke Emby - http://127.0.0.1:18612` 并进入库首页 |
| 媒体库浏览 | 通过 | 显示 `VidHub Smoke Movies` 和 `VidHub Valid 2024` |
| 条目详情 | 通过 | 详情页显示标题、年份和播放入口 |
| 本地 MP4 直放 | 通过 | VidHub 播放器进入 `VidHub Valid` 播放页面；初始 10 字节伪 MKV 的失败提示属于无效测试夹具，换成有效 MP4 后播放成功 |
| 收藏/已观看 | 通过 | UI 开关操作后，Lux API 返回 `isFavorite=true`、`isPlayed=true`、`playCount=1` |
| 播放位置上报 | 未观察 | 30 秒 MP4 播放并退出后，服务端 `positionTicks` 仍为 0；不把服务端接口测试当作真实客户端进度证据 |

本次测试没有记录密码、token、Cookie 或真实媒体数据。字幕、多版本和 Infuse 仍未完成真实客户端实测。

VidHub 2.1.8 登录后请求序列（动态用户 ID 已脱敏；这是服务端实现 `Views/Resume` 前的历史探针）：

| 方法 | 路径 | 状态 | 结果 |
|---|---|---:|---|
| GET | `/emby/Users/:userId/Views` | 404 | 未实现的媒体库视图路径 |
| GET | `/emby/Users/:userId/Items/Resume` | 404 | 未实现的继续观看路径 |

这组 404 只代表当时运行的服务端版本，不代表当前源码状态。当前源码已提供这两条路径；`tests/acl.rs` 覆盖 `Views`，`tests/resume_favorites.rs` 覆盖 `Items/Resume`。上述最新 ARM64 实测已补充真实客户端浏览、详情、播放和用户状态证据。

## VidHub 播放进度回传实测（2026-08-05）

VidHub 2.1.8（macOS arm64）连接当前 Mac 地址 `http://192.168.50.108:8097`，使用包含回调字段兼容和 `PlaySessionId` 响应修复的工作树构建。此前保存的 `192.168.50.113:8097` 已失效，切换地址后客户端重新加载媒体库。

本次明确选择了二毛条目的本地 4K 标记 MKV 媒体源；Lux 收到的直放路径为脱敏后的 `/emby/Videos/:itemId/:mediaSourceId/stream.mkv`，没有请求 `.strm` 外部地址。客户端实际播放画面后，服务端结构化日志和 SQLite 均观察到：

| 流程 | 请求 | 状态/结果 |
|---|---|---|
| 建立播放 | `POST /emby/Sessions/Playing` | `204`，位置 0 |
| 播放进度 | 多次 `POST /emby/Sessions/Playing/Progress` | 均 `204`，位置从 `126000000` 增长至 `861670000` ticks |
| 停止播放 | `POST /emby/Sessions/Playing/Stopped` | `204`，最终状态 `STOPPED` |
| 客户端读回 | `GET /emby/Users/:userId/Items/Resume` | `200`；VidHub 详情页显示“继续播放” |

最终数据库记录绑定到该本地 MKV 的 `media_source_id`，`user_item_state.position_ticks=861670000`；播放会话的 `state=STOPPED`。该实测证明 VidHub 播放、退出停止和继续观看进度回传链路已打通。文件名中的 `2160p` 只属于媒体源标签，本机 ffprobe 对该夹具实际识别为 1920x1080 H.264，属于现有测试媒体内容差异。

SenPlayer 6.0.6 的历史实测结果：服务器已添加，但客户端重复请求 `POST /emby/Users/AuthenticateByName`，服务端均返回 `200`；客户端随后显示“未能读取数据，数据已丢失”，没有继续请求 `System/Info`。2026-08-06 真实 UI 重试捕获到认证后的 `GET /emby/Users/:userId`；该路由此前缺失，请求落入 Web 前端 fallback 并返回 HTML 200，正是客户端 JSON 解析失败的直接原因。补齐路由后，列表接口按请求的 `Fields` 省略未请求的 `MediaSources/MediaStreams`，并将服务监听到 SenPlayer 实际使用的 `192.168.50.108:8097`；真实 UI 已进入“我的媒体”，电影页显示 16 个条目，服务端总数为 22。

2026-08-07 SenPlayer 6.0.6 播放复测：客户端请求的脱敏路径为 `/emby/videos/:itemId/stream.mkv%3F...`，Lux 返回 `307` 并将 `.strm` 的外部地址放入 `Location`，不代理媒体字节；SenPlayer 播放器显示真实画面并以约 2.3 MB/s 读取，SQLite 播放会话记录为 `PLAYING`。未记录 token、Cookie、真实 `.strm` URL 或用户数据。

### 可重复的本地协议探针

`tools/compatibility-probe/probe.py` 可对本机 Lux 运行一次脱敏协议序列：

1. `System/Info/Public`
2. `Users/Public`
3. `Users/AuthenticateByName`
4. 带 token 的 `System/Info`、`System/Ping`
5. `Sessions/Logout`
6. logout 后再次访问 `System/Info`，应为 `401`

密码通过 `LUX_PROBE_PASSWORD` 注入，token 只在进程内使用；输出只包含路径、状态码和响应字段摘要。该工具用于协议回归，不等同于 VidHub、SenPlayer 或 Infuse 的真实客户端兼容性结论。

## TMDb 电影 NFO 字段（2026-09-30）

电影手动识别或完整刮削时，Lux 将 TMDb 能提供的评分、发行信息、类型、国家、制片公司、合集、官网、外部 ID、crew、演员和预告片写入 Emby/Kodi 风格 NFO；演员按 provider 顺序最多写入 100 人，不生成缺失的 IMDb/TVDb/Douban 人物 ID。有 IMDb ID 时写 `<id>`，有官网时写 `uniqueid type="official website"`。`sorttitle` 和 `dateadded` 从 Lux 数据库的 `sort_title` 与 UTC `added_at` 补入，但既有 NFO 值优先。未知 XML 字段保留。仅因为已有 NFO 缺少这些丰富字段，不会额外创建 `FILL_MISSING` 刮削任务；下一次真实元数据刮削会请求完整详情。

Rust 回归由 `tests/metadata_selection.rs`、`tests/nfo_writer.rs` 覆盖；它们证明代码序列化与合并合同，不代表某一台已部署 Lux 与 Emby 的现场文件对比。

## 本地探测 NFO `fileinfo/streamdetails`（2026-09-30）

成功的本地电影探测会把实际探测到的视频、音频和字幕轨写入主媒体 source 对应的 NFO，并按媒体库策略同步配置卷镜像。重复探测会替换旧 streamdetails，同时保留 NFO 其他字段。宽高、codec、帧率、aspect、语言、声道、采样率、默认/强制标志和时长都来自 Lux 探测结果；`.strm` 仅使用旁车数据供播放信息读取，不据此生成本地 NFO 技术信息。

回归由 `tests/probe.rs` 与 `tests/nfo_writer.rs` 覆盖，包含真实媒体 source 的 NFO 回写、重探测去重、镜像同步和 `.strm` 不写回；尚未部署到实际媒体库与 Emby 对照验证。

## LUX-537：Emby 鉴权来源优先级（2026-10-14）

依据官方 [Emby 4.10.1.0 ARM64 发布包](https://github.com/MediaBrowser/Emby.Releases/releases/tag/4.10.1.0) 的临时原生实例实测：在 `/System/Info` 和 `/Users/{user_id}/Items/{root_item_id}` 对比有效/无效用户 token、静态 key、不同 URL 顺序与普通用户权限；`/emby` 前缀详情结果一致。安装包 SHA256 为 `12974f6833d01953733274b52d4396200cf8ff7852135eb8ed91b27fe0b68281`。凭据含义参考官方 [API Key 认证](https://dev.emby.media/doc/restapi/API-Key-Authentication.html) 与 [用户认证](https://dev.emby.media/doc/restapi/User-Authentication.html)；下面的优先级与重复参数结果来自运行时实测，不能仅从官方文档或 2018 年历史源码推断，也不声称覆盖其他 Emby 版本。

标准来源按以下顺序选择首个非空凭据：

| 优先级 | 来源 |
| --- | --- |
| 1 | HTTP header `X-Emby-Token` |
| 2 | query `X-Emby-Token` |
| 3 | `X-Emby-Authorization` 的 `Token`，其次 `Authorization` 的 `Token` |
| 4 | HTTP header `X-MediaBrowser-Token` |
| 5 | query `api_key` |

authorization 两个 header 的比较只实测了都含非空 `Token` 的情况。Lux 在前一个 header 没有非空 `Token` 时继续读取后一个；该细节不声称已完成 Emby 对照。

不同 query 名称各自代表来源，不再作为同一 Serde 字段参与反序列化。选中后仍由既有服务验证身份和权限；标准 token 无效返回 401，不尝试低优先级凭据。不同来源不要求值相同，不合并权限。普通用户 query token 与代理补入的管理员 key 并存时，仍使用普通用户权限。

| 请求组合 | 标准 token 鉴权结果 |
| --- | --- |
| query `X-Emby-Token=U&api_key=U` | 接受 U，不再返回重复字段 400 |
| query `X-Emby-Token=U&api_key=K`，任意顺序 | 使用 U 的身份 |
| query `X-Emby-Token=无效&api_key=K` | 401 |
| query `X-Emby-Token=&api_key=K` | 使用 K |
| query 同名 `api_key` 两次，即使值相同 | 401 |
| 更高优先级有效 header / query `X-Emby-Token` 与重复 query `api_key` | 使用高优先级来源 |

U 表示有效用户 token，K 表示有效静态 key。query 名称大小写不敏感；同一来源的重复出现不会取首值或末值。非鉴权参数保留原编码、顺序与原有重复参数语义，例如媒体入口重复 `MediaSourceId` 仍取首值。根路径和 `/emby` 下的受保护路由统一处理，涵盖 GET/HEAD/POST、详情、列表、Counts、搜索、图片、PlaybackInfo、登出与媒体入口。公开发现、Ping、公开用户和密码登录沿用原规则，不因为未使用的 query token 重复而拒绝请求。原生 `/api/v1` 的鉴权规则不变。

实测 Emby 不把 query `apiKey` 或 query `X-MediaBrowser-Token` 当作标准来源。为保留现有 Lux 客户端合同，Lux 将它们作为所有标准来源为空时的扩展回退；历史 `X-Lux-Api-Key`、`X-Emby-Authentication` 和 Authorization 的 Bearer/原始 token 也仅作扩展回退。选中的 query token 按原始凭据处理，不把其中的 `Bearer ` 或 `Token=` 当作 header 语法。

共享管理员静态 key 的 query 回退只允许只读媒体请求：`/api/v1` 下的 stream/download/image/subtitle/hls 路径，
以及 Emby 媒体路径（`/Videos/...`、`/emby/Videos/...`、`/Audio/...`、`/Items/.../Images/...`）。`/api/v1/auth/me`、
`/api/v1/items`、`/Search/Hints` 等非媒体路径必须改用 header 或 Bearer，query 中的 key 不再被接受。共享 key 没有用户身份，
因此媒体流请求不参与按用户的并发播放准入；它仍不能写入播放 URL 或读取管理员端点。

请求内选中的凭据只在 Emby 路由内部传递，外部同名内部 header 会被清除；该内部 header 不会转发给插件，也不会作为 header 输出到响应或日志。既有用户、媒体库 ACL 与 HMAC 播放票据验证保持不变；签名播放票据继续使用原有独立授权路径。PlaybackInfo 使用实际选中的用户 token 生成 `.strm` 签名播放 URL，低优先级 Lux key header 不再抑制它；管理员共享 key 仍禁止写入播放 URL。

本机验证（Toshiba 已挂载，macOS `arm64`，所有 Cargo 命令使用 `CARGO_TARGET_DIR=/Volumes/Toshiba/mywork/Lux/target`）：

- 修复前回归明确复现不同 query 名称但相同 token 返回 400；统一提取后通过。播放 URL 补充回归也先复现用户 token 丢失，再修复；公开发现/密码登录边界回归先复现 401，再修复。
- 11 个相关 integration target 共 27/27 通过，新增凭据解析单元测试 3/3 通过。收尾再次运行 `emby_auth`、`strm`、`playback`、`web_playback`、`subtitles`、`strm_resolver_playback`、`shutdown`，共 17/17 通过。
- `cargo build --locked`、`cargo fmt --all -- --check`、`cargo clippy --locked --all-targets --all-features -- -D warnings` 与 `git diff --check` 通过。
- 第一轮 `cargo test --locked --all-targets` 在 `shutdown` 停止：1451 通过、1 失败、44 ignored。单独复现启动错误为 `AddrInUse`，本机已有 Lux 占用默认 UDP 7359；只对测试临时设置 `LUX_DISCOVERY_BIND_ADDR=127.0.0.1:0` 后，shutdown 通过，原服务未停止或重启，代码默认端口不变。
- 在该临时发现端口下重跑全量，库测试 858 通过、1 失败、22 ignored；失败是项目此前已记录的 `application::playback::hls::tests::emby_init_and_segment_share_the_requested_generation`，在 `src/application/playback/hls.rs:2290` 遇到 `Superseded`。该用例第一轮全量通过、第二轮失败、随后单独运行通过，HLS 文件本任务未修改。全量完成门保留失败，不能由定向通过或单跑通过替代。

本次没有推送或部署，不代表 NanShare/Caddy/Hills 的已部署链路已通过实机验证；也不外推 NAS/x86 或其他 Emby 版本的结果。

## LUX-551：Emby 路径大小写不敏感（2026-10-16）

Lux 在根路径和 `/emby` 前缀下，对已注册 Emby 路由的静态路径片段按 ASCII 大小写不敏感匹配。动态路径参数和 query 保持原值；Lux 原生 `/api/v1` 路由不做此归一化。大小写混合的发现、密码登录和带 query token 的用户接口由 `tests/emby_system.rs` 覆盖；路径归一化单测验证动态片段与 query 保留，以及原生 API 路径不变。

媒体详情页使用的 `GET /items/{itemId}` 与大小写不敏感的 Emby `Items/{itemId}` 路由相同。浏览器以 `Accept: text/html` 打开此地址时保留小写路径并交给 Web SPA fallback；JSON 请求仍归一化到 Emby 接口。回归由 `tests/web_static.rs::media_detail_navigation_is_served_as_html_while_json_uses_emby` 覆盖。

这是本机自动化服务端验证，不代表 MoviePilot 插件或第三方播放器的实机链路已经复测，也不代表 FNOS 已部署此版本。

## 虚拟“合集”媒体库排序（2026-10-18）

当当前用户至少能看到一个全局合集时，虚拟媒体库 ID `00000000-0000-7000-8000-000000000538` 可通过
`GET/PATCH /api/v1/auth/library-order` 读取和保存顺序。它与普通媒体库共用管理员/个人顺序策略，Web
`GET /api/v1/libraries`、Emby `Views` 和登录响应中的 `OrderedViews` 按同一有效顺序排列。没有可见合集的用户
仍不能提交该 ID。合集保持虚拟库身份，不会加入物理媒体库 ACL，也不会改变合集成员的来源库权限过滤。

## LUX-584 至 LUX-591：扫描后处理诊断与重试（2026-10-18）

`scan_jobs.status=COMPLETED`、`JOB_COMPLETED` 和 `ScanCompleted` 继续表示索引完成；本次不增加扫描状态或数据库迁移。后处理失败仍进入 `COMPLETED/IDLE`，但保存稳定错误码 `POSTPROCESSING_FAILED`，重试开始和最终成功时清除。已完成的目标阶段保留，恢复时继续处理未完成阶段。

管理员扫描列表与详情附加布尔字段 `hasPostprocessingIssues`、`canRetry`。历史任务即使 `error=NULL`，仍可由目标阶段的 `PENDING/FAILED`，或 workflow 2/3、format 3 的未就绪目标检查点识别问题；无需重写旧数据。列表支持可选 `hasPostprocessingIssues=true/false`，与既有 `status` 条件组合，并在数据库分页前筛选。现有分页上限、状态白名单及其他消费者的扫描 DTO 保持原合同。

`canRetry` 与重试入口共用资格判断：检查同库同类型活动任务、旧队列待处理工作及未完成目标；只有终态目标的正常完成任务没有重试入口。后处理重试还在事务内复核条件，竞争或重复请求返回 `409`，不会退回新建全库扫描。保留的 Manifest 检查点继续使用原任务 ID；缺少或不能恢复的旧检查点仍沿用既有迁移恢复路径，新建 Manifest 并承接未完成目标。GET 的能力标记是读取时快照，POST 仍负责校验当前状态。

Web 将这些任务显示为“已完成，有问题”，提示“索引已完成，后处理未完成”，使用 `canRetry` 控制重试。全局问题筛选包含扫描及元数据任务。展开原因时按需读取有界的 WARN/ERROR 事件，只显示稳定错误码与已知文案，不显示原始事件详情；日志缺失或读取失败仍保留重试入口。重试成功刷新任务并清除旧原因缓存，进入“后处理进行中”状态。

诊断按页批量读取，目标检查按三个阶段分别使用既有部分索引；查询次数与实际 SQLite 查询计划已有回归覆盖。该证据不等同于 NAS 性能测量。

### 本机验证

环境为 Toshiba 挂载盘、macOS `arm64`；全部 Cargo 命令使用 `CARGO_TARGET_DIR=/Volumes/Toshiba/mywork/Lux/target`。PostgreSQL 为一次性本地 PostgreSQL 16 容器。各增量的失败在实现前复现，详见 LUX-DEVELOPMENT.md 的 LUX-584 至 LUX-589。

| 检查 | 结果与边界 |
| --- | --- |
| 后处理与旧 workflow 定向回归 | 后处理 9/9、重试及旧 workflow 7/7 通过；覆盖保留错误码、清除错误、检查点恢复、已完成阶段保留、重复请求及活动冲突。两组不合并计数。 |
| 最终诊断回归 | 查询计划、SQLite 诊断矩阵、PostgreSQL 诊断矩阵 3/3 通过；包括历史空错误码、未物化检查点、批量查询次数与分页前筛选。 |
| PostgreSQL 后处理 | `cargo test --locked --test postgres_database postprocessing -- --ignored --test-threads=1`：2/2 通过。 |
| 管理员接口 | `job_events_api`：2/2 通过，覆盖列表/详情能力、WARN 原因、筛选分页、409 竞争拒绝和 202 恢复。回环测试客户端显式禁用本机系统代理；原有代理干扰已在基线复现。 |
| 扫描完整 target | `scanning_jobs`：89 通过、2 失败；两项失败均在干净基线 `8b019cef` 以相同断言复现，见下文。 |
| Web 定向 | `admin-operations.test.tsx`：27/27 通过；冻结依赖安装、TypeScript/production build 通过。 |
| 真实浏览器 | Chromium 使用构建产物与受控 API fixture 验证警告、WARN 原因、混合问题筛选、重试后 POSTPROCESSING 和旧原因缓存清除；390px 宽度无横向溢出，控制台 0 error/0 warning。这是 UI 运行时证明，未连接真实媒体库。 |
| Rust build / fmt / Clippy | 全部通过。Clippy 首次发现新增测试模块位置问题，移动模块后完整 Clippy、fmt 和上述诊断回归重跑通过；移动不改变生产实现。 |
| Shell / Python 工具 | `bash -n scripts/*.sh` 通过；compatibility-probe 3/3、catalog-fixture 2/2 通过。 |

### 完整门禁仍失败

最终 `cargo test --locked --all-targets` 在库测试阶段得到 **972 passed、4 failed、25 ignored**，因此没有继续运行后面的 integration targets；上述相关 integration targets 已独立运行。全量运行之后只移动查询计划测试模块，随后重跑相关测试、格式与完整 Clippy。四项失败分别为：

- `automatic_and_explicit_fill_missing_jobs_keep_dispatch_sources_separate`：预期 1，实际 0。
- `automatic_fill_missing_retry_backoff_excludes_manual_modes_and_cancelled_failures`：读取空集合时越界。
- `changed_local_fill_request_during_running_item_is_not_lost`：预期 1，实际 0。
- `local_metadata_worker_dispatches_fill_missing_without_blocking_scan`：完整并发运行时超时；在最终代码和干净基线中单独复跑均通过。超时原因未在本任务内修复，仍保留完整门禁失败。

前三项在干净基线 `8b019cef` 均复现。较早一轮全量还出现过 `scan_local_nfo_page_flushes_actor_credits_and_isolates_invalid_nfo` 的 actor-credit 断言失败，该失败同样在基线复现；它在最终全量中通过。

`scanning_jobs` 的两项失败也在基线逐项复现：`manifest_discovery_reopens_and_retries_persisted_frontier_idempotently` 的提交检查点预期 2、实际 1；`streamed_manifest_bulk_insert_avoids_redundant_availability_trigger_update` 仍断言 schema 181，而当前实际为 183。本次没有修改它们的断言或相关实现。

完整 Web 静态检查为 **145 passed、3 failed**，`pnpm --dir web test` 在这一阶段停止；另行运行完整 Vitest 为 **655 passed、4 failed**。七项均在基线复现：

- 静态：`detail-actions-loading.test.mjs` 的编辑器懒加载、`home-media-layout.test.mjs` 的移动首页横排、`responsive-layout.test.mjs` 的触屏动作样式。
- Vitest：`home-page.test.tsx` 的媒体库聚焦预取，`library-card.test.tsx` 的 hover/focus 预取及虚拟合集入口，`media-query-polling.test.tsx` 的详情图片轮询计数。

因此不能把本次定向通过或构建通过记为完整项目门禁通过。此次没有合并、推送或部署，不代表 FNOS、NAS/x86 或真实客户端恢复链路已经验证。

## 用户管理阶段 1：页面骨架、账号生命周期与用户查询（2026-10-19）

本轮覆盖用户管理设计模块一的账号资料及基础生命周期、模块三的列表查询基础和页面骨架。管理员列表默认每页 20 条、服务端上限 100 条；用户名、显示名称和邮箱搜索，状态筛选及创建时间/最近登录/最近活跃排序均在分页前执行，并返回匹配总数。普通列表排除回收站账号，回收站支持详情查看、恢复和确认后彻底删除。详情页支持资料、头像与启用/禁用/软删除/恢复操作；邮箱更新不会标为已验证。删除宽限设置通过管理员设置 API 的 `userDeletionGraceDays` 读取和更新，默认 7 天，接受 1–3650 天；列表和详情的删除确认会显示当前配置的期限；配置只影响之后删除的账号，已有清理期限保持不变。

模块三的批量启用、禁用、调整权限、应用预设和复制偏好属于设计阶段 2，本轮未实现。模块六“播放与转码权限”维持无交互的未实施占位，也未新增权限语义。待激活注册、邀请和审批尚未进入阶段 1 的此轮实现范围。

| 检查 | 结果与边界 |
| --- | --- |
| 环境 | `/Volumes/Toshiba` 已挂载；macOS `arm64`；所有 Cargo 命令设置 `CARGO_TARGET_DIR=/Volumes/Toshiba/mywork/Lux/target`。 |
| 定向 Rust | 配置删除宽限期存储测试 1/1；`admin_dashboard` 1/1；`user_settings` 1/1；`emby_auth` 9/9；`users` 1/1。`users` 目标同步了已变化的 API 契约：重复账户使用通用冲突文案；软删除返回账号及清理期限；回收站中的用户名在清理前仍受唯一约束。 |
| 定向 Web | 用户列表、权限路由与生命周期 13/13；`admin-users-delete` 与 `admin-user-profile-lifecycle` 11/11（含配置 14 天时两处确认文案）；删除期限设置 3/3；账户资料设置 23/23。 |
| Web 依赖与构建 | `pnpm --dir web install --frozen-lockfile` 和 `pnpm --dir web build` 通过。 |
| 完整 Web | `pnpm --dir web test` 的静态阶段 144 通过、4 失败，因此未进入该命令的 Vitest 阶段；独立完整 Vitest 为 662 通过、4 失败（首页预取、媒体库卡片 2 项、详情轮询）。相关用户管理定向回归通过。 |
| Rust 构建、格式、Clippy | `cargo build --locked`、`cargo fmt --all -- --check`、`cargo clippy --locked --all-targets --all-features -- -D warnings` 通过。 |
| 完整 Rust | `cargo test --locked --all-targets` 在库测试结束，972 通过、5 失败、25 忽略；集成 targets 未继续执行。3 个元数据调度失败与先前文档记录的干净基线 `842f9870` 失败相同；另 2 个回环超时项在单独运行时通过，其中 HTTP 回环测试需设置 `NO_PROXY/no_proxy=127.0.0.1,localhost`。完整门禁仍未通过。 |
| 浏览器与部署 | 使用隔离 Chromium/Playwright、临时 SQLite 数据库和独立本地端口实测用户列表搜索、详情、全局保留设置、创建普通账号、移入回收站及恢复；模块六呈现无操作控件的占位。截图：`output/playwright/user-management-list.png`。控制台 0 warning；7 个资源错误仅为初始化前未登录的 `/auth/me` 401 与无头像账户的头像 API 404，通用头像回退可见；未见脚本异常。未完整审计网络面板；未推送或部署，未验证 FNOS/x86_64。 |

因此阶段 1 的定向实现、构建检查和临时数据库上的真实浏览器交互验证已记录；完整项目门禁仍未通过，网络面板也未完整审阅。阶段 2 不自动开始，等待项目所有者确认阶段结果。

## 用户管理模块六：播放与转码权限（2026-10-19）

新建 Web 或 Emby 播放会话时，服务端按当前用户策略选择可用方案：Direct 不依赖转码开关；STRM 仍为 Direct-only；Remux 受 `allow_remux` 控制；音频转码受 `allow_audio_transcode` 控制。当前 HLS 视频转码命令也会输出 AAC 音频，因此硬件与软件视频转码同时要求 `allow_video_transcode` 和 `allow_audio_transcode`。策略禁止所有兼容转码方案时，创建会话返回 403，且不创建会话或 HLS 资源。服务器未启用硬件编码时，硬件方案不会被选中。

每次读取已签发的服务端 HLS 资源（含 HEAD）都会重新检查当前用户策略。权限撤销后该请求返回 403，并停止会话、释放播放并发占用及清理 HLS 临时资源；同一 ticket 后续请求返回 410。Direct 与 STRM 的资源授权行为未变。此处只完成模块六；设备、会话活动和登录限制等模块七能力未在本轮实现。

### 本机验证

环境为 Toshiba 挂载盘、macOS `arm64`；Cargo 构建、测试与 Clippy 均使用 `/Volumes/Toshiba/mywork/Lux/target`。

| 检查 | 结果与边界 |
| --- | --- |
| 定向 Rust | `user_policy_`：3/3；`web_playback`：1/1；`playback`：4/4。覆盖新建会话选档及拒绝、Web/Emby 403、已签 HLS ticket 撤权后的拒绝、停止与资源释放。 |
| Rust build / fmt | `cargo build --locked` 与 `cargo fmt --all -- --check` 通过。 |
| 完整 Rust | `cargo test --locked --all-targets` 的库 target 为 981 通过、4 失败、25 忽略；4 个失败是扫描/元数据队列用例：`local_metadata_worker_dispatches_fill_missing_without_blocking_scan` 超时，`automatic_and_explicit_fill_missing_jobs_keep_dispatch_sources_separate` 与 `changed_local_fill_request_during_running_item_is_not_lost` 预期计数为 1、实际为 0，`automatic_fill_missing_retry_backoff_excludes_manual_modes_and_cancelled_failures` 读取空集合时越界。全量命令因此未继续执行 integration targets；模块六定向 targets 均独立通过。 |
| Clippy | `cargo clippy --locked --all-targets --all-features -- -D warnings` 未通过：`src/api/media.rs::serve_emby_media_file` 和 `src/application/playback/session.rs::verify_emby_direct_stream` 各有 8 个参数，触发 `clippy::too_many_arguments`。本轮未改这两个函数签名。 |
| Web | 冻结依赖安装与 `pnpm --dir web build` 通过。`pnpm --dir web test` 静态阶段为 144 通过、4 失败（编辑器懒加载、首页 hero 标题行高、首页媒体卡片宽度、触屏卡片动作样式），因此未进入同命令中的 Vitest 阶段。模块六没有 Web UI 改动。 |
| 浏览器与部署 | 本轮模块六以 API / HLS 服务端策略为改动面，使用定向 Web/播放协议测试验证；未验证真实 HLS 播放器、第三方客户端、FNOS 或 NAS/x86_64，也未推送或部署。 |

因此模块六的定向实现与本机服务端检查已记录；Rust 全量测试、Clippy 和 Web 静态门禁仍未全部通过。未进入模块七或后续阶段。

## LUX-840：STRM 播放时后台补全媒体信息（2026-10-21）

仅当 `org.lux.strm-media-info` 已安装并启用、媒体信息提取已开启、来源所在媒体库已启用、来源仍缺少媒体信息时，Lux 才为当前 STRM 来源排入后台补提取。该来源作业不继承全库 `OVERWRITE`，不触发截图；重复播放请求按来源去重。探测和插件失败不改变播放请求结果，播放入口不等待插件执行。

播放补提取不受插件媒体库选择约束：`libraryIds` 只决定定时与增量任务的范围。播放触发的单来源作业也不再等待全库或增量作业，它以固定并发 1 运行，一次播放潮最多额外占用一个插件并发；活动作业唯一索引因此从 `(library_id)` 改为 `(library_id, coalesce(target_source_id, ''))`，允许同库批量作业与单来源作业并存，批量与增量任务的创建闸门只看批量作业（2026-11-14 修订，定向回归 `strm_probe` 5/5、`strm_probe_api` 2/2、`playback_strm_probe` 2/2、`web_playback` 1/1；PostgreSQL 迁移未在本机执行）。

可触发入口为已授权的 Web/Emby 实际播放 GET、已授权的 Emby `PLAYING` 回调，以及 Web 播放事件进入 `PLAYING`（网页可能从 `.strm` 原始地址直连播放，此时 Lux 收不到媒体 GET）；PlaybackInfo、HEAD、浏览详情、暂停和停止回调不触发。

播放触发的探测会把客户端请求媒体时的 User-Agent 原文传给插件（迁移 `0251_strm_probe_job_user_agent` 持久化在播放作业上），插件用它请求直链并作为 `ffprobe`/`ffmpeg` 的 `-user_agent`；宿主不裁剪、不改写、不归一化，空值、超过 1024 字节或含控制字符的值被丢弃且不写日志。定时与增量任务不带该值，插件继续使用自己的默认 UA。这样 115 等把短期直链绑定到请求 UA 的网盘不会因为服务端换 UA 而在播放期间取链失败；旧版插件忽略未知的 `userAgent` 字段，继续使用默认 UA。播放只排队当前来源，不扩展为全库扫描。单来源范围由 SQLite/PostgreSQL 迁移持久化，普通全库与扫描增量任务范围保持不变。

本机 macOS `arm64` 服务端验证：`playback` 5/5、`playback_strm_probe` 1/1、`strm` 1/1、`strm_probe` 4/4、`strm_probe_api` 2/2、`web_playback` 1/1；另有扫描范围重试锁回归 1/1。完整 Rust 门禁的 4 个失败已在干净 `test` 基线上复现，完整 Clippy 尚有既有诊断；未验证 FNOS/NAS、真实远程媒体服务器或第三方播放器，因此不代表部署环境链路已验证。

## LUX-869：搜索语义矩阵（2026-10-27）

搜索在两个后端走不同索引，但必须给出同一结果集。本轮把差异逐项核对并补齐：

| 维度 | SQLite | PostgreSQL | 处理 |
| --- | --- | --- | --- |
| 索引 | FTS5 `media_search`（触发器 + `media_search_map` 行号映射） | `media_search` 表 + `pg_trgm` GIN（`title`/`original_title`/`aliases`） | 各自使用，不共享 DDL |
| 词元命中 | 先 `MATCH`（整词/短语，`AND` 连接多词，可跨列） | 无词元层，只有 `ILIKE '%…%'` 包含匹配 | 结果集取并集语义：FTS 命中优先，空页回退 LIKE |
| 包含匹配 | `LIKE … ESCAPE '!'`，ASCII 大小写不敏感 | `ILIKE`，按库 locale 折叠 | 对 ASCII 与 CJK 用例等价 |
| 可搜索列 | `title`/`original_title`/`aliases`（LIKE）+ `title`/`sort_title`/`original_title`/`aliases`（FTS） | `title`/`original_title`/`sort_title`/`aliases` | 本轮给两后端的 LIKE 分支补上 `sort_title`，列集一致 |
| 中文 1–2 字 | FTS 单词元不含子串，回退 LIKE 全表（66k 约 16 ms p95） | `ILIKE` + trigram GIN | 都不使用 trigram FTS：FTS5 trigram 要求 ≥3 字符 |
| 前缀（拉丁） | `"token"` 短语不匹配前缀，回退 LIKE | `ILIKE '%pre%'` | 语义一致（都是包含） |
| 大小写/重音 | FTS `unicode61` 折叠大小写并去重音；LIKE 只折叠 ASCII | `ILIKE` 折叠大小写 | FTS 命中集合可能更大，回退分支保持一致 |
| 排序 | `sort_title, id` | `sort_title, id` | 一致；不使用 FTS rank |
| 权限与内容限制 | 先 ACL/内容限制再分页 | 同 | 一致 |

已知差异与限制：

- 词元语义只在 SQLite 侧存在（例如查询命中 `sort_title` 的某个整词）。因为结果集是“FTS 并集 LIKE”，
  SQLite 的命中集合是 PostgreSQL 的超集；PostgreSQL 侧通过补齐 `sort_title` 缩小差距，但没有引入
  `tsvector`，因为 `tsvector` 的中文词元化会把整段中文切成一个 token，反而改变 API 语义。
- `pg_trgm` 对 CJK 三元组有效，但查询短于 3 字符时 PostgreSQL 也退化为顺序扫描。
- 本轮未在真实的 PostgreSQL 实例上跑用例矩阵，PostgreSQL 侧只核对了 SQL 形状与绑定数；需要在有
  PG 的环境执行 `cargo test --locked --test search` 补齐证据。

## W4：搜索索引维护方式的差异（2026-10-28）

| 维度 | SQLite | PostgreSQL |
| --- | --- | --- |
| 写入路径 | 触发器只向 `search_outbox` 追加（`0243` 之前是 `catalog_outbox(kind='search')`）；消费者 `search_reindex@2` 批量重建 `media_search`（FTS5） | 行级触发器（`0219` 已按列过滤）在写事务内维护 `media_search` 表 |
| 一致性 | 搜索请求前有界排空（200 条/请求）+ 后台 worker（1 s、500 条/批）；队列缺口时全量重建 | 同步写入，无滞后 |
| 滞后 | 最坏约 1 秒；`FTS 空页 → LIKE 回退` 保证不会返回空结果 | 无 |
| 行号映射 | `media_search_map` 由消费者按批取号，条目删除后清理映射 | 无（`item_id` 直接是主键） |
| 不一致时的兜底 | 水位缺口检测 → 为所有条目重新入队；drain 幂等 | 不适用 |

因此两后端的**查询语义一致**（同样的 FTS/LIKE 组合在 `LUX-869` 已对齐），差异只在维护机制：
SQLite 侧可能滞后约 1 秒，PostgreSQL 侧同步但把 FTS 写放大留在扫描路径上。PostgreSQL 的等价入队
改造待有 PG 实例时再做（见 `LUX-DEVELOPMENT.md` W4「剩余」）。

## W6：迁移配对清单（2026-10-28）

两套迁移目录由各自的专有能力（SQLite 的 FTS5/rowid 映射/pragma，PostgreSQL 的扩展与语句级触发器）
决定内容，因此允许存在单侧迁移，但**必须登记**。`docs/migration-map.json` + `scripts/check-migration-parity.py`
（已接入 `scripts/check-all.sh`）保证：

- 每个迁移文件都在清单里（新文件必须 `--write` 生成条目）；
- 成对迁移两侧的版本号不得单边漂移（例如只改了 SQLite 的 0238 却忘了 PostgreSQL）；
- 清单里登记为单侧的迁移不得悄悄变成双侧（或反之）。

当前：169 对、51 个 SQLite 专有、19 个 PostgreSQL 专有。同名的相对顺序在两套历史里并不一致
（`rank_mismatches = 84`），规则改为“新增迁移在两侧保持相邻”，计数不得增长。

### `DatabaseBackend::` 分支清单（W6）

除迁移清单外，后端分支本身也登记：`docs/backend-branches.json` 记录每个文件里
`DatabaseBackend::` 的出现次数与理由，`scripts/check-backend-branches.py` 拒绝“新文件带分支”和
“已登记文件增长”。当前 26 个文件、265 处，集中在 `sql_templates.rs`（SQL 方言模板）、
`repository.rs`（整族查询分派）、`catalog.rs`/`library_deletion.rs`/`database_maintenance.rs`
（JSON、级联与 pragma 差异）等；`search_reindex.rs` 里的一处是“PostgreSQL 仍走同步 FTS 维护”这个
已记录的差距。

## `TotalRecordCount` 与回滚步骤（W3/W5 收口）

`TotalRecordCount`（Emby）与 `total`（Lux API）都表示**过滤后的匹配总数**，不是当前页条数：

- 搜索与列表先应用 ACL、库启用状态与内容限制，再算总数；分页字段在总数之后计算。
- 读模型 `on` 模式下，总数取自派生表；派生表缺行或未回填时**整页回退**权威查询，因此不会出现
  “条目少一条、总数还是旧值”的短页。
- 搜索的 FTS 命中为空时回退 LIKE，总数同样来自同一个 SQL 的计数，不会跨路径混用。
- 已知上限：搜索/列表的总数在 66k 夹具上仍要遍历匹配集（搜索 “Spec” 命中 5.6 万行时 p95 约 106 ms），
  若要再降需要改总数为有界/近似值，这属于 API 语义变更，需所有者确认（见 `LUX-DEVELOPMENT.md` W5 剩余）。

回滚步骤（按改动类别）：

| 改动 | 回滚方式 | 数据影响 |
|---|---|---|
| 读模型开关 `LUX_READ_MODEL_MODE=on`（默认） | 设回 `off`，无需迁移回退 | 派生表可保留，随时重建；增量消费者停用不影响权威数据 |
| 读模型派生行形状变更 | 递增 `READ_MODEL_SCHEMA_VERSION` 后重启，自动重建 | 旧行被忽略，新构建重建 |
| 搜索入队（W4） | 迁移 `0237` 已随发布落地；回退需重新部署旧二进制，旧触发器由遗留修复路径重建 | FTS 会在旧二进制启动时由触发器继续维护；出队行残留在 `catalog_outbox`，可安全清空 |
| JSON gzip/ETag（W5） | 移除 `CompressionLayer`/`json_response_etag` 两个 layer | 无数据影响；客户端立即回到整包传输 |
| 符号链接媒体源（0.7.1） | 把 `LUX_SYMLINK_POLICY` 设为 `none` 只停用目录链接；文件链接按目标识别是固定的，完全回到旧行为需重新部署 0.7.0 二进制 | 迁移 `0239`/`0241` 只加 `is_symlink`、`resolved_path` 两列，旧二进制可忽略；链接布局若已入库，重扫会按策略不再发现这些路径，条目按缺失处理，目标文件不受影响 |
| 迁移配对清单（W6） | 删除 `docs/migration-map.json` 即跳过校验 | 无运行期影响 |

## search_outbox 拆表（outbox 无限重排修复）

迁移 `0243_search_outbox_split.sql`（SQLite）/ `0245_search_outbox_split.sql`（PostgreSQL）把搜索重建事件从
`catalog_outbox(kind='search')` 拆到独立的 `search_outbox`，消费者改名 `search_reindex@2`。Lux/Emby API、
DTO 与对外数据模型不变。

- **原因**：两种事件共用一个 id 序列，消费者水位与“队列是否有洞”的判断落在不同坐标上，误报缺口后每一拍都
  全量重排 `media_items`，把 `catalog_outbox` 写到数十 GB。拆表后每条流的序列只属于一个消费者。
- **升级**：迁移重建 6 个搜索触发器（PostgreSQL 为 3 个语句级函数）指向 `search_outbox`，删除旧水位
  `search_reindex@1`，并把所有条目入队一次，因此不会丢搜索更新。`catalog_outbox` 里遗留的 `search` 行由后台
  worker 分批（每拍至多 10 × 2,000 行）删除，迁移本身不删。
- **缺口修复语义**：检测到缺口后只做一次全量重排（每消费者 5 分钟冷却；队列待处理行数超过 2,000,000 时拒绝重排并记
  ERROR），并立刻把水位推到最旧事件之前，同一个洞不会被再次检测。
- **回退**：SQLite 旧二进制启动时会按旧常量重建触发器，回到 `catalog_outbox`，水位从零重放，可安全清空
  `search_outbox`。**PostgreSQL 旧二进制不会重建函数**，触发器仍写 `search_outbox` 而旧消费者读
  `catalog_outbox`，回退后全文索引会停止更新；PostgreSQL 请向前发布修复版本而不是回退。
- 已膨胀部署的清理步骤见 `docs/RUNBOOK-OUTBOX-BLOAT.md`。

## Web 播放：客户端解码回退与原生直放门控（2026-11-01）

背景：在 FNOS/x86_64 测试实例（Docker，`luxd` 0.7.5，本机 `test` 分支构建，6 种编码的 10 秒样本）上，
用户在 macOS Safari 与 Win11 Edge、本机 macOS Chrome 无头模式实测发现以下问题，均已在前端修复；后端未改。

| 现象 | 根因 | 修复 |
|---|---|---|
| 4K HEVC mkv 停在「正在准备客户端解码…」/ `MKV MSE SourceBuffer append failed` | 解封装库的 Buffer 视图被 MP4Box 按偏移 0 拷贝，init 分段里 `hvcC` 载荷是 EBML 头字节 | `matroska-demuxer.ts` 新增 `copyBytes`，remux/transcode 全部改用独立数组；`tests/mkv-remux-worker.test.ts` 逐字节断言 |
| 上述失败不触发服务端转码 | `ERROR` 事件仅在原生引擎时回退，`load()` 的 catch 遇 `FAILED` 直接返回 | 统一 `requestDirectFallback()`，DIRECT 计划下客户端引擎任何失败只回退一次 |
| 360p MPEG-4 mkv 有声音无画面（Chrome/Edge） | `matroskaCodecHint()` 对未知编码默认 `avc1`，走了原生 mkv，`videoWidth=0` | 原生 mkv 仅限 h264/hevc/vp9/av1；`videoWidth===0` 看门狗回退 |
| 10-bit H.264 + ac3 在 Edge 无声 | Edge 无 Dolby 扩展却可能谎报 ac-3 可用 | 音频解码字节为 0 看门狗回退；回退请求把 ac-3/ec-3/mpeg4 视为不可复制 |

规则变更：客户端 WASM 软解 HEVC 仅用于 ≤1080p（更高分辨率走服务端转码，原生 HEVC remux 路径不受限）；这取代了上文
“4K HEVC 客户端 fallback”作为默认路径的描述，该节的 `speedX≈0.37` 结果仍是历史性能证据，不代表当前默认行为。

验证：Web 冻结安装、`pnpm --dir web test`（150 个文件 / 1273 个测试）、`pnpm --dir web build` 通过。本机 arm64 Chrome
无头实测 4K HEVC（3840×2160）、AV1 480p、10-bit H.264+ac3 起播并播放到结尾，MPEG-4 360p 回退服务端转码后有画面；
Safari 的 4K HEVC 与 Edge 的 720p VP9、480p AV1、4K HEVC、10-bit H.264（ac3 有声）由项目所有者在同一测试实例上确认可播。

未覆盖：Firefox、iOS Safari、真实 GPU 硬件转码、长时间 HLS 稳定性、B 帧 HEVC 在 remux 模式下的时间戳回序（remux
把 Matroska PTS 同时当 dts/cts）。测试实例对“同时播放数”有上限（超出返回 429 `RateLimited`），自动化脚本异常退出后会话需等待过期。

## Emby 媒体源 id：STRM 源改发 32 位十六进制（QMediaSync / Emby302 兼容，2026-11-02）

背景：QMediaSync 的 Emby302 反代（`emby302/service/emby/media.go` 的 `resolveMediaSourceId`）用
`len(MediaSourceId) <= 32` 判定“源服务器原始 id”，否则按 `[[_]]` 解析转码合成 id，两条都不命中就报
`MediaSourceId 格式错误`。Lux 的 `media_sources.id` 是 36 字符 UUID，因此该反代在扫码解析阶段就失败，
并按 `proxy-error-strategy: origin` 静默回源：视频能播，但 115 直链 302 失效、媒体字节全部经反代主机中转。
本次只改 Lux，不改第三方：把 `MediaSources[].Id` 的**线上表示**收敛到 Emby 原生的 32 位小写十六进制。

### 规则

- **STRM 源**（`source_kind = 'STRM_URL'`，URL/Path 型目标都算）下发 `Uuid::simple()`：内部 UUID 去横线，
  32 位小写十六进制，与内部 UUID 互为双射，不建映射表、不迁移数据库。
- **LOCAL_FILE 源保持内部 UUID**：它们的 id 只流经 Lux 自己的 HLS/转码路径，改形态没有收益。
- 所有客户端输入边界统一解码回存储 UUID，两种形态都接受：`PlaybackInfo` 的 query 与 body、
  `?MediaSourceId=`、`/Videos/{item}/{source}/stream[.ext]`、字幕 `.../Subtitles/...` 路径参数、
  `/Items?Ids=`、`/Items/{id}` 的媒体源回查、`/Sessions/Playing` 进度回调、插件 `POST /Items/SyncMediaInfo`。
- 签名票据仍以**内部 UUID** 计算 HMAC，只在 URL 上写公有 id：升级前签发、仍在 12 小时 TTL 内的 URL 继续有效。
- `/Sessions` 的 `MediaSourceId` 仍是内部 UUID（只读展示，不参与任何反查；客户端若回传也会被解码）。

### 风险与验收（逐条必须验证）

1. **漏改入口即 404，不会静默降级。** `emby_ordered_playback_sources` 用 `?` 取匹配结果，任何未解码的入口都会让
   PlaybackInfo 直接 404。新增/修改媒体源 id 相关代码时，必须同时改“下发”和“解析”两侧。
2. **旧 UUID 形态必须继续可用。** 覆盖：带 UUID 的 `MediaSourceId` 查询、`/Items?Ids=<UUID>`、
   `/Items/<UUID>` 媒体源回查、升级前签发的 `DirectStreamUrl`、`/Sessions` 回传的 UUID。
3. **混合条目会出现两种 id 形态。** 同一部片子同时有本地版与网盘版时，`MediaSources[]` 里 32 位十六进制与 UUID
   并存；消费方必须把 id 当不透明字符串（Emby 契约本就如此），不能按长度分支。
4. **十进制 item id 与 32 位全数字公有 id 的歧义。** `/Items?Ids=` 同时承载 item id 与媒体源 id：十进制串优先按
   item id 解析，媒体源查找另有原始候选兜底；32 位全数字串与某个媒体源 UUID 完全相等的概率可忽略，测试已覆盖
   “十进制 item id 原样返回”。
5. **HLS / 转码 / 管理 API 不变。** `/Videos/{item}/master.m3u8`、`/Videos/{item}/transcoding/...` 与
   admin 的 `mediaSourceId` 仍使用内部 UUID，LOCAL_FILE 行为零变化。

### 验证

- 单元测试：`emby_public_source_id`/`emby_internal_source_id` 双射与直传兼容、STRM 与 LOCAL 的 `Id` 形态、
  `DirectStreamUrl` 与字幕 `DeliveryUrl` 使用公有 id（`cargo test --locked --lib emby_catalog::`，48 项通过）。
- 集成测试：`--test strm`（42 项，含用公有 id 请求 PlaybackInfo/stream/`Ids=` 以及 UUID 回归）、`--test playback`
  （33 项）、`--test emby`（43 项）、`--test api_web`（55 项通过）。
- 已知与本改动无关的基线失败：`api_web::remote::forwarded_headers_are_only_honoured_for_trusted_proxies`、
  `api_web::web_playback::broken_hardware_encoder_falls_back_to_software_transcoding`、
  `plugins::danmaku::…`、`plugins::media_info_config_api::…`（在本机未改动的基线上同样失败）。
- 真机交接（未在本机执行）：把 Emby302 的 `proxy-error-strategy` 置为 `reject` 后播放 115 STRM，日志中不应再出现
  `解析 MediaSource 失败 … MediaSourceId 格式错误`，反代主机网卡不应出现媒体字节流量。

## LUX-889 Emby `GET /Items/{id}/Similar`（2026-11-06）

证据等级：端点形态为**真机抓包确认**；相似排序与参数语义为**静态推断**。Hills 1.11.0 与 Yamby 2.1.0.11
在电影、剧集详情页都实际请求了 `/emby/Items/<id>/Similar`（Hills 带 `UserId`、`Fields`、`Limit`、
`ImageTypeLimit`；Yamby 带 `Limit`、`UserId`、`ImageTypeLimit`、`Fields`、`EnableTotalRecordCount=false`），
Lux 当时返回 404 空响应，客户端页面不报错、推荐区整块缺失
（`docs/reviews/2026-11-06-hills-yamby-capture.md` 问题 3）。本任务只在 Lux 服务端实现该端点并用自动化
测试覆盖，**没有在修复后的实例上复测客户端 UI**；“推荐区会重新出现”仍是推断，未经验证。

- 路由：`GET /Items/{id}/Similar`，沿用现有 Emby 路由构建器，因此根路径与 `/emby` 前缀、大小写不敏感、
  鉴权与播放令牌中间件都与其他 Emby item 路由一致。抓包没有出现 `/Users/{userId}/Items/{id}/Similar`，
  所以没有新增该形态。
- 响应：`{"Items":[...],"TotalRecordCount":n}`（不返回 `StartIndex`）。条目复用现有 Emby 列表投影，
  `Fields` 与 `/Items` 同义，默认仍带 `UserData` 等列表字段。
- `EnableUserData=false` 移除 `UserData`。`EnableImageTypes`（逗号或 `|` 分隔、大小写不敏感）只保留
  请求的 `ImageTags` 键，未请求 `Backdrop` 时清空 `BackdropImageTags`；`ImageTypeLimit=0` 清空全部图片
  tag，正数把 `BackdropImageTags` 截断到该数量，负数按“不限制”处理。显式空的 `EnableImageTypes=`
  （以及空的 `ImageTypeLimit=`）按未提供处理，与 LUX-888 的空值规则一致：响应保留全部图片 tag，而不是
  清空。这些参数的语义来自 Emby/Jellyfin 文档与客户端请求形态，属静态推断，没有逐项真机比对。
- 相似规则：同类型（`Movie`/`Series`）且至少共享一个已入库 Genre；**候选池有硬上限**：最多 10 个源
  Genre（按 `name_key` 取前 10 个），每个 Genre 最多 200 个通过 ACL、可见性与内容限制的候选；在这两个
  上限内按共享数量降序，再按 `LOWER(title)`、条目 id 升序稳定排序，并排除自身。数据只来自
  `media_item_facets` 的 `GENRE` 投影，不解析 NFO、不扫描媒体库、不调用 TMDb。每个 Genre 按
  `item_id` 索引顺序取前 200 个可见条目，因此一个更相似但排在该 Genre 索引第 200 个之后的条目不会
  出现。没有 NFO/facet 的条目不参与推荐；源条目没有 Genre 时返回 200 空列表。
- `TotalRecordCount` 是**上述有界候选池内去重后的条目数**，不是库内所有“相似条目”的总数；客户端不应
  把它当作全库推荐数量。Yamby 发送的 `EnableTotalRecordCount=false` 仍被忽略，响应总带该字段。
- ACL：候选限定为请求用户可访问的已启用媒体库（管理员为全部已启用媒体库），并复用列表端点的可见性
  谓词（已删除、已合并、无可用源）和内容限制（评级与标签策略）。被排除的库或条目不会出现在 `Items`
  或 `TotalRecordCount` 中。
- 错误与分页：条目不存在或对当前用户不可见都返回 404（与 `/Items/{id}` 一致）；未鉴权 401；
  `Limit` 默认 50、上限 1000（与其他 Emby 列表一致），空值按未提供，负数、非整数或超上限 400；
  无相似条目 200 空列表且 `TotalRecordCount=0`。
- 性能边界：每个 Genre 的候选分支从源 Genre 的 `media_item_facets` 索引出发，`ORDER BY facet.item_id`
  正是 `idx_media_item_facets_lookup(kind, name_key, item_id)` 的尾部，因此查询计划按索引顺序读取并在
  `LIMIT 200` 处停止，不会先收集该 Genre 的全部条目再排序；ACL、可见性、内容限制、同类型与排除自身
  都在分支内、`LIMIT` 之前生效，被隐藏条目不会占用候选名额。聚合与排序只处理 ≤ 10×200 行的并集，
  `TotalRecordCount` 也只在该并集上 `COUNT(DISTINCT)`，不再对全库计数。存储测试
  （`cargo test --locked --lib similar_catalog`）断言单个 Genre 分支的计划使用 facet 索引、没有
  `USE TEMP B-TREE FOR ORDER BY`、没有 `SCAN media_items`，并验证候选池上限与同一请求两次结果一致。
  热门 Genre 的请求成本仍有上界，但会随“前 200 个可见候选在该 Genre 索引中的位置”变化；没有全表
  扫描，也没有新增索引或迁移。证据仅为本机 SQLite `arm64`，不代表 NAS/x86_64 性能。
- 自动化：`cargo test --locked --test emby emby_similar::` 6 例覆盖电影/剧集、共享 Genre 排序、
  不含自身与不同类型、ACL 排除、`Limit`/`TotalRecordCount`、空列表、404/401、根路径与 `/emby` 前缀、
  `EnableUserData`/图片类型选择、空值与非法 `Limit`。该记录只证明 Lux 服务端合同，不代表客户端已确认
  推荐区恢复。

## LUX-899 Lux 原生 `GET /api/v1/items/{id}/similar`（2026-11-07）

证据等级：**Lux 服务端合同**（自动化测试），不是客户端真机验证；本任务不做 Web 详情页展示，也没有在
修复后的客户端上复测推荐区。该接口取代 LUX-889 中“不改 `/api/v1`”的约束，成为相似条目的权威实现。

- 路由与鉴权：`GET /api/v1/items/{item_id}/similar`，与其他 `/api/v1/items/{item_id}/*` 一样走
  `require_web_user`（Web session 或用户级客户端令牌），未鉴权 401
  `AUTHENTICATION_REQUIRED`。条目不存在或对当前用户不可见（含媒体库 ACL）返回 404 `NOT_FOUND`，
  与 `/api/v1/items/{item_id}` 一致；数据库不可用返回 503。媒体库 ACL 与内容限制由共享服务执行，被排除
  的条目不会出现在 `items` 或 `total` 中，也不会进入 Emby 的 `TotalRecordCount` 和候选池计数。
- 响应：Lux 自有形状 `{items,page,pageSize,hasNext,total}`，直接复用
  `lux_catalog_page_json_for_user`。`items` 是 Lux 媒体条目（`lux_catalog_items_json_for_user`），
  **不复用 Emby DTO**；`page` 是请求的 1 起页码，`pageSize` 是生效的 `limit`，`total` 是有界候选池内的
  去重总数，`hasNext = offset + items.len() < total`（`offset = (page - 1) * limit`）。`offset` 超出候选池
  时返回 200 与空 `items`，`total` 在各页相同。Emby 的 `TotalRecordCount` 与 `total` 同义，保持不变。
- 分页参数：`limit` 默认 50、允许 1-1000；`page` 从 1 起、默认 1。显式空值（`?limit=`/`?page=`）视为
  未提供；`limit` 的 `0`、负数、非整数（含 `1.5`）或超过 1000，以及 `page` 的 `0`、负数、非整数返回
  400 `INVALID_REQUEST`。`offset = (page - 1) * limit`，`limit` 只决定每页条数，不改变 `total`；`0` 被
  拒绝与 Lux 其他列表 `pageSize` 必须为正的规则一致，也避免分页信封做 `offset / limit` 时除零。
  `pageSize` 是 `limit` 的别名，使用同一 1-1000 边界；两者同时提供且数值不同返回 400。
- 相似规则与候选池：与 LUX-889 完全一致，由同一个 `CatalogService::list_similar_items` 提供：同类型
  （`MOVIE`/`SERIES`）、至少共享一个已入库 Genre、最多 10 个源 Genre × 每个 200 个通过 ACL/可见性/内容
  限制的候选，共享数量降序后再按 `LOWER(title)`、条目 id 升序，并排除自身。没有复制 SQL、没有新增
  迁移、没有改查询逻辑；`cargo test --locked --lib similar_catalog` 的查询计划断言继续通过。
- Emby 兼容层：`GET /Items/{id}/Similar`（根路径与 `/emby` 前缀）改为调用同一个
  `similar_items_page` 入口，只保留 Emby 的 `Items`/`TotalRecordCount` DTO、`Fields`、`EnableUserData`、
  `EnableImageTypes`/`ImageTypeLimit` 与 `Limit` 处理，对外状态码、字段、排序和 `TotalRecordCount`
  不变；`emby_similar` 的 6 个用例断言未改。
- 分页上限按协议各自定义：Lux 使用 `LUX_SIMILAR_DEFAULT_LIMIT`（50）与 `LUX_SIMILAR_MAX_LIMIT`
  （1000），并额外支持 1 起的 `page`；Emby 适配层保留自己的 `EMBY_SIMILAR_DEFAULT_LIMIT`（50）与
  `EMBY_MAX_PAGE_LIMIT`（1000），不接收 `page`，行为与 6 例断言不变。`src/api/media.rs` 的单测
  `lux_similar_limit_and_page_validation` 钉住 Lux 的 1000/1001 与 page 边界。
- 并发闸门只覆盖 Lux 路由：`/api/v1/items/{id}/similar` 计入目录聚合闸门；Emby
  `/Items/{id}/Similar`（根路径与 `/emby` 前缀）与 Lux 共用同一聚合查询，但为了避免饱和时把 Emby
  相似区变成 503，Emby 路径刻意不计入目录闸门。因此已鉴权用户可以通过 Emby 路径绕过新增的并发上限；
  这是已知的性能权衡，列为后续风险。
- 自动化：新增 `tests/library/similar_api.rs`（`cargo test --locked --test library similar_api::`，
  6 例）：同一用户同一库下 Lux 与 Emby 的条目 id 顺序一致（普通用户与管理员、含 ACL 排除项）、
  `limit`/`page` 默认值与 400 边界、`limit=1000` 接受、三页拼接与一次取全顺序一致且无重复/遗漏、超界页
  200 空列表、404/401（未知条目、无权条目、无会话）、内容限制排除的条目不出现在 `items`/`total`
  （Emby 同源端点也不进 `TotalRecordCount`）、剧集只返回剧集与无相似条目的 200 空列表。
  `cargo test --locked --test emby emby_similar::` 6/6；本机 `uname -m` = `arm64`（macOS），
  不代表 NAS/x86_64 性能，也未做客户端 UI 复测。

## LUX-891：Emby `/embywebsocket`（Yamby 实时会话与计划任务）

目标客户端：Yamby 2.1.0.11（versionCode 20010012）与 2.0.5.5。入口是「服务器状态/日志」页，
不是 App 级常驻连接。

### 证据等级

| 项 | 证据 | 等级 |
|---|---|---|
| 连接 URL 形态 | `Y11/mc/C4000.java:86-99` 把 base URL 的 `https://`→`wss://`、`http://`→`ws://`，拼 `"{base}/embywebsocket?api_key={token}&deviceId={deviceId}"`；路径固定，不按 Emby/Jellyfin 协议加 `/emby` 前缀 | **确认**（静态分析） |
| 握手失败后的行为 | `Y11/r8/C5326.java:543-580` 的 `onClosed`/`onFailure` 在页面存活期间**立即重连**，没有退避与次数上限；`Y11/a0/C0004.java:251-253` 的 `mo66(Exception)` 方法体为空，没有任何提示 | **确认**（静态分析） |
| 客户端消息 | 连上后先发 `{"MessageType":"ScheduledTasksInfoStart","Data":"1000,1000"}` 与 `{"MessageType":"SessionsStart","Data":"0,1500,0,true,true"}`（`Y11/a0/C0004.java:241-247`） | **确认**（静态分析） |
| 客户端处理的服务端消息 | 只处理 `Sessions` 与 `ScheduledTasksInfo`（`Y11/a0/C0004.java:1377-1420`）；`Sessions` 条目缺 `NowPlayingItem` 或 `PlayState` 会被丢弃；其余类型忽略 | **确认**（静态分析） |
| `Data` 语义与响应形状 | `Data` 为 `初始延迟毫秒,轮询间隔毫秒,…`，`Data` 是会话/任务 DTO 数组；按 Emby 约定推断（其反编译代码只做 JSON 解析，未包含服务端形状定义） | **推断** |
| 真机 | 抓包任务（`docs/reviews/2026-11-06-hills-yamby-capture.md`）中 Yamby **没有**发起 `/embywebsocket`，Lux 对普通 GET 与 Upgrade 握手都返回 404；本次实现**未做真机验证**（未在手机上复测握手、面板数据与重连行为） | **未验证** |

### 已实现的契约

- 路由：`GET /embywebsocket` 与 `GET /emby/embywebsocket`，路径大小写不敏感，沿用 Emby 路由构建器与
  凭据规范化中间件；握手凭证接受 query `api_key` 与标准 Emby token 头。
- 鉴权：无效/缺失 token 在**握手阶段**返回 `401`（不会完成 `101` 后再关闭）；播放票据 token
  （`luxpb_{item}_{random}`）被拒绝（`401`）；非管理员可以连接。
- 客户端消息：`SessionsStart`/`SessionsStop`、`ScheduledTasksInfoStart`/`ScheduledTasksInfoStop`
  启停对应推送；`KeepAlive` 以同样的 `{"MessageType":"KeepAlive"}` 应答；未知类型与非法 JSON 被忽略，
  连接保持。`ScheduledTasksInfoStart` 对非管理员静默忽略（不推送、不报错）。
- 服务端消息：`{"MessageType":"Sessions","Data":[…]}` 与
  `{"MessageType":"ScheduledTasksInfo","Data":[…]}`；`Data` 与同凭证下 `GET /Sessions`、
  `GET /ScheduledTasks` 的响应**逐字节相同**（共用同一个构建函数，ACL 也相同：非管理员只看自己的会话，
  计划任务仅管理员）。
- 资源边界：全局 32 条、每用户 4 条并发连接（超限握手返回 `503`，不升级）；轮询间隔钳制到
  1000–60000 ms（初始延迟钳制到 0–60000 ms）；入站帧上限 8 KiB；心跳 25 s、空闲 120 s 关闭。
- 推送限频：`Sessions` 与 `ScheduledTasksInfo` **各自独立**地保证两次推送尝试之间至少间隔
  `min_interval`（默认 1 s），与客户端发多少 `…Start` 帧无关。`…Start` 只重置计划：新计划的首次推送取
  `max(now + 初始延迟, 上一次尝试 + min_interval)`，`Stop`/`Start` 也保留上一次尝试时间，因此一个
  `Data="0,…"` 的小帧无法让服务端立即重建文档（每次重建是 3–4 次数据库查询）。这里限制的是“尝试”
  （包含因临时错误被跳过的尝试），比只限制成功推送更严格。
- 写超时与有界写缓冲：写缓冲初始容量 16 KiB（只是容量提示，不是文档上限）、硬上限 4 MiB；每次发送
  （含 `KeepAlive` 应答、心跳、数据帧和关闭帧）都在 10 s 的硬超时内完成。硬上限按最大文档量级取值：
  `MAX_LISTED_PLAYBACK_SESSIONS = 500`，实测单条会话条目约 1.3–1.5 KiB，最坏约 750 KiB，4 MiB 留了五倍
  以上余量。序列化后的文档若达到或超过硬上限，本次推送被跳过并按每条连接 60 s 限频记一条 warn（不含
  凭据），连接保留而不是断开（Yamby 无退避重连）；判定时预留 16 字节帧头与可能已缓冲的控制帧，避免
  “检查通过但 `start_send` 仍返回 `WriteBufferFull`”的边界断连。读端停止消费时写入在 10 s 内失败并释放
  槽位。公开的限额覆盖会被钳制而不是 panic：`max_connections` 至多 1024（`Semaphore::MAX_PERMITS` 只是
  硬天花板），`max_connections_per_user` 同样至多 1024，所有时长字段至多 24 小时（`Instant::now() +` 在
  `Duration::MAX` 这类覆盖下会溢出 panic，而该运算发生在 `101` 之后的连接任务里），初始写缓冲容量钳到
  1 KiB–1 MiB 并强制严格小于硬上限。
- 定时工作不受入站帧影响：心跳、空闲检查、周期重校验和两路推送都在每轮循环顶部先处理，之后才等待入站
  帧，所以持续高速发送 `KeepAlive` 的客户端也无法把它们饿死（撤销 token 同样在有界时间内生效）。
- 重校验失败分类：`401`/`403`（token 被撤销、账号或远程访问策略被禁）以 `1008` 关闭；`5xx`/`503`
  （数据库或访问规则暂时不可用）**跳过本次推送并保留连接**，下次计划到期再试，日志按每条连接 60 s
  限频记一条 warn（不含 token）。
- 周期重校验：即使没有任何活动推送计划（刚连上未 `Start`，或已 `…Stop`），连接仍每 45 s 重新校验
  token，所以“登出/撤销即关闭”对所有连接成立。
- 关停：进程开始优雅停机时向所有连接发 `1001` Close 并退出，随后有 5 s 的有界排空，长连接不再拖住
  `axum::serve` 的停机等待。

### 与官方的差异

- 只实现 `Sessions` 与 `ScheduledTasksInfo` 两类推送；`ForceKeepAlive`、`UserDataChanged`、
  `LibraryChanged` 等其它 Emby WebSocket 消息一律不推送（客户端对这些类型本就忽略）。
- `Sessions` 的条目来自 Lux 现有的 `GET /Sessions` 投影（`NowPlayingItem`/`PlayState` 完整），没有为了
  WebSocket 增加额外字段；`ScheduledTasksInfo` 复用 `GET /ScheduledTasks` 的单一 `RefreshLibrary`
  任务项。
- 推送是"按客户端要求的间隔轮询现有应用服务"，不是事件驱动；两个客户端请求的 1.5 s / 1 s 间隔都在
  钳制范围内，因此行为与 Emby 原生推送在观感上一致，但延迟上限由间隔决定。

### 验证

- `cargo test --locked --test emby emby_websocket::`：23/23（握手 401/播放票据拒绝、根路径与 `/emby`
  前缀及大小写、`Sessions` 与 `GET /Sessions` 一致且含 `NowPlayingItem`/`PlayState`、管理员收到
  `ScheduledTasksInfo` 而非管理员收不到、`SessionsStop` 停止、未知/非法消息忽略、间隔上下钳制、连续
  `…Start` 不能突破推送最小间隔（且两条流互不影响）、全局与每用户连接上限、token 撤销后关闭、无推送计划
  时的周期重校验、空闲关闭、超大帧拒绝、读端停读时由发送超时关闭并释放槽位、超过写缓冲上限的文档被
  跳过而连接保留、100 条会话（约 130 KiB，远超初始写缓冲）的文档完整推送、写缓冲两值相等时不 panic、
  持续入站洪水下推送与撤销仍按时生效、极限限额覆盖（`usize::MAX`/`Duration::MAX`）下握手与收发正常、
  关停不被打开的连接阻塞）。
- `cargo test --locked --lib emby_websocket::`：10/10（重校验状态码分类 401/403/500/503、发送超时包装、
  连续 `Start` 与 `Stop`/`Start` 的最小间隔下限、`Data` 钳制、写缓冲严格大小关系（相等/更小/`usize::MAX`）、
  默认上限与最大文档的量级关系、帧头余量边界（`max-17` 发送、`max-16`/`max-1`/`max` 跳过）、极限覆盖值
  钳制后构造连接预算与计算截止时间都不 panic）。
- 真机：**未真机验证**。静态分析确认了请求形态与"失败即无退避重连"的行为，响应形状按 Emby 约定推断；
  部署后需要在 Yamby 的「服务器状态」页复测握手、面板数据、离开页面后的断开与无重连风暴。
- 真机尝试（2026-11-06）：在本 worktree 起独立实例并用 `adb reverse` 让 Yamby 2.1.0.11 连上临时服务器，
  客户端可以正常登录、浏览媒体库；打开「管理服务器 → 系统日志」时它只请求
  `/emby/System/Logs/embyserver.txt/Lines`（Lux 没有该端点），**没有**发起 `/embywebsocket`（服务端
  `RUST_LOG=luxd=debug` 下无任何该路径请求，也没有新的长连接），说明 WebSocket 不在日志页启动。「服务器
  状态」页面的入口没有在时间预算内找到，因此客户端**从未实际握手**。临时服务器、端口转发与实例数据都已
  删除，手机设置未改动。

## LUX-896 WebSocket 反向代理配置与部署文档（2026-11-06）

证据等级：**样例与文档为静态检查；服务端行为由 LUX-894 的真实 socket 集成测试覆盖；真实反向代理
握手未运行**。本分支已 rebase 到含 LUX-894 的 `test`（`a8c7928a`），但本机没有 nginx，任务禁止 Docker
构建与安装软件，所以 `scripts/proxy-smoke.sh` 未执行。下面把“已由测试覆盖”“只有静态一致”“未验证”
分开记录：

- 服务端行为（LUX-894 已合并）：普通 GET（无 `Upgrade`）返回 `426 Upgrade Required`（集成测试
  `a_plain_get_answers_426_upgrade_required`）；`Origin` 与 `Host` 只比较 host[:port]，80/443 在两侧
  都视为无端口（P3 修复，见下），不比较 scheme、不读转发头；跨源 `400`、缺 `Origin` 的 cookie 握手
  `401`、预算超限 `429`。这些是进程内真实 socket 的测试，不经过 nginx。
- ADR-054 措辞已按实现最小修订：缺失 `Upgrade` 的「反向代理要求」由“提取器默认 `400`”改为 handler
  显式返回 `426`；「Origin 校验」规则 2 改为 80/443 两侧都视为无端口。六条所有者决定未改。
- nginx 样例（`docs/DEPLOYMENT.md` 的 `## Nginx 反向代理`、`scripts/proxy-smoke.nginx.conf`）：都补了
  `proxy_set_header Upgrade $http_upgrade;` 与 `proxy_set_header Connection "upgrade";`，`Host` 由 `$host`
  改为 `$http_host`，保留 `proxy_http_version 1.1;`、`proxy_buffering off;` 与 1 小时的
  `proxy_read_timeout`（远大于 25 s 心跳）。`scripts/check-proxy-config.sh` 从 `docs/DEPLOYMENT.md` 抽出
  `nginx` 代码块，与 smoke 样例一起断言这几条；`scripts/proxy-smoke.sh` 在启动容器前先跑它，
  `scripts/check-all.sh` 也调用它，所以样例被删改时会先失败。
- 非默认端口：smoke 监听 `18611`，只有 `Origin: https://127.0.0.1:18611` 与 `Host: $http_host` 一致时才
  能升级；写成 `$host` 时 `Host` 变成 `127.0.0.1`，握手会因端口丢失被 `400` 拒绝。这条已写成
  `scripts/proxy-smoke.sh` 的断言，**未实机运行**。
- 缺头的症状：文档写明“握手以普通 GET 到达 → 不升级 → 浏览器只看到 `close 1006`，与 401 无法区分 →
  前端静默落到轮询（用户面 30 s，管理面 2 s/5 s/15 s）”，并给出服务端日志的拒绝分类
  （`origin-missing`/`origin-mismatch`/`sec-fetch-site`/`unauthenticated`/`budget`）与
  `502/504 → 400/426 → 401 → 101` 的读法。
- `Host` 改写：文档写明“反代改写 `Host` 会让所有握手被 Origin 校验拒绝，修正在反代侧，不是放宽校验”；
  明确 Lux 没有 `LUX_ALLOWED_ORIGINS`，也不读取 `X-Forwarded-Proto`/`Forwarded`/`X-Forwarded-Host`。
- Caddy：按 Caddy 文档，`reverse_proxy` 默认透传 `Upgrade`/`Connection` 并保留原始 `Host`；仓库里没有
  Caddy 配置，该链路**未实机验证**（与 ADR-054 的结论一致）。
- P3 修复（LUX-896 分支，LUX-894 审查遗留项）：① `parse_origin_authority` 原先只丢弃 Origin 自身
  scheme 的默认端口，与 `request_authority` 丢弃 80/443 不对称，`Host: nas:443` +
  `Origin: http://nas:443` 会被误拒；现在两侧都用 `&[80, 443]`，新增单测
  `origin_normalization_drops_both_default_ports_on_either_side`（http:443 / https:80 与 `Host` 的组合）。
  ② `docs/API.md` 补写传输层 64 KiB 上限（超出直接断开、无 close 帧）与“超过 4 KiB 的二进制消息先得
  `1003` 而不是 `1009`”。③ `docs/LUX-DEVELOPMENT.md` 的 LUX-894 实施结果由 28 例改为 30 例（与验收记录、
  `docs/TEST-TARGETS.md` 的实测一致）。
- 冒烟探针自测（**不代表反向代理**）：用本机自签名证书的本地 TLS socket 桩（建在 `.tmp/` 内、已删除）
  验证了两处逻辑——`curl --http1.1 --max-time` 能取到 `101` 状态与握手头，`Sec-WebSocket-Accept` 与
  客户端 key 匹配；`openssl s_client` 能在有界轮询内读到 `{"type":"ready","version":1}` 首帧。桩同时
  覆盖 `400`（跨源、缺 `Origin`）与 `426`（普通 GET）。这只证明探针本身可用，不证明 nginx 行为。
- **未验证项**：真实 nginx 的 `101` 与首帧、缺头时的实测状态码、非默认端口实测、`$host` 回归实测、
  Caddy/Tailscale Serve 链路。应在有 Docker 的机器执行
  ``LUX_IMAGE=<含 /api/v1/ws 的镜像> ./scripts/proxy-smoke.sh`` 补跑，并把结果回填到本节。

本次实际执行：`cargo test --locked --test admin lux_websocket::` 30/30、`cargo test --locked --lib
lux_websocket::` 15/15、`cargo test --locked --lib websocket::` 25/25、`cargo fmt --all -- --check`、
`cargo clippy --locked --all-targets --all-features -- -D warnings`、`python3
scripts/check-backend-branches.py`、`scripts/check-proxy-config.sh`、`bash -n scripts/*.sh` 全部通过；
`scripts/proxy-smoke.sh` **未运行**（本机无 nginx，脚本需要 Docker 构建 `lux:arm64-local`，任务禁止）。

## ADR-058 Emby 虚拟目录与收藏求片（2026-12-31）

证据等级：**服务端与 Web 端由自动化单元测试和进程内真实 HTTP socket 集成测试覆盖（mock TMDB）；
真实第三方播放器（Infuse / VidHub / Hills / Yamby / SenPlayer / Forward）真机联调待部署后验证**。

- 默认关闭（`virtual_catalog.enabled = false`）：关闭时 Emby 搜索、详情、收藏、图片与播放链路完全无额外外部请求或 DTO 变化，保持与既有 Emby 兼容面字节等价。
- 虚拟 ID 编码（`VirtualItemId`）：采用与 Lux 公开 ID 同构的 128 位纯十进制字符串（48 位固定魔数 `0x4C55_5856_0001` + 版本半字节 `0xF`），数学上与 UUIDv4/v7 零冲突，且不向 Lux 核心库写入任何伪文件或占位媒体行。
- 覆盖端点：
  - 搜索融合：`GET /Users/{uid}/Items?SearchTerm=...`、`GET /Items?SearchTerm=...`、`GET /Search/Hints?SearchTerm=...`（受 `search_timeout_ms` 硬超时保护，异常时静默退化，自动按 `media_item_provider_ids` 去重）。
  - 虚拟详情与层级：`GET /Users/{uid}/Items/{vid}`、`GET /Items/{vid}`、`GET /Users/{uid}/Items?Ids={vid}`、`GET /Shows/{vid}/Seasons`、`GET /Shows/{vid}/Episodes` 及 `ParentId={vid}` 浏览，海报/背景图走 `DiscoverImageProxy` 代理并校验未鉴权请求的确定性 `tag`。
  - 收藏即求片/订阅：`POST/DELETE /Users/{uid}/FavoriteItems/{vid}`、未入库求片在 `GET /Users/{uid}/FavoriteItems` 展示、入库自动核销并迁移收藏到 Lux 真实条目；取消收藏仅撤回 `pending` 申请（并退还预扣积分），绝不删除已生效订阅或已下载文件。
  - 安全写保护：`POST /Items/{vid}/PlaybackInfo` 返回空 `MediaSources: []`（不触发 `ffprobe`/STRM 探测）；`DELETE /Items/{vid}`、`POST /Items/{vid}`、`POST /Items/{vid}/Refresh`、`POST /Users/{uid}/PlayedItems/{vid}` 返回 `422`；`Ancestors`/`Similar`/`MediaSegments` 返回空集；`Sessions/Playing*` 返回 `204`。
- **待真机验证项**：各第三方播放器对虚拟电影 `LocationType = "Virtual"` 与 `"FileSystem"` 两种模式的呈现差异（已在后台提供 `movie_location_mode` 可切换开关）。

## Emby P0 兼容面补齐（Slice 1–5，2027-01-02）

证据等级：**服务端行为、数据库迁移（SQLite）、ACL 隔离与虚拟目录边界由本地 macOS `arm64` 进程内真实 HTTP socket 集成测试覆盖（`tests/emby/emby_p0_compat.rs`）；PostgreSQL 实库迁移与第三方播放器（Infuse / VidHub / Hills / Yamby / SenPlayer / Emby Web）真机交互待部署后验证**。

- **Slice 1（会话能力、播放保活与活动转码清理）**：
  - `POST /Sessions/Capabilities`、`POST /Sessions/Capabilities/Full`：支持 query-only 或受限 JSON 对象体（上限 64 KiB），写入有界进程内缓存并刷新设备活跃度，返回 `204`；非法 JSON 返回 `400`。
  - `POST /Sessions/Playing/Ping`：兼容 query 或 JSON 体中的 `PlaySessionId`，对 `lux-emby:<session_id>` 刷新对应 `web_playback_sessions` 心跳与准入续期，返回 `204`。
  - `DELETE /Videos/ActiveEncodings`、`POST /Videos/ActiveEncodings/Delete`：已在 `/Videos/*` 路由白名单放行；按 `PlaySessionId` 或 `DeviceId` 停止本人或管理员可见的活动服务端 HLS 转码会话并回收 FFmpeg/临时目录；跨用户非管理员请求返回幂等 `204` 且不触碰他人会话（避免会话 ID 枚举）。
- **Slice 2（详情页辅助查询，消除第三方客户端 404 噪声）**：
  - `GET /Users/{user_id}/Items/{item_id}/SpecialFeatures`、`GET /Users/{user_id}/Items/{item_id}/LocalTrailers`：按条目 ACL 校验可见性，返回裸 JSON 数组 `[]`。
  - `GET /Users/{user_id}/Items/{item_id}/Intros`、`GET /Videos/{item_id}/AdditionalParts`：返回标准分页信封 `{"Items":[],"TotalRecordCount":0,"StartIndex":0}`。
  - `GET /Items/{item_id}/ThemeSongs`、`GET /Items/{item_id}/ThemeVideos`、`GET /Items/{item_id}/ThemeMedia`：返回含 `OwnerId` 的空主题媒体结构（`AllThemeMediaResult` / `ThemeMediaResult`）。
  - 以上端点均执行媒体库/内容分级 ACL（不可见或不存在返回 `404`，跨用户访问返回 `403`），对 ADR-058 `VirtualItemId` 直接返回合法空结构而不查 `media_items`。
- **Slice 3（聚合筛选与字母索引条）**：
  - `GET /Items/Filters`（`QueryFiltersLegacy`：`Genres: string[]`、`Tags`、`OfficialRatings`、`Years`）与 `GET /Items/Filters2`（`QueryFilters`：`Genres: NameGuidPair[]`，ID 与 `GET /Genres` 一致）。
  - `GET /Items/Prefixes`：返回可见条目按 `sort_title` 归并后的 `[{"Name":"#"}, {"Name":"A"}, ...]`（数字与 CJK 等非 ASCII 字母归入 `#`，SQL 侧最多返回 27 行且不依赖后端排序规则）。
  - 三者均支持 `ParentId`、`IncludeItemTypes`、`Recursive` 与用户 ACL（无权限 `ParentId` 返回 `404`），并纳入目录聚合并发背压保护。
- **Slice 4（条目图片清单）**：
  - `GET /Items/{item_id}/Images`：返回 Emby `ImageInfo[]`（`ImageType`、`ImageTag`、可选 `ImageIndex`/`Width`/`Height`/`Size`），复用 `CatalogService` ACL，`ImageTag` 与 `GET /Items/{item_id}` 一致，刻意不暴露宿主机文件路径 `Path`；虚拟条目返回 `[]`。
- **Slice 5（用户配置、分组选项与持久化 DisplayPreferences）**：
  - `POST /Users/{user_id}/Configuration`：允许本人或管理员提交受限 JSON 对象（64 KiB 上限），合并持久化到既有 `user_emby_configuration` 表并返回 `204`；读取沿用 `GET /Users/{user_id}`（含 `force_admin_library_order` 约束）。
  - `GET /Users/{user_id}/GroupingOptions`：按用户可见媒体库及排序返回 `NameIdPair[]`。
  - `GET /DisplayPreferences/{display_preferences_id}` 与 `POST /DisplayPreferences/{display_preferences_id}`：新增双后端表 `user_emby_display_preferences`（SQLite `0268` / PostgreSQL `0272`，按 `(user_id, client, display_preferences_id)` 隔离存储，单条上限 32 KiB、每用户上限 128 条并自动淘汰最旧记录），`Client` 不区分大小写归一，读取时合并默认值并始终回显当前 `Id` 与 `Client`。

## Emby P1 兼容面补齐（零新表批次：Slice 1 / 2 / 3 / 5，2027-01-02）

证据等级：**服务端行为、ACL 隔离、设备令牌吊销、`/embywebsocket` 下行消息、外挂字幕上传与流式读取由本地 macOS `arm64` 进程内真实 HTTP / WebSocket socket 集成测试覆盖（`tests/emby/emby_p1_compat.rs`）；第三方播放器（Infuse / VidHub / Hills / Yamby / SenPlayer / Emby Web）真机联调与启用外部字幕插件时的实机下载待部署后验证**。Slice 4（`Playlists`）因涉及新增双后端表，已按约定单独拆出留待后续确认。

- **Slice 1（测速、网络拓扑判断与公开品牌配置）**：
  - `GET` / `HEAD /Playback/BitrateTest`：要求 Emby 鉴权；`Size` 默认 `500_000` 字节，合法范围 `1..=10_000_000`（越界返回 `400`），通过异步重复流输出零落盘合成字节并附 `Content-Length` 与 `Cache-Control: no-store`。
  - `GET /System/Endpoint`：要求 Emby 鉴权；通过 Lux 受信任代理 IP 解析器计算 `IsLocal`（回环地址）与 `IsInNetwork`（私网/回环），忽略不可信 `X-Forwarded-For` 且对畸形代理链 fail-closed。
  - `GET /Branding/Configuration`、`GET /Branding/Css`、`GET /Branding/Css.css`：公开路由（免鉴权），返回空默认品牌配置与空 `text/css; charset=utf-8`，消除登录页 404 噪声。
- **Slice 2（首页推荐、即将播出与 Latest 别名）**：
  - `GET /Items/Latest`：与 `GET /Users/{user_id}/Items/Latest` 共用实现，按 `UserId` 或当前登录主体解析目标用户并沿用跨用户/媒体库 ACL。
  - `GET /Users/{user_id}/Suggestions`：结合 `HomeService::carousel` 与有界高分回退构建推荐页，支持 `Type`、`MediaType`、`StartIndex`、`Limit` 与用户可见性 ACL。
  - `GET /Movies/Recommendations`：返回裸 `RecommendationDto[]` 数组，按用户收藏/已播电影挑选种子（`CategoryLimit` 默认 5、上限 8）并经 `similar_items_page` 扩展（`ItemLimit` 默认 8、上限 20），严格执行 `ParentId` 与媒体库/分级 ACL。
  - `GET /Shows/Upcoming`：返回用户可见且未播放、首播日期（`premiere_date` ISO 日期前缀）晚于当前 UTC 日期的 `EPISODE` 分页列表，按首播日期升序排列。
- **Slice 3（通用 `UserData`、管理员设备管理与会话消息推送）**：
  - `GET` / `POST /Users/{user_id}/Items/{item_id}/UserData`：统一读写 `Played`、`IsFavorite`、`PlaybackPositionTicks`、`PlayCount`、`LastPlayedDate`（RFC3339）、`HideFromResume` 并返回最新 `UserItemDataDto`；跨用户非管理员返回 `403`，不可见条目返回 `404`，非法负数/时间返回 `400`，对 ADR-058 `VirtualItemId` 禁止修改播放态（返回 `422`）。
  - `GET /Devices`、`GET /Devices/Info`、`DELETE /Devices`、`POST /Devices/Delete`：严格限制管理员（`can_manage_server()`，非管理员返回 `403`）；复用既有 `user_devices` 表分页列举与查询；删除设备时在单事务内同时吊销该 `device_id` 对应的 `access_tokens` 与 `web_sessions` 并立即失效认证缓存。
  - `POST /Sessions/{session_id}/Message`：严格限制管理员（`403`），请求体上限 16 KiB；向匹配的活动 `/embywebsocket` 连接发送有界 `GeneralCommand`（`DisplayMessage`，含 `Header`/`Text`/`TimeoutMs`），目标离线时返回幂等 `204`。
- **Slice 5（本地化静态表、字幕扩展路由、远程/上传字幕与 FallbackFont）**：
  - `GET /Localization/Cultures`、`GET /Localization/Countries`、`GET /Localization/ParentalRatings`、`GET /Localization/Options`：鉴权静态内置表，零数据库查询。
  - `GET` / `HEAD /Items/{item_id}/Subtitles/{stream_index}/Stream.{format}`：复用无 sourceId 字幕读取链路，消除带扩展名字幕 URL 的 404。
  - `GET /Items/{item_id}/RemoteSearch/Subtitles/{language}` 与 `POST /Items/{item_id}/RemoteSearch/Subtitles/{subtitle_id}`：严格限制管理员；完全通过 Plugin Platform v2 字幕插件执行搜索/下载与库根目录安全校验写入（核心进程不直连外部字幕站）；未启用字幕插件时搜索返回 `[]`。
  - `POST /Videos/{item_id}/Subtitles`：已在 `/Videos/*` 路由白名单放行，严格限制管理员；解码 Base64 UTF-8 字幕内容并复用 `PluginService::write_item_subtitle_sidecar` 执行格式白名单、大小上限与规范化媒体库根目录边界校验，成功返回 `204`。
  - `GET /FallbackFont/Fonts` 返回 `[]`，`GET /FallbackFont/Fonts/{name}` 返回 `404`。

## Emby P1 Slice 4（Playlists 双后端表与完整兼容面，2027-01-02）

证据等级：**服务端双后端迁移、外键级联、CRUD/容器展开/拖拽重排/权限与 ACL 隔离由本地 macOS `arm64` 进程内真实 HTTP socket 集成测试与存储测试覆盖（`tests/emby/emby_p1_playlists.rs`、`tests/storage/storage.rs`）；PostgreSQL 实库迁移执行与第三方播放器真机联调待部署后验证**。

- **双后端存储与迁移**：新增独立表 `playlists` 与 `playlist_items`（SQLite `0269` / PostgreSQL `0273`，登记于 `docs/migration-map.json`），零后端 SQL 分支；支持同一条目重复加入（每次加入分配独立 UUIDv7 `PlaylistItemId`）、外键级联删除（删除用户自动清理其播放列表，删除媒体条目自动移除对应项）与事务内稠密重排（无单列唯一位置约束冲突）；单列表上限 `2000` 条、单次增删上限 `200` 项。
- **权限与安全边界**：任意已启用登录用户可创建与管理自己的私有播放列表；仅管理员（`can_manage_server`）可将 `IsPublic` 设为 `true`（普通用户返回 `403`）；读取要求本人、公开或管理员（否则 `404`），编辑/增删/重排/删除要求本人或管理员（否则 `403`）；所有列表与成员计数按**查看者**自身媒体库 ACL 与内容分级实时过滤；所有入参拒绝 ADR-058 `VirtualItemId`（`422`）。
- **核心路由与 Emby 目录整合**：
  - `POST /Playlists`（支持 Query 与 JSON Body 合并）、`POST /Playlists/{playlist_id}`、`GET` / `POST` / `DELETE /Playlists/{playlist_id}/Items`、`POST` / `DELETE /Playlists/{playlist_id}/Items/Delete`、`POST /Playlists/{playlist_id}/Items/{item_id}/Move/{new_index}`。
  - 添加 `Series`/`Season`/`BoxSet` 时自动按顺序展开查看者可见的可播放子条目（`Movie`/`Episode`/`Video`）；每条返回项附加稳定 `PlaylistItemId`。
  - 虚拟视图 `GLOBAL_PLAYLIST_LIBRARY_ID`（`CollectionType: "playlists"`、`Name: "播放列表"`）在存在可见播放列表时自动出现在 `/Users/{user_id}/Views`，并打通 `/Items?ParentId=...`、`/Items?IncludeItemTypes=Playlist`、`/Items?Ids=...`、`/Items/{playlist_id}`（GET/POST/DELETE）、`/Items/{playlist_id}/Ancestors` 与首条可见项封面图回退（`/Items/{playlist_id}/Images/Primary`）。
