import type { ChangelogRelease } from "../types";

export const changelogReleases08: ChangelogRelease[] = [
  {
    version: "0.8.3",
    date: "2026-12-26",
    sections: [
      { kind: "added", items: [
        "✨ feat(webhooks): 扫描入库时为每个新条目发送 Emby 兼容的 library.new Webhook 事件，附带完整 Item 与 ProviderIds。",
        "✨ feat(admin-users): 单用户管理接口（查看、修改资料、删除与恢复）与列表字段对齐，返回 createdAt、活跃度与播放次数。",
      ] },
      { kind: "changed", items: [
        "⚡ perf(storage,catalog): 数据库索引与批处理写入全面优化（SQLite 0264、PostgreSQL 0266–0267） — 新增扫描/合集/最近入库与 PG sort_title GIN 索引，消除可空 OR 键集扫描，优化未播/可见/续播 SQL 计划与 O(N) 装配，批处理 manifest/演职员/章节/限制索引写入，195 条动态 SQL 改非持久执行，缩略图重试抢占收敛至 2 条无锁查询。",
        "⚡ perf(api,emby,playback): 零拷贝 DTO 序列化与播放热路径提速 — Emby 与 Web 目录/详情/流改用零拷贝序列化并并行富化，合并签名播放鉴权、单次阻塞 Range I/O、内嵌字幕缓存与事件驱动 HLS 启动，消除 Emby 播放心跳冗余 SQL，缓存黑名单/权限/媒体库并短路零订阅 Webhook。",
        "♻️ refactor(backend): 架构收口重构 — 内部宏消除大量手写错误与影子 Row 结构，双后端分支从 247 处收敛至 10 处，269 个 Axum Handler 统一迁移至鉴权提取器与 ApiResult，统一后台任务监督句柄与有序停机（无对外契约变更）。",
      ] },
      { kind: "fixed", items: [
        "🐛 fix(web): 全站多轮巡检修复 — 管理后台恢复 Webhook 配置项与校验、修复用户管理样式/插件诊断/Cron 预览/抽屉可访问性与媒体库对话框；播放器修复引擎/会话生命周期、音轨字幕切换、Matroska BlockGroup、弹幕与窄屏控件；浏览与外壳修复轮播 TTL、媒体库隔离、详情分集、媒体编辑器、焦点陷阱、浅色 Token 与认证/活动同步。",
        "🐛 fix(api,storage): Emby 公开系统信息向导状态收口至 SetupService；媒体删除与扫描探测更新增加立即写锁保护。",
      ] },
    ],
  },
  {
    version: "0.8.2",
    date: "2026-12-25",
    sections: [
      { kind: "added", items: [
        "✨ feat(web): 全新双画布视觉体系与导航框架 — 引入双画布设计 Token 与 Podcast 强调色预设，采用单侧边栏外壳、全局 Cmd+K 搜索与移动端毛玻璃底部标签栏；首页轮播支持无缝拖拽切换与实时背景色插值，媒体详情页新增整页海报色溢与移动端操作栏。",
        "✨ feat(web): 全站核心页面重设计 — 统一媒体库、收藏、搜索与观看历史的编辑式页头、强调色筛选胶囊与网格布局，重做媒体/合集/人物详情页、认证页与共享弹窗控件；账户设置及管理后台全部子页升级为内嵌分组双画布布局。",
      ] },
      { kind: "changed", items: [
        "🔧 chore(ci): 移除已废弃的 test 分支构建工作流，统一由 main 分支发布。",
      ] },
      { kind: "fixed", items: [
        "🐛 fix(web): 修复首页轮播拖拽速度采样的子帧异常峰值；消除未留白卡片包裹，并打磨弹窗层级、媒体库表单、浅色模式对比度、收藏角标、搜索胶囊、管理设置/转码布局及移动端窄屏适配。",
      ] },
    ],
  },
  {
    version: "0.8.1",
    date: "2026-12-24",
    sections: [
      { kind: "added", items: [
        "✨ feat(notifications): 丰富通知模板、事件负载与 Emby Webhook 兼容 — 扩展播放、扫描、重新识别与删除等事件的通知上下文，补齐 Emby Webhook 兼容字段。",
        "✨ feat(chapters): 优化远程片头/片尾查找调度与限流退避 — 队列按未查询/失败/未命中/已命中与最新入库优先，FOUND 刷新延至 180 天、NOT_FOUND 7–90 天指数退避，并在 plugin_kv 持久化限流冷却与部分批次结果。",
      ] },
      { kind: "changed", items: [
        "⚡ perf(backend): 服务端热路径与查询优化 — 无锁 LRU、Emby 目录预解析字段与并行计数、高吞吐流式读取缓冲、日志扫描前释锁，以及人物相关目录查询走索引路径。",
        "⚡ perf(web): 包体瘦身与播放/详情页性能提升 — 延迟加载远程 MKV 字幕读取器与认证流、预压缩 WASM、移除未引用静态资源，将 MediaSession 从 10Hz 播放时钟剥离并并行拉取人物作品。",
        "♻️ refactor(backend,web): 持续模块化拆分 — 后端拆解存储、插件、播放、扫描、元数据、Webhook 与日志等大文件，Web 端拆分播放器、媒体库、用户管理、人物详情与首页（无对外契约变更）。",
      ] },
      { kind: "fixed", items: [
        "🐛 fix(playback): 修正重看旧集时的继续观看更新（按最近播放排序、重看重置已播并保留播放次数、二刷看完自动推进下一集），并补齐代理候选的直连票据注册与撤销。",
        "🐛 fix(plugins): 全面加固弹幕、章节、刮削、通知、登录背景、IP 归属、Emby 迁移与 STRM 探测宿主链路 — 统一 SSRF/no-proxy 校验与常驻运行时超时控制，豆瓣图片补 Referer/User-Agent，Emby 迁移修权限边界与断点恢复，STRM 探测支持 #EXTM3U/file:// 并修正外挂字幕保留范围。",
        "🐛 fix(web): 人物详情页预留顶部栏安全间距并收紧顶部模糊遮罩。",
        "🐛 fix(docker): 拷贝真实源码后刷新文件时间戳，修复多阶段构建沿用占位 workspace crate 导致编译失败的问题。",
      ] },
    ],
  },
  {
    version: "0.8.0",
    date: "2026-12-16",
    sections: [
      { kind: "added", items: [
        "✨ feat(plugins): 插件平台 v2 — 协议抽成独立的 lux-plugin-protocol crate 并导出 v1/v2 JSON Schema，另有 lux-plugin 命令行工具（validate、dev、conformance、schema）；plugin.hello / health / shutdown 真正接通，停用或重启前会先给插件 500ms 优雅退出，管理员还能在接口上探测插件健康状态；v2 通用插件支持事件订阅、Host API 权限、KV 存储与任务进度上报。",
        "✨ feat(plugins): 字幕插件接入条目页 — 字幕编辑器里可以直接用插件搜索候选、挑一条下载落盘；字幕插件结果也进了管理 API。",
        "✨ feat(web): 一轮界面改版 — 首页轮播按当前条目动态取色，搜索页固定顶部工作台，观看历史变成按天分组的海报墙；合集、人物详情、媒体库画廊与收藏页都重做，浏览页头部与筛选浮层精简，继续观看支持移除条目，合集卡片和条目统一跳合集详情页。",
      ] },
      { kind: "changed", items: [
        "💥 breaking(plugins): 插件不再收到 LUX_CONFIG_DIR 共享配置目录 — 需要读配置的插件统一只从 LUX_PLUGIN_CONFIG_PATH 拿自己的配置文件路径；仍依赖共享目录的老插件需要改造。",
        "⚡ perf(storage): 数据库压缩与索引瘦身（迁移 0258–0265） — person_credits 规范化与可续跑压缩、元数据完整性位图快照、NFO 缓存十六进制指纹、删掉 54MB 的回填索引、清理 phase 3 冗余索引、PostgreSQL fillfactor 与 1.7 倍压缩比、维护追赶轮与 64MiB 压缩下限。",
        "⚡ perf(danmaku,chapters): 跨库弹幕扫描限制并发并加失败退避；片头片尾并发提取并修正远程 ID 查找；扫描与存储侧降低 PostgreSQL 压力，避免 NFO 回填卡死。",
        "🔧 build(docker): 构建成功但 promote 被跳过时仍合并 manifest；test 的已校验 manifest 同步到 main 时 promote 为 latest。",
      ] },
      { kind: "fixed", items: [
        "🐛 fix(danmaku): 保留分集后缀前的空格，并对所有候选去重。",
        "🐛 fix(chapters): 插件返回 429 时熔断远程查找。",
        "🐛 fix(scanner): 删除媒体时清理 filesystem_entries 并恢复孤儿记录；合并剧集的连载分集路由回主层级。",
        "🐛 fix(merge): 非 cut 的版本标签不再阻止自动合并。",
        "🐛 fix(web): 全局合集从条目详情重定向到合集详情页，合集卡片链接修正。",
      ] },
    ],
  },
];
