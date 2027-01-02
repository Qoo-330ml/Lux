# ADR-061：元数据写入位置策略与独立元数据目录

- 状态：已接受
- 日期：2027-01-02
- 关联：修订并扩展 ADR-014（统一元数据资源目录），继续遵守 ADR-005（本地 NFO/图片优先原则）

## 背景

ADR-014 建立了 `<config_dir>/metadata` 目录用于统一存放人物与 Lux 管理的元数据资源，但既有实现存在两项限制：

1. 既有策略开关 `images.writeToMetadata` 的语义为“先写媒体目录旁车，再额外镜像到 `metadata/library/<shard>/<item_id>/`”。对于 `rclone mount`、WebDAV/Alist、只读 NFS 等以 `:ro` 挂载的网盘媒体库，NFO 写回、在线/上传图片写入和 FFmpeg 本地截图都会因媒体目录只读而失败，进而阻断自动/手动刮削和元数据编辑。
2. 元数据目录路径固定为 `<LUX_CONFIG_DIR>/metadata`，无法单独指向独立存储卷（例如将配置与 SQLite 放在小容量 SSD，而将体量较大的图片/元数据挂到大容量磁盘）。

## 决定

### 1. 独立元数据根目录（`LUX_METADATA_DIR`）

- 新增可选环境变量 `LUX_METADATA_DIR`。未设置或为空白时，默认解析为 `<LUX_CONFIG_DIR>/metadata`，与现有部署完全兼容。
- 服务启动时在 `ensure_runtime_directories` 中校验该目录非符号链接并自动创建。
- `LUX_METADATA_DIR` 仅承载持久化业务元数据资源（`library/`、`people/`、`collections/`、`genres/`、`studios/`、`tags/`）；数据库、日志、插件配置/密钥、用户头像及可重建派生缓存（`image-cache/`、`library-covers/`）仍保留在 `LUX_CONFIG_DIR`。
- 路径解析工具与各业务服务（`NfoWriteService`、`MetadataWriteService`、`ImageWriteService`、`ImageService`、`LibraryCoverService`、`ThumbnailService`、`PeopleService`、`MetadataObjectStore`、`MetadataSelectionService`）均显式接受解析后的 `metadata_root`，避免与 `config_dir` 隐式耦合。
- `item_images.local_path` 在 Phase 1 维持既有 schema（零数据库迁移），图片读写边界统一以当前配置的 `metadata_root` 校验。

### 2. 全局默认 + 按媒体库覆盖的元数据写入位置策略（`metadataWriteTarget`）

- 复用现有全局 `media_strategy` JSON 与单库 `libraries.media_strategy_json`（零数据库迁移），在 `MediaStrategySettings` 新增 `metadataWriteTarget` 枚举：
  - `MEDIA_DIR`（默认）：仅写入媒体目录旁车，与现网默认行为一致。
  - `MEDIA_DIR_AND_METADATA`：写入媒体目录旁车并镜像到元数据目录，等价于旧 `images.writeToMetadata: true`。
  - `METADATA_ONLY`：仅写入 `<metadata_root>/library/<shard>/<item_id>/`，绝不向媒体目录写入任何文件，面向网盘/只读挂载与 `.strm` 场景。
- 向后兼容规则：
  - 反序列化时若包含 `metadataWriteTarget` 则以其为准；
  - 若缺省该字段且 `images.writeToMetadata == true`，按 `MEDIA_DIR_AND_METADATA` 解析；
  - 否则按 `MEDIA_DIR` 解析。
  - 保存时同步维护 `images.writeToMetadata = (metadataWriteTarget == MEDIA_DIR_AND_METADATA)`，兼容旧读路径。
- 策略解析延续单查询 JOIN 预算（`query_count == 1`），媒体库级配置优先于全局配置。

### 3. `METADATA_ONLY` 模式下的读写合同

- **NFO（刮削、手动编辑、探测写回、评分同步）**：
  - 直接原子写入 `<metadata_root>/library/<shard>/<item_id>/` 下的规范文件名（`movie.nfo`、`tvshow.nfo`、`season.nfo`、`episode.nfo`、`video.nfo`），不触碰媒体目录。
  - 写入时优先以 metadata 目录已有 NFO 为重写基底；若不存在，允许只读读取媒体目录已有 NFO 作为初始基底，并将合并结果写入 metadata 目录（不修改媒体目录原文件）。
  - 定时评分同步（`ratings_sync`）在 `METADATA_ONLY` 下检查并更新 metadata 目录 NFO。
  - 扫描器（Scanner）仍只扫描媒体目录，不扫描 `metadata/`；当媒体目录无本地 NFO 时，重扫不得覆盖已确认的数据库元数据。
- **图片（在线下载、手动上传、读取、删除）**：
  - `METADATA_ONLY` 下直接写入 `<metadata_root>/library/<shard>/<item_id>/` 并将该路径登记至 `item_images.local_path`，跳过媒体目录写入。
  - 已有本地图片检测仍遵守本地优先原则（媒体目录中自带的只读海报等继续复用，不重复下载）。
  - 读图服务与封面服务统一放行 `metadata_root`；删除托管在 `metadata_root` 中的图片直接删除该文件与数据库记录。
- **FFmpeg 本地截图**：
  - `METADATA_ONLY` 下仍只读读取视频源，但临时文件与最终成品均落在 `<metadata_root>/library/<shard>/<item_id>/` 中并原子重命名，不写入媒体目录或系统临时目录。
- **弹幕 XML 与外挂字幕（Phase 2）**：
  - 弹幕与插件外挂字幕当前以相对媒体根路径存储，保留在 Phase 2 统一扩展其存储与播放读取契约，不阻塞 Phase 1 交付。

## 后果

- `:ro` 挂载的网盘媒体库可端到端完成扫描、自动/手动刮削、海报与背景图下载、手动编辑、FFmpeg 本地截图和定时评分同步，且零写入媒体目录。
- 用户可将 `/metadata` 独立挂载至大容量存储卷，同时保持 `/config` 精简。
- 选择 `METADATA_ONLY` 时元数据仅保存在数据目录（按 Lux 内部条目 ID 组织），备份与迁移需同时包含配置目录与元数据目录；Web 管理界面须给出明确提示。
