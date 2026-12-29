import type { ChangelogRelease } from "../types";

export const changelogReleases10: ChangelogRelease[] = [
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
