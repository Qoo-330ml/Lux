import type { ChangelogRelease } from "../types";

export const changelogReleases10: ChangelogRelease[] = [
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
