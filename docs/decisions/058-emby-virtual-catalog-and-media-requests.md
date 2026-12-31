# ADR-058：Emby 兼容层虚拟未入库目录与「点收藏求片/订阅」闭环

- 状态：已采纳（按 Phase 1–3 分阶段实施）
- 日期：2026-12-31

## 背景

连接 Lux 服务端 Emby 兼容层的第三方播放器（如 Yamby、Hills、SenPlayer、Fileball、爆米花、Infuse 直连模式等）在搜索时只能看到本地已入库条目。用户希望在播放器搜索中直接搜到尚未入库的资源（例如《庆余年》），像已入库条目一样浏览海报、简介、评分、演职员和季集详情，并通过播放器内置的「点 ❤️ 收藏」动作直接触发后台订阅或提交求片审核，待资源整理入库后自动切换为真实可播条目。

## 决定

1. **独立兼容层边界（遵守 ADR-003）与默认关闭开关**
   - 虚拟未入库目录默认关闭（`virtual_catalog.enabled = false`），关闭时对既有 Emby 接口与自动化测试契约零行为变化。
   - 仅在带非空 `SearchTerm`（长度 ≥ 2）的搜索接口（`/Users/{uid}/Items`、`/Items`、`/Search/Hints`）按策略附加未入库候选；绝不混入媒体库列表、最新入库、继续观看、下一集等普通浏览端点。
   - 外部 TMDB 搜索强约束超时（默认 1500ms）与内存/共享缓存，超时或上游故障时静默降级仅返回本地库结果。

2. **零落库的纯十进制 `u128` 虚拟 ID**
   - 虚拟条目不写入 Lux 媒体库表，不伪造本地文件。
   - 使用私有保留前缀 `0x4C55_5856_0001`（`"LUXV"` + v1）加固定 version nibble `0xF`（与 RFC 4122 UUIDv4/v7 数学互斥），低位打包 `(kind, provider, provider_id, season, episode)`，对外仍序列化为纯十进制 `u128` 字符串，兼容仅接受数字 ID 的 Emby 客户端与 302 代理。

3. **存储与进程内融合（遵守 ADR-056）**
   - 求片主单（`media_requests`）、用户请求/投票明细（`media_request_votes`）与用户组策略（`media_request_group_policies`）全部存储在 `hexgate.db`，与 `subscriptions`、`emby_user_groups`、`emby_user_accounts.granules`、`wallet_transactions` 以及既有预留列 `media_pipeline_jobs.media_request_id` 同库同事务，无需改动 Lux SQLite/PostgreSQL 双后端迁移。
   - 业务逻辑收口于 `src/application/virtual_catalog/`，Emby 路由层仅做鉴权、虚拟 ID 分流与 DTO 序列化，零 `sqlx`。
   - 图片代理复用 `DiscoverImageProxy`，TMDB 查询复用 `hexgate-organizer::tmdb`，通知复用 `LuxNotificationBridge`（`WebhookService`），已入库去重查询 Lux 已有 `media_item_provider_ids` 索引表。

4. **收藏（❤️）触发订阅/求片与安全兜底**
   - 管理员及 `auto_approve` 用户组点收藏直接进程内创建/合并 Hexgate 订阅并触发搜源；`request_review` 组写入待审核求片单（按 `(kind, tmdb_id)` 聚合人数并校验待审上限/日限/周限与可选积分扣减），管理员审批通过后转正订阅，拒绝或用户撤回时原路退还积分。
   - 取消收藏绝不删除已生效订阅或已下载文件，仅撤回未审批求片或解除个人关注。
   - 虚拟 ID 对 `/PlaybackInfo` 返回空 `MediaSources: []`（绝不触发 `ffprobe` 或 STRM 探测）；对 `Delete`、`Refresh`、`PlayedItems`、`Download` 等写/管理端点安全拦截。
   - 作品入库后通过实时回调 + 定期对账自动将求片单标为 `fulfilled`，可选自动将请求人收藏迁移至新入库的真实条目，并发送入库通知。

## 后果

- 第三方播放器无需插件或改包即可完成「搜未入库 → 看详情 → 点 ❤️ 求片/订阅 → 收藏夹看进度 → 入库自动可播」完整闭环。
- 不同第三方播放器对无 `MediaSources` 电影条目的 `LocationType` 渲染存在差异，服务端提供 `virtual` / `filesystem_empty` 可选模式，真机实测结果持续记录于 `docs/COMPATIBILITY.md`。
