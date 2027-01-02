import type { ChangelogRelease } from "../types";

export const changelogReleases10: ChangelogRelease[] = [
  {
    version: "1.0.6",
    date: "2027-01-02",
    sections: [
      { kind: "added", items: [
        "✨ feat(emby): 实现 P1 播放列表（迁移 SQLite 0269 / PostgreSQL 0273）与 P2 全 5 切片兼容端点 — 支持播放列表 CRUD/容器展开/拖拽重排与虚拟视图，以及 /Items 完整筛选闭环、多版本合并拆分、外链/分类详情、管理员脱敏日志、活动日志、定时任务控制与 API 密钥管理。",
        "✨ feat(metadata): 落地 ADR-061 Phase 2 — 弹幕 XML 与插件外挂字幕同步支持独立元数据目录（LUX_METADATA_DIR）与 METADATA_ONLY 写入策略。",
        "✨ feat(notifications): 无公网封面链接时，为 Telegram 通知插件安全读取并压缩本地海报（≤512 KiB，校验库根/元数据根边界）通过 inlineImage 直接上传。",
      ] },
      { kind: "changed", items: [
        "⚡ perf(core,storage,web): 落地全栈 73 项性能审计优化（索引迁移 SQLite 0270 / PostgreSQL 0274） — 新增双后端查询索引与批量写入、并行化 Emby 相似与虚拟目录查询、复用扫描/插件/客户端缓存并优化前端分块（Web index.css −53%、冷加载 −27.6%，hex-web 入口 −79.4%）。",
        "🔧 chore(postgres): 默认 PostgreSQL Compose 与 CI 镜像升级至 postgres:18（挂载路径 /var/lib/postgresql），同步补充 PG 16 → 18 逻辑备份迁移指南。",
      ] },
      { kind: "fixed", items: [
        "🐛 fix(access): 在 Web 与 Emby 客户端端点严格执行管理员账户的媒体库访问范围（ALL / SELECTED / NONE），同时保持管理后台与服务器管理接口全局访问不受限。",
        "🐛 fix(web): 修复 iOS 长按卡片菜单时原生图片拖拽浮起遮挡菜单的问题；触控与移动端隐藏横向滚动箭头、桌面端悬停时显示。",
      ] },
    ],
  },
  {
    version: "1.0.5",
    date: "2027-01-02",
    sections: [
      { kind: "added", items: [
        "✨ feat(emby): 实现 Emby P0/P1 核心兼容端点与持久化显示偏好（迁移 SQLite 0268 / PostgreSQL 0272） — 补齐会话能力上报、转码会话清理、花絮/预告/主题曲、筛选与前缀、图片列表、/DisplayPreferences 持久化，以及测速、品牌、最新/推荐/即将播出、设备吊销、WebSocket 会话消息、本地化、字幕流/远程字幕搜索与回退字体等接口。",
        "✨ feat(metadata): 支持独立元数据目录 LUX_METADATA_DIR 与 METADATA_ONLY 写入策略（ADR-061） — 支持全局及按媒体库配置 metadataWriteTarget，只读挂载网盘与 STRM 库可将 NFO、图片、本地截图与评分同步全部写入元数据目录而零触碰媒体目录。",
        "✨ feat(web): 卡片触控长按菜单与界面打磨 — 移除海报 1px 外环，触控端改用长按弹出菜单（新增 useTouchLongPress）；优化移动端管理导航、仪表盘正在播放、登录页排版与订阅追更周/月/日程日历视图。",
      ] },
      { kind: "fixed", items: [
        "🐛 fix(audit): 集中修复全仓库 7 大领域审计确认的 79 项缺陷（覆盖 API/安全、双后端存储、应用服务、播放、插件平台与 Schema、HexGate 及 Web/hex-web），消除重新识别阶段冗余策略查询并修复封面路径顺序相关去重问题。",
        "🐛 fix(covers): 媒体库自动封面改用索引分层抽样且仅取顶层条目唯一海报，排除季/集/文件夹与重复合并条目，避免同一作品或海报重复出现。",
      ] },
    ],
  },
  {
    version: "1.0.4",
    date: "2027-01-02",
    sections: [
      { kind: "added", items: [
        "✨ feat(plugins): 扩展 ADR-060 115 代理原语 — 新增 host.p115.listDirEntries（支持根目录只读分页浏览）与 host.p115.listDirRecursive（带深度/文件数上限护栏的递归列举）两个 Host RPC 及 JSON Schema。",
        "✨ feat(discover): 国内榜单中无 tmdbId 的条目支持一键订阅。",
      ] },
      { kind: "fixed", items: [
        "🐛 fix(strm,p115): 修复共享目录 STRM 孤儿清理（保护兄弟任务、解除大目录移动 50 文件/20% 限制、自动清理空父目录）与 115 生活事件增量同步（子目录移动/重命名/删除免全扫、移除冷等待、按账号退避并推送 SSE 刷新），hex-web 同步补齐清理开关与共享目录标识。",
        "🐛 fix(scanner,web,account): 扫描器保留 64 位无符号 device/inode 标识；发现页 TMDB 海报改走 Lux 后端代理并补图片回退；优化移动端 115 账号池布局并代理账号头像。",
      ] },
    ],
  },
  {
    version: "1.0.3",
    date: "2027-01-01",
    sections: [
      { kind: "added", items: [
        "✨ feat(organizer,web): 新增独立的分类与命名规则控制台 — 提供精细化分类预设、可视化分类/命名规则编辑器与实时规则预览模拟器，同步增强整理引擎解析与命名能力。",
        "✨ feat(plugins): 插件平台 v3 能力与 UI Kit v1（ADR-059 / ADR-060） — 新增 v3 UI 挂载、公开 Webhook、用户生命周期 API 与配额钩子，开放宿主整理命名与 115 账号池代理 RPC；推出 Plugin UI Kit v1（复用站点 Design Token 与主题桥接），支持插件页无框自适应高度融入控制台。",
        "✨ feat(hex-web,site): STRM 页面开放 115 远端删除联动开关；官网上线 11 章用户手册 Wiki、完整 API 参考与 Platform v2/v3 插件开发指南。",
      ] },
      { kind: "changed", items: [
        "♻️ refactor(core,web): 内嵌支付与积分经济模块从核心与 Web 剥离为可选 v3 插件（ADR-059），新增控制台插件挂载点并将「我的求片」迁至独立入口。",
      ] },
      { kind: "fixed", items: [
        "🐛 fix(notifications): 修复外部通知拉图鉴权与剧集封面解析 — 按真实图片类型附带 ?tag 参数，季/集统一使用剧集封面，无公网地址时自动回退公开 source_url 并在无 Hexgate 时从 Lux DB 补齐封面、链接与 seriesId。",
        "🐛 fix(plugins,115,auth): UDS 插件启动健康检查放行 degraded 状态避免工作台 502，对齐 ui-mounts DTO 并在插件卡片提供控制台直达入口；115 登录二维码改为本地 data URL 渲染；新建管理员默认开启远程访问。",
      ] },
    ],
  },
  {
    version: "1.0.2",
    date: "2026-12-31",
    sections: [
      { kind: "added", items: [
        "✨ feat(emby,lux-api): 虚拟 TMDB 目录搜索与收藏即求片（ADR-058） — Emby 与 Lux /api/v1 同步支持可选虚拟 TMDB 搜索、详情与图片代理，收藏虚拟条目自动触发内嵌 Hexgate 订阅/分季合并，支持按组配额、积分扣退与入库后自动迁移收藏。",
        "✨ feat(notifications): 统一 Lux 与内嵌 Hexgate 通知中心 — 6 类云盘/自动化事件汇入统一队列并收口入库出口消除重复推送，后台异步补齐 TMDB 封面/评分/清晰度徽章与连集折叠；重设计多渠道卡片，企业微信统一图文卡片并原生支持自建应用双向回调与自定义菜单同步。",
        "✨ feat(auth,plugins,web): 管理员 API Key 与 Webhook Key 升级为多作用域 API Token（admin / share_transfer / webhook）；新增端到端插件图标、插件状态面板通用 SWR 缓存、三区插件卡片与多账号来源卡片，优化移动端管理底栏与云盘文件浏览器。",
      ] },
      { kind: "changed", items: [
        "♻️ refactor(admin-users,media-requests): 统一管理端用户与策略组为 Apple Settings 视觉表面；拆分求片海报墙、虚拟目录设置与用户/组策略视图。",
      ] },
      { kind: "fixed", items: [
        "🐛 fix(strm,organizer): 定向 STRM/附属文件解析失败时回退 list_dir 并显式上报错误；配置接口改为强类型 DTO 保留分类策略顺序并自动修复历史字母排序策略，TMDB 实时查询失败时从本地缓存回填类型与地区。",
        "🐛 fix(plugins,web): 隐藏插件 Schema 隐藏字段并对齐多账号 ui-config 持久化；管理端媒体库操作菜单改为 Portal 渲染避免裁切与层级穿透。",
      ] },
    ],
  },
  {
    version: "1.0.1",
    date: "2026-12-30",
    sections: [
      { kind: "added", items: [
        "✨ feat(plugins): 插件平台 v2.1（ADR-057） — 新增 lux-plugin:// 插件专属 STRM 协议（Tier-0 直连）、受控 Host RPC（strm.write / metadata.read）以及受监督 UDS 管理端 UI 面板代理与 Web 工作台弹窗。",
        "✨ feat(discover,web): 新增原生公开榜单、发现页与 4+1 导航，开放用户积分/支付入口与管理端积分视图；订阅引擎与服务器设置收归管理后台，侧边栏媒体库支持折叠，移动端订阅页改为 3 列海报网格。",
        "✨ feat(network,scraper): 新增私网反代默认信任开关（trustPrivateProxies）并同步至内嵌 Hexgate；刮削协议新增 crop hints、rawName、exactMatch 与更安全的年份解析。",
      ] },
      { kind: "changed", items: [
        "♻️ refactor(users,admin): 统一用户禁用原因与到期/IP 控制至 Lux 用户表单一事实源（迁移 SQLite 0267、PostgreSQL 0271），启动升级自动回填并移除内嵌旧封禁表。",
        "🔧 ci(docker): hex 分支正式转正至 main 并发布 :latest 镜像，构建上下文放行来源图标。",
      ] },
      { kind: "fixed", items: [
        "🐛 fix(hexgate): 修复番剧集数范围解析、115 离线任务旧记录碰撞与跨源黑名单关联；8 秒播放租约按 sticky_key 保持 115 Cookie 粘性且预热走后台优先级；修复沙盒 UI、插件包升级反馈与 Portal API null 兼容。",
        "🐛 fix(media,scanner,web): 清理音轨声道布局与多余发行标签并去重分集通知标题；修复扫描对账 STRM 目标与软链放行；修复 IpCidr 跨家族溢出与浅色页 iOS 状态栏沉浸显示。",
      ] },
    ],
  },
  {
    version: "0.0.1~1.0.0",
    date: "2026-12-29",
    sections: [
      { kind: "added", items: [
        "✨ feat(lux): 迈入 1.0.0 时代 — 从最初的 Rust 媒体库原型演进至 1.0.0 正式版，完成 SQLite（WAL）/PostgreSQL 双后端与全链路性能优化、增量扫描与多版本合并、NFO 双向读写与演职员/刮削/评分/弹幕/章节体系、STRM 302 直链与 Emby 生态兼容、多用户权限与通知/Webhook/统一日志、lux-uds.v1 插件平台，以及 Lux × Hexgate 零 FFmpeg 单进程深度融合与双画布统一 Web SPA/PWA 体验。",
      ] },
    ],
  },
];
