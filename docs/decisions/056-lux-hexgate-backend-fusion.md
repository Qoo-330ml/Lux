# ADR-056：Lux × Hexgate 全链路深度融合与去重架构方案（v2 终稿）

## 状态

已采纳 / Accepted（按 Phase 1–5 全量实施）

## 背景与双视角深度审查发现

在 `hex` 分支的 M0–M5 里程碑中，Lux 与 Hexgate 已完成 14-crate 统一工作区、单容器无 FFmpeg 部署、统一 SPA 前端，以及 5 条浅层进程内桥接（`src/application/hexgate_bridges.rs`、`src/api/hexgate_mount.rs`）。

经过**后端审查 + 用户视角审查 + 开发者架构视角审查**三轮深度审计，确认当前融合存在一批线上级缺陷（P0）与结构性割裂：

### 一、线上级缺陷与阻断（P0 必须优先止血）

1. **`LuxScanBridge` 在全部 8 处通知调用点被静默跳过**：
   - `scheduler.rs`（1333/1350/5843/5852/14242）、`routes/files_storage.rs:3558`、`routes/organizer_sub.rs:1944/2715`、`routes/p115_strm.rs:4601`、`state.rs:2222` 全部把 `notify_emby_grouped` 包在 `if has_emby` 内、把 `notify_lux` 包在 `if cfg.lux.enabled` 内。嵌入模式默认无外部 Emby 且 `cfg.lux.enabled == false`，导致 `InProcessScanTrigger` 从未被调用；而一旦开启 `cfg.lux.enabled`，`notify_lux` 又调用 `trigger_full(None)`，单文件变更触发全库扫描。
2. **启动/关闭时序竞态与反转**：
   - `EmbeddedHexgateRuntime::start` 先启动 10 个后台调度循环（含启动即跑的 pipeline recovery 与 subscription sweep），再返回给 Lux 调用 `wire_hexgate_bridges`，导致早期任务错过桥接。
   - 关机时 Hexgate 被排在 Lux `scan_jobs` / `library_watch` 之后关闭，且 `signal_websocket_shutdown()` 在 `axum::serve` 排空前过早发 `shutdown_tx` 中断在途任务。
3. **302 播放上下文失明与可信代理语义分叉**：
   - `src/api/media/streaming.rs` 传入空的 `client_ip = ""`、`user_name = ""`、`emby_group_id = ""`，导致风控、设备槽位、按组选 115 账号、同播与过期拦截全部失效。
   - Hexgate `auth.rs` 的 `probe_local_network_topology` 存在阻塞读取且放行 `container_bridges` 子网，违背 Lux AGENTS.md「仅信显式 CIDR + 单容器默认网关，绝不信桥接子网」安全红线。
4. **`hexgate://` 默认化对三条链路的影响必须同步打通**：
   - **纯 Rust 容器探测**：`src/application/media_container_probe/mod.rs` 拒绝非 `http/https` 协议，需在 `StrmProbeService` 前经 Hexgate 进程内直链解析（不计播放、不占设备槽）获得 CDN URL + 请求头，并复用共享 `reqwest::Client`。
   - **Emby 第三方客户端**：`src/api/emby_catalog/item_dto.rs` 直接把 `hexgate://...` 放进 `MediaSourceInfo.Path` 且标记 `SupportsTranscoding: true`，需对 `hexgate://` 合成标准虚拟文件名路径（保留 4K/HDR/编码标签供 Infuse/VidHub 解析），并在无转码/STRM 场景返回 `SupportsTranscoding: false`。
   - **Lux Web 外部播放（Infuse/IINA/MPV/PotPlayer/VLC）**：`web/src/features/detail/external-player.ts` 对 `hexgate://` 发出无票据的 `/api/v1/items/{id}/stream`（外部播放器无浏览器 Cookie 直接 **401**），对旧 HTTP STRM 直接暴露内网 `IP:2083` 导致远程 HTTPS 用户无法播放。需新增短效签名外部播放 URL 接口并携带签名外挂字幕 URL。
5. **影子库残留读取 & 全表 JSON 扫描**：
   - Lux 自迁移 `0107` 起**已内置并由 SQLite/PG 触发器自动维护 `media_item_provider_ids` 索引表**（`idx_media_item_provider_ids_lookup`），但 `src/storage/hexgate_queries.rs` 仍全表扫描 `media_items.provider_ids_json`。
   - `crates/hexgate-subscription/src/engine.rs:1483`、`organizer_sub.rs:1343/8541/9194`、`emby_segments.rs:4612/4978` 仍在直接读取 `emby_shadow_episodes`；`LuxScanBridge::resolve_enabled_roots` 存在 N+1 查库。
6. **支付/企微回调 404 + 就绪自检死锁 + STRM 预检死锁**：
   - XorPay/EPay 回调与企微回调 URL 在嵌入模式缺失 `/api/hex` 前缀（全部 404）；`admin_pay_readiness` 在嵌入模式因隐藏的 `cfg.emby.url` 误判失败；支付/邀请落地页返回空 `emby_url`。
   - `check_strm_ready()` 在嵌入模式使用 `hexgate://` 时仍强制要求填写 `system.host`。
7. **Tokio Core Worker 阻塞与双层压缩/指标失明**：
   - `SystemTelemetrySampler::sample`（同步调用 `sysctl`/`vm_stat`/`ps`/`/proc`）与 `SchedulerBridge::list_jobs`（`block_in_place` + `block_on`）在 Tokio 核心线程阻塞。
   - `/api/hex/*` 叠加双层 `CompressionLayer` 破坏 ETag，且 `fallback_service(service_fn)` 丢失 `MatchedPath` 导致监控指标全部归入 `"unmatched"`。
8. **管理端用户组 / 会员有效期 / 积分 / 邀请码 UI 孤岛化**：
   - `EmbyHub` 隐藏 `users` 标签后，管理员在 Lux `/admin/users` 中完全找不到用户组（115 账号池与商品依赖）、会员有效期/积分/封禁与 Hexgate 自助邀请码管理。

---

## 核心架构决策

### 1. 数据单一真源（SSOT）与双库轻耦合

保留 `lux.db`（SQLite/PostgreSQL 双后端）与 `hexgate.db`（50+ 业务表），建立清晰 SSOT，**不再为 `media_item_provider_ids` 重复建表**（直接复用已有触发器维护的 `media_item_provider_ids`），仅新增一组双后端迁移为 `media_sources` 增加 `content_sha1` 列用于同片探测结果复用：

| 数据域 | 唯一真源（SSOT） | 另一侧消费方式 | 退役项 |
|---|---|---|---|
| 媒体目录、Provider ID 索引、季集、观看历史/进度 | **Lux DB**（复用 `media_item_provider_ids`） | `HostCatalogLookup` 进程内直查 | 退役 `emby_shadow_sync` 调度与 `emby_shadow_episodes` 全部嵌入态读取 |
| 主用户身份、会话、媒体库权限、并发访问规则 | **Lux DB** | `HostUserProvisioningBridge` 进程内直连 | 退役嵌入态 `EmbyHttpClient`（38 处调用）及独立 `/api/hex/login` 双轨密码登录 |
| 片头片尾章节（展示与多端下发） | **Lux `media_chapters`** | `HostSegmentsSyncCallback` 主动写回 + `Item.Chapters` 直出 | 消除仅靠 `/MediaSegments/{id}` 懒加载导致 Infuse/VidHub 无跳过按钮 |
| 115/VFS 缓存、PickCode、STRM 基线、HexPool | **Hexgate DB** | `StrmIngestHint` + `CloudSubtitleBridge` + 302 进程内直链 | 消除 STRM 期 115 字幕下载与 `hexgate://` 探测失败 |
| 订阅/洗版、整理记录、纠偏库、钱包/订单/用户组 | **Hexgate DB** | 进程内 Bridge 双向联动 | 消除独立 Emby 轮询与 404 回调 |
| 网络代理、可信代理 CIDR、对外域名、TMDB Key、IP 属地 | **Lux 设置 / 共享缓存** | `HostRuntimeConfigBridge` + `HostMetadataCacheBridge` + `HostIpLocationBridge` | 消除双份配置与重复 TMDB/IP 外部请求 |

### 2. 依赖反转与统一 Trait 契约

严格维持无环依赖方向 `luxd -> hexgate-server -> ... -> hexgate-core`：

- **通用宿主 Trait 与纯 DTO 统一定义在 `crates/hexgate-core/src/host_bridges.rs`**（零 `sqlx`/`axum`/`luxd` 依赖）：
  1. `HostCatalogLookup`（`find_movie_path`, `list_tv_episodes`, `count_owned_by_tmdb_ids`, `get_item_segment_metadata`, `find_next_episode_source`, `library_stats`, `watch_activity_by_tmdb_ids`, `find_item_status_by_tmdb`）
  2. `HostUserProvisioningBridge`（`list_libraries`, `list_users`, `get_user`, `find_user_by_name`, `create_user`, `rollback_provisioned_user`, `set_user_enabled`, `update_user_library_scope`, `update_user_access_limits`, `list_active_playback_sessions`, `stop_playback_session`, `get_user_avatar`, `get_item_poster`）
  3. `HostMetadataCacheBridge`（`get_json`, `set_json`, `tmdb_api_key`, `on_organizer_correction`）
  4. `HostSegmentsSyncCallback`（`on_segments_saved`）
  5. `HostRuntimeConfigBridge`（`public_base_url`, `proxy_url`, `trusted_proxy_cidrs`）
  6. `HostTelemetryBridge`（非阻塞系统遥测快照）
- **STRM 通知升级**：`crates/hexgate-strm/src/notifier.rs` 定义 `StrmIngestHint` 并扩展 `InProcessScanTrigger::trigger_with_hints`（带默认降级实现），新增 `has_in_process_trigger()` 与统一 `notify_embedded_or_external` 路由，修复全部 8 处静默跳过。
- **Lux 侧模块化落地**：将 `src/application/hexgate_bridges.rs` 拆分为 `src/application/hexgate_bridges/{mod,scan,catalog,metadata,playback,subtitles,segments,deletion,users,runtime}.rs`，全部 SQL 严格收口在 `src/storage/hexgate_queries.rs`，遵守 `check-arch-boundaries.py` 全部边界与无 panic 约束。

---

## 分阶段全量实施路线图

### Phase 1（P0）：止血修复、索引化查重、`hexgate://` 全链路打通与生命周期修正

1. **拆分 `src/application/hexgate_bridges/` 模块**，在 `crates/hexgate-core/src/host_bridges.rs` 定义核心 Trait 家族。
2. **修复启动/关闭时序竞态**：拆分 `EmbeddedHexgateRuntime::prepare` + `start_background_tasks`，确保 `wire_hexgate_bridges` 在调度器启动前完成；调整 `ShutdownSequence` 使 Hexgate 在 `scan_jobs` 之前排空，并拆分 SSE 停止信号与后台 worker 取消信号。
3. **修复 `LuxScanBridge` 8 处静默跳过与全库扫描风暴**：为 `MediaServerNotifier` 增加 `has_in_process_trigger()`，在 `hexgate-server` 中统一 `notify_media_servers` 入口，嵌入模式无条件走 `InProcessScanTrigger::trigger_with_hints`（绝不因 `cfg.lux.enabled` 触发 `trigger_full`）。
4. **修复 302 播放真实上下文 & 安全对齐**：
   - `src/api/media/streaming.rs`（`lux_stream`、`lux_download`、`emby_stream*`、`emby_download`）经由 Lux `access_ip` 解析真实客户端 IP，并透传真实 `user_id`、`username`、`is_admin` 与封禁状态。
   - `hexgate-server/src/redirect302.rs` 新增 `EmbeddedPlaybackContext`，嵌入模式直接采信 Lux 已验证的 `effective_ip`，不二次解析 raw XFF；在嵌入模式下禁用 `auth.rs` 的 `container_bridges` 子网放行。
5. **目录查重全面切到已有 `media_item_provider_ids` 索引表 + 消灭影子库残余读取**：
   - 重写 `src/storage/hexgate_queries.rs` 的 `find_active_movie_path_by_provider_ids`、`list_active_tv_episodes_by_tmdb` 走 `media_item_provider_ids` 索引（零全表 JSON 扫描），并新增单 SQL `list_enabled_library_roots`、`count_owned_by_tmdb_ids`、`library_stats`、`find_next_episode_source`。
   - `SubscriptionEngine::load_emby_owned_map` 在注入 `emby_lookup` 时短路跳过 `emby_shadow_episodes`；`organizer_sub.rs`、`emby_segments.rs` 嵌入模式改走 `HostCatalogLookup`；在 `scheduler.rs` 的 `list_jobs()` 与 `run_cron_scheduler_loop` 中完全禁用 `emby_shadow_sync`。
6. **`hexgate://` 默认协议 + 三端全打通**：
   - `crates/hexgate-strm/src/generator.rs`：`StrmRunOptions::embedded_protocol` 默认在嵌入且未显式覆盖 `redirect_host` 时生成 `hexgate://pickcode/...` 或 `hexgate://d/...`；`check_strm_ready()` 在嵌入模式豁免 `system.host` 必填。
   - **纯 Rust 探测兼容**：`redirect302.rs` 新增 `resolve_direct_url_for_probe`；`StrmProbeService` 对 `hexgate://` 进程内解析直链 + 请求头后交给 `media_container_probe`（并复用共享 `reqwest::Client`）。
   - **Emby 协议兼容**：`src/api/emby_catalog/item_dto.rs` 对 `hexgate://` 合成安全虚拟文件名路径（保留分辨率/HDR/编码标签）并在无转码/STRM 场景设 `SupportsTranscoding: false`。
   - **Web 外部播放签名直链**：新增 `POST /api/v1/items/{id}/external-play-url`（签发复用 Lux 签名票据的流地址 + 外挂字幕地址），改造 `web/src/features/detail/external-player.ts` 彻底消除 401 与内网 IP 泄漏。
7. **消除 Tokio 阻塞 & 中间件/回调 P0 修复**：
   - 去除 `build_embedded_api_router` 内层重复 `CompressionLayer`；`hexgate_mount.rs` 保留 `MatchedPath` 恢复监控指标与 ETag。
   - 修复 `SystemTelemetrySampler` 阻塞（接入 Lux `ResourceMetrics` 或 `spawn_blocking`）与 `SchedulerBridge::list_jobs` 去除 `block_in_place`。
   - 修复支付回调（XorPay/EPay）与企微回调在嵌入模式补齐 `/api/hex` 前缀、修复 `emby_monitor_status` 的 `emby_configured` 与海报路径。

### Phase 2（P0）：识别直通入库（`StrmIngestHint`）、`content_sha1` 探测复用与共享 TMDB 缓存

1. **双后端迁移（仅 1 对）**：新增 `migrations/0266_media_sources_content_sha1.sql` 与 `migrations-postgres/0270_media_sources_content_sha1.sql`（登记 `docs/migration-map.json`），为 `media_sources` 增加可空 `content_sha1 TEXT` 及索引 `idx_media_sources_content_sha1`。
2. **`StrmIngestHint` 直通扫描与刮削**：
   - `StrmGenerator` & `MediaPipelineJob` 汇总 `StrmGeneratedEntry` + `organizer_records` / `download_episode_plans` + 解析出的 release tags，经 `InProcessScanTrigger::trigger_with_hints` 推入 Lux `LuxScanBridge` 有界提示表（并支持按路径反查 Hexgate DB 兜底）。
   - Lux 扫描落库时直接回填 `size_bytes`、`content_sha1`、`container` 与基于文件名/115 元数据的零成本基础信息；若已有相同 `content_sha1` 且 `probe_status = READY` 的媒体源，直接克隆 `media_streams` 与 `duration_ticks` 并标为 `READY`（0 次探测）。
   - Lux 元数据刮削（`src/application/metadata/enricher/`）优先读取 `StrmIngestHint` 中的 `tmdb_id`/`imdb_id`/`season`/`episode`，命中时跳过 TMDB Search（Search 请求 = 0）。
3. **共享持久化 TMDB 缓存与统一 API Key**：
   - `hexgate-organizer/src/tmdb.rs` 接入 `HostMetadataCacheBridge`，读写 Lux `ProviderResponseCache`（磁盘持久化 + 统一退避）并在 `organizer.tmdb_api_key` 为空时自动读取 Lux `org.lux.tmdb` 插件 Key。
4. **嵌入模式默认跳过 Hexgate 重复 NFO/海报下载**（`hexgate-organizer/src/metadata.rs`）。
5. **双向人工纠偏互通**：Lux `reidentify/service.rs` 人工重识别后写入 Hexgate `organizer_corrections` 并同步修正关联记录；Hexgate 人工纠偏完成后反推 Lux 按 ID 重识别。

### Phase 3（P1）：云端字幕按需直出 + 四大自动化闭环

1. **云端字幕按需直出**：`CloudSubtitleBridge` 查 `remote_file_cache` 同目录同前缀外挂字幕，透出至 Lux `PlaybackInfo` / Web 详情；首次请求按 `file_id`/`pick_code` 下载单文件到受控有界 LRU 缓存（≤ 32 MiB/文件），二次请求零 115 流量。
2. **详情页防抖预热 + 精准下一集 115 预热 + 早停 CDN 自愈**：
   - `PlaybackInfo` / 详情页读取触发防抖预热；
   - `src/api/playback/emby_sessions.rs` 与 `lux_web.rs` 完整转发 `PLAYING`/`PAUSED`/`STOPPED` 及播放时长/进度至 Hexgate：播到阈值或起播时用 Lux SQL 精确查下一集 `.strm` 预热 115 直链；早停（`< 15s`）自动触发 `self_heal` 刷新 CDN 缓存；
   - 302 遇到死 `pick_code` 时按 `remote_path` / `sha1` 尝试自愈回查 `remote_file_cache`。
3. **片头片尾双向闭环 + `Item.Chapters` 直出**：
   - Lux 剧集刮削获 `tmdb_id`/`imdb_id` 后自动向 `segment_backfill_queue` 入队；
   - `MediaSegmentsService` 嵌入模式通过 `HostCatalogLookup::get_item_segment_metadata` 取代 3 处 `EmbyHttpClient`，回填结果或按季手动标记通过 `HostSegmentsSyncCallback` 主动写回 Lux `media_chapters`；
   - Emby `ItemDetail` / `PlaybackInfo` 的 `Chapters` 同步兜底 Hexgate 缓存，确保 Infuse/VidHub 立即展示「跳过片头」。
4. **媒体删除双向闭环**：Lux `MediaDeleteService` / `LibraryDeletionService` 删除媒体源时经 `HostMediaDeletionBridge` 清理 Hexgate `path_pickcode` / `remote_file_cache` / `hexpool_published_files`，并按策略或单次开关进入 `pending_deletions` 延迟删云端队列。

### Phase 4（P1）：用户、权限、经济、风控、会话、IP 属地与配置合一

1. **全量接入 `HostUserProvisioningBridge`**：改造 `economy.rs`（10 处）、`payment.rs`（7 处）、`embymonitor.rs`（7 处）、`emby_segments.rs`（14 处）、`economy_pay.rs`（1 处），实现嵌入模式零外部 `EmbyHttpClient` 调用。
2. **支付就绪自检、邀请注册与过期拦截统一**：
   - `admin_pay_readiness` 嵌入模式通过 `HostUserProvisioningBridge` 自动通过；`emby_url` 返回 Lux 对外域名。
   - 嵌入模式 `emby_monitor_should_run` 不再要求 `cfg.emby.url`，直接读取 Lux 实时会话执行多 IP 并发检测与会话踢出。
   - 302 播放统一执行宽限期/过期拦截返回 `expired-notice.mp4`。
   - 嵌入模式默认收敛独立密码登录 `/api/hex/login` & `/api/hex/my/login`。
3. **单一配置真源 & IP 属地共享**：
   - Lux 代理、Trusted Proxies CIDR、Public URL、TMDB Key 变更通过 `HostRuntimeConfigBridge` 热同步到 Hexgate；
   - Lux `IpLocationService` 接入 Hexgate 持久化 SQLite `ip_location_cache` 兜底，免插件实现 7 天持久化 IP 属地解析。

### Phase 5（P2）：观看行为联动、通知/遥测收敛与前后端融合体验

1. **观看行为反哺订阅与 HexPool 校准**：订阅调度优先权结合 Lux `watch_state`（正在追更提权、冷门归档提示）；HexPool 发布同步补齐 Lux 已校准 `tmdb_id`/季集。
2. **统一通知出口与非阻塞遥测**：Lux 通知事件支持转发至 Hexgate 已配置的 TG/企微/Bark/Webhook 渠道（海报直读 Lux 本地缓存）；Hexgate 遥测直读 Lux `ResourceMetrics`。
3. **前端核心体验融合（消除割裂与孤岛）**：
   - 恢复**用户组、会员有效期/积分/封禁编辑、Hexgate 自助邀请码**至 Lux `/admin/users` 与用户详情页；
   - `StrmTask.tsx` 隐藏 `:2083`、展示与 Lux 媒体库根目录匹配状态及快捷绑定；`AdminLibrariesPage.tsx` 支持快捷选用 Hexgate STRM 目录；
   - `AdminDashboardPage.tsx` 新增「云盘与管线健康」卡片（115 Cookie 健康、活跃任务、待删队列、风险告警）；
   - `SearchPage.tsx` 空结果/次级入口一键跳转 `/admin/discover?q=...`；`MediaDetailPage.tsx` 展示订阅/追更状态与 115 刷新缓存操作；
   - `AccountPage.tsx` 与 `LuxShell.tsx` 展示会员到期/宽限期提醒条；`MediaDeleteDialog.tsx` 明确展示 STRM 本地/云端删除范围；
   - 隐藏嵌入模式失效的 Emby 反代表单（2077–2082 附加实例、反代客户端规则、重复代理/Trusted Proxies 说明）。

---

## 质量门禁与验证标准

- 每阶段迭代均在 `source scripts/lux-env.sh` 下运行对应单测、集成测试与架构检查（`check-arch-boundaries.py`、`check-migration-parity.py`、`check-backend-branches.py`）。
- 全部实现完成后执行完整 `./scripts/check-all.sh`（覆盖 workspace build/test/fmt/clippy、API 类型同步、迁移一致性、架构边界、Web test & build），并记录 `uname -m` 平台实测结果。
