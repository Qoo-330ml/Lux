# Lux 更新日志

Lux 的版本变更记录，按版本倒序排列；`0.0.1~1.0.0` 汇总了迈入 `1.0.0` 正式版之前的全部演进历程，后续版本从 `1.0.0` 之后独立记录。

> 格式：本日志按 git-cz（Conventional Commits）的类型分组，每个条目就是一行 `type(scope): 摘要`；
> 类型包括 `feat`（新功能）、`fix`（修复）、`perf`（性能）、`refactor`（重构）、`docs`（文档）、`build`（构建）、`test`（测试）、`chore`（杂项），`💥 BREAKING CHANGES` 表示破坏性变更。
> 发版时两处都要改：本文档，以及应用内「设置 → 更新日志」页面使用的内置列表：新版本条目追加到 `web/src/features/admin/changelog/releases/` 下对应大版本的文件（如 `v1-0.ts`）；新大版本需新增文件，并在 `releases/index.ts` 中按倒序插入（该页面不读取本文件）。

## [1.0.6] - 2027-01-02

1.0.6 完成 Emby P1 播放列表与 P2 全 5 个切片兼容端点、落地 ADR-061 Phase 2（弹幕与外挂字幕支持独立元数据目录）、实现全栈 73 项性能审计优化（含 2 组双后端迁移：SQLite `0269`–`0270` / PostgreSQL `0273`–`0274`）、支持 Telegram 通知内联本地海报上传、将默认 PostgreSQL 部署镜像升级至 `18`，并修复了管理员客户端媒体库访问范围、iOS 长按菜单遮挡与触控滚轴箭头等问题。

### ✨ feat

* **emby:** 实现 P1 播放列表双后端完整兼容面与 P2 全 5 个切片兼容端点

  - **P1 Slice 4 播放列表（迁移 SQLite `0269` / PostgreSQL `0273`）**：新增 `playlists` 与 `playlist_items` 表，支持创建/编辑/增删/拖拽重排、同一条目重复加入（独立 `PlaylistItemId`）、添加剧集/季/合集时自动展开可播放子项、私有/公开权限与查看者 ACL/分级实时过滤，并在 `/Users/{id}/Views` 呈现虚拟「播放列表」视图。
  - **P2 兼容端点（零迁移）**：补齐 `/Items` 筛选闭环（`Tags`/`TagIds`/`OfficialRatings`/`GenreIds`/`StudioIds`/`PersonIds`/`NameStartsWith` 等）、合集移出与多版本合并/拆分（`/Videos/MergeVersions`、`/Videos/{id}/AlternateSources`）、外部链接模板与单分类详情（`/ExternalIdInfos`、`/Genres|/Studios|/Tags|/Years`）、管理员脱敏只读系统日志与活动日志（`/System/Logs` 含 `embyserver.txt`、`/System/ActivityLog/Entries`），以及定时任务控制与管理员 API 密钥管理（`/ScheduledTasks`、`/Auth/Keys`）。

* **metadata:** 落地 ADR-061 Phase 2 — 弹幕 XML 与插件外挂字幕同步支持 `LUX_METADATA_DIR` 与 `METADATA_ONLY` 写入策略，覆盖自动/手动弹幕拉取、插件字幕写入与播放流式读取。

* **notifications:** 当通知事件无公网 `imageUrl` 时，为 Telegram 通知插件安全读取并压缩本地海报（≤512 KiB，严格校验库根与元数据根边界并在阻塞线程池处理），经 `target.inlineImage` 直接附带封面上传。

### ⚡ perf

* **core,storage,web:** 落地 73 项全栈性能审计优化（索引迁移 SQLite `0270` / PostgreSQL `0274`）

  - **存储与接口**：新增双后端高频查询索引、批量 upsert 与级联删除、认证黑名单缓存与变更失效；并行化 Emby 相似条目与虚拟目录扇出、下推分页与过滤并降低热路径分配。
  - **扫描、插件与前端**：批处理清单扫描、复用插件解包与宿主 API/配置缓存、分页批查用户生命周期；复用 HexGate HTTP/Emby 客户端与并行源搜索，拆分前端样式与 Vite 分块（Web `index.css` 体积 −53%、冷加载 −27.6%；`hex-web` 入口 −79.4%）。

### 🐛 fix

* **access:** 在 Web 与 Emby 客户端端点严格执行用户作用域管理员的媒体库访问范围（`ALL` / `SELECTED` / `NONE`），同时保持管理面板、仪表盘汇总与 Emby 服务器管理文件夹的全局管理员访问不受限；新建管理员默认 `ALL`。

* **web:** 阻止 iOS 长按卡片菜单时触发原生图片拖拽浮起遮挡菜单；触控与移动端隐藏横向滚动箭头、桌面端悬停时显示。

### 🔧 chore

* **postgres:** `compose.yaml` 与 CI 默认 PostgreSQL 镜像升级至 `postgres:18`（容器挂载路径调整为 `/var/lib/postgresql`），同步更新 `docs/DEPLOYMENT.md` 及官网部署/Wiki 文档并补充 PG 16 → 18 逻辑备份升级步骤。

## [1.0.5] - 2027-01-02

1.0.5 补齐了 Emby P0/P1 核心兼容接口与持久化显示偏好（新增数据库迁移 SQLite `0268` / PostgreSQL `0272`）、支持独立元数据目录 `LUX_METADATA_DIR` 与面向只读挂载/网盘库的 `METADATA_ONLY` 写入策略（ADR-061）、打磨了 Web 端触控长按菜单、移动端导航、追更日历与登录页体验，并集中修复了全仓库 7 大领域审计确认的 79 项缺陷与媒体库封面海报抽样去重问题。

### ✨ feat

* **emby:** 实现 P0 与 P1 Emby 兼容端点及持久化显示偏好

  - **P0 端点与偏好表（迁移 SQLite `0268` / PostgreSQL `0272`）**：补齐会话能力上报与转码清理（`/Sessions/Capabilities(/Full)`、`/Sessions/Playing/Ping`、`/Videos/ActiveEncodings(/Delete)`）、花絮/预告/片头/主题曲媒体接口（支持 ACL 与虚拟条目）、筛选器与首字母前缀（`/Items/Filters`、`/Items/Filters2`、`/Items/Prefixes`）、本地图片列表（`/Items/{id}/Images`，不暴露宿主机路径）、用户配置/分组选项及基于 `user_emby_display_preferences` 表的 `/DisplayPreferences/{id}` 持久化。
  - **P1 零迁移端点**：补齐测速/端点/品牌配置（`/Playback/BitrateTest`、`/System/Endpoint`、公开 `/Branding/Configuration` 与 `/Branding/Css`）、最新/推荐/即将播出（`/Items/Latest`、`/Users/{id}/Suggestions`、`/Movies/Recommendations`、`/Shows/Upcoming`）、用户播放数据读写与设备管理（`/Users/{id}/Items/{itemId}/UserData`、管理员 `/Devices` 查询与立即吊销令牌/会话、`/Sessions/{id}/Message` 经 `/embywebsocket` 推送消息）、本地化选项、字幕流/外挂上传/插件代理搜索及回退字体接口。

* **metadata:** 支持独立元数据根目录 `LUX_METADATA_DIR` 与 `METADATA_ONLY` 写入策略（ADR-061）

  - 新增可选环境变量 `LUX_METADATA_DIR`（未配置时默认 `<LUX_CONFIG_DIR>/metadata`，零迁移），允许将持久化元数据资源单独挂载到大容量存储卷。
  - 全局与单媒体库策略新增 `metadataWriteTarget`（`MEDIA_DIR` / `MEDIA_DIR_AND_METADATA` / `METADATA_ONLY`），在 `METADATA_ONLY` 下 NFO 写回、图片下载上传、FFmpeg 本地截图与定时评分同步均仅写入元数据目录、零触碰只读媒体目录，管理端策略面板同步提供配置入口。

* **web:** 交互与视觉体验打磨

  - 移除明暗主题下 1px 海报/封面外环（保留当前剧集高亮环），触控设备隐藏卡片角标按钮并新增 `useTouchLongPress` 长按菜单（带按压缩放、滑动取消与防误触），继续观看卡片支持 Portal 弹出移除菜单，同时保持键盘 `:focus-visible` 与桌面端悬停/右键菜单体验。
  - 优化管理后台移动端导航壳层、仪表盘正在播放卡片、登录页视觉排版，以及订阅追更日历（周视图、月视图、日程列表、剧集卡片与分段切换控件）。

### 🐛 fix

* **audit:** 修复全仓库 7 大领域代码审计确认的 79 项缺陷与测试回归

  - 覆盖 API/安全、双后端存储、应用服务、媒体播放、插件平台（含重新生成的 Schema）、HexGate crates 与 Web/`hex-web` 前端；消除 `reidentify` 规划阶段冗余的策略表查询，修正 `library_covers::resolve_poster_paths` 依赖顺序的去重问题，并同步对齐集成测试、`hex-web` 测试与工作区格式化。

* **covers:** 媒体库自动封面改为仅从对应库类型的顶层条目抽样唯一海报

  - 排除季/集/文件夹与合并重复项，改用基于 `idx_media_items_library_type_visible` 索引的分层抽样，并对规范海报路径与内容标签去重，避免同一作品或海报重复出现。

## [1.0.4] - 2027-01-02

1.0.4 扩展了 ADR-060 插件 115 目录分页与递归浏览 Host RPC、支持国内榜单无 `tmdbId` 条目一键订阅，并重点修复了共享目录 STRM 孤儿清理、115 生活事件增量同步、扫描器 64 位设备/inode 标识保留、发现页 TMDB 海报后端代理与移动端 115 账号池布局等问题（无数据库迁移）。

### ✨ feat

* **plugins:** 扩展 ADR-060 受控 115 代理原语至 12 个 Host RPC，新增 `host.p115.listDirEntries`（支持从根目录 `"0"` 只读分页浏览目录与文件）与 `host.p115.listDirRecursive`（带深度/文件数/子目录上限护栏的递归列举），并同步导出 JSON Schema。

* **discover:** 国内榜单中无 `tmdbId` 的条目支持一键订阅。

### 🐛 fix

* **strm,p115:** 修复 STRM 孤儿清理与 115 生活事件监听器

  - 共享 `output_dir` 下可按任务基线安全清理旧 `.strm`/附属文件并保护兄弟任务，解除大目录移动时触发旧 50 文件/20% 清理上限的阻塞并自动清理空父目录。
  - 115 生活事件监听支持对受跟踪子目录的移动、重命名与删除进行增量同步而无需全量重扫；防止绑定代次失效产生虚影行、移除启动/切换冷等待、遵循按账号错误退避、发出 SSE 更新并准确透出状态、错误详情与孤儿拦截原因；`hex-web` 同步提供 `clean_orphans` 开关、准确输出路径预览/共享标记与保存后状态刷新。

* **scanner:** 保留 64 位无符号 `device` 与 `inode` 文件系统标识，避免高位截断或符号位冲突。

* **web,account,p115:** 发现页 TMDB 海报改由 Lux 后端代理并增加图片加载失败回退；优化移动端 115 账号池布局并代理账号头像。

## [1.0.3] - 2027-01-01

1.0.3 新增独立的分类与命名规则控制台（含精细化预设与实时预览模拟器），将支付与积分经济体系从核心剥离为可选 v3 插件（ADR-059），落地 Lux Plugin UI Kit v1 与整理命名/115 账号池代理 Host RPC（ADR-060），补齐官网用户 Wiki 与 API/插件开发文档，并修复通知外网剧集封面解析、插件降级启动被误杀及 115 本地二维码等问题（无数据库迁移）。

### ✨ feat

* **organizer,web:** 新增独立的分类与命名规则控制台，内置精细化分类预设、可视化分类/命名规则编辑器与规则预览模拟器，同步增强整理引擎的解析与命名能力。

* **plugins:** 插件平台 v3 能力扩展与统一 UI 体验（ADR-059、ADR-060）

  - 协议新增 v3 UI 挂载、公开 Webhook、用户生命周期 API 与配额钩子，配套支付与经济插件四态生命周期 E2E 测试。
  - 新增宿主整理命名与 115 账号池代理 Host RPC（ADR-060）。
  - 提供 Lux Plugin UI Kit v1（`/api/v1/public/plugins/ui-kit/v1.css` 复用站点 Design Token、`v1.js` 主题桥接与 `window.LuxUiKit`），支持 `html[data-lux-autosize]` 插件页无框自适应高度无缝嵌入控制台。

* **hex-web:** STRM 页面开放 115 远端删除联动开关。

* **site,docs:** 官网上线 11 章 Lux 用户手册 Wiki（含 17 张脱敏截图）与完整 API 参考文档，插件开发指南同步升级至 Platform v2/v3。

### ♻️ refactor

* **core,web:** 将内嵌支付与积分经济模块从核心与 Web 剥离为可选 v3 插件（ADR-059），新增控制台插件挂载点并将「我的求片」调整至独立入口；清理扫描器 STRM 对账路径中的 `expect()`。

### 🐛 fix

* **notifications:** 修复通知封面解析与外网回退——按真实 `item_images` 类型（`FANART`/`POSTER`/`THUMB`）附带 `?tag={image.id}` 使企业微信等外部通道免鉴权拉图；季/集统一取剧集封面；`public_base_url` 未配置或为内网时优先回退公开 `source_url`（TMDB 缩至 `w780`/`w500`），并支持无 Hexgate 时从 Lux DB 直接补齐封面、链接与 `seriesId`。

* **plugins,plugin-supervisor:** 启动健康检查将 UDS 插件的 `degraded` 状态视为就绪（避免未配置凭据等降级状态启动被误杀导致工作台 502）；对齐 `ui-mounts` 前后端 DTO 契约，插件卡片为 `admin_nav` 挂载提供「控制台打开」直达入口。

* **115,auth:** 115 登录二维码改为本地渲染为 data URL；新建管理员账号默认开启远程访问权限。

## [1.0.2] - 2026-12-31

1.0.2 推出虚拟 TMDB 目录搜索与「收藏即求片」工作流（ADR-058，覆盖 Emby 与 Lux `/api/v1`）、Lux 与内嵌 Hexgate 统一通知中心（含企业微信图文卡片、双向回调与自定义菜单）、多作用域 API Token 体系以及插件图标与三区卡片改版，并修复定向 STRM 生成回退与分类策略顺序等关键问题。

### ✨ feat

* **emby,lux-api:** 虚拟 TMDB 目录搜索与「收藏即求片」工作流（ADR-058）

  - 新增可选的虚拟 TMDB 目录条目（可逆 128 位 `VirtualItemId`，与本地 `media_item_provider_ids` 自动去重且不污染核心媒体表），同时接入 Emby 与 Lux `/api/v1` 的搜索、详情、季/集、图片代理与安全读写/播放保护。
  - 收藏虚拟条目自动触发内嵌 Hexgate 订阅创建或分季合并；支持按用户组配置求片权限模式、配额、积分扣费/退款与入库后自动迁移收藏，并配套求片海报墙、虚拟目录设置与策略管理界面。

* **notifications:** 统一 Lux 与内嵌 Hexgate 通知管线并升级卡片与企业微信交互

  - 通过 `HostNotificationBridge` 将云盘、整理、上传、订阅、风控与系统等 6 类自动化事件汇入 Lux 统一通知队列与投递日志，收口入库通知至 Lux `MEDIA_ADDED` 消除重复推送，并在后台异步补齐 TMDB 封面/评分/简介与清晰度徽章（连集自动折叠如 `S01E15–E17`）。
  - 重设计企业微信（统一图文卡片）、Bark、Telegram、钉钉、飞书与 PushPlus 通知排版；`org.lux.notifier.wecom-app` 原生支持企业微信自建应用双向回调与自定义菜单同步。

* **auth:** 统一管理员 API Key 与 Webhook Key 为多作用域 API Token

  - 按 `admin` / `share_transfer` / `webhook` 作用域持久化至 `0600` 权限 `lux_api_tokens.json`（启动兼容导入旧密钥），新增 `/api/v1/admin/api-tokens` CRUD 与多 Token 管理面板并按作用域校验内嵌回调与 302 播放回退。

* **plugins,web:** 支持端到端插件图标与内置图标，为插件账号/状态面板新增通用 SWR 缓存，重设计插件三区卡片与多账号来源卡片，并优化移动端管理底栏/更多面板与云盘文件浏览器样式。

### ♻️ refactor

* **admin-users,media-requests:** 统一管理端用户与策略组为 Apple Settings 风格表面；拆分求片海报墙、虚拟目录设置与用户/组策略视图。

### 🐛 fix

* **strm,organizer:** 定向单文件 STRM 与附属文件解析在 `search_file_in_dir` 未命中或报错时回退 `list_dir` 并将错误透出至调度日志与事件；配置 API 改为强类型 DTO 与原始字节反序列化以保留影视分类策略顺序，自动修复历史按字母排序的默认分类策略，并在实时 TMDB 查询失败时从本地元数据/订阅缓存回填类型与地区。

* **plugins,web:** 隐藏插件 Schema 中的隐藏字段并对齐多账号 `ui-config` 持久化；管理端媒体库操作菜单改为 Portal 渲染避免裁切与 `z-index` 穿透。

## [1.0.1] - 2026-12-30

1.0.1 引入插件平台 v2.1 通用原语（ADR-057）、原生发现页与榜单、内网反代默认信任开关及用户禁用状态统一（迁移 SQLite 0267 / PostgreSQL 0271），并修复 115 粘性 Cookie/离线任务碰撞/跨源黑名单、番剧集数解析与媒体标签/通知标题清理等问题；同时 `hex` 正式转正至 `main` 发布 `:latest` 镜像。

### ✨ feat

* **plugins:** 插件平台 v2.1 通用原语（ADR-057）

  - 新增插件归属的 STRM 协议 `lux-plugin://<plugin_id>/<opaque>`，支持严格归属路由、安全转发 `User-Agent` 与 Tier-0 直连语义。
  - 开放受控 Host RPC：`strm.write`（`host.strm.upsert` / `delete` / `triggerScan`）与 `metadata.read`（`host.metadata.search`）。
  - 新增受监督 v3 UDS 管理端 UI 面板代理（`/api/v1/admin/plugins/{plugin_id}/ui*`），内置管理员鉴权、CSRF 校验、安全请求头白名单、`LUX_PLUGIN_STATE_DIR` 与通用 Web 工作台弹窗。

* **discover,web:** 新增原生公开榜单后端、发现页与 `4+1` 导航；暴露用户积分/支付入口与管理端积分视图；订阅引擎标签页与服务器设置收归管理后台，侧边栏媒体库支持折叠，并优化订阅页布局与移动端 3 列海报网格。

* **network:** 新增 `trustPrivateProxies` 设置（默认开启）与管理后台开关，自动信任 RFC1918/回环/ULA 私网反代解析客户端真实 IP 并同步至内嵌 Hexgate；修复 `IpCidr::contains` 跨 IPv4/IPv6 家族位移溢出。

* **scraper:** 刮削协议新增裁剪提示（crop hints）、`rawName`、`exactMatch` 与更安全的年份解析。

### ♻️ refactor

* **users,admin:** 统一用户禁用状态与到期/IP 控制至 Lux 用户表单一事实源（迁移 SQLite 0267、PostgreSQL 0271），管理端接口暴露 `disabledReason`/`disabledMessage`/`disabledAt`，启动升级自动回填并移除内嵌旧表 `emby_user_ban_states`。

### 🐛 fix

* **hexgate:**
  - 修复番剧方括号/中文集数范围解析（如 `[01-06]`、`[01~08]`、`第1-10集`），拒绝无集号磁链盲目回落 E01；修复 115 离线任务旧记录碰撞（核验收件箱与 `add_time` 后仅以 `flag=0` 清理历史并重提）、分享快照回退与跨源黑名单关联。
  - 播放租约按 `sticky_key` 隔离以保持同用户连播 115 Cookie 粘性，预热与只读探测走后台优先级；公共插件包更新默认走系统代理；修复 `/api/hex` 沙盒 UI 与来源图标打包、保留 manifest 包版本并显示升级反馈，兼容 Portal API 显式 `null` 字段。

* **media,scanner,web:** 清理音轨声道布局与多余发行标签并去重分集通知标题；修复扫描对账 STRM 目标、策略软链放行与探测状态保留；保持浅色主视觉页面 iOS 状态栏沉浸显示。

* **ci,docker:** `hex` 正式转正为 `main` 并发布 `:latest` 镜像；构建上下文放行 `hex-web/public` 来源图标。

## [0.0.1~1.0.0] - 2026-12-29

从最初的 Rust 媒体库原型演进至 1.0.0 正式版，Lux 已完成从个人媒体服务到一体化流媒体平台的全面蜕变：核心采用模块化 Rust 架构并支持 SQLite（WAL）与 PostgreSQL 双数据库后端及全链路索引/零拷贝查询优化；具备增量目录扫描、多版本自动合并、NFO 双向读写、演职员体系、刮削与评分同步、弹幕与片头片尾章节识别、远程/本地 STRM 302 直链及 Emby 生态兼容；内置多用户权限、内容分级限制、登录/邀请与远程访问控制、统一审计日志及多渠道通知与 Webhook；推出统一 `lux-uds.v1` 插件平台（协议 crate、监督器与 CLI）；并完成 Lux 与 Hexgate 的零 FFmpeg 单进程深度融合（网盘、订阅、整理与 302 直链一站式协同）及双画布统一 Web SPA 与 PWA 体验。
