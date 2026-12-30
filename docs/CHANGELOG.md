# Lux 更新日志

Lux 的版本变更记录，按版本倒序排列；`0.0.1~1.0.0` 汇总了迈入 `1.0.0` 正式版之前的全部演进历程，后续版本从 `1.0.0` 之后独立记录。

> 格式：本日志按 git-cz（Conventional Commits）的类型分组，每个条目就是一行 `type(scope): 摘要`；
> 类型包括 `feat`（新功能）、`fix`（修复）、`perf`（性能）、`refactor`（重构）、`docs`（文档）、`build`（构建）、`test`（测试）、`chore`（杂项），`💥 BREAKING CHANGES` 表示破坏性变更。
> 发版时两处都要改：本文档，以及应用内「设置 → 更新日志」页面使用的内置列表：新版本条目追加到 `web/src/features/admin/changelog/releases/` 下对应大版本的文件（如 `v1-0.ts`）；新大版本需新增文件，并在 `releases/index.ts` 中按倒序插入（该页面不读取本文件）。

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
