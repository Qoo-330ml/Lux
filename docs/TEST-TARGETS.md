# 测试 target 分组与窄测试指南

`tests/` 下的集成测试按领域合并为 12 个分组 binary，另有 8 个因进程级共享状态或外部依赖保持独立的
binary（共 20 个集成测试 target），避免每个测试文件单独链接一次 `luxd` 导致 `target/` 体积膨胀。

> 本文档**不维护易腐烂的精确用例计数**，也不按任务号追加流水账。实时模块列表与用例数以代码和
> `cargo test --locked --test <group> -- --list` 为准；日常改动只在**新增集成测试模块或独立
> binary** 时更新下表。

## 1. 常用窄测试命令

运行前先在同一 shell 中加载外置盘环境：`source scripts/lux-env.sh`。

```bash
# 1) 集成测试：按分组 + 模块前缀收窄（模块路径前缀匹配，不会误带前缀相同的其他模块）
cargo test --locked --test scanner scanning_jobs::
cargo test --locked --test scanner scanning_jobs::incremental_resume

# 2) 跑整个领域分组或查看该分组实时用例列表
cargo test --locked --test scanner
cargo test --locked --test scanner -- --list

# 3) 仅改 src/ 库内逻辑时的单元测试
cargo test --locked --lib <module-or-filter>

# 4) Workspace 插件子 crate 测试（不包含在无 --workspace 的默认 cargo test 中）
cargo test --locked -p lux-plugin-protocol -p lux-plugin-cli --all-targets

# 5) Web 定向单测与全量单测
pnpm --dir web exec vitest run <test-file>
pnpm --dir web test
```

## 2. 12 个领域分组总览

`<group>` 对应 `tests/<group>/main.rs`（Cargo 自动发现，无需在 `Cargo.toml` 声明 `[[test]]`）。

| Target | 领域覆盖 | 模块清单权威位置 |
|---|---|---|
| `--test admin` | 管理后台、API Key/客户端令牌、日志导出、WebSocket 实时通道、可观测性与运维事件 | `tests/admin/main.rs` |
| `--test api_web` | HTTP 契约（错误/限流/压缩/健康/远程策略/ACL）、Web 会话、Web 播放与静态资源、Webhook | `tests/api_web/main.rs` |
| `--test auth_users` | 认证、初始化引导、会话、登录背景、用户与设置、续播收藏、偏好迁移 | `tests/auth_users/main.rs` |
| `--test emby` | Emby 兼容层（认证、系统信息、增量刷新、发现、多段播放、检索、下载、WebSocket、查询参数大小写、季作用域、管理任务/识别/条目更新/图片端点） | `tests/emby/main.rs` |
| `--test scanner` | 媒体库扫描、增量/混合/剧集扫描、计划任务、作业事件与关停 | `tests/scanner/main.rs` |
| `--test library` | 媒体库生命周期、合并/拆分、合集、目录、系列、相似条目与标签 API | `tests/library/main.rs` |
| `--test metadata` | 元数据抓取与选择、NFO 回写、扫描后剧集元数据、人物、字幕 | `tests/metadata/main.rs` |
| `--test images` | 图片变体、解析缓存、写回、缩略图与图片 API | `tests/images/main.rs` |
| `--test playback` | 播放、播放令牌/历史/续播、观看状态归档、章节与片头片尾检测 | `tests/playback/main.rs` |
| `--test storage` | SQLite/PostgreSQL 存储配置、迁移升级、索引审计、WAL、数据库维护与启动守卫 | `tests/storage/main.rs` |
| `--test plugins` | 插件协议与运行时、插件平台 v2、弹幕、评分同步、IP 属地、媒体信息插件配置 | `tests/plugins/main.rs` |
| `--test strm` | STRM 目标解析/允许根/探测/播放与 ffprobe | `tests/strm/main.rs` |

## 3. 8 个保持独立的集成测试 binary

以下顶层 `tests/<name>.rs` 因进程级共享状态、时序敏感性或外部服务依赖必须独占进程，禁止并入分组：

| Target | 必须独立的原因 |
|---|---|
| `--test background_work_budget` | 修改进程级环境变量（`env::set_var` / `remove_var`），同进程并行会污染其他用例。 |
| `--test filmly_image_diag` | 依赖启动期读取进程级 `LUX_FILMLY_IMAGE_MODE` 开启 Filmly 兼容模式。 |
| `--test image_variants_perf` | 依赖 `LUX_PERF_IMAGE_DIR` 外部图片素材目录的性能测试。 |
| `--test performance` | 安装全局 tracing subscriber 并读取 `LUX_PERF_*`，同时是 `scripts/run-performance.sh` 入口。 |
| `--test postgres_database` | 依赖本机/CI PostgreSQL 实例，用例默认 `#[ignore]`（`-- --ignored --test-threads=1`）。 |
| `--test reidentify` | 调用 `AppState::shutdown_background_workers()`，会永久关闭进程级 `GLOBAL_PROBE_RUNTIME` 准入闸门。 |
| `--test scanned_metadata` | 对本地元数据队列轮询窗口敏感，高并发并入 `metadata` 分组时易出现调度抖动。 |
| `--test shutdown` | 走 `shutdown_background_workers_checked()`，同样会永久关闭进程级探测准入闸门。 |

> 补充：代码内另有若干 `OnceLock`/`static`（如 `MAINTENANCE_RUNNING`、`REMOVED_ITEM_PURGE_RUNNING`、
> `METADATA_GLOBAL_PERMITS`、`GLOBAL_FFMPEG_PERMITS`、`LOCAL_IMAGE_READ_PERMITS` 等），它们只会让同
> 进程并发用例排队而不会永久关闭，可安全留在分组内；`tests/storage/database_maintenance.rs` 通过
> `tokio::sync::Mutex` 自串行，每个用例使用独立临时目录数据库。

## 4. Workspace 子 crate 测试

根 `Cargo.toml` 定义了 `[workspace]`，但未设 `default-members`，因此不带 `--workspace` 的
`cargo test --locked --all-targets` 仅测试根包 `luxd`。改动插件协议或插件 CLI 时，务必跑对应子包或
`--workspace`：

| Crate | 职责 | 窄测试命令 |
|---|---|---|
| `crates/lux-plugin-protocol` | 插件 manifest、RPC 线协议、Cron 与 JSON Schema 契约 | `cargo test --locked -p lux-plugin-protocol --all-targets` |
| `crates/lux-plugin-cli` | 开发者 CLI（脚手架、校验、Schema 导出、模拟宿主调测） | `cargo test --locked -p lux-plugin-cli --all-targets` |

## 5. 模块 → 分组速查表

旧单文件命令 `cargo test --locked --test <module>` 统一对应 `cargo test --locked --test <group> <module>::`。

| 分组 target | 下属测试模块（不含 `common` / `test_http` / `realtime` 辅助模块） |
|---|---|
| `admin` | `admin_api_key`, `admin_client_token`, `admin_dashboard`, `admin_database_diagnostics`, `admin_health`, `admin_jobs`, `admin_library_audit`, `admin_mail_settings`, `admin_performance_metrics`, `admin_settings`, `admin_user_invitations`, `log_export`, `lux_websocket`, `observability`, `realtime_contract`, `removed_event_streams`, `user_event_scoping`, `user_query_events` |
| `api_web` | `acl`, `api_error_contract`, `domain`, `health`, `rate_limit`, `ready_version`, `remote`, `response_compression`, `web_auth`, `web_playback`, `web_static`, `webhooks`, `webhooks_api` |
| `auth_users` | `account_preferences_migration`, `auth`, `login_background`, `lux_api_auth`, `resume_favorites`, `sessions`, `setup`, `user_settings`, `users` |
| `emby` | `discovery`, `download_api`, `emby_admin_item_update`, `emby_admin_media`, `emby_admin_tasks`, `emby_auth`, `emby_counts`, `emby_empty_numeric_params`, `emby_facets`, `emby_filter_metadata`, `emby_global_collection_playback`, `emby_incremental_refresh`, `emby_item_filters`, `emby_multi_part_playback`, `emby_scoped_search_ancestors_vf`, `emby_season_scope`, `emby_series_season_strm_paths`, `emby_similar`, `emby_system`, `emby_websocket`, `mixed_library_api`, `query_case`, `search` |
| `scanner` | `job_events_api`, `mixed_scanner`, `scanner`, `scanning_jobs`, `scheduled_tasks`, `series_scanner`, `shutdown_jobs` |
| `library` | `catalog`, `cd_movie_versions`, `collections`, `item_merge`, `item_unmerge`, `libraries_api`, `library`, `library_cover_generation`, `library_deletion`, `library_order`, `media_deletion`, `series_api`, `similar_api`, `tags_api` |
| `metadata` | `identification`, `media_matching`, `metadata`, `metadata_api`, `metadata_cancel`, `metadata_objects`, `metadata_paths`, `metadata_selection`, `nfo_writer`, `people_api`, `scanned_series_metadata`, `scraper`, `series_metadata`, `subtitles` |
| `images` | `image_api`, `image_resolve_cache`, `image_variants`, `image_writer`, `images`, `thumbnails` |
| `playback` | `chapter_detection`, `chapter_detection_api`, `chapters`, `playback`, `playback_history_archive`, `playback_strm_probe`, `playback_token`, `playback_webhooks`, `watch`, `watch_state_archive` |
| `storage` | `database_config`, `database_maintenance`, `database_setup_api`, `database_startup_guard`, `index_audit`, `log_migration`, `schema_upgrade`, `sqlite_wal`, `storage` |
| `plugins` | `danmaku`, `danmaku_api`, `danmaku_config`, `danmaku_config_api`, `danmaku_manual_api`, `ip_location_plugins`, `media_info_config`, `media_info_config_api`, `payment_economy_lifecycle`, `platform_v2`, `plugin_protocol`, `plugin_runtime`, `plugins`, `ratings_sync` |
| `strm` | `probe`, `strm`, `strm_allowed_roots`, `strm_playback`, `strm_probe`, `strm_probe_api`, `strm_resolver`, `strm_resolver_playback`, `strm_target` |

> 注：`tests/playback/playback.rs` 仍通过 `#[path = "playback_strm_probe.rs"]` 复用了
> `playback_strm_probe.rs`，与分组前的历史行为保持一致。

## 6. 新增测试放置规则

1. **默认放入现有分组**：新建 `tests/<group>/<module>.rs`，在 `tests/<group>/main.rs` 追加
   `mod <module>;`，并在本文第 5 节补上模块名。
2. **仅在满足隔离条件时新建顶层 `tests/<file>.rs`**：修改进程级环境变量、安装全局 subscriber、关闭
   全局闸门（如 `shutdown_background_workers()`），或依赖外部服务/素材目录（PostgreSQL、性能素材），
   同时登记到本文第 3 节。

## 7. 合并收益历史快照（供架构参考，非实时数据）

以下为当初将 127 个单文件 target 合并为分组结构时的 Apple Silicon `arm64` 实测快照（dev/test
profile：`debug = "line-tables-only"`、`incremental = false`）：

| 指标 | 合并前 | 合并后 | 变化 |
|---|---|---|---|
| 集成测试 target 数 | 127 | 19（后增 `filmly_image_diag` 至 20） | -108 |
| `target/debug/deps` 测试二进制体积 | 16.18 GiB | 3.23 GiB | -80% |
| `target/` 总体积 | 20.3 GiB | 8.3 GiB | -12.0 GiB |
| 全量编译+链接 CPU 时间（`--no-run`） | 761 s | 540 s | -29% |
| 全量 `--all-targets --no-fail-fast` 墙钟 | 4201 s | 1899 s | -55% |

> 说明：本机开启 VideoToolbox 时，`admin_settings::transcoding_settings_are_admin_only_validated_and_persisted`
> 曾因环境假定无硬件编码而失败；`web_static::*` 依赖先执行 `pnpm --dir web build` 生成 `web/dist`。
