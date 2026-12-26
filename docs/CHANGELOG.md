# Lux 更新日志

Lux 的版本变更记录，从 `0.1.0` 开始按版本倒序排列。

> 格式：本日志按 git-cz（Conventional Commits）的类型分组，每个条目就是一行 `type(scope): 摘要`；
> 类型包括 `feat`（新功能）、`fix`（修复）、`perf`（性能）、`refactor`（重构）、`docs`（文档）、`build`（构建）、`test`（测试）、`chore`（杂项），`💥 BREAKING CHANGES` 表示破坏性变更。
> 版本开头用一句话说明这个版本的主线，细节留在提交和对应文档里。日志根据源码版本、Git 提交和已记录的验证结果整理；日期是对应提交日期，不等同于已发布到各渠道的正式发布日期。每个版本只记录主要的用户可见变化，不逐条复制 Git 提交。
>
> 发版时两处都要改：本文档，以及应用内「设置 → 更新日志」页面使用的内置列表：新版本条目追加到 `web/src/features/admin/changelog/releases/` 下对应大版本的文件（如 `v0-7.ts`）；新大版本需新增文件，并在 `releases/index.ts` 中按倒序插入（该页面不读取本文件）。

## [0.8.3] - 2026-12-26

0.8.3 带来全链路后端性能优化（双后端新索引 SQLite 0264 / PostgreSQL 0266–0267、零拷贝 DTO 序列化、批处理写入与播放/认证热路径提速）、架构收口重构、Emby `library.new` 逐条事件与单用户接口补全，以及针对 0.8.2 重设计的全站 Web 多轮巡检修复。

### ✨ feat

* **webhooks:** 扫描入库时为每个新条目发送 Emby 兼容的 `library.new` Webhook 事件，附带完整 `Item` 与 `ProviderIds`。

* **admin-users:** 单用户管理接口（`GET`、资料 `PATCH`、`DELETE`、`POST` 恢复）与列表接口字段对齐，补全 `createdAt`、活跃度与播放次数。

### ⚡ perf

* **storage,catalog:** 数据库索引、执行计划与批处理写入优化（SQLite 0264、PostgreSQL 0266–0267）

  - 新增扫描/合集/最近入库复合索引与 PostgreSQL `sort_title` `pg_trgm` GIN 索引；消除可空 `OR` 键集扫描，任务活动条目改为索引查找，并优化未播/可见/续播 SQL 计划与 `O(N)` 条目装配。
  - 批量写入 manifest 增量、演职员、探测章节、内容限制索引/标签与归档观看状态；将 195 条变参动态 SQL 改为非持久语句，优化 SQLite PRAGMA、写事务与 `analyze_catalog` 边界，缩略图重试抢占收敛至 2 条无锁查询。

* **api,emby,playback:** 零拷贝 DTO 序列化与播放/请求热路径提速

  - Emby 与 Lux Web 目录/详情/媒体流改用零拷贝 DTO 序列化，并行执行目录查询与富化并减少整页克隆；HTTP 中间件引入零分配快路径与媒体库缓存。
  - 合并签名播放鉴权、采用单次阻塞 Range I/O 与内嵌字幕缓存、事件驱动 HLS 启动通知，消除 Emby 播放进度心跳冗余 SQL。
  - 缓存认证黑名单与访问限制、去重 CSRF 校验、空闲调度跳过写锁、精简 Emby WebSocket 轮询、零订阅 Webhook 短路并共享 `Arc<PluginCatalog>`，缩减扫描/元数据/图片本地 I/O。

### 🐛 fix

* **web:** 针对 0.8.2 重设计开展全站多轮稳定性与交互修复

  - **管理后台**：恢复通知目标编辑器的 Webhook 配置字段与校验；修复用户管理样式与权限面板、媒体库对话框（Portal/CSS）、插件诊断、Cron 预览、图片策略、转码/运维/设置流程及移动端抽屉可访问性。
  - **播放器**：修复 MSE/MKV 播放引擎与 Matroska `BlockGroup`、会话生命周期、音轨/字幕切换与互斥弹层、弹幕、快捷键/Esc 优先级、窄屏控件与安全区提示条。
  - **浏览与外壳**：修复轮播 TTL 与媒体库隔离、收藏预取、观看历史、详情分集与内联刷新错误提示、媒体编辑对话框，以及外壳导航/焦点陷阱、浅色主题 Token、开关对齐、触控悬停、认证/初始化与活动同步。

* **api,storage:** Emby 公开系统信息的初始化向导状态改由 `SetupService` 提供；媒体删除与扫描探测更新增加立即写锁保护。

### ♻️ refactor

* **backend:** 架构收口与重复样板清理（无对外契约变更）

  - 引入内部宏消除 63 处手写错误实现与 48 个影子 Row 结构，将 `DatabaseBackend` 双后端分支从 247 处收敛至 10 处并提取通用分页/WHERE 构建器。
  - 完成 `SetupState`/`ReadyAppState` 清理，将 269 个管理端与非管理端 Axum Handler 迁移至统一鉴权提取器与 `ApiResult`；统一后台监督句柄、有序停机、任务池以及探测/重识别编排。

## [0.8.2] - 2026-12-25

0.8.2 带来 Web 端全站视觉与交互重设计（双画布设计体系与全新导航、浏览、详情及设置/后台布局），并清理已废弃的 `test` 分支 CI 工作流（无后端逻辑变更、无数据库迁移）。

### ✨ feat

* **web:** 升级双画布设计体系、单侧边栏外壳与首页/详情页动态交互

  - 引入双画布设计 Token 与 Podcast 强调色预设；采用单侧边栏导航、全局 `Cmd+K` 搜索入口与移动端毛玻璃底部标签栏。
  - 首页轮播支持无缝拖拽切换与实时背景色插值；媒体详情页加入整页海报色溢背景与移动端操作栏。

* **web:** 全站浏览、详情、账户设置与管理后台页面重设计

  - 统一媒体库、收藏、搜索、观看历史等浏览页的编辑式页头、强调色筛选胶囊与海报网格，重做媒体/合集/人物详情页及认证页与共享控件、浮层、媒体弹窗。
  - 账户设置与管理后台全部子页升级为内嵌分组（inset grouped）双画布卡片与控件布局。

### 🐛 fix

* **web:** 修复首页轮播拖拽速度采样的子帧异常峰值；消除未留白卡片包裹，并打磨弹窗层级 `z-index`、媒体库对话框表单、浅色模式对比度、收藏角标、搜索胶囊、管理设置/转码页及移动端窄屏布局。

### 🔧 chore

* **ci:** 移除已废弃的 `test` 分支构建工作流，统一由 `main` 分支发布。

## [0.8.1] - 2026-12-24

0.8.1 聚焦于通知模板与 Emby Webhook 兼容增强、远程章节查找调度优化、播放继续观看修复与各插件宿主链路全面加固，并完成一轮前后端性能优化与大文件模块化拆分（无数据库迁移）。

### ✨ feat

* **notifications:** 丰富通知模板、事件负载与 Emby Webhook 兼容

  扩展播放会话、扫描入库/对账、重新识别与条目删除等事件的通知上下文与模板渲染能力，并补齐 Emby Webhook 兼容字段与负载文档。

* **chapters:** 优化远程片头/片尾查找调度、单集结果记录与持久化限流退避

  - 扩展 `ChapterLookupRpcResult`（`failedKeys`、`unprocessedKeys`、`rateLimitedRetryAfterSeconds`）及宿主校验；队列按 `NULL > FAILED > NOT_FOUND > FOUND` 与最新入库时间优先调度，移除单集批次重叠。
  - `FOUND` 刷新周期延至 180 天，`NOT_FOUND` 按 7–90 天指数退避并保留 `last_success_at`；远程插件限流冷却持久化到 `plugin_kv`，中断前先应用已完成的部分批次结果。

### ⚡ perf

* **backend:** 服务端热路径与人物查询优化

  目录与路由改用无锁 LRU、共享缓存键与零分配指标；Emby 目录预解析字段集、零分配十六进制编码并并行查询详情计数；API `ReaderStream` 使用有界高吞吐缓冲；日志扫描与导出前释放管理器锁；`find_person_credits_for_libraries` 与 `person_id` 目录过滤改走索引路径。

* **web:** 包体瘦身与播放/详情页性能提升

  延迟加载远程 MKV 字幕读取器与认证流、拆分管理端用户页分包、预压缩 WASM 并移除 11 个未引用静态资源；将 `MediaSession` 更新从 10Hz 播放时钟剥离、记忆化根/详情上下文，并并行拉取人物详情作品列表。

### 🐛 fix

* **playback:** 修正重看旧集时的「继续观看」与代理直连票据管理

  重看已播分集超过续播阈值时重置 `is_played` 并保留 `play_count`，剧集续播候选优先按 `last_played_at` 排序，二刷及以上播完自动推进到下一集；同时为代理候选正确注册与撤销直连票据。

* **plugins:** 全面加固插件宿主链路

  - 共享运行时与网络统一 IPv4-mapped/6to4/Teredo/NAT64 SSRF 校验、no-proxy 传输、4 MiB RPC 行限额与优雅停机。
  - 弹幕与章节改走常驻运行时（≥60s 超时）并控制并发与单批 6 集；刮削透传 `supportedItemTypes`、保留 `PLUGIN_PROVIDER_NOT_FOUND` 负缓存、下载豆瓣图片携带 `Referer`/`User-Agent` 并修正评分同步低置信度处理。
  - 通知链路加固 Webhook SSRF/重试/密钥持久化；登录背景与 IP 归属放行 Bing/TMDb CSP、`If-None-Match` 缓存短路并补防击穿与熔断；Emby 迁移修复权限边界、分集匹配上下文、游标与断点恢复；STRM 探测支持 `#EXTM3U`/`file://`、常驻并发进程与 429/5xx 冷却，并修正 `save_media_probe` 外挂字幕保留范围。

* **web:** 人物详情页预留顶部栏安全间距并收紧顶部模糊遮罩。

* **docker:** 拷贝真实源码后刷新 `src`/`crates` 文件时间戳，避免多阶段构建的 Cargo 缓存沿用占位 `lux-plugin-protocol` 导致编译失败。

### ♻️ refactor

* **backend,web:** 持续模块化拆分（无对外契约变更）

  后端拆解存储、插件、播放、扫描、元数据、Webhook 与日志等 11 个大文件并统一 HMAC/按 key 异步锁与管理端字幕落盘入口；Web 端拆分 `PlayerPage`、`usePlaybackRuntime`、`LibraryPage`、`AdminUsersPage`、`PersonDetailPage` 与 `HomePage`。

## [0.8.0] - 2026-12-16

0.8.0 的主题是插件平台 v2（ADR-055）：协议抽成独立的 `lux-plugin-protocol` crate，配上 `lux-plugin` 本地 CLI，宿主补齐生命周期、
KV 与权限，并把字幕插件的搜索/下载接进管理 API 与 Web。Web 端做了一轮整体改版，存储层继续做压缩与索引瘦身（迁移 0258–0265），
另有弹幕、章节与扫描的若干修复。

### 💥 BREAKING CHANGES

* **plugins:** 插件不再收到 `LUX_CONFIG_DIR`

  所有需要读配置的插件统一只从 `LUX_PLUGIN_CONFIG_PATH` 拿自己的专属配置文件路径，共享配置目录的注入已移除（`notification`
  插件的凭据由 RPC 参数下发，两种路径都不注入）。仍依赖 `LUX_CONFIG_DIR` 读共享目录的老插件需要改成读自己的配置文件。

### ✨ feat

* **plugins:** 插件平台 v2（ADR-055）

  - 协议单一事实源迁到 workspace 子 crate `crates/lux-plugin-protocol`，导出 Draft 2020-12 的 manifest / RPC JSON Schema
    （v1 与 v2）。新增 `lux-plugin` CLI：`validate`（离线校验 manifest、入口与 SHA-256）、`dev`（mock 宿主单步调用并实时打印
    stderr）、`conformance`（协议与生命周期一致性检查）、`schema`（导出 Schema 给 IDE 校验）。
  - 生命周期方法真正接通：`plugin.hello` / `plugin.health` / `plugin.shutdown`。停用、卸载、重启或关闭服务时宿主先发
    `plugin.shutdown` 并给 500ms 优雅退出窗口，未实现或超时再强杀；管理员可用 `GET /api/v1/admin/plugins/{plugin_id}/health`
    探测健康状态，老插件不支持时平滑降级。
  - v2 通用原语：`apiVersion: 2`、`type: general`、`subscribedEvents`、`permissions.hostApi`、`PLUGIN_TASK:*` 调度、双向 stdio
    RPC、`plugin.config_changed` 热重载，以及按权限校验的 Host API（`host.kv.*`、`host.library/item.*`、
    `host.playback.userState`、`host.task.reportProgress`）。
  - 存储新增 `plugin_kv` 表与 `installed_plugins.granted_host_api_json`（SQLite 0263、PostgreSQL 0265），带事务性的按 key /
    按插件配额；官方插件 ID 按能力解耦，并捕获插件的 stderr 便于排障。

* **plugins:** 字幕插件的搜索与下载接进管理 API 与 Web

  条目页的字幕编辑器新增插件搜索与下载入口，插件返回的候选可在界面里挑一条交给插件落盘，Web 类型与测试同步更新。

* **web:** 一轮整体改版

  - 首页轮播重做，按当前条目动态取色；搜索页改成固定顶部工作台；观看历史改成按天分组的「海报墙」。
  - 合集与人物详情页重做；媒体库画廊与收藏页重做；浏览页头部与筛选浮层精简。
  - 继续观看支持直接移除条目；多版本合并条目的「拆分」入口移进对话框；全局合集卡片与条目详情统一跳转到合集详情页。

### ⚡ perf

* **storage:** 压缩与索引瘦身（迁移 0258–0265）

  - `person_credits` 规范化为整数键表并支持可续跑的压缩（PostgreSQL 0263、SQLite 0261）；已结算的元数据完整性压缩成单行位图
    快照（0260 / 0262）。
  - `media_item_nfo_cache` 改用十六进制指纹压缩并支持可续跑回填；本地元数据回填改为由 `media_sources` 驱动并删掉一个 54 MB
    索引（0259 / 0260）；清理 phase 3 的冗余索引并瘦身图片 `source_url` 索引（0258 / 0259）；`catalog_items` 可见性改用部分
    索引（0264）。
  - PostgreSQL 侧 `media_streams` 与 `item_images` 调高 `fillfactor`（0262），压缩宽度按 `null_frac` 加权、压缩比调至 1.7 倍；
    新增维护追赶轮与 64 MiB 压缩下限；`NO_IMAGE` 尝试按请求的图片计划收窄并清理已完成行。

* **danmaku:** 跨库扫描限制并发并加失败退避。

* **chapters:** 片头/片尾并发提取，并修正远程 ID 查找。

* **scanner,storage:** 降低 PostgreSQL 压力，避免本地 NFO 回填卡死。

### 🐛 fix

* **danmaku:** 保留分集后缀前的空格，并对所有候选去重。

* **chapters:** 插件返回 429 时熔断远程查找。

* **scanner:** 删除媒体时清理 `filesystem_entries` 并恢复孤儿记录；合并剧集的连载分集路由回主层级。

* **merge:** 非 cut 的版本标签不再阻止自动合并（LUX-841）。

* **plugins:** 官方插件 ID 按能力解耦并捕获插件 stderr；导出 `normalized_danmaku_identifier` 给插件 crate 使用。

* **web:** 全局合集从条目详情重定向到合集详情页，合集卡片链接修正。

### 🔧 build

* **docker:** 构建成功但 promote 被跳过时仍执行 manifest 合并；`test` 的已校验 manifest 在同步到 main 时 promote 为 `latest`。

## [0.7.37] - 2026-12-11

这版几乎全是存储层的瘦身与清理：删掉没人用的大索引、给 PostgreSQL 高变更表调 fillfactor 并回收膨胀，把选中的候选 JSON 压缩、
清理已结算的图片尝试与延迟任务，顺手修了本地文件在 Emby 端 `MediaSources.Path` 为空的问题。

### ⚡ perf

* **storage:** 索引瘦身与膨胀回收（迁移 0256–0258）

  删除没有查询使用的大索引（指纹统计索引、`completeness_missing` 索引），合并 `person_credits` 的查询索引，并清理一批过期数据：
  已结算的图片尝试、到期的 Emby 匹配记录、已完成的延迟 reidentify 任务与终态任务的临时行。PostgreSQL 侧给高变更表调高
  `fillfactor` 以利用 HOT 更新、按 `pg_stats` 估算膨胀比例，并把人工回收阈值交给 autovacuum。SQLite 对应迁移为 0256、0257，
  PostgreSQL 为 0256–0258。

* **storage:** 候选与详情的存储压缩

  选中的元数据候选 JSON 会压缩后再保存，并推迟到演员补充窗口结束之后，避免在批次中途改写；`media_streams.details_json` 去掉
  占位默认值，presence 查询的 SQL 也一并整理，减少无意义的行膨胀。

### 🐛 fix

* **emby:** 本地文件的 `MediaSources.Path` 不再为 `null`（PR #65）

  本地文件条目在 Emby 详情里可能返回 `null` 的 `Path`，部分客户端会因此在选择播放源或下载时出错。现在对本地文件输出非空的合成
  路径，并把合成 `Path` 的构造与回退归一化到同一处，避免不同入口产生不同形状。

## [0.7.36] - 2026-12-06

这版给了管理端一个远程访问开关，让原生 Lux 客户端在播放会话和登录设备里显示真实的设备与平台，并修了 NFO 根标签与
provider ID 大小写造成的重复/串片问题，以及 Emby 端 SERIES / SEASON 条目缺 STRM 目录路径的问题。

### ✨ feat

* **web:** 用户权限页新增「允许远程访问」开关

  管理员在用户详情的「权限」区块里可以直接切换该账号能否从内网与回环地址以外访问，改动立即提交（`canRemoteAccess`），成功后
  同步更新详情与列表缓存并给出「已开启远程访问」/「已关闭远程访问，仅允许本地访问」提示；失败在原位提示重试。之前这个策略只能
  通过接口调整，界面上看不到也改不了。

### 🐛 fix

* **playback:** 原生 Lux 客户端的播放会话与设备身份不再被写成「Lux / Web」

  携带客户端令牌（`X-Lux-Token` / `X-Emby-Token` / `Bearer`）时，`/api/v1/playback/sessions/{id}/events` 与
  `/api/v1/items/{id}/progress` 以前固定记录 `"Lux"` / `"Web"`，管理台的正在播放和设备列表因此分不清是手机、平板还是电视。
  现在结合 `access_tokens` 的设备信息与 `User-Agent`（`LuxPlayer/<版本> (<platform>)`，`AndroidTV` 归一为 `Android TV`）记录真实
  设备与细分平台名（`Lux iOS` / `Lux iPadOS` / `Lux Android` / `Lux Android TV`）；登录与设备清单也按同一规则识别 `deviceType`，
  非 Lux 客户端仍回退 `EMBY`。浏览器 `lux_session` Cookie 请求保持原来的 `"Lux"` / `"Web"` 标识不变。

  真机联调还需要客户端侧同步上报同一格式的 `User-Agent`，完成后复测；本轮已加自动化回归（`tests/api_web/web_playback.rs`、
  `src/auth/emby.rs`）。

* **metadata:** NFO 根标签、provider ID 大小写与本地 NFO 冲突（PR #63）

  写回 NFO 时按条目类型选择根标签（`<movie>` / `<tvshow>` / `<season>` / `<episodedetails>`），自闭合的根标签也会被归一；
  provider ID 的键从存储、enricher、NFO 写回、候选替换一直到 Emby/Lux DTO 统一小写，消除 `Tmdb` 与 `tmdb` 并存导致的重复
  `uniqueid` / `*id` 节点。`ONLINE_CONFIRMED` 与带路径标记（`{tmdb-...}`）的条目不再被标题冲突的本地 NFO 串片污染，候选选择
  覆盖磁盘 NFO 时会重建一份干净的 NFO。

* **emby:** SERIES 与 SEASON 条目返回 STRM 目录路径（PR #64）

  剧集与季度容器现在会批量查询代表性的活跃 `STRM_URL` 分集源路径（每批 500、确定性排序、SQLite 与 PostgreSQL 通用），再用
  `scanner::parse_season_directory` 推导出相对媒体库根的剧集/季度目录：年份嵌套、标准 `Season`/`Specials` 和没有季目录的平铺剧集
  都能给出正确路径，并且永远不会把媒体库根自身暴露出去。非 STRM 的本地媒体和空容器继续回退到 `emby_safe_path` 占位。

## [0.7.35] - 2026-12-02

这版修的是两处「顺序」问题：开启读模型后媒体库分页会按主键顺序返回，排序看起来失效；首页「最新 XX」栏目点进去也不是按入库时间排的。
另外把 README 和官网重写了一遍。

### 🐛 fix

* **catalog:** 读模型分页保持排序

  `read_model_rows_for_ids` 之前按 `IN (...)` 的主键顺序返回结果，多条目分页时页内顺序被打乱；现在按
  `shadow_catalog_library_page` 返回的已排序 id 重新排列。同时把 `shadow_catalog_library_page` 的 `ORDER BY` 与
  `catalog_item_order` 对齐：补上 `sort_title` 决胜键，`SortTitle` 降序的决胜方向一致，评分与年份为 `NULL` 的行在
  SQLite 与 PostgreSQL 上都稳定排在最后。

* **web:** 首页「最新 XX」按入库时间打开，媒体库页支持 URL 排序参数

  首页最新栏目的链接现在带 `?sortBy=DateCreated&sortOrder=Descending` 进入媒体库页（虚拟全局合集库除外），点进去看到的
  就是按入库时间倒序的结果；`LibraryPage` 会读取 URL 里的 `sortBy`/`sortOrder`，之后在工具栏改排序仍是即时切换，不会
  被 URL 拉回去。

### 📝 docs

* **readme:** 重写定位、授权说明与已知限制

  README 改成以当前能力为基线：一句话定位（Rust 核心 + 同源 Web + Emby 兼容层）、授权说明前置、特性总览（媒体库与元数据
  治理、分级播放、插件、Emby 客户端），并单列「已知限制」（受控转码边界、`.strm` 地址可见性、容器以 root 运行、明确不做的
  范围）。

* **site:** 官网首页与配置指南刷新

  GitHub Pages 首页的特性网格围绕 Web 分级播放、插件商店、Emby 兼容层与运维重写，新增 Lux 客户端区（iOS TestFlight 与
  Android APK 入口），配置指南同步了 GPU 转码、客户端连接、调优默认值与常见问题。

## [0.7.34] - 2026-11-30

这版一半是推荐算法的第二轮调优，一半是架构治理收尾：轮播改成按媒体类型均衡取候选、给新入库和新更剧集预留席位、冷却窗口拉到 21 个
批次；Stage 5 把 storage / application / API / Web 剩下的大文件全部拆开，去掉 Tailwind v4，ts-rs 绑定扩到 32 个，`.database()`
直连预算从 144 降到 101。另外 fill-missing 刷新现在会给已有 NFO 演员补头像。

### ✨ feat

* **recommendations:** 按类型均衡候选、预留新片席位、冷却窗口 21 批次

  候选池在 SQL 层按媒体类型分别取前 100 个高分电影与前 100 个高分剧集（避免单一类型因评分分布差异把另一类型挤出去），再补充最近
  30 天内新入库或有新单集入库的未看资源前 40 条；最终仍用确定性排名加权无放回抽样（衰减指数 `0.45`，无首屏固定锚点）生成最多 7 个
  推荐，其中优先预留最多 2 个席位给近 30 天的新资源，其余从均衡池抽取。冷却从 7 个批次扩到 21 个批次，候选不足时按最久未展示回退。

  评分映射改成分段线性：`0–8.5` 分每分 `+5`（最多 `+42.5`），`8.5–10` 分每分 `+1`（最多 `+1.5`），抑制 9.0 以上虚高冷门片垄断；
  发行年份的调整按首播与连载区分（当年首播 `+18`、上一年首播 `+9`，往年首播但持续更新的连载剧按 `last_air_date` 给 `+6`/`+3`）；
  入库新鲜度改用 `COALESCE(catalog_items.recent_added_at, media_items.added_at)`，跟得上新分集。抽样阶段另加「单一媒体类型最多占
  4 个」的限制（候选不足时放宽），批次历史保留 21 天。前端轮播缓存绑定批次键，长驻标签页回到前台或跨过换批点时立即拉新批次。

* **people:** fill-missing 刷新补齐已有 NFO 演员的头像

  以前 fill-missing 只看元数据、图片、演职员、外部 ID 和预告，NFO 里已存在但没存头像的演员会一直空着。现在请求计划里多了
  `needs_actor_profiles`，并按条目关系记录在线头像同步状态（是否已同步、尝试次数、下次重试时间）：只给已有演员补缺失头像、不追加
  在线演员列表；下载失败会退避并在到期后重试，同步成功后不再重复请求。同时允许显式开启回环 HTTP 的头像地址。

### ♻️ refactor

* **arch:** Stage 5 把剩余大文件全部拆开

  `storage/users.rs` 与 `storage/catalog.rs` 拆成子域模块，`repository_tests.rs`（38.9k 行）拆成 10 个域模块，`application` 里 9 个巨型
  服务（合计 58k 行）按职责拆分，API 的 `admin_users`、`users`、`emby_handlers` 也拆开。分层门禁覆盖 346 个 Rust 生产文件与 335 个
  Web 文件，0 循环、0 越层；`.database()` 直连预算从 144 降到 101。

* **api:** 对齐分页与错误契约，ts-rs 绑定扩到 32 个

  `GET /api/v1/libraries/{id}/latest`、`GET /api/v1/people` 等接口的 Web 类型与实际响应对齐（`items` 信封与 `hasNext`），生成的
  TypeScript 绑定从 12 个增加到 32 个，`check-api-types.sh` 一起更新。

* **web:** 去掉 Tailwind v4，样式按语义令牌拆分

  删除 Tailwind v4 与三个未使用的样式依赖（`clsx`、`class-variance-authority`、`tailwind-merge`），新增独立的 `reset.css`；`types.ts`
  拆成 8 个无环域模块，四个超大页面按区块拆分，`react.css` / `admin.css` 按语义主题令牌拆成域样式表。

* **startup:** Setup 模式不再启动 ready-only 的后台任务

  选择 Setup 与 Ready 路由之前会先构建全部服务并启动后台 worker 的历史行为，现在只在 Ready 模式启动这些任务，Setup 模式不再空转。

本轮没有数据库迁移；合并 stage5 时，5 个被拆分路径与新功能冲突，均按语义移植到新模块（演员身份匹配与头像重试、`needs_actor_profiles`、
均衡候选池的查询与 `recent_arrival_rank`、以及对应测试），`cargo check --all-targets --all-features` 通过。

## [0.7.33] - 2026-11-29

这版主体是一次分阶段的架构治理（23 个提交、276 个文件）：Rust 与 Web 两侧按分层规则重新切模块，把历史上最大的几个文件拆开，并用脚本
把边界规则变成可执行的门禁。功能上只加了推荐评分里的「当年度 / 上一年度」加权。

### ✨ feat

* **recommendations:** 推荐评分给当年度与上一年度加权

  按当前 UTC 年份，发行年份等于当年的条目在推荐评分上加 18 分、上一年度加 9 分，用来把新片抬到候选池前列。连载剧按
  `production_year` 与 `last_air_date` 前四位年份中较新的那个参与比较，且不在 SQL 里做不安全的整数转换。

### ♻️ refactor

* **arch:** 分层边界变成可执行门禁

  `src/domain`、`clock.rs`、`security.rs` 不得引用其它内部模块；`config` / `network` 不得依赖 application、api、storage、auth；
  storage 生产代码不得上漏到 application/api/auth；application 不得引用 api，也不得按 `DatabaseBackend::` 分支；api 生产代码
  不得直接用 `sqlx`。`scripts/check-arch-boundaries.py` 现在覆盖 316 个 Rust 生产文件与 293 个 Web TS/TSX 文件，报 0 个循环依赖、
  0 个越层，并新增「每个 API 文件直连 `.database()` 的次数」棘轮，只减不增。后端分支数从 28 个文件 / 267 个分支降到
  22 个文件 / 247 个分支。

* **arch:** 后端按子域拆分

  `api/legacy.rs` 拆出 `state.rs`、`http_middleware.rs`、`legacy_tests.rs`；`media.rs` 拆成 catalog / item / image / streaming / DTO
  五个模块；`emby_catalog.rs` 拆成 query / views / listing / detail / DTO；`playback.rs` 拆成 Emby、Lux Web 与用户标记三块；
  `storage` 的 catalog、users、library 拆成 9 个子域模块。同时统一了 `SupportedImageFormat`、原子文件写入、`PinnedClientCache`
  的 LRU、时钟、`KeyedAsyncLocks`、SQL 占位符与 `CatalogBind` 绑定，并把应用层残留的 `DatabaseBackend` 分支全部消掉。

* **arch:** Web 按域拆分

  `lib/api/client.ts` 拆成一个传输层加 6 个域客户端；注册计划工作台、媒体库、任务与账户页拆开；跨文件重复的 CSS 选择器去重，
  `LuxSelect` 收进 `ui/`；统一 query key 与请求传输，打断 features 之间的 import 环，把媒体、实时、鉴权等共享 context 上提。

* **quality:** Rust 1.100 的 clippy 全量清零

  `cargo clippy --locked --all-targets --all-features -- -D warnings` 在 lib、bin 与全部集成测试上 0 警告，顺带修掉一个触发
  `module_inception` 的嵌套测试模块命名。

外部契约没有变化：本轮没有数据库迁移，Lux API 与 Emby 兼容层的路由、DTO 与状态码保持原样。逐阶段的验证快照记录在
`docs/ARCHITECTURE-GOVERNANCE.md`。

## [0.7.32] - 2026-11-27

这版换了首屏推荐轮播的选片方式：不再留两个固定置顶位，7 个位置都参与轮换，并且对最近 7 天已经上过轮播的条目做冷却避让；
推荐批次缓存（服务端与浏览器）都绑到当前批次键上，跨过 UTC 02:00 之后马上换成新一批，而不是继续显示旧缓存。

### ✨ feat

* **recommendations:** 轮播加 7 天冷却、去掉固定锚位，批次缓存绑定批次键

  - 去掉首屏固定的 2 个置顶锚位，7 个精选位全部由「确定性排名加权无放回抽样」产生，同一批次内稳定、跨批次更换。
  - 每日候选池从 40 扩到 100，并保留最近 7 天的每日批次；抽样时先在近 7 批次没上过轮播的条目里挑，挑不够再按「最久
    未展示」回退。
  - 已看条目不再叠加最多 +30 的最近播放新鲜度加分；「播放活跃度资源最多占 5 个」的约束从 SQL 预截断（候选池只剩 40 条
    时会被误伤）移到精选抽样阶段，候选不足时放宽。
  - `HomeService` 的快照缓存与 Web `sessionStorage` 的轮播缓存都绑定当前批次键，跨过 UTC 02:00 的批次后立刻拿到新一批。

推荐统计仍只在每日批次刷新时物化，首页请求不会因此变慢；本轮没有数据库迁移。

## [0.7.31] - 2026-11-27

这版是一次大扫除式的性能版本：数据库读模型瘦身并加了守卫触发器、补了两轮索引，几个缓存都加了字节上限，Web 播放器的 MSE
缓冲有了背压和淘汰，还有一批热路径从「每次都查 / 每次都写」改成事件驱动或缓存命中。功能上补齐 Emby 的搜索作用域、条目祖先
链和虚拟文件夹条目数；同时删掉了已退役的 Lux Prism 桌面客户端与设备配对子系统。

### 💥 BREAKING CHANGES

* **auth:** 删除退役的 Lux Prism 桌面客户端与设备配对子系统

  配对相关的接口、存储、安全辅助与前端入口整体移除（`src/auth/device_pairings.rs`、`src/storage/device_pairings.rs`、
  `tests/auth_users/device_pairings.rs`，以及 ADR-041、ADR-047），迁移 0255 直接删除 `device_pairings` 表。仍在使用旧桌面
  客户端或自行调用配对接口的部署需要改用 Web 或 Emby 兼容登录。

### ✨ feat

* **emby:** 搜索结果按 `ParentId` 限定范围，新增条目祖先链与虚拟文件夹条目数

  `GET /Items`、`GET /Users/{userId}/Items` 与 `/Search/Hints` 带 `SearchTerm` 时只在请求的 `ParentId` 子树内搜索（媒体库，
  或下属的剧集/季/文件夹/合集子树），并照旧执行媒体库 ACL；实现是一条 SQLite/PostgreSQL 通用的 `WITH RECURSIVE` CTE，没有
  新增后端分支。新增 `GET /Items/{id}/Ancestors`（含 `/emby` 前缀），按标准 `BaseItemDto` 返回直到所属媒体库的父链，鉴权
  与 ACL 一致，条目不存在或无权返回 404。`GET /Library/VirtualFolders` 的 `ItemCount` 改成一次 `GROUP BY` 聚合，电影、剧集、
  混合与家庭视频库都不再逐库查询。

### ⚡ perf

* **storage:** 读模型瘦身与新索引（迁移 0253、0254）

  0253 删掉没有读者的 `catalog_item_stats`、两个多余索引和 `catalog_items` 上 11 个无读者的列，退役两套不再驱动任何列的
  outbox 触发器，其余触发器补上列清单与 `WHEN` 守卫，只在层级、可用性或入库时间真的变化时才级联刷新；SQLite 的
  `has_available_source` 触发器也加了空操作守卫，避免把没变的行标脏。0254 给 `user_series_next` 的外键和 `people` 合并相关
  列补索引，并清理 `media_items.nfo_metadata_json` 里 0228 之后就重复保存的内联 JSON。

* **api/images:** 图片解析与 Emby 字段投影提速

  图片解析与变体生成走更短的路径，Emby 路由与字段投影减少重复分配，Tokio 线程池按负载配置；黑名单查询合并成一条，解析好的
  可信代理 CIDR 做缓存，中间件开销进一步削减。

* **cache:** 缓存全部加上字节上限

  `ProviderResponseCache` 有总字节预算并把磁盘持久化改成流式；目录页缓存共享 `Arc<CatalogPage>` 且按字节封顶；弹幕播放 XML
  改为流式输出并缓存流式校验结论；共享管理员 API Key 的哈希做带 epoch 失效的缓存，令牌撤销时整批失效。

* **runtime:** 内存与热路径

  Linux 容器里给 jemalloc 配置 decay 与 arena 上限；`PeopleService` 的锁表与 manifest 映射会淘汰，扫描任务的终态记录也会
  回收；STRM 播放与 webhook 复用固定地址的 reqwest 客户端池；身份合并改成事件驱动、封面与日志缓冲改成流式；设备观察写入按
  设备时间窗节流；推荐统计的空闲检查不再取锁、也不唤醒 outbox；`choose_preferred_canonical_person` 改成只读查询。

* **web:** MSE 播放缓冲加背压与淘汰

  HEVC/MKV 播放引擎给 MSE 加上按缓冲水位的背压与分段淘汰，字幕 worker 在停止时真正终止，详情页的无限查询加上上限，避免
  长时间播放或反复切换后内存一路涨。

迁移 0253–0255 会在升级时自动执行；0255 删除 `device_pairings` 表，回滚只能靠备份。

## [0.7.30] - 2026-11-24

这版几乎全是安全与稳定性收紧：图片、STRM、webhook 与 Emby 迁移四条访问外部地址的路径统一到同一套「解析一次、只连校验过的
地址」的原语上；登录限流改成先占额度再验密码，Web 与 Emby 三个登录入口共用一份额度；`can_remote_access` 重新生效，且只按
可信解析出的地址判断。另外合入了 PR #61 的 PostgreSQL 人物序列并发与 FILL_MISSING 修复。

### ✨ feat

* **access:** `can_remote_access` 重新生效，只看解析后的地址

  `RemoteAccessPolicy::is_remote` 之前被简化成恒 `false`，用户策略实际上一直没生效。现在只接受可信 `access-IP resolver`
  解析出的客户端地址（对端 + 已配置可信代理 + 容器默认网关，从右向左）：loopback、RFC1918、IPv4 链路本地、IPv6 ULA/链路
  本地算本地，公网与 Tailscale/CGNAT `100.64.0.0/10` 算远程。Web 登录、Web session、客户端令牌、共享 API Key、管理后台、
  Emby 接口、播放资源（签名直链/HLS）、图片下载与 WebSocket 握手统一执行；远程登录被拒时撤销新凭证并返回 403，可信代理
  配置读不出来或转发链畸形返回 503 而不放行。原来直接读 `X-Forwarded-For` 的 `client_ip` 助手已删除，调用方无法再从请求头
  自行判断本地/远程。

### 🐛 fix

* **images:** 图片下载只连校验过的地址

  校验域名之后到真正建连之间还会再解析一次，DNS 可以在两者之间换成内网地址。现在只解析一次、要求每个候选地址都通过
  `remote_url_policy`，直连时用 `resolve_to_addrs` 固定这组地址，重试复用同一个客户端；演员资料图也走同一条路径。配了代理
  时最终连接由代理发起、host 侧无法固定，仍按私网规则拒绝，并修掉了 socks 代理与 reqwest 代理规则（`HTTP_PROXY`、
  `NO_PROXY` 等）的解析差异。

* **strm:** 拒绝禁止的播放目标并固定解析结果

  URL host 改按 `url::Host` 解析、去掉结尾根点、大小写不敏感地拒绝 `localhost`/`metadata.google.internal`；新增独立的 STRM
  地址策略（局域网 RFC1918 与 ULA 允许，loopback、链路本地、未指定、组播、广播、0/8、240/4、CGNAT、文档网段以及
  IPv4-mapped/compatible/6to4/Teredo/NAT64 形式拒绝）；域名解析后任一候选被拒就整体拒绝，初始请求与每次重定向都用
  `resolve_to_addrs` 固定地址。Web Range 路径命中禁止目标直接 502，不转发上游 body、也不联系目标。

* **emby:** 迁移来源的 URL host 也走 host 侧私网闸门

  带类型的 URL host 在 Emby 迁移里按同一套分类判断，不再依赖字符串前缀。

* **auth:** 登录限流先占额度，且按账户归并

  `is_allowed` 与 `record_failure` 拆成两次调用时，同一账户的并发请求会读到同一个未递增的失败数，一波并发猜测全被放行之后
  才记账。现在合并成一次「预留一次尝试」：额度检查与自增在同一把锁内完成，锁在跑 Argon2 之前释放；凭证错误保留预留，登录
  成功清空，访问地址解析失败、`AccessDenied`、规则读取失败或存储错误则归还预留，不会把服务端故障算成密码错误。限流键改为
  解析后的账户（`user:<id>`），Web 登录、`/Users/AuthenticateByName` 与 `/Users/{id}/Authenticate` 共用一份额度，解析不到
  的用户名或 id 才退回 `name:`/`id:` 桶。

* **config:** 数据库凭据写入与宿主机挂载下的持久化加固

  `database.json` 与选择标记改走同一个私有原子写入：临时文件从创建起就是 `0600`，写完 `fsync`、改名、再 `fsync` 父目录，
  任何失败路径都会删掉临时文件，不会留下写了一半的密码文件。配置目录缺失时按 `0700` 创建，宿主机给的 `0755` 保留，
  world-writable 会在写入前收紧（NFS/SMB 上 `chmod` 失败视为尽力而为并记录）。改名之后父目录 `fsync` 失败（FUSE/SMB、
  部分 NFS）只影响掉电持久性，降级为日志而不是报保存失败。

* **metadata:** PostgreSQL 人物序列并发与 FILL_MISSING 的条目不存在（PR #61）

  并发建人物时 `person_id_sequence` 会撞号：现在用 `pg_advisory_xact_lock` 串行推进，单条 CTE 里读
  `pg_sequence_last_value` 再 `setval`，恢复时先插入显式序列行，`ON CONFLICT DO NOTHING` 的分配重试不再让 PostgreSQL 事务
  进入 aborted 状态，拆分人物身份也加了元数据写锁与事务。FILL_MISSING 里只读的图片/NFO 探查把「条目不存在」干净地转成
  `ItemNotFound`，图片写回前先预检本地目录；只为指纹的写入同步到 `media_item_nfo_cache`，已合并或已移除的条目不再发多余的
  `MetadataUpdated` webhook。

### ♻️ refactor

* **remote_url_policy:** 抽出一套共用的出站地址原语（host 分类、地址判定、DNS pinning），STRM、图片、webhook 与 Emby 迁移
  共用同一份实现；同时修正「展开后的地址」判断并把 IANA 特殊用途网段边界固定下来。

### ⚡ perf

* **people:** 规范化人物合并时不再遍历整个 manifest 目录。

### 📝 docs

* 对齐 `lux-env` 的加载方式、探测默认值、Docker root 规范与安全 cookie 检查的说明。

## [0.7.29] - 2026-11-24

0.7.27 的人物收敛上线后在实机上暴露了两个问题：旧版人物关系快照会被误判成过期、整块挪进隔离区；已经存在的双 NFO 也不
会自己重新读一遍。这版把两件事都补上。

### 🐛 fix

* **people:** 旧版人物关系快照不再被误隔离

  `LUX-FP-1` 时代写下的 32 字节快照，遇到 `LUX-FP-2` 且容器/FUSE 挂载的设备号 `st_dev` 发生漂移时，会被判成「和设备
  不一致」而把好好的 `people.json` 挪进 `quarantine/people-relations/`。现在这种情况回退到精确文件尺寸、纳秒级修改时间、
  片名与年份一起校验，正常的 `people.json` 不会再被隔离。

* **people:** 被误隔离的快照会自动搬回来

  升级后首次启动会跑一次一次性恢复（`lux_meta` 的 `people_quarantine_legacy_fp_recovery_v1`）：把当初因为这个原因被
  隔离、且仍能匹配在库媒体的旧快照迁回原位并重建人物索引（索引 schema 升到 4）。

* **metadata:** 存量的双 NFO 会重新读一遍

  本地元数据队列（`start_local_metadata_outbox_worker`）和手动刷新路径之前没有拿到 `PeopleService`，双 NFO 的演员合并
  在批处理里跑不到；同一批里并发写同一个演员时，`DeferredNfoActorCredits` 的重定向也会指错。两处都已修好，并把本地 NFO
  缓存与人物关系 schema 分别升到 2 和 5，启动后对已完成扫描的根目录重排一次本地元数据回填
  （`nfo_actor_identities_backfill_v1`），已有的 `<片名>.nfo` + `movie.nfo` 会被重新读取，碰撞的演员自动收敛。

升级后首启仍会重建人物索引并额外跑一次本地元数据回填，大库上会有明显耗时；本次没有数据库结构变更。

## [0.7.28] - 2026-11-24

这版只有两个「剧集目录」相关的修复：`Season 1 - CMCTV` 这类带连字符标签的季目录能被识别，剧集不会再被挂到季目录
名下；没有季子目录的平铺剧集也不会再让本地元数据批次一直失败重试。

### 🐛 fix

* **scanner:** `Season N - <标签>` 形式的季目录不再被当成剧集本身

  剧集目录下的 `Season 1 - CMCTV`、`Season 2 - HHWEB`、`S01 - HDR` 这类季目录，以前因为连字符后带着空格不被识别成
  季目录，扫描时该目录自己会被当成一部剧集（剧名、`tvshow.nfo` 和海报全部对不上）。现在 `Season N - <标签>` 和
  `Season N-<标签>` 都按第 N 季处理，标签仍然只用于区分同一季的不同版本（`CMCTV`、`HHWEB` 各成一条来源，合并到同
  一个剧集下）；季区间（`Season 1-2`、`Season 1 - 2`）和多词描述（`Season 1 - Part Two`）仍然不当作标签。

* **metadata:** 平铺剧集不再报 `image path ... is outside the allowed image roots`

  剧集文件直接放在剧集目录下（没有季子目录）时，读取本地 NFO 与图片完整性会把它判成越出媒体库根，日志里刷
  `image path '...' is outside the allowed image roots`，`local_metadata` 批次因此一直失败重试。现在先校验文件所在
  目录在媒体库根内，没有季目录时回退到该目录（与扫描判定剧集目录的规则一致）；文件直接躺在媒体库根下这种没有按剧集
  分目录的情况按「没有本地旁挂」处理，读完整性直接跳过，写入仍然返回未找到。

这次没有数据库结构变更，也不需要重建索引。受影响的目录重扫一次即可看到修正后的剧集归属与版本标签。

## [0.7.27] - 2026-11-24

这版收的是「人物」这条线：同一个演员因为不同来源的 ID 被拆成好几个人物的，现在会自己收敛成一条；NFO 里一个演员写的多个
外部 ID 不再只剩最后一个，同目录的两份电影 NFO 也会互相补齐。

### ✨ feat

* **nfo:** 演员的多个外部 ID 不再互相覆盖（LUX-918）

  过去 `<actor>` 下同时出现 `<tmdbid>`、`<imdbid>`、`<doubanid>` 时，后一个标签会把前一个盖掉，写回也只保留一个。
  现在这些 ID 全部保留（去重排序，主 ID 按 tmdb > douban > imdb 取），电影 NFO 写回时一并写出。同目录同时存在
  `<片名>.nfo` 与 `movie.nfo` 时，只要两份确认是同一部影片（外部 ID 无冲突且至少匹配一个，或片名一致且年份不冲突），
  就会互补补齐缺失的条目外部 ID 和演员 ID；描述不同影片时仍然不合并，LUX-841 的防串片约束不变。

* **people:** 同一演员的多个身份自动收敛，并新增管理员合并接口（LUX-919）

  当同一个演员的多个 provider ID 已经分别建成不同的 `lux-*` 人物时，入库和人物索引重建都会自动选一条主记录（tmdb
  身份优先，其次作品数多的，再其次 ID 小的），把其余人物的身份映射、参演关系、用户收藏、外部收藏迁移与匹配候选引用
  并进主记录，源人物标为 `MERGED`；重启后的清单恢复不会把它重新激活。收藏迁移保留收藏状态并取较新的更新时间。

  另外新增 `POST /api/v1/admin/people/merge`（管理员 + CSRF 或管理权限的客户端令牌），手动把源人物合并进目标人物，
  返回合并结果并记录 `PEOPLE_MERGED` 审计；自合并、已合并或不可合并返回 409，人物不存在 404，请求非法 400。

* **people:** 无外部 ID 的本地演员按姓名收敛（LUX-918）

  `local-*` 的生成从「姓名 + 角色」改成只按规范化姓名，同一演员在不同影片饰演不同角色不会再分裂成多条。人物索引重建
  会把旧格式的收藏键（`user_person_state`）和已上传的头像/索引资产迁移到新 ID，并把索引 schema 版本升到 3 触发存量
  重建；重建后搜索、详情收藏态和头像请求继续可用。

这次不改数据库表结构（没有新增 migration），但**升级后首次启动会重建一次人物索引**（索引 schema 版本 2→3），大库上
会有一段重建耗时，重建期间人物搜索可能暂时不全。

## [0.7.26] - 2026-11-24

这版集中在管理后台和人物页：通知页能按目的地和状态筛投递、逐条重试；任务页把「执行计划」搬进独立工作台，建、改、克隆、
删除都在一处，还能对照 cron 的本地时间；人物详情变成档案页，作品按年份分组、可按类型筛选。顺带修了 PostgreSQL 上通知
投递列表数不出来的问题。

### ✨ feat

* **web:** 通知页重做目的地与投递视图

  目的地面板先显示已配置的项，再补齐提供商与投递数据；支持按启用状态筛选、按名称搜索、显示提供商图标，新建通知收进面板
  标题、默认收起，编辑走独立弹窗（切换提供商时重新要求凭据，轮换与删除收进溢出菜单）。投递列表可以按状态和目的地缩小
  范围、服务端分页，并对单条失败投递直接重试。

* **web:** 执行计划搬进独立工作台

  `AdminOperationsPage` 里已注册任务的计划编辑拆成 `RegisteredPlansWorkbench`，与任务列表同一轮预取，`/admin/jobs` 一次
  请求即可渲染。计划按任务类型归组，可新建、编辑、克隆、启用停用与删除；界面同时给出 cron 的本地时间与 UTC 时间对照。

* **web:** 人物详情页改成档案页

  简介默认折叠、可展开，也可以打开详情弹窗看完整内容；页面顶部按媒体类型给出作品数，作品列表按年份倒序分组，可切换电影/
  剧集筛选；切换人物时不再重新挂载照片，避免闪一下。

### 🐛 fix

* **storage:** PostgreSQL 下通知投递列表数不出来

  `count_notification_deliveries` 仍用裸 `sqlx::query_scalar`，状态与目的地筛选条件带着 SQLite 的 `?` 占位符进了
  PostgreSQL，管理端的投递计数直接失败。现在计数和列表都走 `Database::query_scalar`/`query`，由适配器按后端重写占位符；
  另加一条库内测试，断言 `notifications.rs` 里不再出现裸 `sqlx::query`。

* **web:** 执行计划工作台的边界情况

  新建计划只提供已经有媒体库级计划的任务类型（后端不接受凭空建出的类型），一个都没有时禁用创建入口；把某个类型最后一份
  计划移走后给出提示，并允许直接删除空计划；搜索过滤计划时统计数字仍按真实覆盖计算，cron 字段越界（分钟 60、小时 24
  等）直接判为非法，而不是悄悄接受。

## [0.7.25] - 2026-11-23

这版把用户级客户端令牌扶正成一条完整的登录方式：管理员的令牌能调管理接口，普通用户的令牌能改资料、换头像、管设备。
Emby 兼容层补上了第三方客户端真正会点的编辑入口——条目元数据编辑、图片上传与按槽替换，以及只给 `ProviderIds` 的
远程搜索。

### ✨ feat

* **api:** 用户级客户端令牌可以调用管理接口，自助接口全面支持

  `GET /api/v1/auth/me` 改为返回当前认证主体（普通用户回 `user`，共享管理员 API Key 回 `principal`），客户端判断管理入口
  应以 `canManageServer` 为准。拥有该权限的用户级客户端令牌现在能直接调用 `/api/v1/admin/*`、条目图片搜索与选中、条目
  元数据 `PATCH`，不再需要 Web Cookie 和 CSRF；`/api/v1/admin/api-key*` 与注册审批等高敏端点仍只接受管理员 Web session。

* **api:** 头像、设备会话与改密的自助接口

  新增 `GET|PUT /api/v1/auth/avatar`：只接受原始图片字节（按 magic bytes 校验，上限 5 MiB，不裁切不缩放），未设置时返回 404。
  `GET /api/v1/auth/sessions` 与 `DELETE /api/v1/auth/sessions/{sessionId}` 现在同时覆盖 Web 会话与客户端令牌会话，正在使用的
  那个不能自我撤销（400）。资料、邮箱验证、账户偏好和改密接口都接受客户端令牌；改密后保留发起请求的当前会话或令牌，
  其余 Web 会话与客户端令牌立即吊销。

* **api:** 新增 `POST /api/v1/admin/libraries/scan`，一次为所有已启用媒体库排队扫描（已有活动任务则复用），成功返回 202
  与任务列表，并记录 `SCAN_STARTED` 审计。

* **emby:** `POST /Items/{id}` 可以编辑媒体条目元数据

  人物编辑保持原样；电影、剧集、季度、分集走媒体编辑，要求服务器管理权限。接受 `Name`、`OriginalTitle`、`Overview`、
  `ProductionYear`、`LockData`、`LockedFields`（PascalCase/camelCase 都认），缺失键保留原值、显式 `null` 清空可选字段，
  未建模字段（`Genres`/`Studios`/`People` 等）忽略而不是整条拒绝。写入复用 Lux 管理端的元数据用例，NFO 写回与
  400/403/404/413/422/503 映射一致，成功返回 204 并记录 `METADATA_EDITED` 审计。

* **emby:** 条目图片可以上传，也可以按槽位原地替换

  `POST /Items/{itemId}/Images/{Type}` 与带索引写法同时接受原始图片和 Base64 文本（解码后上限 5 MiB，路由层预留 4/3 膨胀
  与折行余量），媒体条目要求 `canManageServer`；`Backdrop`/`Fanart` 带索引时替换指定槽位而不是追加，单图类型 `index > 0`
  返回 404。`DELETE /Items/{itemId}/Images/{Type}/{Index}` 增加了不带 `/Delete` 后缀的写法。

* **emby:** 其它兼容补齐

  `GET /Users/Me` 返回当前令牌对应的用户 DTO（未带用户级令牌或账号已禁用返回 401）；`POST /Items/RemoteSearch/{Movie|Series}`
  在只提供 `ProviderIds` 时走精确 ID 直查，同时给名称与 ID 时仍按名称搜索并把 ID 命中的候选置顶；`GET /Sessions` 与
  `POST /Sessions/{id}/Playing/Stop` 改用 `canManageServer`，与 Lux 自己的会话页权限一致。

### 🐛 fix

* **emby:** 图片上传与条目编辑的评审修正

  带索引的上传此前会因为路径段数不符直接失败，现在正确解析三段路径并校验索引；标准 DTO 回显的
  `LockData: false, LockedFields: []` 不再清掉管理员在 Lux 设的字段锁——Emby 侧字段锁只增不减，`LockData: true` 才锁全部
  四个可编辑字段；未被改动的字段保留原有 `provenance`，不会降级成 `LocalNfo`；请求没带 `Type` 时按内部 ID 区别人物与媒体
  条目，历史人物编辑不再撞上媒体编辑的 403/404。

## [0.7.24] - 2026-11-23

这版改的是「最近添加」的排序直觉：剧集不再按第一次入库的时间钉在原地，而是跟着最新一集走；首页轮播接口也顺带
返回了类型标签。

### ✨ feat

* **catalog:** 「最近添加」按剧集的最新可播放分集排序

  以前剧集用自身的 `added_at` 排序，一部很早入库、最近才更新分集的剧集一直沉在列表下面，新增分集也不会让它回到最前。
  现在剧集取「自身入库时间」与「最新可播放分集入库时间」中的较新者：已移除的分集、没有可用文件的分集都不参与；电影、
  季和分集仍按各自入库时间排序。Lux 列表与 Emby `SortBy=DateCreated` 使用同一语义。迁移 0252 给 `catalog_items`
  增加 `recent_added_at` 与 `latest_episode_added_at_sort` 两列和排序索引，并用现有数据回填；读模型 schema 版本升到 3，
  升级后旧读模型会整体重建，不会被当成新数据信任。

* **home:** 首页轮播条目带上 `genres`

  `GET /api/v1/home/carousel` 的每个推荐条目新增 `genres` 数组，取自本地 NFO 缓存；条目没有 NFO 或缓存读取失败时
  返回空数组，其余字段不受影响。Web 的 `MediaItem` 类型同步加上这个可选字段，页面暂时还没有消费它。

## [0.7.23] - 2026-11-18

Emby 管理端补齐了 Yamby、Hills 会去点的那些入口：任务面板、条目刷新与删除、远程搜索和远程图片。

### ✨ feat

* **emby:** 扫描任务改名 `RefreshLibrary`，并支持从任务面板启动
* **emby:** `/Items/{id}/Refresh` 按客户端意图分流为元数据刷新与文件扫描
* **emby:** 新增 `POST /Items/RemoteSearch/{Type}` 与 `Apply`
* **emby:** 新增 `RemoteImages` 列表、下载与图片删除端点

### 🐛 fix

* **emby:** `DELETE /Items/{id}` 的 id 映射修正，并接受 `/Delete` 后缀

## [0.7.22] - 2026-11-16

Emby 兼容层修了两处 camelCase 与演员署名/背景图，首页轮播的推荐条目也带上了外部 ID。

### 🐛 fix

* **emby:** camelCase 查询参数不再被静默丢弃
* **emby:** 演员署名改成 `Actor`，并补上 `ImageTags.Backdrop`
* **home:** 每日推荐与首页轮播的行带上外部 ID

## [0.7.21] - 2026-11-15

失败的候选搜索和图片搜索现在会说清具体原因。

### 🐛 fix

* **metadata:** 候选搜索失败时说清是哪种失败
* **metadata:** 带版本标签的季目录也能定位剧集目录
* **images:** 空的图片搜索不再和「还没搜」长得一样
* **images:** 图片搜索会告诉你哪个来源回答的、返回了什么

## [0.7.20] - 2026-11-15

网页直连播放也补媒体信息，并带上客户端 UA。

### 🐛 fix

* **probe:** 网页从原始地址直连播放也会补媒体信息
* **probe:** 播放补提取带上客户端自己的 User-Agent

## [0.7.19] - 2026-11-14

播放补提取不再挑库，元数据写回按真实原因报错。

### 🐛 fix

* **probe:** 播放补 STRM 媒体信息不再挑库、也不再排队
* **admin:** 元数据写回失败按真实原因返回状态码
* **metadata:** 同一份 NFO 的并发写改成排队

## [0.7.18] - 2026-11-12

下载 `.strm` 改为 302 重定向，季度分集卡片改用 360 图。

### ✨ feat

* **api:** 下载 `.strm` 与播放走同一条重定向路线

### ♻️ refactor

* **downloads:** 删掉不再使用的 `.strm` 上游中继

### 🐛 fix

* **web:** 季度页的分集卡片改用 360 变体

## [0.7.17] - 2026-11-11

详情返回本地路径，探测补 HDR，首页按容器形状换图。

### ✨ feat

* **api:** 条目详情返回本地文件路径
* **probe:** 探测结果补上 HDR 信息
* **web:** 首页轮播图按容器形状选图

## [0.7.16] - 2026-11-09

相似推荐和标签改为 Lux 原生接口，新增弹幕刮削入口，扫描器认更多容器。

### ✨ feat

* **web:** Web 电影/剧集详情页新增「相似推荐」区块
* **api:** 相似推荐有了 Lux 原生接口
* **api:** 标签列表有了 Lux 原生接口
* **emby:** Emby 筛选面板的 `/Tags` 返回真实标签
* **danmaku:** Web 端可以直接刮削弹幕了
* **scan:** 扫描器识别更多视频容器

### 🐛 fix

* **plugin:** 只做评分的插件不再能被选成库刮削器
* **metadata:** 已保存但不受支持的刮削器会显示成禁用项
* **metadata:** 评分能力的清单校验收紧了

### ♻️ refactor

* **plugin:** 插件配置页按 manifest 的 `configFields` 通用渲染

### 📝 docs

* **plugin:** 插件开发指南

## [0.7.15] - 2026-11-07

实时推送换成单条 WebSocket，Emby 兼容层补齐多项接口。

### 💥 BREAKING CHANGES

* **realtime:** 移除 SSE 端点

### ✨ feat

* **emby:** STRM 条目的 Emby 媒体源 id 改成 32 位十六进制
* **metadata:** 条目菜单的“刷新元数据”跟随所在媒体库的刮削模式
* **metadata:** 媒体库菜单的“刷新元数据”按当前刮削模式显示并执行
* **emby:** Emby 详情页的“相似推荐”返回真实数据
* **realtime:** Emby 实时通道 `GET /embywebsocket`
* **plugin:** Trakt 评分可以按计划写回旁车 NFO
* **emby:** Emby 筛选面板有了官方分级列表
* **realtime:** Lux Web 的实时通道新增 WebSocket 端点 `GET /api/v1/ws`
* **realtime:** Web 端实时通道改用 WebSocket

### 🐛 fix

* **emby:** Emby 查询端点不再因为空的可选数值参数返回 400
* **emby:** Emby 列表的 `Filters=IsResumable` / `Filters=IsFavorite` 现在生效
* **image:** 已有光盘图的条目不再被海报覆盖
* **image:** 同一条目的多张同类型图片不再共用一个文件
* **plugin:** 保存插件配置后刮削马上按新配置取数
* **api:** 同源握手不再误拒“默认端口写成带端口形态”的请求
* **media:** `Season 1(1)` 这种复制出来的季目录不再多出一整套剧集
* **media:** 建合集、往合集里加条目不再偶发 503
* **probe:** STRM 探测任务不会永远挂在“运行中”

### 📝 docs

* **realtime:** 部署文档与反向代理样例补上 WebSocket 升级配置

## [0.7.14] - 2026-11-05

删掉图片宽度设置，同季多版本目录合并为一个剧集。

### ✨ feat

* **media:** 同季不同版本的目录会合并成一个剧集的多个版本

### ♻️ refactor

* **image:** 主程序不再提供「最小下载宽度」

## [0.7.13] - 2026-11-05

修 NFO 评分读取、封面回退补图与 PostgreSQL 首启。

### 🐛 fix

* **emby:** Emby/Jellyfin 写法的 `<ratings>` 容器现在能读到评分
* **image:** 刮削器只给了海报字段时不再丢封面
* **image:** 上游给了海报字段的条目不再被永久判成「没有图」
* **db:** 首次启动时选了 PostgreSQL 会卡在空数据库上起不来

## [0.7.12] - 2026-11-05

Emby 图片按尺寸缓存并脱敏，仪表盘活动记录改读索引。

### ✨ feat

* **emby:** Emby 图片请求有了脱敏诊断日志
* **emby:** Emby 客户端按请求尺寸命中图片变体缓存
* **db:** 用户活动索引默认只保留 7 天

### 🐛 fix

* **log:** 登录失败现在有稳定的结构化日志事件
* **log:** 日志写入失败后不再重复输出已写成功的行

### ⚡ perf

* **web:** 管理仪表盘的「近期活动」不再加载封面与章节数据
* **web:** 管理员审计和任务事件列表改为有界读取
* **web:** 管理后台打开得更快了

### ♻️ refactor

* **db:** 管理仪表盘的「近期活动」改读活动索引
* **log:** tracing 运行日志经过脱敏
* **web:** 详情页的横向分隔线去掉了

## [0.7.11] - 2026-11-04

播放器控制栏改版，Emby 字幕轨给出取字幕地址。

### ✨ feat

* **web:** 播放器中间那颗按钮换成了 Lux 标记
* **web:** 播放器设置抽屉重做
* **emby:** Emby 字幕轨带上了投递信息
* **web:** 播放器能读远程 HTTPS 媒体了

### 🐛 fix

* **web:** 播放器设置面板点外面收不起来
* **web:** 倍速按钮把文字挤在图标旁边
* **api:** `.strm` 直连播放到第二个请求就 410

### ♻️ refactor

* **subtitle:** 字幕下载地址支持带格式后缀
* **emby:** Emby 视频的 DisplayTitle 先显示分辨率

## [0.7.10] - 2026-11-03

弹幕可指定具体分集，Emby 补齐筛选与观看历史。

### ✨ feat

* **danmaku:** 弹幕可以手动指定某一集了
* **danmaku:** 弹幕的合法性规则前后端共用一份
* **emby:** Emby 兼容层多了类型、厂牌和年份
* **media:** 媒体库页能筛选了
* **api:** 观看历史页
* **emby:** Emby 的流信息更完整

### 🐛 fix

* **emby:** 电视剧库列表空了
* **web:** 首页/收藏/账户页样式丢了
* **danmaku:** 弹幕设置写入合并与泳道高度修复
* **danmaku:** 插件返回超大弹幕响应按无效处理

### ♻️ refactor

* **danmaku:** 弹幕模块拆开重写了
* **danmaku:** Web 弹幕解析和渲染重建

## [0.7.9] - 2026-11-02

播放器控制条重排，首页轮播加暂停与预加载。

### ✨ feat

* **web:** 播放器的控制条重排了
* **metadata:** 每日推荐改成按权重抽
* **emby:** 外部通知插件能直接拿宿主拼好的 Emby 对象
* **web:** 新通知的入口挪到目标面板里
* **web:** 首页轮播会自己停

### 🐛 fix

* **web:** 轮播暂停的几种别扭情况

## [0.7.8] - 2026-11-02

通知可翻页筛选，Emby webhook 对齐官方插件。

### ✨ feat

* **web:** 后台通知能翻页和筛选了
* **emby:** 发给 Emby 的 webhook 和官方插件对齐了
* **playback:** 第一次播放会先把媒体信息补上

### ♻️ refactor

* **probe:** Linux 上换成 jemalloc

## [0.7.7] - 2026-11-02

通知渠道改成插件，修 Chromium 播放 AAC 5.1 失败。

### ✨ feat

* **plugin:** 通知渠道可以做成插件了
* 换 provider 不会沿用旧凭据
* **playback:** 播放兼容性对照工具
* **web:** Web HLS 的 AAC 声道布局统一了
* **scan:** 实时增量扫描也会探测新文件了

### 🐛 fix

* **web:** 回退到服务端计划后还被当成已停止
* **playback:** 回退后没重载播放引擎
* **danmaku:** 弹幕接口 404 被当成报错
* 非内置 webhook 不显示接收地址

### ♻️ refactor

* **plugin:** 插件搬到独立仓库
* **playback:** HLS 首个播放列表的等待时间放宽到 30 秒

### 📝 docs

* **docs:** 文档同步

## [0.7.6] - 2026-11-02

Web 播放补音轨切换、分档画质与解码失败回退。

### ✨ feat

* **metadata:** 自动连播下一集
* **subtitle:** 播放页内切换音轨
* **probe:** 按分辨率选画质
* **probe:** 手动画质上限（码率）
* **playback:** 原生直放静默失败会自动回退
* **playback:** 播放不可用时说人话
* **web:** 快捷键帮助
* **playback:** 转码管理页重做
* **web:** 清掉几个重复入口

### 🐛 fix

* 4K HEVC 等 MKV 在浏览器里重新封装失败
* **playback:** 客户端解码卡死不回退
* 原生 MKV 直放的静默失败
* **probe:** 10-bit 探测更准
* **web:** 自动连播的边角
* **playback:** 播放页交互

### ⚡ perf

* **probe:** 奇数分辨率上限向下取偶

### ♻️ refactor

* **probe:** 浏览器端软解 HEVC 限制到 ≤1080p

### 📝 docs

* **docs:** 规则文档对齐
* 路线图盘点

## [0.7.5] - 2026-11-01

空闲唤醒改成事件驱动，收紧 HLS 与元数据重复读写。

### ✨ feat

* **web:** 手机端底部标签栏
* **web:** 看板合并成一张资源卡
* **playback:** 内存也显示百分比了
* **log:** 播放活动日志能直接读

### 🐛 fix

* **playback:** 播放中撤权不生效
* **db:** 库页缓存来回翻转
* **probe:** 探测失败会跳过 drain
* **scan:** 扫描重建后消费者会被叫醒
* **metadata:** 手动跑完元数据任务不刷新

### ⚡ perf

* **metadata:** 空闲唤醒改成写事件驱动
* **metadata:** 元数据任务批量预取
* **db:** 重复写入与查询减负
* **playback:** 缓存与轮询收紧

### ♻️ refactor

* **playback:** 播放会话回收按到期时间休眠
* **playback:** 播放准入 30 秒一次
* **metadata:** 人物页整页一个事务
* **image:** 图片写入合并成一次提交

### 📝 docs

* **docs:** 升级前请先备份

## [0.7.4] - 2026-10-31

去掉读路径重复工作，修 outbox 重排撑满磁盘。

### ✨ feat

* **db:** SQLite 同步级别可配
* **web:** 详情页顶部横版背景
* **playback:** 删除进度挪到媒体库页
* **probe:** STRM 探测失败写清原因
* **deploy:** 膨胀后的回收手册

### 🐛 fix

* **media:** 队列无限重排撑满磁盘
* 续播位置在阈值处不更新
* **playback:** 进度回调不再加载整条详情
* **db:** PostgreSQL 起不来

### ⚡ perf

* **playback:** 播放进度写入合流
* **auth:** 鉴权结果缓存 5 秒
* **api:** 访问限制策略缓存 5 秒
* **web:** 首页按用户缓存
* **image:** 图片路径解析结果缓存

### ♻️ refactor

* **db:** 派生状态按需刷新
* **auth:** 用户级事件只推给本人
* **emby:** 列表页改用摘要投影
* **db:** 写入少一次索引维护

### 📝 docs

* **docs:** 升级前请先备份

## [0.7.3] - 2026-10-31

理顺安装向导与首扫续跑，补后台审计界面。

### ✨ feat

* **emby:** 未初始化时只挂安装向导
* **api:** 装完自动重启
* **web:** 前端会等它回来
* **media:** 被打断的首扫会自己续跑
* **probe:** 续扫的限额
* **log:** 审计记录带上更多上下文
* **log:** 系统日志能读了
* **log:** 运营与通知页重新排版
* **playback:** 播放计划给出直放候选顺序
* **playback:** 播放令牌只认一个条目
* **api:** API 类型自动生成

### 🐛 fix

* **probe:** 硬件编码器自检更准
* **probe:** 阻塞调用不再占核心线程
* **web:** 键位监听只绑一次
* 冒烟脚本会等重启恢复
* 类型生成前清空环境变量

### ⚡ perf

* **db:** 占位符改写按语句缓存

### ♻️ refactor

* 启动修复按版本只跑一次
* **db:** 库根只查一次
* 清理任务不再反复抢锁
* **web:** 页面隐藏时停止采样

## [0.7.2] - 2026-10-30

插件商店支持多目录，Emby 令牌收窄到播放。

### ✨ feat

* **plugin:** 插件商店支持多个目录
* **emby:** Emby 令牌收成播放专用
* **web:** Web 直放会挨个试候选
* **db:** 查询统计自动就绪
* **playback:** 继续观看的文案分场景
* **probe:** 只列出本机可用的硬件编码器

### 🐛 fix

* **metadata:** 空闲时一直占 CPU
* **db:** 对账轮询不再扫全表
* **db:** 推荐统计能刷新了
* **scan:** 读模型终于真的就绪
* 搜索表没变化就不重写
* **probe:** 探测超时放宽到 130 秒
* **web:** 「正在播放」卡片排版修正

### ♻️ refactor

* **deploy:** 容器里的访问 IP 认对了
* **auth:** 用户列表工具栏更扁
* **web:** 浅色主题改用语义状态色

## [0.7.1] - 2026-10-29

后台共享控件与权限标签页，读模型改由 outbox 维护。

### ✨ feat

* **web:** 后台控件统一成一套
* **web:** 确认操作改用应用内弹窗
* **auth:** 用户详情编辑区默认收起
* **scan:** 扫描能经符号链接找到媒体
* **media:** 链接目标必须在允许的根内
* **scan:** 一次扫描只遍历一次

### 🐛 fix

* **web:** 确认文案的换行保留了
* **web:** 进度条样式不再互相污染

### ♻️ refactor

* **scan:** 读模型默认开成 `on`
* **db:** 触发器和迁移的细节
* **web:** 窄屏用户列表改卡片
* **auth:** 用户与权限换成顶部标签
* **auth:** 用户列表更紧凑
* **auth:** 权限摘要挪到详情头部
* **image:** 头像和名字都能点进用户
* **media:** 删链接只删链接本身
* **danmaku:** 链接判定在所有路径统一
* **web:** 下拉选择补齐属性透传

### 📝 docs

* **docs:** 升级前请先备份

### 🔧 build

* **playback:** 链接转 `.strm` 脚本

## [0.7.0] - 2026-10-29

读模型与搜索索引改为派生表 + 队列消费者。

### ✨ feat

* **web:** 读模型换成派生表
* **db:** 搜索索引改成入队重建
* **emby:** 搜索可以不算总数
* **api:** 响应压缩与 ETag
* **metadata:** 详情 NFO 解码结果缓存
* **api:** 列表补齐媒体流字段
* **web:** 前台变慢时后台自动让路
* **playback:** 删掉条目，播放历史还在
* **scan:** 观看状态跟着作品走
* **db:** 单文件即可完整备份

### 🐛 fix

* **metadata:** 坏掉的 NFO 缓存会被重建
* **db:** 库文件不见了就不启动

### ⚡ perf

* **scan:** 扫描空闲退避

### ♻️ refactor

* **db:** 存储层按触达域拆分
* **scan:** 统计信息定期维护
* **playback:** 空间回收给播放让路
* **db:** 慢写入会被记下来

### 📝 docs

* **docs:** 升级前请先备份

## [0.6.20] - 2026-10-25

### ✨ feat

* **playback:** 转码设置独立成页
* **playback:** 转码实时进度列表
* **playback:** 管理员能停掉转码会话
* **playback:** 转码历史

### 🐛 fix

* **api:** 并发上限对每个请求一致生效
* **playback:** 汇总不再把软件算成硬件
* **web:** 浅色主题下的徽章颜色

### ♻️ refactor

* **playback:** 硬件自检失败自动走软件
* **api:** 编码器参数补齐
* **playback:** 关掉转码只影响实时播放
* **metadata:** 自动合并的边界收紧了
* **metadata:** NFO 读取顺序

## [0.6.19] - 2026-10-25

### ✨ feat

* **web:** 播放信息面板
* **api:** 播放统计接口
* **playback:** HLS 会话采集实时进度
* **web:** 看板显示真实输出
* **plugin:** 插件可以绕过出站代理
* **web:** 后台可调转码参数
* **playback:** 关掉转码后明确拒绝

### ♻️ refactor

* **deploy:** 部署级覆盖仍然保留

## [0.6.18] - 2026-10-24

### 🐛 fix

* 历史清理按表独立跑
* **metadata:** 清理不再长时间占连接
* **scan:** 孤儿扫描目标会被清掉

## [0.6.17] - 2026-10-24

### ✨ feat

* **image:** 图片策略可以按格配
* **media:** 分层策略矩阵

### ⚡ perf

* **image:** 上限在筛选和写入时都生效

### ♻️ refactor

* **image:** 背景图和艺术图各管各的
* **image:** 本地图片始终优先
* **db:** 旧配置不用迁移
* 张数和宽度改成预设档位
* **image:** 图片开关改两态

## [0.6.16] - 2026-10-23

### ✨ feat

* **media:** 同库的多版本自动合并
* **media:** 合并的条目可以拆开
* **db:** 新增一对迁移

### ♻️ refactor

* **media:** 升级后已有的重复条目也会合
* **media:** 合集详情和媒体详情对齐
* **web:** API Key 面板更好认

## [0.6.15] - 2026-10-23

### ✨ feat

* **realtime:** 各处预算都有上限
* **web:** 后台任务共享一份预算

### 🐛 fix

* **playback:** HLS 会话相关的安全问题
* **scan:** 扫描与事件的一串问题
* **emby:** Emby 列表的错误
* **db:** 数据库层的杂项

### ♻️ refactor

* **auth:** 认证与访问控制收紧
* **auth:** 外部资源读取收紧
* **emby:** 列表更贴近 Emby
* **log:** 数据库与日志访问
* **scan:** 扫描失败的隔离

## [0.6.14] - 2026-10-22

### ✨ feat

* **auth:** 用户管理改成工作区

### 🐛 fix

* **db:** 升级数据库不再失败

### ⚡ perf

* **scan:** 写入压力降低
* **db:** 数据库性能优化
* **web:** 后台空闲开销减少

### ♻️ refactor

* **media:** 删媒体库改成有界批处理
* **db:** 内容分级索引用持久队列
* **db:** 旧版兼容修复只跑一次

## [0.6.13] - 2026-10-21

### ✨ feat

* 注册方式可选
* **auth:** 权限设置更明确
* **auth:** 设备和会话可查
* **auth:** 按用户限内容分级
* **web:** 删媒体库改成后台任务
* **image:** 数据库维护和图片缓存
* **playback:** STRM 播放时补信息
* **image:** 图片缓存改成全局开关

### 🐛 fix

* **api:** 改邮箱时的并发问题
* **realtime:** 推送更新少做无用功
* **playback:** STRM 重试不再绕开限制
* **db:** PostgreSQL 上的访问黑名单查询

### ⚡ perf

* **web:** Web 媒体页加载更快

### ♻️ refactor

* **playback:** 黑名单覆盖播放授权

## [0.6.12] - 2026-10-19

### ✨ feat

* **auth:** 用户管理页能筛能搜
* **auth:** 账号可回收和彻底删除
* **playback:** 按用户限制播放

### 🐛 fix

* **media:** 搜索里混进合集内容

## [0.6.11] - 2026-10-19

### ✨ feat

* **scan:** 扫描进度看得见
* **scan:** 后处理失败可以重试
* **deploy:** 反向代理下的客户端地址

### 🐛 fix

* **image:** 图片读取失败只跳一条
* **metadata:** 刮削部分成功不重做
* **media:** 合集从排序里漏掉

### ♻️ refactor

* **metadata:** 自动刮削开关合并
* **web:** 首页卡片标题字体
* **web:** 详情页标语位置

## [0.6.10] - 2026-10-18

### ✨ feat

* **playback:** 继续观看信息更全

### 🐛 fix

* **playback:** 看完一集继续观看会往下走

### ⚡ perf

* **db:** 媒体合并索引优化

### ♻️ refactor

* **scan:** 全量扫描的排队方式
* **plugin:** Manifest 查询分批
* **web:** 首页标题字体

## [0.6.9] - 2026-10-17

### ✨ feat

* **web:** 后台共用一个 CPU 预算
* **probe:** ffprobe 并发会自动调
* **scan:** 扫描指纹换新格式
* **probe:** STRM 探测队列门槛
* **metadata:** 自动补信息任务退避重试

### 🐛 fix

* **probe:** ffprobe 预算回收
* **metadata:** 取消人物任务时文件锁没放

### ⚡ perf

* **probe:** 自动并发默认开启

### ♻️ refactor

* **scan:** 扫描查询少拼 SQL 字符串
* **api:** 删除差异改为分页
* **scan:** 扫描发现分片提交
* **web:** 活动弹窗只盯在跑的任务
* 自动识别失败原因分得清

## [0.6.8] - 2026-10-16

### ✨ feat

* **media:** 媒体库网格只渲染看得见的部分
* **web:** 页面靠推送更新
* **web:** 切页面有加载占位

### 🐛 fix

* **auth:** 其他登录会话的数据不刷新
* **emby:** Emby 路径大小写

### ⚡ perf

* **web:** 详情页少做无关更新

### ♻️ refactor

* **web:** 横向滚动栏

## [0.6.7] - 2026-10-15

### ✨ feat

* **playback:** 继续观看条目可以藏起来
* **image:** 子目录图也算剧照

### 🐛 fix

* **metadata:** 选完元数据还显示旧数据
* **web:** 旧前端分块导致白屏
* **image:** 图像编辑器不再显示旧缓存

## [0.6.6] - 2026-10-15

### ✨ feat

* **metadata:** 详情页显示 NFO 标语

### 🐛 fix

* **metadata:** NFO 回写一行一个字段
* **metadata:** 人物匹配补齐字段

### ♻️ refactor

* **web:** 详情页标题样式统一

## [0.6.5] - 2026-10-15

### ♻️ refactor

* **web:** 详情页徽标换位置
* **web:** 剧集详情页区块顺序

## [0.6.4] - 2026-10-15

### ✨ feat

* **media:** 全局电影合集会自动校准

### 🐛 fix

* **media:** 最近添加里漏了合集

### ♻️ refactor

* **web:** 详情页信息排版调整

## [0.6.3] - 2026-10-15

### 🐛 fix

* **db:** 迁移 0126 之后升不动

## [0.6.2] - 2026-10-15

### ✨ feat

* **media:** 全局电影合集
* **scan:** 侧车文件变更会被跟踪

### 🐛 fix

* **emby:** Emby 认证来源和播放代理链接
* **scan:** 侧车变更没进队列

### ♻️ refactor

* **web:** 移动端首页布局调整

## [0.6.1] - 2026-10-14

### ✨ feat

* **image:** 详情页有剧照横滑区了

### 🐛 fix

* **web:** 浅色主题下的卡片显示

### ♻️ refactor

* **web:** 详情页布局调整

## [0.6.0] - 2026-10-14

### ✨ feat

* **scan:** 扫描进度看得见了

### 🐛 fix

* **metadata:** 元数据任务的三处状态错误
* **db:** SQLite 0126 迁移
* **media:** 删除媒体源时顺手清理旁车文件

### ♻️ refactor

* **scan:** 补全队列分开排队
* **web:** 详情页和首页的排版

### 📝 docs

* **docs:** 项目官网和使用指南

## [0.5.25] - 2026-10-13

### ♻️ refactor

* **api:** 管理员 API 边界重划

### 🔧 build

* **build:** 静态服务只提供构建产物

## [0.5.24] - 2026-10-13

### ♻️ refactor

* **web:** 移动端首页卡片收窄

## [0.5.23] - 2026-10-13

### ✨ feat

* **metadata:** 任务详情能看到逐条问题
* **image:** 手动识别可以按来源挑
* **web:** 移动端首页改横向滚动

### 🐛 fix

* **metadata:** 没有匹配项不再当成刮削器挂了
* **image:** 本地海报读不出来还能重试

### ♻️ refactor

* **scan:** 增量扫描的检查范围
* **web:** 后台任务拆了子模块
* **web:** 剧集详情页按页加载单集
* **image:** 首页操作菜单挪到海报角落

### 📝 docs

* **docs:** 性能基准的数据来源核对了

## [0.5.22] - 2026-10-10

### 🐛 fix

* **media:** 合并电影条目报错
* **media:** 默认源重复或缺失
* **emby:** 多段影片不再拆成多个版本
* **web:** 选择器布局统一了

### ⚡ perf

* **scan:** 增量扫描查询更快了

### ♻️ refactor

* **scan:** 历史记录会定期回收
* **web:** 手机管理页用满屏幕宽度
* **web:** 浏览器主题色跟着主题变

### 🚀 chore

* 感谢 @anlostyle

## [0.5.21] - 2026-10-10

### 🐛 fix

* **metadata:** 空候选和刮削器不可用分开处理
* **media:** 改过标题年份后重扫被拆条目
* **scan:** 自己写 NFO 触发重复扫描
* iOS 输入框不再自动放大
* **web:** 浅色主题下的深色残留

### ⚡ perf

* **scan:** 默认并发调整

### ♻️ refactor

* **web:** 默认强调色换成银色
* **image:** 图片尺寸改成读文件头

## [0.5.20] - 2026-10-09

### 🐛 fix

* **image:** 图片阶段的误判
* **metadata:** 人物关系快照会检测过期
* **playback:** 重识别和进度通知的边角

### ⚡ perf

* **image:** NFO 和图片处理少做无用功

### ♻️ refactor

* **media:** 自动补全按媒体库排队
* **metadata:** 补了几个耗时和批次指标

## [0.5.19] - 2026-10-06

### 🐛 fix

* **scan:** 自动扫描不再乱触发补全
* **emby:** 取消的任务被迟到的结果覆盖
* **media:** 媒体删除改成按条目串行
* **web:** 取消刷新会打断推荐计算
* **web:** Web 缓存的两处串用
* **auth:** 令牌过期还在用旧值

### ⚡ perf

* **metadata:** 补全并发上限为 2
* **probe:** 健康页的探测合并缓存

### ♻️ refactor

* **db:** 又加了一个索引

## [0.5.18] - 2026-10-05

### 🐛 fix

* **auth:** 共享 Key 的服务器权限

### ⚡ perf

* **scan:** 完整度检查复用快照

### ♻️ refactor

* **api:** API Key 改成独立身份

## [0.5.17] - 2026-10-04

### 🐛 fix

* **probe:** 合法值被误拒
* **web:** 轮播和 Webhook 修正
* **subtitle:** 字幕测试夹具和通知定时器
* **db:** 迁移和已取消的任务
* **emby:** 共享 Key 的身份不一致
* **web:** 移动端布局溢出

### ⚡ perf

* **db:** 批量写配置少跑几趟数据库

### ♻️ refactor

* **plugin:** 第三方插件导入更宽容
* **scan:** 补全排队更克制
* **metadata:** 人物文件按键串行写入
* **metadata:** NFO 和剧集元数据少写一遍

### 🔧 build

* 质量检查工作流

## [0.5.16] - 2026-10-04

### ✨ feat

* **probe:** 能导入第三方媒体信息

### 🐛 fix

* **auth:** 导入校验加严了

### ⚡ perf

* **db:** 播放进度同步少跑数据库

## [0.5.15] - 2026-10-04

### ✨ feat

* **metadata:** 本地元数据回填看得清了

### 🐛 fix

* **metadata:** NFO 身份冲突不再无限重试

### ♻️ refactor

* **metadata:** NFO 写入不再反复改
* **web:** 管理台刷新变轻

## [0.5.14] - 2026-10-03

### ✨ feat

* **auth:** 用户可以自己改密码
* **playback:** STRM 兼容第三方导入

### 🐛 fix

* **emby:** Emby 请求的认证和归属

### ⚡ perf

* **danmaku:** 批量处理的范围扩大了

## [0.5.13] - 2026-10-02

### ✨ feat

* **playback:** 播放活动和通知带剧集层级
* **docs:** 非商业源码许可证

### ⚡ perf

* **probe:** 批量写入少了重复操作

### ♻️ refactor

* **web:** 详情页信息排版更紧凑

## [0.5.12] - 2026-10-01

### ♻️ refactor

* **emby:** Emby 目录查询更宽松

## [0.5.11] - 2026-10-01

### ♻️ refactor

* **auth:** 普通用户能看哪些库说清楚了

## [0.5.10] - 2026-10-01

### 🐛 fix

* **media:** 合集 ID 两种类型都兼容

### ♻️ refactor

* **plugin:** 插件页适配窄屏
* 补全详情时多给一个候选

## [0.5.9] - 2026-10-01

### ✨ feat

* **web:** 首页分区独立加载
* **auth:** 登录背景统一配置
* **metadata:** 电影 NFO 写得更全

### 🐛 fix

* **metadata:** 旧候选缓存不再冒充完整详情

### ⚡ perf

* **metadata:** 刮削少做无用功

## [0.5.8] - 2026-09-30

### ♻️ refactor

* **emby:** Emby 媒体库可按年份排序
* **subtitle:** 音轨字幕选择器收窄

## [0.5.7] - 2026-09-30

### 🐛 fix

* **plugin:** 插件 JSON 响应上限 4 MiB
* **web:** 首页请求失败不再卡在骨架屏

### ⚡ perf

* **db:** 首页每库最新资源查询提速

### ♻️ refactor

* **image:** 写入改有界批处理

## [0.5.6] - 2026-09-30

### ✨ feat

* **scan:** 扫描能认出电影多版本
* **db:** 管理员只读数据库体检 API
* **image:** 头像可以自己裁

### ⚡ perf

* **metadata:** 元数据补全队列降负载
* **web:** 首页请求有独立容量

### ♻️ refactor

* **log:** 活动日志改存 JSONL
* **auth:** 按用户 ID 验证密码登录
* **subtitle:** 音轨字幕选择器按宽度排

## [0.5.5] - 2026-09-29

### ✨ feat

* **metadata:** 扫完前就能处理本地元数据
* **scan:** 详情页显示入库时间

### 🐛 fix

* **scan:** 删媒体库不再和扫描抢
* **db:** 删除时外键查找补了索引
* **scan:** 扫描失败能看到错误码

### ♻️ refactor

* **web:** 删媒体库改用自家的确认弹窗
* **emby:** Emby 目录查询支持排序参数
* **auth:** 支持用显示名登录
* **auth:** 登录背景多了两个来源
* **scan:** 扫描事务改用局部异步提交
* **deploy:** 发布完成可推 Telegram 通知

## [0.5.4] - 2026-09-28

### ✨ feat

* **media:** “其他视频”媒体库

### 🐛 fix

* **image:** 登录页不再闪海报墙

### ♻️ refactor

* **playback:** 续看按剧集收敛

## [0.5.3] - 2026-09-27

### 🐛 fix

* **plugin:** 插件下拉配置能显示了

### ⚡ perf

* **scan:** 扫描新增轻量 Manifest 发现模式
* **db:** 搜索和索引刷新批量处理
* **scan:** Manifest 扫描继续优化

### ♻️ refactor

* **image:** 缺图重试有了时间表

## [0.5.2] - 2026-09-26

### ✨ feat

* **auth:** 登录页背景支持单张图

### 🐛 fix

* **metadata:** 人物资料重命名不再丢标识

### ♻️ refactor

* **playback:** 继续观看同一剧集只留最新进度
* **scan:** 全量扫描可以中断续跑
* **emby:** Emby 剧集来源名改成文件名

## [0.5.1] - 2026-09-23

### 🐛 fix

* **playback:** 日期为空的旧记录排后面

## [0.5.0] - 2026-09-23

### 🐛 fix

* **playback:** 多会话不再互相覆盖进度

### ♻️ refactor

* **emby:** Emby 轨道详情更完整

## [0.4.15] - 2026-09-23

### 🐛 fix

* **emby:** Emby 详情补上播放信息
* **web:** 播放进度更新后首页及时刷新

## [0.4.14] - 2026-09-23

### ✨ feat

* **image:** 动态背景最多 40 张海报

### ♻️ refactor

* **image:** 海报墙位置和角度调整
* **auth:** 登录表单更简洁

## [0.4.13] - 2026-09-22

### ✨ feat

* **auth:** 会话带上用户和片名
* **emby:** Emby 会话字段补齐
* **scan:** 扫描能看到「发现中」了
* **metadata:** 补全元数据少做无用功
* **api:** 补齐 Qmby 要的接口
* **image:** 合集和媒体库封面可维护
* **emby:** Emby 目录查询能力扩展

### 🐛 fix

* **playback:** STRM 直链改 302 交接
* **playback:** STRM 详情的路径分开给了
* **emby:** Matroska 统一报 mkv
* **playback:** STRM 地址带上 DeviceId
* **playback:** 容器名不同不再误判成要转码
* **playback:** 直播放地址补上两个参数
* **playback:** `.strm` 声明可转码但不托管
* **playback:** `MediaSource.Name` 不再为空
* **playback:** 不把播放票据交给外部代理
* **playback:** 改回 Lux 播放地址交接
* **image:** 登录页海报墙布局固定下来
* **probe:** 码率字段不再为 null
* **auth:** 停止回调不会误停会话
* **auth:** 会话活跃时间卡在 90 秒内
* **scan:** 扫描收尾更省事

## [0.4.12] - 2026-09-21

### ✨ feat

* **auth:** 登录页改成媒体中心风格
* **auth:** 密码可以看明文了
* **auth:** 登录背景来源可配置
* **api:** 登录背景接口
* **auth:** 品牌资源补齐

### 🐛 fix

* **image:** 动态背景只取电影和剧集海报
* **image:** 动态海报改成三列倾斜瀑布流
* **emby:** 声道参数传字符串也能用
* **scan:** 扫描期间的刷新通知合并了

## [0.4.11] - 2026-09-20

### ✨ feat

* 搜索支持 Provider ID 过滤
* **media:** 剧集分集不再漏
* **auth:** 用户管理能禁用和删号了
* **media:** 媒体库刷新状态可查
* **web:** 播放活动能看出 Web 会话

### 🐛 fix

* **api:** 搜索默认不再塞季度和单集
* **api:** 筛选组合下的列表范围修正
* **media:** VidHub 分集列表补全
* **api:** 不传分页参数时给完整列表

## [0.4.10] - 2026-09-20

### ✨ feat

* **playback:** 「正在播放」能看实际链路
* **emby:** Emby 会话详情带转码输出
* **media:** 媒体库顺序可以统一管了
* **web:** 详情页可以先选轨道
* **auth:** 禁用和永久删除分开处理
* **web:** 轮播指示改成进度点

### 🐛 fix

* **auth:** 会话状态跟实际输出对上了
* **auth:** 登录表单补了自动填充字段
* **media:** 媒体库排序来回切时不乱
* **subtitle:** HLS 会话记住选的音轨

## [0.4.9] - 2026-09-19

### 🐛 fix

* **playback:** 转码不再被空会话提前拉起
* **api:** 并发请求不会拿到过期的分片
* **playback:** 越界起点不会从片尾起播
* **api:** 远距离 seek 分片不串台
* **api:** Harbor 不再收到空 init
* **playback:** 默认走 MPEG-TS
* **auth:** TS 与 fMP4 会话隔离

## [0.4.8] - 2026-09-18

### 🐛 fix

* **playback:** HLS 按完整时长出清单
* **playback:** 续播的分片编号对得上
* **playback:** 不传时长参数也能接着上次播
* 续播能读到第一个分片
* 允许客户端先探前面几片
* **emby:** seek 不再重置时间戳
* **api:** seek 后时间线还连得上

## [0.4.7] - 2026-09-18

### ✨ feat

* **web:** 通知创建改成弹窗
* **scan:** 通知模板信息更全
* **emby:** Emby 局部刷新
* **scan:** 按路径增量扫描

### 🐛 fix

* **scan:** 改缩略图策略后补得回来
* **playback:** 过期停止回调不再误停转码
* **metadata:** NFO 不会冲掉演员档案
* **db:** 首页推荐不再等数据库写事务
* **api:** 切换和续播也认起始位置

### ♻️ refactor

* **scan:** 目录刷新走同一个扫描队列

## [0.4.6] - 2026-09-18

### ✨ feat

* **plugin:** 通知事件字段统一
* **playback:** 播放通知内容更实

### 🐛 fix

* **playback:** URL 型 `.strm` 能读旁车

## [0.4.5] - 2026-09-17

### ✨ feat

* **db:** 引导页可以直接重启
* **metadata:** 缩略图来源可选
* **core:** 三种并发可以分别调

### 🐛 fix

* **playback:** 失败的转码会话会收干净
* **scan:** 扫描不再反复改可用性状态

### ♻️ refactor

* **web:** 通知模板能在管理台改
* **plugin:** 插件地址放宽了

### 🔧 build

* **deploy:** Docker 默认 root 运行

## [0.4.4] - 2026-09-16

### 🐛 fix

* **playback:** 播放时长不再跟着清单变
* **playback:** 播放回调不会把总时长改短
* **scan:** 转完之前也能开始播
* **playback:** 放弃播放就释放转码

## [0.4.3] - 2026-09-16

### ✨ feat

* **image:** 缺图时用截图补
* **emby:** 自有接口认 Emby 令牌
* **image:** 点封面进编辑器
* **metadata:** 刮削器按顺序兜底

### 🐛 fix

* **metadata:** 刮削失败不再报数据库错
* **plugin:** 只给插件它声明的配置
* **playback:** 只发转码开关也生效
* **db:** 参数分开放也能协商
* **playback:** 选了转码就关掉直放
* **probe:** 码率上限参与协商
* **playback:** 重复协商不再撞 502
* **probe:** 码率真的进了编码器
* **emby:** Emby 转码进度条对了
* **emby:** 按设备能力表协商
* **playback:** 转码 offer 字段补齐
* **scan:** 自己写的图片不再触发扫描
* **metadata:** 元数据缺失不再误判
* **probe:** 新文件会被及时探测

### ⚡ perf

* **playback:** 继续观看不吃缓存

### ♻️ refactor

* **image:** 图片优先级理清了
* **auth:** 令牌照样受媒体库权限约束
* **playback:** 强制转码参数能盖过直放
* **web:** Web API 类型补齐
* **playback:** 转码问题好查了
* **scan:** 实时扫描只处理本次登记的文件

## [0.4.2] - 2026-09-15

### ✨ feat

* **media:** 单季剧集直接看分集
* **image:** 图片上直接播放
* **emby:** Emby 客户端能协商转码

### ♻️ refactor

* **playback:** 播放和详情分开点
* **playback:** 转码清单用短期签名

## [0.4.1] - 2026-09-10

### ✨ feat

* **media:** 同一部片子能合成多版本
* **playback:** 合并后数据都留着

### 🐛 fix

* **media:** FANART 与缩略图分家
* **image:** 启动时修掉旧的路径冲突
* **image:** Hero 操作区不再被撑高

### ♻️ refactor

* **media:** 被合并的条目藏起来

## [0.4.0] - 2026-09-09

### ✨ feat

* **image:** 季度没海报就用剧集海报

### ♻️ refactor

* **image:** 季度浏览的图片更连贯
* **web:** 管理台首页卡片变矮

## [0.3.12] - 2026-09-09

### ✨ feat

* **web:** 媒体库卡片显示数量
* 局域网设备配对
* **scan:** 旁车文件边扫边登记

### 🐛 fix

* **web:** 首页不再吐旧快照
* **scan:** 旁车登记不再拖到扫描收尾

### ♻️ refactor

* **web:** 服务器概况重排
* **auth:** 配对边界收紧了

## [0.3.11] - 2026-09-09

### ✨ feat

* **metadata:** TMDb 加了「原语言」模式
* **playback:** 继续观看能看出是哪部剧

### ♻️ refactor

* **image:** 原语言图片按语言挑
* **media:** 分集带上剧集名

## [0.3.10] - 2026-09-08

### ✨ feat

* **web:** 后台任务能看到在跑什么
* **metadata:** TMDb 语言按语言组展示
* **plugin:** 自定义执行计划能删了

### 🐛 fix

* **build:** 计划配置不再重复建计划
* **scan:** 任务列表标签准了
* **web:** 仪表盘去掉重复面板
* **media:** 剧集在「最新」里会挪位置

### ⚡ perf

* **scan:** 扫描索引瘦身

### ♻️ refactor

* **api:** 任务活动接口统一带当前媒体

## [0.3.9] - 2026-09-08

### ✨ feat

* **web:** 执行计划按任务类型管
* **subtitle:** MKV 播放和字幕补齐

### 🐛 fix

* **subtitle:** 字幕竞态修好了
* **subtitle:** 解析加了边界和上限
* **plugin:** 插件同步不再覆盖自定义计划

### ♻️ refactor

* **api:** 任务的展示层级改了
* **scan:** 实时扫描的边界

## [0.3.8] - 2026-09-04

### ✨ feat

* **emby:** Emby 兼容删除接口

### 🐛 fix

* **metadata:** 平铺电影目录的 NFO 问题
* **emby:** Hills 等客户端的兼容
* **playback:** URL/路径型 `.strm` 的播放鉴权

### ♻️ refactor

* **playback:** `.strm` 改用短期票据

## [0.3.7] - 2026-09-02

### ✨ feat

* **api:** 管理员用户分页与实时监听开关
* **emby:** Emby 条目 ID 改数字

### 🐛 fix

* **scan:** 扫描不再留过期记录
* **scan:** 扫描与 `.strm` 修复

### ♻️ refactor

* **web:** 启动和关闭时不接续任务
* **playback:** `.strm` 入口统一了

## [0.3.6] - 2026-09-01

### ✨ feat

* **emby:** Emby 用户管理补齐
* **emby:** 同季度上一集下一集
* **auth:** 用户配置会存下来

### 🐛 fix

* **auth:** 一批用户相关问题
* **metadata:** 人物索引与条目拆分

### ♻️ refactor

* **api:** 服务器概况与 DTO 收敛

## [0.3.5] - 2026-08-31

### 🐛 fix

* **api:** 隐私浏览也能写请求
* **emby:** 弹幕与 Emby 字段兼容
* **scan:** 文件短暂缺失不再被删

### ⚡ perf

* **danmaku:** 弹幕匹配和扫库并发可调

### ♻️ refactor

* **scan:** 扫描不容易被卡住

## [0.3.4] - 2026-08-31

### 🐛 fix

* **playback:** 远程 `.strm` 播放
* **metadata:** NFO 评分和用户接口
* **api:** HTML 响应和 CSRF

### ⚡ perf

* **metadata:** 批量预读与稳定推荐

### ♻️ refactor

* **metadata:** 章节标记并进共享时间轴

## [0.3.3] - 2026-08-30

### ✨ feat

* **web:** 移动端详情页重新排过

### 🐛 fix

* **scan:** 一批修复
* **deploy:** 远程源与容器识别

### ♻️ refactor

* **web:** 移动端详情页收紧

## [0.3.2] - 2026-08-30

### ✨ feat

* **db:** 迁移可以圈范围了
* **web:** 首页与播放周边
* **scan:** 扫描后处理能看进度了

### 🐛 fix

* **scan:** 一批修复
* **subtitle:** 一批兼容问题

### ⚡ perf

* **scan:** 迁移和扫描的性能

### ♻️ refactor

* **db:** 移动端控制与迁移向导

## [0.3.1] - 2026-08-28

### ✨ feat

* **danmaku:** LuxPlayer 立起来了
* **db:** 媒体删除和连接池

### 🐛 fix

* **playback:** 一批播放侧修复
* **scan:** 一批兼容与缓存修复

### ♻️ refactor

* **web:** 播放页换成新播放器
* **danmaku:** 章节、字幕、弹幕跟着媒体源走

## [0.3.0] - 2026-08-27

### ✨ feat

* **metadata:** 元数据能接别的供应商了

### 🐛 fix

* **emby:** 一批修复

### ♻️ refactor

* **plugin:** TMDb 和豆瓣搬进插件

## [0.2.9] - 2026-08-27

### ✨ feat

* **web:** Web 本地播放
* **emby:** Redia 源与补全管线

### 🐛 fix

* **playback:** 一批播放相关修复

### ♻️ refactor

* **auth:** 统一走短期签名和配额

## [0.2.8] - 2026-08-25

### ✨ feat

* **danmaku:** 一堆基础件补上了
* **metadata:** 迁移工作区和人物那块

### 🐛 fix

* **scan:** 一批修复

### ♻️ refactor

* **scan:** 任务记录与扫描流程

## [0.2.7] - 2026-08-20

### ✨ feat

* **metadata:** 播放和人物的一批新增
* **scan:** 扫描活动与人物治理

### 🐛 fix

* **scan:** 一批修复

### ✅ test

* **test:** 探针验收与一轮调优

## [0.2.6] - 2026-08-17

### ✨ feat

* **emby:** Emby 那边的基础件
* **emby:** Emby 人物列表

### 🐛 fix

* **emby:** 一批修复

### 🚀 chore

* 补齐的一些细节

## [0.2.5] - 2026-08-16

### ✨ feat

* **api:** 共享 API Key 与混合库

### 🐛 fix

* **emby:** 一批修复

### ♻️ refactor

* **api:** API Key 换成文件存储

## [0.2.4] - 2026-08-15

### 🐛 fix

* **db:** PostgreSQL 布尔值存储

## [0.2.3] - 2026-08-15

### ✨ feat

* **auth:** 管理员可以删用户

### 🐛 fix

* **scan:** 一批修复

### ♻️ refactor

* **scan:** 扫描任务同步与取消流程

## [0.2.2] - 2026-08-15

### ✨ feat

* **auth:** 多根路径与 session 恢复

### 🐛 fix

* **metadata:** 一批修复

### ♻️ refactor

* **metadata:** 实时元数据匹配默认开启

## [0.2.1] - 2026-08-14

### ✨ feat

* **metadata:** 管理台和元数据确认

### 🐛 fix

* **emby:** 一批兼容问题

### ⚡ perf

* **web:** 首页性能和确认流程

## [0.2.0] - 2026-08-14

### ✨ feat

* **playback:** 已看阈值改成按人调
* **plugin:** NFO 元数据、插件卸载与首页

### 🐛 fix

* **image:** 演员、媒体流和图片回退

### ♻️ refactor

* **auth:** 已看阈值落进用户设置

## [0.1.18] - 2026-08-14

### ✨ feat

* **emby:** Emby 侧的 NFO 富元数据

### 🐛 fix

* **emby:** Filmly 的分集和主图回退

### ♻️ refactor

* **emby:** 播放流配置收窄到 Filmly

## [0.1.17] - 2026-08-13

### ✨ feat

* **web:** 详情页信息更全

### 🐛 fix

* **emby:** Emby token 写法兼容

### ♻️ refactor

* **playback:** Logo 换新，用例也补了

## [0.1.16] - 2026-08-13

### ✨ feat

* **metadata:** 章节这块的基础件齐了
* **emby:** 章节能配、能管、也能给 Emby 用

### ♻️ refactor

* **metadata:** 章节只认剧集和分集

## [0.1.15] - 2026-08-12

### ✨ feat

* **metadata:** NFO 富元数据与演员快照

### 🐛 fix

* **metadata:** 快照、派生数据与演员信息

### ♻️ refactor

* **metadata:** NFO 和演员信息的投影合到一处

## [0.1.14] - 2026-08-12

### ✨ feat

* **plugin:** 元数据目录与按架构装插件

### 🐛 fix

* **probe:** 写回重试与探测任务外键

### 🔧 build

* **plugin:** TMDb 插件升级，打包和启动跟着调

## [0.1.13] - 2026-08-11

### ✨ feat

* **plugin:** STRM 链路和远程插件商店

### 🐛 fix

* **web:** 层级、首页和缩略图回退

### ♻️ refactor

* **probe:** STRM 变了就定向探测

## [0.1.12] - 2026-08-11

### 🐛 fix

* **probe:** STRM 探测结果缺媒体信息

## [0.1.11] - 2026-08-10

### ✨ feat

* **probe:** STRM 定时探测

## [0.1.10] - 2026-08-10

### 🐛 fix

* **deploy:** Docker 镜像里缺文件

### 🔧 build

* **build:** 构建缓存重排了一遍

## [0.1.9] - 2026-08-10

### ✨ feat

* **media:** 任务记录带上所属媒体库

### 🐛 fix

* **web:** 排序偏好没被用上

### ⚡ perf

* **scan:** 扫描和后台任务加了并发上限

## [0.1.8] - 2026-08-10

### 🐛 fix

* **probe:** 图片命名与探测释放

### ⚡ perf

* **db:** 查询改成有界批量

## [0.1.7] - 2026-08-09

### 🐛 fix

* **metadata:** 元数据候选分类与滚动箭头

### ♻️ refactor

* **metadata:** 元数据后台处理调整

## [0.1.6] - 2026-08-09

### 🐛 fix

* 横向媒体栏的箭头跟得上滚动了

### 📝 docs

* **docs:** 扫描性能的验证记录

## [0.1.5] - 2026-08-09

### 🚀 chore

* 这一版只动了版本号

## [0.1.4] - 2026-08-09

### 🐛 fix

* **emby:** Redia 版 Emby 的兼容回退

## [0.1.3] - 2026-08-09

### ✨ feat

* **db:** 可选的 PostgreSQL 部署

### 🐛 fix

* **emby:** 一批修复

## [0.1.2] - 2026-08-09

### ✨ feat

* **db:** 首次引导里就能选数据库

### 🐛 fix

* **db:** PostgreSQL 下的搜索和诊断

## [0.1.1] - 2026-08-08

### 🐛 fix

* **metadata:** 本地元数据刷新失败被隔离

## [0.1.0] - 2026-08-02

### ✨ feat

* **core:** 服务骨架
* **media:** 媒体库与索引
* **playback:** 播放与个人数据
* **web:** Web 端与管理台
* **deploy:** 部署与验证
