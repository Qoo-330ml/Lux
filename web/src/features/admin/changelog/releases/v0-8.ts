import type { ChangelogRelease } from "../types";

export const changelogReleases08: ChangelogRelease[] = [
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
