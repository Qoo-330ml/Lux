import type { ChangelogRelease } from "../types";

export const changelogReleases10: ChangelogRelease[] = [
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
