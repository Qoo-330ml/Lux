<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-white.svg">
    <img src="assets/logo-black.svg" alt="Lux 标志" width="132">
  </picture>
  <h1>Lux</h1>
  <p>面向 NAS 的轻量、高性能个人媒体服务端 —— Rust 核心服务 + 同源 Web 客户端 + Emby 兼容层</p>
  <p>
    <a href="https://github.com/Qoo-330ml/Lux/stargazers"><img src="https://img.shields.io/github/stars/Qoo-330ml/Lux?style=flat-square" alt="GitHub Stars"></a>
    <a href="https://hub.docker.com/r/pdzhou/lux"><img src="https://img.shields.io/docker/pulls/pdzhou/lux?style=flat-square" alt="Docker Pulls"></a>
    <a href="docs/CHANGELOG.md"><img src="https://img.shields.io/badge/changelog-docs-blue?style=flat-square" alt="Changelog"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-LUX--NCSAL%201.0-orange?style=flat-square" alt="License: LUX-NCSAL 1.0"></a>
  </p>
  <p>Telegram 群组：<a href="https://t.me/lux_prism">@lux_prism</a></p>
</div>

---

> **授权说明**
>
> 本项目采用 **[`LUX-NCSAL 1.0`](LICENSE)（源码可见、非商业授权）**，不是 Open Source Initiative（OSI）认可的开源许可证。
> 允许用于源码审查、安全审计、教育、测试及其他非商业用途。任何使用本项目代码的项目，都必须公开完整源码并按本项目许可证发布其自有代码，不得通过拆分仓库、拆分进程或增加包装层规避该义务。
> 本项目及使用本项目代码的项目均不得用于商业行为；即使公开完整源码也不因此获得商业使用权，商业使用须另行取得版权所有者书面许可。完整条款见 [`LICENSE`](LICENSE)。

## 为什么做 Lux

Lux 是面向 NAS 的个人媒体服务端：后端用 **Rust** 提供高效、可诊断的媒体索引、元数据治理与播放服务，前端用 **React + TypeScript** 提供同源 Web 客户端，并通过独立的 **Emby 兼容层**连接 VidHub、SenPlayer、Infuse、Yamby、Hills、网易爆米花等第三方客户端。

Lux 的出现是为了解决 Emby 在面对大库时内存占用过大、页面加载慢等痛点。虽然 Emby 的第三方客户端生态很成熟，大量优秀播放器弥补了一部分体验，但治标不治本——作为媒体库管理者，打开 Emby 网页管理媒体库依然非常痛苦。Lux 兼顾了**轻量流畅的本地管理体验**与**主流 Emby 第三方客户端兼容**，在大媒体库下也能保持低内存占用与顺畅响应。

> **产品边界声明**
>
> Lux 不是 MovieClaw 也不是 MoviePilot，不提供自动订阅、追新下载等功能。Lux 是一个纯粹的本地个人媒体管理器，专注解决大库管理与播放痛点；欢迎提建议，但请不要与不同定位的工具直接比较。

## 核心特性

### 媒体库与元数据治理
- **多类型媒体库**：支持**电影、电视剧、混合、家庭视频**四类媒体库，单库可绑定多个根路径，并可混合包含本地媒体与 `.strm` 文件。
- **实时增量扫描与可控后台任务**：支持文件系统实时监听（可按库开关），只对受影响目录做局部增量扫描；全量校验、元数据匹配等后台任务均支持暂停、恢复、取消、重试与计划调度。
- **本地 NFO 与图片优先**：优先保留并读取媒体目录已有 NFO、海报、背景图与演职员信息，支持字段锁定、重新匹配、原子写回媒体目录（可选镜像至 `/config/metadata/library`）。
- **精细图像与自动封面**：支持「媒体层级 × 图片类型」的细粒度图像策略；无自定义封面的媒体库可自动基于库内海报拼贴生成封面（内置得意黑字体，也支持自定义上传）。
- **多版本与整理工作流**：支持 1080p/4K/Remux 等多版本聚合与手动合并、合集（Collections）、人物/演员详情页与头像补齐、低置信度「待确认」筛选与批量确认、标签与相似推荐、智能冷却的首页推荐轮播。

### 播放、按需转码与弹幕
- **直放优先的 0–4 档播放**：本地媒体优先原样直放与单区间 Range 传输；浏览器无法原生播放时，Web 端先尝试客户端 HEVC/MKV MSE 降级，仍不支持时按 **Remux → 音频转码 → GPU 硬件转码（VAAPI / QSV / NVENC）→ 软件转码** 逐档升级为会话级 HLS，并受管理员并发与临时目录配额限制。
- **自研 Web 播放器（LuxPlayer）**：支持多版本与音轨切换、内嵌与外挂字幕（srt/ass/ssa/vtt/sub/sup 等）及时间偏移调节、片头/片尾章节跳过、自动连播下一集与播放状态面板。追求最佳解码体验仍推荐配合 VidHub、SenPlayer、Infuse 等原生客户端。
- **`.strm` 严守直连边界**：支持 HTTP(S)、本地路径、SMB/FTP（通过协议解析插件），播放路径永远只直连/重定向，不转码、不代理媒体字节；支持同名 `-mediainfo.json` 旁车及可控的后台探测。
- **弹幕完整链路**：支持通过弹幕插件自动或手动匹配并原子写回同目录 `.xml` 旁车，同时提供 Lux Web 端本地 XML 渲染与第三方客户端弹幕扩展接口。

### 独立进程插件生态
- 内置**插件商店**与受控的独立进程插件运行时（权限隔离、按平台分发），已支持 **9 类插件能力**：
  - **元数据刮削器**：支持按库编排多个刮削器并指定 `主（PRIMARY）/ 备用（BACKUP）/ 补充（SUPPLEMENT）/ 补充兼备用（BOTH）` 角色（如 TMDb 等）。
  - **评分同步**：支持只读评分同步插件（如 Trakt）定时更新评分并可选写回 NFO。
  - **弹幕匹配**：对接 Dandanplay 兼容接口或 `danmu_api`，支持自动计划匹配与单条目手动搜索。
  - **片头/片尾章节检测**：为剧集提供跳过片头/片尾标记。
  - **STRM 媒体探测与协议解析**：后台探测 `.strm` 媒体轨信息或解析 SMB/FTP 目标。
  - **Emby 数据迁移**：从现有 Emby 实例迁移用户、观看进度与收藏状态。
  - **通知与 Webhook**：支持自定义通知模板、Webhook 及外部通知渠道插件。
  - **实用扩展**：IP 归属地查询、登录页背景定制以及插件扩展 Emby 路由。
- 插件开发文档见 [`docs/PLUGIN-SDK.md`](docs/PLUGIN-SDK.md) 与 [`docs/PLUGIN-DEVELOPER-GUIDE.md`](docs/PLUGIN-DEVELOPER-GUIDE.md)。

### Emby 兼容与多客户端协同
- 独立 Emby 兼容层，同时支持根路径与 `/emby` 前缀，兼容 `Authorization`、`X-Emby-Token`、`api_key` 三种鉴权方式。
- 内置 **UDP `7359` 局域网自动发现**与 `/embywebsocket` 实时状态推送。
- 除浏览、搜索、筛选、播放、进度、收藏、字幕与弹幕外，还覆盖管理员常用的扫描刷新、远程识别、远程图片、元数据编辑/删除、合集与用户管理等 **70+ 接口**。

### 多用户、安全与运维
- **完善的用户体系**：支持用户管理、媒体库 ACL、下载权限、邀请码与自助注册审批、家长控制与内容分级限制（MPA / TVPG / BBFC）。
- **访问安全**：基于可信代理链解析的 `can_remote_access` 远程访问控制、IP/CIDR 黑名单与访问规则、跨入口统一登录限流、共享 API Key 与敏感日志脱敏。
- **可诊断运维**：WebSocket 实时推送（`/api/v1/ws`）、控制台实时正在播放与活动流、计划任务工作台、审计事件、结构化日志与数据库诊断面板。
- **单进程 + 双数据库支持**：单 Rust 进程部署，默认使用 `/config/lux.db`（SQLite），首次初始化时也可选用外部 PostgreSQL；内建内存与后台 CPU 预算自动降级机制，保护前台交互与播放延迟。

## Lux 客户端

Lux 现在有了 iPhone、iPad 与 Android 原生客户端，两端功能对齐，与服务端独立发布（客户端为闭源应用，不适用本仓库的源码授权）。

| 平台 | 系统要求 | 获取方式 |
|---|---|---|
| iPhone / iPad | iOS / iPadOS 17+ | TestFlight 测试分发，测试资格请到 Telegram 群 [@lux_prism](https://t.me/lux_prism) 获取 |
| Android 手机 / 平板 | Android 8.0+（arm64 / armv7） | [GitHub Release · android-mobile](https://github.com/Qoo-330ml/Lux/releases/tag/android-mobile)，安装后可应用内升级（内置国内加速镜像） |

- **双播放引擎**：iOS 为 AVPlayer + MPV，Android 为 ExoPlayer + MPV，自动选择；支持 4K HEVC、HDR10 / 杜比视界与 DTS / EAC3。
- **字幕、音轨与弹幕**：ASS/SSA 特效字幕、PGS 等图形字幕原位渲染，字幕延迟与样式可调，按剧集记住音轨与字幕语言。
- **智能跳过**：片头片尾跳过；端侧 OCR 识别片源内嵌广告并提示或自动跳过，画面不离开设备。
- **播放手势**：长按倍速并横滑调至最高 5×、亮度音量手势、画中画、AirPlay、睡眠定时与硬件键盘快捷键。
- **离线下载**：批量选集、后台下载、仅 Wi‑Fi 保护，离线进度联网后自动回传。
- **发现与追剧**：全网热播 / 口碑榜单、多源评分与库内匹配，追剧日历提醒下一集。
- **多服务器、多线路**：保存多台服务器，内外网多线路按延迟自动优选；也可连接其他常见的家庭媒体服务器。
- **随身管理台**：管理员可在手机上查看媒体库、任务、正在播放、用户与插件；平板提供双栏大屏布局。

客户端不含统计、广告或推送 SDK，凭据只保存在本机，常规请求只发往你自己的服务器。

更多介绍见项目主页：<https://qoo-330ml.github.io/Lux/>。

## 实机截图

### 首页

![Lux 首页](docs/screenshots/lux-home.png)

### 管理控制台

![Lux 管理控制台](docs/screenshots/lux-admin-dashboard.png)

### 插件商店

![Lux 插件商店](docs/screenshots/lux-plugin-store.png)

## 快速开始

### Docker Compose（推荐，默认 SQLite）

需要 Docker Engine 和 Docker Compose v2。以下配置与仓库中的 [`compose.yaml`](compose.yaml) 保持一致：

```yaml
services:
  lux:
    image: pdzhou/lux:latest
    container_name: lux
    user: "0:0"
    mem_limit: ${LUX_MEMORY_LIMIT:-2g}
    environment:
      MALLOC_ARENA_MAX: ${LUX_MALLOC_ARENA_MAX:-2}
      _RJEM_MALLOC_CONF: ${LUX_JEMALLOC_CONF:-background_thread:true,dirty_decay_ms:5000,muzzy_decay_ms:5000,narenas:4}
      LUX_DB_MAX_CONNECTIONS: ${LUX_DB_MAX_CONNECTIONS-}
      LUX_SCAN_CONCURRENCY: ${LUX_SCAN_CONCURRENCY:-4}
      LUX_PROBE_CONCURRENCY: ${LUX_PROBE_CONCURRENCY-}
      LUX_FFMPEG_CONCURRENCY: ${LUX_FFMPEG_CONCURRENCY:-2}
      LUX_BACKGROUND_CPU_BUDGET: ${LUX_BACKGROUND_CPU_BUDGET-}
      LUX_DISCOVERY_BIND_ADDR: ${LUX_DISCOVERY_BIND_ADDR:-0.0.0.0:7359}
      LUX_DISCOVERY_ADVERTISE_URL: ${LUX_DISCOVERY_ADVERTISE_URL-}
    ports:
      - "8097:8097"
      - "7359:7359/udp"
    volumes:
      - ./config:/config:rw
      - ./media:/media:rw
    # 如需启用服务端 GPU 硬件转码，按宿主机平台取消对应注释后重建容器：
    #
    # Intel / AMD（VAAPI、QSV）：确认宿主机存在 /dev/dri/renderD128 后映射 /dev/dri
    # devices:
    #   - /dev/dri:/dev/dri
    #
    # NVIDIA（NVENC）：需安装驱动与 nvidia-container-toolkit
    # gpus: all
    # runtime: nvidia
    restart: unless-stopped
```

启动服务：

```bash
docker compose up -d
```

打开 <http://localhost:8097/>，按首次引导完成数据库选择与管理员创建。

**默认挂载与端口说明：**

| 宿主机 | 容器 | 用途 |
|---|---|---|
| `./config` | `/config` | 数据库、插件、配置与日志；必须持久化（建议位于本机 SSD/卷，避免放在 SMB/NFS） |
| `./media` | `/media` | 媒体目录；如需写回 NFO、图片或弹幕，需保持读写权限 |
| `8097/tcp` | `8097` | Lux Web、Lux API 与 Emby 兼容 HTTP / WebSocket 端口 |
| `7359/udp` | `7359/udp` | Emby 兼容局域网自动发现端口（可选） |

> **安全提示**：首次初始化请仅在局域网完成。初始化完成后再通过 HTTPS 反向代理或 Tailscale 对外提供访问，切勿将未初始化的引导页直接暴露至公网。

### 使用 PostgreSQL（可选）

PostgreSQL 不是 Lux 容器内置子进程。可以直接启用仓库 [`compose.yaml`](compose.yaml) 中的 `postgres` profile，或连接你已有的外部 PostgreSQL 实例：

```bash
# 在 .env 中设置 LUX_POSTGRES_PASSWORD 后启动
docker compose --profile postgres up -d
```

在首次引导页选择 PostgreSQL：若使用本 Compose 提供的容器，主机填写 `postgres`、端口填写 `5432`，保存后点击页面上的「重启 Lux」按钮生效。

> 数据库后端只能在创建第一个管理员之前选择，不支持已初始化实例在线切换，也不会自动执行 SQLite 到 PostgreSQL 的数据迁移。

### 第一次使用

1. 打开 <http://localhost:8097/>，选择 SQLite 或 PostgreSQL。
2. 创建第一个管理员账号。
3. 在「管理控制台 → 媒体库」创建电影、电视剧、混合或家庭视频库。
4. 添加容器内可访问的根路径（例如 `/media/Movies`），启动扫描等待媒体入库。
5. 在「插件商店」按需安装刮削器（如 TMDb）、弹幕、STRM 探测或 Emby 迁移插件并配置。
6. 在媒体库中处理少量低置信度「待确认」条目，即可通过 Web 或第三方 Emby 客户端连接使用。

## 进阶配置与调优

完整环境变量模板见 [`.env.example`](.env.example)。修改 Compose 环境变量后需执行 `docker compose up -d --force-recreate lux` 使配置生效（单纯 `restart` 不会更新环境变量）。

<details>
<summary><strong>点击展开：并发预算、数据库连接池、符号链接、代理与本地镜像构建</strong></summary>

### 并发与后台 CPU 预算

| 变量 | 允许范围 | 默认值（Compose） | 说明 |
|---|---|---|---|
| `LUX_SCAN_CONCURRENCY` | `1–1024` | `4` | 活动文件扫描工作项上限（非 Tokio 总线程数）；非容器部署新建媒体库默认 4，已有库可在管理后台单独覆盖 |
| `LUX_PROBE_CONCURRENCY` | `1–512` | 留空（自动预算） | `ffprobe` 并发上限；传入整数时作为手动覆盖 |
| `LUX_FFMPEG_CONCURRENCY` | `1–4` | `2` | 缩略图等 `ffmpeg` 后台并发上限 |
| `LUX_BACKGROUND_CPU_BUDGET` | `1–32` | 留空（自动推导） | 进程级后台重工作共享名额（覆盖扫描准备、NFO/图片计算、ffprobe、缩略图）；留空时按可见 CPU 与 cgroup 限额推导 `max(1, CPU - 1)`，上限 16 |
| `LUX_MEMORY_LIMIT` | Docker 内存值 | `2g` | 容器 cgroup 内存上限，保持有限值以启用内存感知降级 |

说明：在线元数据刮削（含 `FILL_MISSING`）进程级默认上限为 4 路 worker；后台 worker 会结合 CPU、内存、前台延迟和存储延迟自动降级，SQLite 写操作始终保持单写者。

### 数据库连接池与维护

- `LUX_DB_MAX_CONNECTIONS`：覆盖 SQLite / PostgreSQL 连接池大小（范围 `1–100`，两者默认均为 `8`）。SQLite 增加连接数不会突破单写者限制，调整前请先观察前台 p95、写锁与内存占用。
- `LUX_SQLITE_AUTO_VACUUM=incremental`：新建 SQLite 库可选开启增量空间回收（删除路径有约 1.7x 成本，默认关闭）。
- `LUX_SQLITE_VACUUM_TIMEOUT_SECONDS`：每日维护中 SQLite 全量 VACUUM 上限秒数（默认 `120`）。
- `LUX_TASK_HISTORY_RETENTION_DAYS`：已完成任务历史保留天数（默认 `14`，设为 `0` 禁用每日清理）。

### 符号链接媒体

- 文件软链接始终按目标识别；同一 `(设备, inode)` 只遍历一次，指向自身的环不会重复入库。
- 目录软链接默认仅进入媒体根路径的直接子目录（`root_children`），可通过以下变量调整：
  - `LUX_SYMLINK_POLICY`：`none` / `root_children`（默认）/ `all`
  - `LUX_SYMLINK_TARGET_ROOTS`：允许跟随到当前媒体根路径之外的绝对路径列表，以 `:` 分隔（如 `/mnt/disk2:/mnt/disk3`）。

### 网络发现、封面字体与客户端兼容开关

- `LUX_DISCOVERY_BIND_ADDR` / `LUX_DISCOVERY_ADVERTISE_URL`：配置 UDP `7359` 局域网广播监听地址与通告访问地址。
- `LUX_COVER_FONT_PATH`：覆盖自动生成媒体库封面时使用的默认字体（内置得意黑 Smiley Sans）。
- `LUX_FILMLY_IMAGE_MODE=compat`：网易爆米花（Filmly）部分图片请求会丢弃鉴权头；开启后允许无鉴权读取不带 tag 的图片，会绕过媒体库与内容限制校验，**仅限受信任局域网使用**。
- `LUX_PROXY_URL` / `HTTP_PROXY` / `HTTPS_PROXY` / `NO_PROXY`：配置出站代理。

### 从源码本地构建镜像

本仓库 [`compose.yaml`](compose.yaml) 直接引用 `image` 字段而未配置 `build:`。修改源码或 `Dockerfile` 后，请先用 Bake 构建同标签镜像再重建容器：

```bash
docker buildx bake --load --set app.tags=pdzhou/lux:latest app
docker compose up -d --force-recreate lux
```

</details>

## 客户端兼容性

以下为仓库已有真实客户端实测记录摘要，不代表所有客户端或全部编码均完全兼容；完整测试记录与协议细节见 [`docs/COMPATIBILITY.md`](docs/COMPATIBILITY.md)：

| 客户端 | 实测版本 | 当前记录 |
|---|---|---|
| VidHub | 2.1.8（macOS arm64） | 添加、登录、媒体库浏览、详情、本地 MKV 直放、播放进度/继续观看、收藏/已观看已实测；字幕和多版本尚未测试 |
| VidHub（Android） | 3.0.1（Android 17） | 添加服务器、登录、媒体库、详情、DirectPlay、进度和已观看状态已实测；字幕和多版本未测 |
| SenPlayer | 6.0.6（macOS arm64） | 添加、登录、首页、电影列表和 `.strm` 直连播放已实测；播放进度、收藏、字幕和多版本尚未测试 |
| Infuse | 8.5.5726（macOS arm64） | 添加服务器、登录已通过；登录后的 DisplayPreferences 链路已修复；媒体库浏览、播放、进度和收藏尚待完整实测 |
| Harbor | 1.4.6（macOS arm64） | 添加、登录、进入媒体库并显示条目已实测；播放和状态尚未测试 |
| Yamby（Android） | 2.0.5.5（Android 17） | 媒体库、详情、1080p H264 直放、继续播放、进度和收藏已实测（后续已补齐 `/embywebsocket` 与管理端接口，待真机复测） |
| CapyPlayer（Android） | 1.1.3（Android 17） | 添加服务器、登录、媒体库、详情、Exo 直放、进度回传与收藏/已观看已实测；字幕和多版本未测 |
| Hills（Android） | 1.8.0（Android 17） | 媒体库、详情和 MPV 直放已实测；添加服务器、进度、收藏、字幕和多版本未完整验证 |
| 网易爆米花（Android） | 2.12.5（Android 17） | 远程连接下详情、直放和进度回传已实测（后续已修复演员署名与背景图 tag 字段） |
| Lux Web | Chrome 150 smoke | 登录、筛选、详情、直放与 HLS、收藏、账户、管理流程和多 viewport smoke 已验证 |

> 个别协议兼容修复不等于完整兼容。若遇到客户端异常，欢迎提 Issue，并附上客户端版本、平台、脱敏后的请求路径、状态码及关键响应字段。

## Emby 兼容接口

Lux 的 Emby 兼容层同时挂载在根路径与 `/emby` 前缀下（例如 `/Items` 与 `/emby/Items`），兼容 `Authorization`、`X-Emby-Token`、`api_key` 鉴权及常见大小写查询参数。

<details>
<summary><strong>点击展开：当前已实现的 Emby 兼容端点清单（70+ 路由）</strong></summary>

### 服务发现、认证与实时推送
- `GET /System/Info/Public` · `GET /System/Info` · `GET` / `POST /System/Ping`
- `GET /DisplayPreferences/{id}` · `GET /Auth/Keys`
- `GET /Users/Public` · `POST /Users/AuthenticateByName` · `POST /Users/{userId}/Authenticate`
- `GET /Users/Me` · `POST /Sessions/Logout`
- `GET /embywebsocket`（实时会话与扫描状态推送）

### 媒体库、浏览、搜索与筛选
- `GET /Library/VirtualFolders` · `GET /Library/SelectableMediaFolders` · `GET /Library/MediaFolders`
- `GET /Users/{userId}/Views` · `GET /Users/{userId}/Items/Root`
- `GET /Users/{userId}/Items` · `GET /Users/{userId}/Items/{itemId}`
- `GET /Users/{userId}/Items/Latest` · `GET /Users/{userId}/Items/Resume` · `GET /Users/{userId}/Items/NextUp`
- `GET /Items/Root` · `GET /Items` · `GET /Items/Counts` · `GET` / `HEAD /Items/{itemId}`
- `GET /Items/{itemId}/Children` · `GET /Items/{itemId}/Ancestors` · `GET /Items/{itemId}/Similar`
- `GET /Shows/NextUp` · `GET /Shows/{seriesId}/Seasons` · `GET /Shows/{seriesId}/Episodes`
- `GET /Search/Hints`
- `GET /Genres` · `GET /Studios` · `GET /Years` · `GET /OfficialRatings` · `GET /Tags`

### 播放、按需 HLS、下载与字幕
- `GET` / `POST /Items/{itemId}/PlaybackInfo` · `POST /Items/SyncMediaInfo`
- `GET` / `HEAD /Videos/{itemId}/stream` · `stream.{container}`
- `GET` / `HEAD /Videos/{itemId}/{mediaSourceId}/stream` · `stream.{container}`
- `GET` / `HEAD /Videos/{itemId}/original.strm`
- `GET` / `HEAD /Videos/{itemId}/master.m3u8` · `/Videos/{itemId}/transcoding/{sessionId}/{asset}`（服务端按需 HLS）
- `GET` / `HEAD /Items/{itemId}/Download`
- `GET` / `HEAD /Items/{itemId}/Subtitles/{streamIndex}/Stream`
- `GET` / `HEAD /Videos/{itemId}/{mediaSourceId}/Subtitles/{streamIndex}/Stream` · `Stream.{format}`

> 同时兼容部分客户端使用的小写 `/videos/...` 路径。

### 播放状态、收藏与合集
- `GET /Sessions` · `POST /Sessions/Playing` · `POST /Sessions/Playing/Progress` · `POST /Sessions/Playing/Stopped` · `POST /Sessions/{sessionId}/Playing/Stop`
- `POST /Users/{userId}/Items/{itemId}/HideFromResume`
- `POST` / `DELETE /Users/{userId}/PlayedItems/{itemId}`
- `GET /Users/{userId}/FavoriteItems` · `POST` / `DELETE /Users/{userId}/FavoriteItems/{itemId}`
- `POST /Collections` · `POST /Collections/{collectionId}/Items` · `POST /Collections/{collectionId}/Items/Delete`

### 人物、图片与管理员维护
- `GET /Persons` · `GET /Persons/{personId}`
- `GET` / `HEAD /Persons/{personId}/Images/{imageType}` · `/{index}`
- `GET` / `HEAD` / `POST /Items/{itemId}/Images/{imageType}`
- `GET` / `HEAD` / `POST` / `DELETE /Items/{itemId}/Images/{imageType}/{index}` · `DELETE .../Delete`
- `GET /Items/{itemId}/RemoteImages` · `POST /Items/{itemId}/RemoteImages/Download`
- `POST` / `DELETE /Items/{itemId}` · `DELETE /Items/{itemId}/Delete`
- `POST /Items/RemoteSearch/{searchType}` · `POST /Items/RemoteSearch/Apply/{itemId}`
- `POST /Items/{itemId}/Refresh` · `POST /Library/Refresh` · `POST /Library/Media/Updated`
- `GET /ScheduledTasks` · `POST /ScheduledTasks/Running/{taskId}`
- `GET /Users` · `GET /Users/Query` · `POST /Users/New` · `GET` / `POST` / `DELETE /Users/{userId}` · `POST /Users/{userId}/Policy` · `POST /Users/{userId}/Password`
- `GET` / `HEAD` / `POST` / `DELETE /Users/{userId}/Images/{imageType}` · `/{index}`

### 弹幕扩展接口
以下非标准 Emby 核心接口，而是 Lux 为支持弹幕的客户端提供的兼容扩展：
- `GET /api/danmu/{itemId}`
- `GET /api/danmu/{itemId}/raw`

</details>

## 相关文档

- 更新日志：[`docs/CHANGELOG.md`](docs/CHANGELOG.md)
- 客户端兼容性矩阵：[`docs/COMPATIBILITY.md`](docs/COMPATIBILITY.md)
- 插件 SDK 规范：[`docs/PLUGIN-SDK.md`](docs/PLUGIN-SDK.md)
- 插件开发指南：[`docs/PLUGIN-DEVELOPER-GUIDE.md`](docs/PLUGIN-DEVELOPER-GUIDE.md)
- Web 播放与服务端分级转码设计：[`docs/decisions/026-web-playback-and-server-hls.md`](docs/decisions/026-web-playback-and-server-hls.md)

## 已知限制

- **受控转码边界**：服务端转码为受限的按需能力（见 [`ADR-026`](docs/decisions/026-web-playback-and-server-hls.md)）；`.strm` 永远只直连；不做多码率自适应 HLS、DRM、字幕格式转换/烧录或在线字幕下载；硬件转码依赖宿主机 GPU 与容器设备映射。
- **非完整 Emby API**：只持续覆盖主流第三方客户端实际依赖的接口，不追求 1:1 复刻 Emby 全部端点。
- **`.strm` 地址可见性**：`.strm` 播放目标会下发给有播放权限的客户端，Lux 不会在播放路径中代理媒体流或替客户端隐藏其中的 token。
- **容器权限**：当前 Docker 镜像默认以 `root` 运行以兼容不同 NAS bind mount 的 UID/GID；请妥善保护 `/config`，并始终经由反向代理安全策略对外暴露。
- **范围边界**：不包含音乐库、照片库、直播电视、DVR、DLNA、内置备份恢复、自动订阅追新或多节点高可用部署。

## License

Lux 使用 [`LUX-NCSAL 1.0`](LICENSE)：源码可见、非商业许可证，非 OSI 开源许可证。使用本项目代码的覆盖项目必须公开完整源码，且本项目不得用于商业行为。

仓库内置的得意黑字体适用 SIL Open Font License 1.1，详见 [`assets/fonts/SmileySans-LICENSE.txt`](assets/fonts/SmileySans-LICENSE.txt)。其他第三方组件继续适用各自许可证，详见 [`docs/THIRD-PARTY-NOTICES.md`](docs/THIRD-PARTY-NOTICES.md)。
