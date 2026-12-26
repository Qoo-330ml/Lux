# Lux 产品与架构规格

> 文档状态：现行规格（对齐 v0.8.2；早期 `LUX-000`–`LUX-919` 历史任务单已归档至 [`docs/archive/LUX-DEVELOPMENT-TASKS-HISTORY.md`](archive/LUX-DEVELOPMENT-TASKS-HISTORY.md)）  
> 产品名称：Lux  
> 核心服务端语言：Rust（Cargo Workspace：`luxd`、`lux-plugin-protocol`、`lux-plugin-cli`）  
> 目标部署：x86_64 飞牛 NAS（Debian）上的 Docker  
> 目标客户端：VidHub、SenPlayer、Infuse，以及 Lux 自带 Web 客户端  
> 目标媒体规模：至少 10,000 部电影、50,000 集剧集  
> 最近对齐日期：2026-12-26

---

## 1. 文档用途

本文档记录 Lux 的现行产品需求、架构边界、非功能目标与通用完成标准。仓库内的工程协作分工如下：

- **日常开发护栏与工作流**：见根目录 [`AGENTS.md`](../AGENTS.md)（`CLAUDE.md` 为其符号链接）。
- **自动化硬门禁**：以 [`scripts/check-all.sh`](../scripts/check-all.sh) 及其调用的边界、迁移配对、后端分支白名单与 API 类型同步校验脚本为最终裁决。
- **架构演进决策**：见 [`docs/decisions/`](decisions/)（ADR-001 至 ADR-055+）。
- **窄测试与分组索引**：见 [`docs/TEST-TARGETS.md`](TEST-TARGETS.md)。
- **历史任务单归档**：见 [`docs/archive/LUX-DEVELOPMENT-TASKS-HISTORY.md`](archive/LUX-DEVELOPMENT-TASKS-HISTORY.md)。

日常缺陷修复、内部重构和性能优化不需要为此虚构 `LUX-*` 编号或预先编辑本文档；涉及已确认产品能力边界、公开 API/Emby 兼容契约、核心数据关系或 NFO 写回格式变化时，应先与项目所有者确认，并同步更新对应 ADR 或本文档。

### 1.1 当前核心假设

- 核心服务端、索引、兼容 API、调度和文件传输使用 Rust；Web 前端已确定采用 React + TypeScript + Vite（ADR-006）。
- 三个第三方客户端通过服务器 URL 手动添加 Lux（也提供可选的 UDP 7359 局域网发现）。
- 飞牛 NAS 向 Docker 暴露普通 Linux 目录，媒体路径可 bind mount。
- 因为管理员要求回写 NFO 和图片，相关媒体目录将以读写方式挂载；媒体目录中的本地资源仍需可读，
  Lux 管理的新元数据资源默认写回媒体目录；管理员可以在全局或媒体库策略中选择是否额外保存到
  /config/metadata/library。
- 默认 SQLite 数据库位于 /config 的本机持久化卷，不位于 SMB/NFS；首次引导也可以选择管理员已准备好的外部 PostgreSQL（ADR-013）。
- 兼容性只承诺实施时真实测试并记录版本的 VidHub、SenPlayer 和 Infuse（及兼容性矩阵记录的客户端）；“对标 Emby”不等于实现 Emby 全部端点。
- 当前版本运行单个 Lux 实例，不做多节点或高可用；外部 PostgreSQL 只作为可选的共享存储后端，不代表承诺多节点部署。
- 弹幕能力使用独立 Lux/Emby 弹幕路由与同名 `.xml` 旁车（ADR-052），Web 端支持本地 XML 渲染；不把 Emby 标准字幕端点当作弹幕协议，也不提供 ASS 转换或服务端转码兜底。

---

## 2. 产品目标

Lux 是一个从零实现的个人媒体服务端。它负责组织、索引、展示并直放 NAS 中的电影、电视剧和 .strm 媒体，同时提供与 Emby 客户端 API 足够兼容的接口，使 VidHub、SenPlayer 和 Infuse 能像添加 Emby 服务端一样添加 Lux。

Lux 的核心价值不是功能数量，而是：

- 在至少 60,000 个逻辑媒体条目的库中保持快速、稳定、可诊断。
- 文件变动时只增量处理受影响的目录和条目。
- 扫描、刮削、媒体探测不得阻塞浏览、搜索、登录或播放。
- 优先使用本地 NFO 和图片，保护用户已经整理的元数据。
- 以直接播放为主；本地媒体允许受控的服务端 Remux/HLS 和转码档位，`.strm` 永远不进入服务端处理。
- 使用独立、清晰的 Emby 兼容层，不让兼容 DTO 污染 Lux 内部领域模型。

### 2.1 主要用户

- 管理员：完成初始化、创建用户、管理权限、创建媒体库、配置扫描和刮削、纠正元数据匹配、查看任务与健康状态。
- 普通用户：通过 VidHub、SenPlayer、Infuse 或 Lux Web 客户端浏览和播放自己有权访问的媒体库。

### 2.2 成功定义

达到首个正式可用版本时，必须满足：

- 三个目标第三方客户端均可手动添加 Lux、登录、浏览多个媒体库、搜索、查看详情、直放、同步进度和收藏。
- Lux Web 客户端支持登录、继续观看、多个媒体库入口、搜索、筛选、详情、版本选择和浏览器原生直放。
- 10,000 部电影和 50,000 集剧集的测试库中，常用查询达到第 5 节定义的性能目标。
- 实时文件事件只触发局部增量扫描；定时全量校验在后台可暂停、可恢复，不锁住前台；实时增量扫描可与全量校验共存，并在共享扫描资源可用时按批次优先执行。
- 本地 NFO 和图片优先，所选刮削器仅补缺；低置信度匹配进入“待处理”。
- 管理员能重新匹配元数据条目并将结果原子地回写到媒体目录旁车 NFO 和图片；可选的
  /config/metadata/library 镜像也必须原子写入。
- Docker 容器重启后，用户、索引和已提交进度保持一致；未完成的持久化后台作业不会自动继续，
  而是保留任务记录并标记为 `CANCELLED`，管理员可以按现有重试入口重新提交。

---

## 3. 已确认的产品需求

### 3.1 媒体库

- 支持电影库、剧集库、混合库。
- 可创建多个逻辑媒体库。
- 管理员可以编辑已有媒体库的名称和类型。
- 单个媒体库可包含多个本地路径。
- 同一媒体库可同时包含真实媒体文件和 .strm 文件。
- `.strm` 默认只记录首个非空播放目标；首版支持 HTTP/HTTPS、本地路径、SMB 和 FTP。普通扫描、PlaybackInfo 和播放请求处理器不得同步读取 HTTP/HTTPS、SMB/FTP 目标指向的视频源的容器信息、索引或媒体轨。管理员显式创建 STRM 探测任务后，允许通过受监督的 `media_probe` 插件在后台读取已校验的支持目标；LUX-840 也允许符合条件的实际播放排入单来源后台任务，播放请求本身不运行插件且不等待探测。本地路径只有在 Lux 进程实际可读时才会被读取。其他协议保留原始文本但标记为不支持，不得伪造可播放地址。
- `.strm` 若存在同名 `-mediainfo.json` 旁车，可在后台读取旁车填充已声明的媒体信息；没有旁车时保持媒体信息为空，不因缺少探测结果阻止播放。
- 每个媒体库可设置一个可选的自定义封面图；仅管理员可以上传或替换，普通用户只能在拥有该媒体库访问权限时读取。
- 媒体库封面图首版只接受 JPEG、PNG、WebP，大小上限为 5 MiB，并通过 Lux 的受保护图片接口提供。
- 自动封面内置得意黑（Smiley Sans）字体用于媒体库名称和类型副标题；字体按其官方 SIL Open Font License 1.1 随项目分发，并可通过 `LUX_COVER_FONT_PATH` 指定替代字体。
- 媒体库没有自定义封面时，扫描建立或更新索引并完成本地图片登记后，若该库已有至少 9 个带 poster 的媒体条目，系统自动注册并执行一次 `AUTO_LIBRARY_COVER` 一次性任务；该检查独立于缩略图等其他扫描后处理，服务启动时也会对已有媒体库执行一次补偿检查。任务从库中随机选择 9 张 poster，按旋转堆叠布局生成封面，并将媒体库名称及类型英文副标题绘制在封面上（电影为 `Movies`，电视剧为 `Series`，混合媒体库为 `Mixed`）。已成功生成后的任务不会因后续扫描、海报数量变化或封面删除而自动再次运行，但管理员可以在“任务与日志”中手动执行它；手动执行只会重新生成自动封面，用户上传的封面始终优先。
- 自动封面生成前后，只要管理员上传了自定义封面，就始终以自定义封面为准，自动生成不得覆盖或替换它。
- 每个媒体库默认实时监听文件系统；管理员可以单独关闭 `realtime_watch_enabled`，关闭后该库根目录不创建实时文件监控，但手动扫描、计划调和及外部刷新接口仍可用。新增、修改、重命名和删除事件只触发受影响路径的局部增量扫描。媒体库另有独立的 `realtime_metadata_auto_match_enabled` 开关，默认开启；关闭后，局部增量扫描仍更新索引，并在后台仅探测本次新增或变化的本地媒体 source，不做在线元数据补全或全库探测。开启时，局部增量扫描完成并确认有可用媒体条目时，按 `FILL_MISSING` 提交受影响条目的在线元数据补全任务。`.strm` 媒体信息仍由现有定向插件探测流程处理。全量校验和元数据任务可独立配置计划；局部增量扫描由实时事件触发，不作为管理员可配置的计划任务。
- 每个媒体库可以配置一组已安装的元数据刮削器并按顺序排序。首位固定为 `PRIMARY` 主刮削器；后续每项可标记为 `SUPPLEMENT` 补充、`BACKUP` 备用或 `BOTH` 补充兼备用。未配置时仍读取本地 NFO 和图片，但不发起在线刮削请求。主刮削器先处理本轮请求的全部能力并直接作为可信结果；若某项能力返回空、无效、不支持或重试后失败，`BACKUP` 才按顺序接管该项，已成功的其他项不重复请求。主来源尚未确认身份时，备用来源才可以参与身份匹配。身份确认后，`SUPPLEMENT` 继续请求允许的能力：单值字段只填空，多值字段去重追加，单图类型不覆盖已有图片，背景图按 URL 去重后按索引追加。不同来源的单值结果不做冲突比较、不增加人工确认；后续来源不得覆盖本地 NFO、锁定字段、更高优先级来源或已确认身份。
- 剧集库和混合库可各自选择一个已安装、已启用且可用的片头片尾数据源；未选择表示不为该库生成或输出片头片尾标记。
  片头片尾数据源必须声明 chapters.detect 或 chapters.lookup；电影库不能选择该来源。混合库只对其中的剧集/分集参与检测。
- 管理员可在“全局策略”中设置媒体库的默认元数据、图像和字幕策略；媒体库可以继承全局默认值，也可以单独覆盖。
- 全局图像策略包括海报、背景图（FANART/backdrop）、艺术图（Emby `Art`）、横幅图、徽标、缩略图、光盘封面、壁纸开关和每项最大背景图数量；媒体库可覆盖这些开关。图片最小宽度不再由主程序设置，改由刮削器插件按图片类型负责（LUX-884）。
- 图像策略支持“层级 × 类型”覆盖：电影、剧集、季度、单集四个层级都可以为每种图片类型单独设置是否抓取、允许来源（在线刮削 / 本地截图）、允许的刮削器角色（主 / 备用 / 补充）、覆盖策略（继承 / 保留 / 仅补缺 / 覆盖）和张数上限；单集另有“在线剧照 / 本地截图 / 都不要”三选一。未设置的字段逐级继承上层默认值。本地已有图片始终优先，任何配置都不能让“仅补全”覆盖本地图片。
- 全局策略支持保守的存储预估，并明确应用范围：仅新内容、刷新选中内容或后台刷新全部内容；全局刮削可选择仅补全或完整刮削，批量刷新必须进入任务队列。
- 不在用户请求路径中扫描目录、读取 NFO、调用 ffprobe 或访问 TMDb。唯一例外见 3.3：本地媒体源缺少媒体信息（`PENDING`）时，首次 `PlaybackInfo` 允许同步执行一次单源 `ffprobe`。

### 3.2 媒体来源

- 本地媒体来自 NAS Docker 绑定挂载目录。
- `.strm` 文件的第一个非空文本内容被视为原始播放目标，Lux 只清理 BOM 和首尾空白，不改写目标内容。
- Lux 对目标做有限的词法分类：HTTP(S) URL、本地路径、SMB URI、FTP URI 和不支持的其他协议；分类不访问网络。相对路径在真正播放时相对于 `.strm` 文件所在目录解析，绝对路径按 Lux 进程实际可读性处理，不要求落在当前媒体库根目录内。扫描阶段不读取路径指向的媒体。数据库兼容字段仍保存为 `URL`、`PATH`、`OPAQUE` 或 `EMPTY`，其中 SMB、FTP 和不支持协议使用 `OPAQUE`，运行时再按原始目标区分。
- HTTP(S) 和本地路径型 `.strm` 都保留原始目标并通过 Emby 媒体源交给外部播放代理；HTTP(S) URL 型目标使用 `Protocol=Http`、`IsRemote=true`，本地路径型目标使用 `Protocol=File`、`IsRemote=false`。`PlaybackInfo` 对这两类目标保留原始 `Path`，但 `DirectStreamUrl` 必须使用当前 Emby 服务的标准视频入口，并由 Lux 添加短期播放票据。为兼容所有可能丢失独立媒体请求鉴权的第三方播放器，URL/路径型 `.strm` 统一将 `AddApiKeyToDirectStreamUrl` 设为 `true`，并在签名 URL 中携带本次标准 Emby token 的 `api_key`；请求中有设备 ID 时，也将其作为标准 `DeviceId` 提示带入 URL。本地文件和 SMB/FTP 解析源不携带长期 token。两种情况下 Lux 都仍要求绑定条目、媒体源和用户的短期 HMAC 票据，确保客户端通过公网代理域名回到 `/Videos/{数字ItemId}/stream`，而不是直接连接 `.strm` 中可能存在的内网 302 地址。外部代理从 `Path` 提取自己的映射或 302 信息；Emby 标准视频入口对 HTTP(S) URL 型目标直接返回 302 到原始目标，不在服务器端预探测；Lux 自有播放回退继续使用播放器 User-Agent 有限解析重定向并返回 307。扫描和 `PlaybackInfo` 不访问目标；符合 LUX-840 条件的实际播放可另行排入不等待的单来源后台媒体信息任务，不改变客户端直连播放。SMB/FTP 目标交给已配置的协议解析器，解析结果必须是 HTTP(S) 地址。未配置挂载或解析器时不得伪造可播放 URL，也不得把 `.strm` 文件本身作为媒体返回；其他协议始终不支持。
- Lux 不负责保护目标中可能包含的令牌或路径信息；管理员应理解目标会暴露给有播放权限的客户端或已配置的解析器。

### 3.3 播放

- 本地媒体的 Web 播放使用 0～4 档服务端计划：档位 0 为 Direct Play，档位 1 为视频/音频 copy 的 Remux，档位 2 为视频 copy、音频转码，档位 3 为硬件转码，档位 4 为软件转码。决策始终优先选择较低档位。
- 本地媒体源缺少媒体信息时（`probe_status=PENDING`，扫描已建源但尚无探测结果），首次 `PlaybackInfo` 在构造响应前同步执行一次单源 `ffprobe` 并落库，使响应直接带上总时长、码率、容器和媒体轨；源已有探测结果（`READY`、`FAILED`、`NOT_CONFIGURED`）时只读取已存值，不重复探测。该探测受现有 ffprobe 进程预算约束，等待准入最多 10 秒，同一 source 的并发播放合并为一次探测；失败或超时只回退到已存值（失败状态记为 `FAILED`），仍返回可播放的源，不阻止播放。`.strm` 源、`/Videos/...` 媒体字节请求和 Web HLS 会话都不触发该探测。
- Lux Web 的档位 1～4 输出会话级 fMP4/CMAF HLS；Emby 第三方客户端按会话容器协商，默认使用 MPEG-TS，
  仅在客户端明确声明 `mp4`/`fmp4` 时使用 fMP4。两类 HLS 清单和分片都只存在于播放会话临时目录，不生成永久媒体副本。
- `.strm` 只能使用档位 0。直连或重定向失败时直接返回不支持，不允许 Remux、音频转码、视频转码、HLS、代理媒体字节或在用户请求中对远程目标运行 ffprobe/ffmpeg。
- 本地文件通过带鉴权的 HTTP GET/HEAD 和单区间 Range 请求传输。`.strm` 的本地目标可以位于媒体库根目录之外；目标必须是 Lux 进程实际可读取、canonicalize 后存在的普通文件，且不会把目录或另一个 `.strm` 当作视频返回。
- URL 和本地路径型 `.strm` 在 `Path` 保留原始目标；`PlaybackInfo` 对这两类目标的 `DirectStreamUrl` 使用标准 `/Videos/{数字ItemId}/stream[.Container]?MediaSourceId=...` 入口并附带短期 Lux 播放票据，可额外携带标准 `UserId` 与请求中的 `DeviceId` 供外部代理关联播放身份；这些提示字段不承担授权。为兼容所有可能丢失独立媒体请求鉴权的第三方播放器，URL/路径型 `.strm` 的 `AddApiKeyToDirectStreamUrl=true`，并将本次标准 Emby token 作为 `api_key` 写入签名 URL；本地文件和 SMB/FTP 解析源不携带长期 token。Lux 仍强制验证 HMAC 票据。外部播放代理从原始 `Path` 提取映射或 302 信息，客户端始终请求当前公网代理域名而不是 `.strm` 中的内网地址。Emby 标准入口对 HTTP(S) URL 型 `.strm` 返回 302 并原样交接目标；Lux 自有播放回退仍使用播放器 User-Agent 有限解析重定向并返回 307，不代理媒体字节。Lux Web 的 Direct Play 计划对 URL 和路径型 `.strm` 都同时提供代理入口和签名 Lux 入口，播放器优先使用代理入口，失败后回退到签名入口；未经过代理的 Lux Web 请求仍不会绕过权限。SMB/FTP 继续使用 Lux 的协议解析器和受保护播放入口；空目标和其他协议不可播放。
- 浏览器原生无法播放时，先尝试已有的客户端 HEVC/MKV fallback；本地文件仍不可播放时再按浏览器能力选择服务端档位 1～4。客户端 fallback 不计入服务端档位。
- 暴露本地文件中的内嵌字幕轨以及同目录外挂字幕。
- 外挂字幕至少识别 srt、ass、ssa、vtt、sub、sup/pgs 等常见格式。
- 是否能够渲染某种字幕由客户端能力决定。
- Lux Web 播放使用自有 `LuxPlayer`，不直接引入 ArtPlayer 作为运行时播放器。ArtPlayer MIT 源码可以按模块选择性复制和改造，
  但 Lux 必须拥有自己的状态、事件、UI、字幕、弹幕、手势和引擎接口；所有复制或改造来源记录在
  `docs/THIRD-PARTY-NOTICES.md`。
- LuxPlayer 的字幕、弹幕、移动端手势和浏览器解码能力必须与 Lux 的播放会话、媒体源、版本、ACL、进度、章节和错误降级结合，
  不能绕过 `/api/v1/playback/sessions` 或 `.strm` 播放边界。

### 3.4 多版本

- 同一内容的 1080p、4K、Remux、Web-DL 等媒体源默认聚合为一个逻辑标题。
- 详情页允许用户选择媒体版本。
- 不同媒体源保留独立文件路径、媒体信息、播放地址和可用字幕。
- 已看、进度和收藏绑定逻辑标题，在普通清晰度版本之间共享。
- 导演剪辑版、加长版等内容不同的版本可作为独立逻辑条目。
- 自动聚合必须依赖可靠的 provider ID、显式版本标记或管理员操作，不得仅凭相似标题粗暴合并。
- 自动合并只认同 Lux 自己解析出的 TMDb 身份；旁车 NFO 携带的 IMDb、TVDB、Wikidata 等 ID
  可能来自另一部影片，只用于展示和外部链接，不得作为自动合并键。
- 自动合并还要用媒体源路径做否决：候选条目所在首个目录段标注的上映年份不一致时，即使
  provider ID 相同也保持独立条目，避免被错误 NFO 带偏身份。
- 电影文件名末尾的连字符后缀只有在同目录存在唯一、完全匹配的基础视频文件时，才作为版本标签并归入基础标题；无基础文件或存在多个可能基础名时不自动归并，后缀值不使用固定白名单。

### 3.5 元数据优先级

字段级优先顺序：

1. 管理员手工编辑且锁定的本地字段。
2. 现有 NFO 与本地图片。
3. 已确认的 TMDb 数据。
4. 文件名、目录名和媒体探测得到的技术信息。

具体规则：

- 本地 .nfo 和已有海报、背景图优先。
- 常规自动处理和“仅补全”不覆盖本地已有标题、简介和图片；“完整刮削”只刷新未锁定的 NFO 字段并替换已有图片。
- 锁定的 NFO 字段在任何刮削模式下都不覆盖；在线没有返回的图片不删除本地图片。
- TMDb 插件提供可配置的首选语言，默认使用简体中文 `zh-CN`；界面按语言组展示，每个语言组只保留一个 canonical locale，简体中文合并 `zh-CN`/`zh-SG`，繁體中文合并 `zh-TW`/`zh-HK`，英语等地区变体同样合并并使用友好名称。
- TMDb 语言回退开关默认关闭；开启后，电影、剧集、季度和单集详情只请求一次并 append `translations`，再按管理员选择的语言组顺序逐字段补全，默认预选繁體中文 `zh-TW`。图片请求继续使用 `include_image_language`，并保留英文与无语言图片兜底。
- TMDb 插件提供默认关闭的替代 API 地址开关；开启后可选择默认官方地址 `https://api.themoviedb.org`、`https://api.tmdb.org` 或自定义 HTTP(S) 基础地址。自定义地址不得包含凭据、查询参数或片段，并由插件配置持久化到 `/config/plugin-config/org.lux.tmdb.json`。
- 图片优先本地；在线图片按首选语言组、无语言、英文的顺序选择。
- 电影、剧集、季度和单集 NFO 均应兼容常见 Emby/Kodi 旁挂形式。
- 至少识别 movie.nfo、tvshow.nfo、与视频同名的 .nfo、poster、fanart/backdrop、seasonXX-poster 等常见命名。
- 同一目录同时存在与视频同名的 `.nfo` 和 `movie.nfo` 时，优先使用更具体的同名 NFO；只有它
  不存在时才回退 `movie.nfo`，再回退目录内唯一 NFO。目录级 `movie.nfo` 常由其他工具写入，
  可能描述另一部影片。
- 识别确认写回时，provider ID 以实际选中的刮削器结果为准；本地 NFO 中同一 provider 命名空间
  的旧 ID 被新值替换而不是并存，避免脏 ID 继续参与自动合并。
- 写回时使用稳定、公开记录的 Lux NFO 子集，同时尽量保留未知 XML 字段，避免破坏其他软件写入的信息。

### 3.6 元数据匹配和重新匹配

- 有明确 provider ID 时直接确认身份。
- 没有 provider ID 时，可用规范化标题、年份、媒体类型和季集号通过媒体库的主刮削器和按顺序启用的备用刮削器搜索；补充刮削器不得重新决定媒体身份。
- 匹配结果保存实际成功来源的 scraper ID，并合并各 provider namespace 下的 provider ID；选择 TMDb 时保存 TMDb ID，选择其他刮削器时保存该刮削器返回的 ID。字段、图片和可合并列表数据同时记录实际来源。
- 自动匹配必须达到高置信度阈值；信息不足或最高分未达到阈值时进入“待处理”。
- “待处理”条目保留原始文件名和可播放能力，不因缺少在线元数据从库中消失。
- 低置信度匹配保留为“待确认”状态，但不提供独立的元数据纠错控制台页面。
- 整库匹配任务完成后，任务结果显示自动确认、待确认、无候选和写回失败的数量；待确认数量链接到对应媒体库的“待确认”筛选。
- 媒体库列表支持“待确认”筛选，条目卡片显示待确认标记；管理员从媒体详情页搜索候选、查看差异、选择正确条目并确认。
- 管理员可在服务器设置中选择是否显示媒体库条目的“待确认”标记，默认显示；隐藏标记不改变待确认状态和筛选结果。
- 媒体库页面支持进入多选模式；选中的条目全部为待确认时显示“批量确认”，按各条目最高分待确认候选确认并保留已刮削元数据；混合选择时不显示批量确认，并保留普通媒体操作菜单。
- 媒体详情页在完成待确认匹配后提供“下一个待确认”入口，支持连续处理同一媒体库中的异常条目。
- 元数据匹配错误时支持“重新匹配”。
- 重新匹配可选择仅补缺字段或刷新在线字段；无论哪种模式都不覆盖已锁定字段。
- 成功编辑或匹配后，将 NFO 和 Lux 管理的图片回写到媒体目录旁车；当策略启用
  `writeToMetadata` 时，再将同一份 NFO 和图片额外写入
  /config/metadata/library/<shard>/<item-id>/。媒体目录已有 NFO 和图片仍保留且优先，历史
  metadata 资源不自动搬迁。
- 新建媒体库首次添加可用根路径并完成扫描后，若媒体库配置了刮削器，自动按主/备用角色和高置信度选择最佳候选，再按补充角色补齐缺失元数据，写回元数据并按该媒体库的图像策略下载所需图片；用户无需逐条进入管理后台确认。
- 手动“扫描媒体库文件”只做文件系统调和、媒体探测和本地 NFO/图片索引，不自动发起在线刮削；管理员可以单独执行“元数据匹配/刷新元数据”。条目的“刷新元数据”按条目所在媒体库生效的刮削模式执行：媒体库策略优先，其次全局策略，默认仅补全；菜单文字与提交的模式一致，模式尚未读取完成时保留中性的“刷新元数据”并按仅补全提交。全量扫描期间首页继续读取上一份稳定快照；所有可用根路径的 Manifest 索引及缺失确认提交后立即切换首页快照，不等待本地 NFO、probe、封面或缩略图等后处理完成。NFO/图片登记由独立有界后台 worker 并行补齐。
- 媒体详情页或媒体卡片上的“扫描所在文件夹”只扫描该媒体现有媒体源所在的文件夹；媒体库管理页上的“扫描媒体库文件”才扫描整个媒体库。两者都只做文件系统调和、媒体探测和本地 NFO/图片索引，不自动发起在线刮削。
- 管理员从媒体库入口手动执行“整库元数据匹配”时，使用与新库首次处理相同的自动选择、NFO 写回和图片下载流程；低置信度条目仍进入待处理队列。
- 回写使用临时文件、刷盘和原子重命名；失败时显示可重试状态，不谎报成功。

建议的首版自动匹配门槛：

- NFO 中存在合法 TMDb ID：确认。
- 规范化标题完全一致、媒体类型一致、年份相同或相差不超过 1 年，且最佳候选达到高置信度：可自动确认；多个候选按最高分选择，搜索结果顺序作为同分时的稳定 tie-breaker。只有最高分未达到阈值或信息不足时进入“待确认”。
- 其他情况：待处理。

具体分数只属于 Lux 内部实现，不作为 Emby 兼容 API 的公共契约。

### 3.7 弹幕

- 弹幕使用独立的 Lux 弹幕服务和 Emby 兼容弹幕路由，不伪装成普通字幕轨。
- 管理员可以配置一个 Dandanplay 兼容 API 基地址，也可以配置 `huangxd-/danmu_api` 的 API 基地址；地址可包含部署 token 路径。
- 管理员可以在弹幕插件配置中选择允许匹配的媒体库；未选择的媒体库不能创建**自动**弹幕匹配任务（整库扫描与按计划执行），空选择表示不自动匹配任何媒体库。管理员对单个条目的**手动匹配**（先搜索候选、再选定某一集）是显式操作，不受该选择限制（ADR-052 P5）。
- 弹幕匹配策略支持使用原始文件名、尝试本地已登记的简体/繁体标题、尝试本地已登记的英文/原始标题；按原始文件名、简繁标题、英文/原始标题的顺序逐个回退，仅在前一个候选没有匹配时请求下一个候选。
- 弹幕文字的简繁转换由上游 `danmu_api` 的部署配置负责；Lux 不引入 OpenCC、不把简繁转换伪装成所有 Dandanplay 兼容服务都支持的请求参数，也不在首版筛选弹幕语言。
- 后台匹配任务优先使用上游 `/api/v2/match`，不支持时回退到 Dandanplay 兼容的搜索、详情和弹幕接口。
- 插件安装后宿主立即注册一个全局 `DANMAKU_MATCH` 任务，默认按 UTC 每天 `0 6 * * *` 执行；未配置有效 API 或未选择媒体库时任务保留但停用。配置有效且至少选择一个媒体库后，启用任务；每次执行按所选媒体库创建匹配作业，已运行的同类作业不重复创建。
- 管理员可以在“任务与日志”中立即执行或修改该任务的 Cron；修改会同步回弹幕插件配置。插件停用或卸载后保留注册记录但停用任务，服务重启后从持久化注册记录恢复调度。
- 匹配成功的 XML 弹幕写回视频同目录、同 basename 的 `.xml` 旁车；使用临时文件、刷盘和原子重命名。
- 只承诺支持弹幕接口的第三方客户端可以通过 Lux 的 Emby 接口读取；其他客户端是否识别 `.xml` 不属于 Lux 兼容承诺。
- LUX-150 本身不实现 Web 播放器弹幕、ASS 写回、Lux 侧弹幕文字转换、实时发送、代理播放或非弹幕客户端适配；
  后续 LUX-213/LUX-214 只能读取已登记的本地 XML 并在 Lux Web 内部渲染。

### 3.8 图片

首版必须：

- 海报 poster。
- 背景图 backdrop/fanart。
- 背景图写回采用 Emby 兼容命名：首张为 `backdrop.jpg`，后续为 `backdrop1.jpg`、`backdrop2.jpg`；读取继续兼容 `fanart.jpg`、`fanart-1.jpg` 等历史命名。
- 本地图片发现、尺寸读取、缓存标签、HTTP 缓存和缩放接口兼容。
- 缺失时从实际成功来源下载并写入媒体目录的标准旁车文件；当策略启用
  `writeToMetadata` 时，同时写入 /config/metadata/library/<shard>/<item-id>/。匹配选择时按所属
  媒体库启用的图片类型逐项处理：海报、徽标、缩略图等单图类型只在没有更高优先级本地图片时写入；背景图允许多张，主来源和补充来源的图片按 URL 去重并按优先级追加。扫描发现的媒体目录图片仍按本地优先
  规则登记和提供。
- 季条目没有自己的海报时，Lux Web 可以临时展示父剧集海报作为视觉回退；该回退不创建季的
  `item_images` 记录、不写回季目录，也不改变季自身图片的来源。季自身海报后来补全后，必须优先
  展示真实季海报。

分层图片策略的具体规则：

- 层级覆盖只影响解析结果，不新增数据库迁移：配置保存在现有 `media_strategy` JSON 与
  `libraries.media_strategy_json` 的 `images.levels` 中，旧配置（无 `levels`）解析结果与升级前一致。
- `backdrop` 开关负责 FANART/backdrop。旧配置缺少该字段时按开启处理，因此升级不改变既有产出；
  `artwork` 只负责 Emby `Art` 类型，Web 详情页不展示该类型。
- 覆盖策略与任务模式取更保守的一方：`KEEP` 永不改动已有图片；`FILL` 只补缺失；`OVERWRITE`
  仅在“完整刮削”任务中生效，“仅补全”时自动降级。默认 `INHERIT` 保持原有语义（仅补全不覆盖、
  完整刮削替换）。
- 张数上限只作用于背景图、艺术图和壁纸；上限为 4 张，0 表示该类型不下载。补充来源追加时按
  剩余名额截断。
- 最小宽度不再由 Lux 主程序设置或过滤：候选入库前只按类型归并，不读取上游宽度；宽度筛选由刮削器插件负责（LUX-884）。
- 海报候选（`Primary`/`Poster`）在没有独立光盘图时也用于填充 `DISC`；条目已经有光盘图（本地文件、
  已登记图片或写入目录）时，刷新不会用海报覆盖它，上游明确给出的 `Disc` 候选仍按覆盖策略处理
  （LUX-886）。
- 刮削器角色过滤只在配置了具体角色时查询一次条目所属媒体库的角色；来源角色未知时保持原有放行
  行为。本地图始终优先，因此不提供“不使用本地图”的开关。
- 单集图片三选一：`SCRAPER_STILL` 使用在线剧照（写入 FANART），`LOCAL_SCREENSHOT` 使用 ffmpeg
  截图并跳过在线剧照，`NONE` 两者都不要。

首版不阻塞但数据模型需预留：

- 透明 Logo。
- 横幅 banner。
- 人物图。
- 章节缩略图。

### 3.9 合集

- 支持电影合集。
- 读取 TMDb collection 信息自动建立电影系列。
- 合集是逻辑实体，不移动或复制媒体文件。
- 合集成员仍受媒体库 ACL 约束。
- 自定义合集不是首个可用版本的阻塞项。

### 3.10 用户、会话和权限

> 专项设计与实施核对表：[Lux 用户管理设计方案](USER-MANAGEMENT-DESIGN.md)（2026-10-19；当前实施状态见 §5.4 与各 LUX 任务记录）。
> 覆盖账号生命周期、注册邀请、用户查询、权限预设、内容限制、播放控制、设备与活动七个模块。原模块八“外挂字幕权限”已于 2026-10-19 取消，不新增用户级字幕权限或字幕文件管理功能；现有字幕播放、媒体字幕属性编辑及扫描能力保持既有规则。
> 模块一至七的仓库实现与自动化核对已完成；Lucky、SMTP、FNOS/x86_64 和真实第三方客户端等未实测边界仍以专项设计 §5.4 为准。

- 第一次启动进入初始化引导。
- 第一个完成初始化的账户为管理员。
- 默认采用指定邮箱邀请注册；邀请用户完成邮箱验证、设置用户名和密码后激活。
- 管理员仍可直接创建用户，也可选择开启公开邮箱注册；公开注册默认关闭。
- 公开注册用户验证邮箱后进入待审批状态，经管理员批准后激活。
- 待邮箱验证或待审批的账户不能登录或访问媒体；模块二的实现还需提供有界请求频率限制和一次性验证凭证。
- 支持大量普通用户。
- 每个用户的进度、已看状态和收藏独立。
- 用户可以上传或替换账户头像；头像由服务端校验并持久化到 `/config/user-avatars`，同一账户在不同浏览器登录后可读取相同头像。
- 用户权限至少包括：
  - 媒体库访问模式明确为 `ALL`、`SELECTED` 或 `NONE`。`ALL` 可访问所有已启用媒体库；`SELECTED` 只可访问正向授权的媒体库；`NONE` 不可访问任何媒体库。升级前没有正向授权记录的旧账号迁移为 `ALL`，已有正向记录的账号迁移为 `SELECTED`；迁移不得改变现有账号的可见媒体。
  - 是否允许外网访问。
  - 是否允许使用下载功能。
  - 是否允许进入管理控制台。
- 内容分级和按标签控制属于后续阶段。
- 管理控制台的权限必须由服务端校验；隐藏前端菜单不等于授权。

### 3.11 首页、浏览和搜索

普通用户首页：

- 继续观看。
- 推荐轮播：服务端基于用户收藏、播放状态、播放活跃度、评分、发行年份新鲜度和媒体入库新鲜度，对可访问的已入库电影与剧集进行可解释的加权排序；按用户和 UTC 每日 02:00 批次，在 SQL 层按媒体类型分别取前 100 个高分电影与前 100 个高分剧集（避免单一类型因评分分布差异挤出另一类型），并补充最近 30 天内新入库或有新单集入库的未看资源前 40 条，通过确定性排名加权无放回抽样（衰减指数 `0.45`，不设首屏固定锚点）生成最多 7 个推荐：其中优先预留最多 2 个席位给近 30 天未看新入库/新更剧，其余席位从均衡主候选池抽取；同一批次保持稳定，跨批次更换推荐内容并对最近 21 个批次内已进入精选轮播的资源执行冷却避让（候选不足时按最久未展示优先自动回退）；冷启动时优先最近入库内容。基础权重保留无用户状态 `+35`、已看 `-35` 和未看完时的最近播放新鲜度最多 `+30`（已看条目不再叠加最近播放新鲜度加成）；发行年份按 UTC 当前年份计算，当年首播资源（`production_year >= 当年`）`+18`、上一年首播资源（`production_year = 上一年`）`+9`，而往年首播但持续更新的连载剧集按 `last_air_date` 年份给予温和加分（当年 `+6`、上一年 `+3`），避免长寿老剧压过当年新首播；入库新鲜度优先取含剧集最新可播单集时间的 `COALESCE(catalog_items.recent_added_at, media_items.added_at)`，最多 `+7`，每天衰减 1 分，7 天后为 0。移除“有用户状态且未看完”和“有播放进度且未看完”两项。评分采用分段线性映射抑制 9.0–10.0 虚高冷门片垄断：`0–8.5` 分按每分 `+5` 映射为最多 `+42.5`，`8.5–10.0` 分按每分 `+1` 映射为最多 `+1.5`（合计最多 `+44`），无评分时使用全部评分中位数；中位数持久化并固定 30 天。180 天内每个播放过该资源的不同用户 `+1`、最多 `+50`，候选池保留全部计分条目，每日精选抽样限制这类播放活跃度资源最多占 7 个结果中的 5 个（候选不足时放宽），并限制单一媒体类型最多占 4 个（候选不足时放宽）；每个当前收藏用户 `+5`、最多 `+50`，不设时间衰减。播放和收藏统计在每日批次刷新时物化，每日推荐批次历史保留最近 21 天，避免首页请求全量聚合；服务端与前端轮播缓存均绑定当前批次键，跨批次切换及前端长驻标签页回到前台或到达换批点时立即失效并拉取新批次。
- 用户有权访问的多个媒体库入口。
- 搜索入口。
- 普通搜索按逻辑资源返回电影和整剧，不把季度、单集作为默认结果；剧集层级在进入剧集详情后浏览。Emby 客户端明确通过 `IncludeItemTypes=Season` 或 `Episode` 搜索时，保留对应层级结果。
- 首页分区标题、精选轮播纯文字标题，以及媒体详情页的标题、原文名、标语和分区标题，在桌面与移动端使用随 Web 包分发的 Libre Bodoni 与 Noto Serif SC（Didone/宋体风格）；首页媒体卡片片名中文保持无衬线，英文可用 Libre Bodoni；不依赖设备预装字体，图片 Logo 不受影响。

媒体库浏览首版支持：

- 按媒体类型筛选。
- 按年份筛选。
- 按已看/未看筛选。
- 按收藏筛选。
- 按名称排序。
- 按最近添加排序。
- 按发行日期排序。
- 按评分排序。
- 所有列表分页并设置服务端上限；Emby `/Persons` 为兼容现有客户端的明确例外，接受任意正整数 `Limit`，由调用方自行承担请求超大结果集的资源成本。

后续能力：

- 演员、导演、制作公司等深度浏览。
- 全站排行榜和更复杂的内容相似度推荐。

### 3.12 播放进度

- 每个用户独立保存。
- 进度时间使用 Emby 兼容的 ticks 表示时，1 秒等于 10,000,000 ticks。
- 默认播放达到 95% 自动标记为已看；实际阈值由每个用户在个人设置中单独调整。
- 默认不足 2 分钟的进度不进入继续观看。
- 继续观看的最短进度由管理员在全局设置中调整；自动标记已看的百分比由用户在个人设置中调整。
- Lux Web 首页和 Emby Resume 按剧集聚合继续观看进度：同一剧有多条符合继续观看条件的单集时，只展示季号优先、集号其次最大的单集进度；并列时使用最近播放时间决胜。电影保持逐条显示。
- Lux Web 首页和 Emby Resume 在某剧最近播放的已看单集之后没有更靠后的合格未完成进度时，显示季号、集号顺序中其后的第一集未看且可播放单集；该单集没有进度时从 0 开始。
- Lux Web 继续观看卡片的电影首行显示片名和剩余时长，第二行显示年份；剧集首行显示剧名和剩余时长，第二行显示季集号与单集标题。第三行以自然的短句显示当前续看条目的最近播放时间；未知时间不显示该行，不把当前单集的播放时间描述成上一集完播时间。
- 收到播放开始、进度和停止事件时采用幂等更新。
- 客户端重复、乱序或延迟上报时，不允许进度无理由倒退；显式从头播放除外。
- 电影和单集达到已看阈值后自动标记为已看；季度在其全部未删除且可播放的单集均已看后标记为已看，剧集在其全部季度的可播放单集均已看后标记为已看。
- 季度或剧集没有未删除且可播放的单集时不自动标记；单集被取消已看后，相关季度和剧集重新按单集状态计算。

### 3.13 外网访问

- Lux 不实现公网穿透、UPnP 端口映射或自带证书签发。
- 外网通过 Tailscale、反向代理或用户域名接入。
- 网络代理设置是全局出站配置，支持 HTTP、HTTPS、SOCKS4、SOCKS4a、SOCKS5 和 SOCKS5h；可通过代理 URL 携带认证信息。
- 出站代理可使用 Lux 的统一配置或标准 `HTTP_PROXY`、`HTTPS_PROXY`、`ALL_PROXY`、`NO_PROXY` 环境变量；配置影响 TMDb、插件、图片和下载等出站请求。URL 型 `.strm` 的解析请求由 Lux 直连目标并绕过全局出站代理，但不代理客户端最终读取的媒体字节和入站反向代理。
- 管理员可在网络代理设置中检测 TMDb、百度、Google 和 Cloudflare 的逐站延迟，并查看通过 Cloudflare trace 获取的网络出口 IP 与国家/地区代码。
- 远程访问权限由用户策略 `can_remote_access` 控制。
- 本地与远程由统一的可信 `access-IP resolver` 判定。resolver 从连接对端（服务器中间件写入的 `peer`）开始，仅当当前跳点属于显式配置的可信代理网段、或容器内检测到的单一默认网关主机地址时，才读取完整 `X-Forwarded-For` 链并从右向左逐跳校验。解析出的客户端 IP 属于本地地址时为本地请求；其余地址为远程请求。
- 本地地址指 loopback `127.0.0.0/8`、`::1`、RFC1918 私网、IPv4 链路本地 `169.254.0.0/16`、IPv6 ULA `fc00::/7`、IPv6 链路本地 `fe80::/10` 及上述地址的 IPv4-mapped IPv6 形式，与 `user_access_rules::is_private_or_loopback` 保持一致。公网 IP 以及 Tailscale/CGNAT `100.64.0.0/10` 等非局域网地址一律视为远程。
- 未配置可信代理 CIDR、或连接对端不在可信代理内时，转发头被忽略并回退连接对端地址；原始 `X-Forwarded-For` 绝不单独用于远程访问判定。可信代理设置不可读或转发链畸形时失败关闭（返回 `503`），不回退放行。
- `can_remote_access` 在所有入口统一执行：Web 登录、Web session 与 CSRF 校验、用户级客户端令牌、共享管理员 API Key、管理后台、Emby 兼容登录与接口、Web 播放资源（签名直链、Range、HLS、字幕）、图片与下载端点，以及 `/api/v1/ws` 与 `/embywebsocket` 的握手和周期性重校验。远程登录被拒绝时撤销刚签发的凭证并返回 `403`；已登录的远程请求在下一次请求即被阻断，无需重新登录。
- Lux 展示的客户端 IP 仍按有效的 X-Forwarded-For、X-Real-IP、Forwarded 顺序读取；Forwarded 只采用首个代理元素的 for 参数，支持 IPv4、带方括号的 IPv6 和可选端口。转发 IP 缺失或无效时不把反代对端地址当作真实客户端 IP。HTTPS 判断仍读取 X-Forwarded-Proto，仅用于 Cookie 的 `Secure` 标记，不参与认证、授权或 ACL。
- 反向代理场景必须使用 HTTPS；用户名和密码登录协议本身不能替代 TLS。

### 3.14 管理与可观测性

管理员控制台至少显示：

- 可编辑的服务器名称、Lux 服务端版本和 schema 版本。
- 每个媒体库的条目数、路径和状态。
- 当前正在播放的会话，包括账户、媒体、海报、播放进度、设备、客户端、媒体来源和音视频轨道摘要。
- 播放会话持久化并展示 Emby 风格的 `Client`、`DeviceName`、`DeviceId`、`DeviceType` 和 `ApplicationVersion`；播放事件显式字段优先，缺失字段从认证头回填。
- `PLAYING` 或 `PAUSED` 会话超过 90 秒没有收到任何播放事件时，服务端按失活会话处理，不再出现在当前播放列表、Emby `GET /Sessions` 或 Web 当前播放状态中；客户端显式上报 `STOPPED` 仍立即生效。
- 最近的账户活动，包括登录、开始播放、暂停和停止播放事件；活动请求有可识别 IP 时记录并显示 IP，
  如果启用了 IP 归属地插件且已解析成功，则同时显示归属地和运营商信息。归属地沿用进程内短期缓存，
  不写入活动记录或日志。
- 实时监听状态。
- 当前扫描进度、扫描游标和预计剩余项。
- 最近一次增量扫描与全量校验时间。
- 后台任务队列、运行中任务和失败重试。
- 待处理、元数据匹配失败、NFO 回写失败和图片下载失败数量。
- 服务端版本、运行时间、数据库状态、磁盘可写状态。
- 管理仪表盘显示 Lux 容器自身的 CPU 使用率、内存使用量/限制、`/media` 挂载点空间使用量/可用量；这些指标只能来自容器 cgroup 和容器内 `/media` 文件系统，不得回退为宿主机整体资源。
- 结构化日志查看和下载。

首版不提供内置备份与恢复。配置和数据库通过 Docker 持久化卷由 NAS 自己备份。

### 3.15 外置插件与刮削器

- Lux 提供安全的插件注册表；插件以标准 `.zip` 插件包放入 `/config/plugins`，服务重启时扫描并加载。插件代码运行在受监督的独立进程中，不直接注入 Lux Rust 主进程。Lux 发布包和 Docker 镜像不包含任何现有插件实现、打包器或插件 ZIP。
- 插件商店使用可配置的 HTTPS 目录地址；目录返回插件元数据和包地址。默认目录源为 `https://github.com/Qoo-330ml/Lux-plugins`，Lux 将其解析为仓库 `main` 分支的 `index.json`；管理员可以在插件商店页面填写其他目录地址。
- 管理员从插件商店安装插件时，Lux 只下载目录声明的 `.zip` 包，限制大小、文件数量、路径、manifest、协议版本、平台入口和声明文件 SHA-256，并在校验成功后原子写入 `/config/plugins`；未经目录声明的地址不得作为下载目标。
- 首个独立插件为 `org.lux.tmdb`，由外部插件仓库发布。它提取 Emby `MovieDb.dll` 的 TMDb 行为，按 Lux 插件协议重写，并保留 Emby 风格的媒体类型、ProviderIds、ImageType、搜索结果和图片结果定义；上游 client、凭据和图片地址处理均只存在于插件进程。
- SDK v1 同时支持 `media_probe` 插件类型。`org.lux.strm-media-info` 只接收 Lux 宿主按单个任务提交的已校验 STRM 探测目标，按原始字符串调用 `ffprobe` 并返回受限的 format/stream 结果；插件不能访问 Lux 数据库、媒体根目录或任务对象，宿主负责并发、取消、恢复、结果落库和可选旁车写回。
- 只有已安装、已启用且可用的插件才能被媒体库选择或调度。插件可以声明自己的配置字段；没有配置项的插件不需要展开配置。TMDb 的 API Key、历史 Read Access Token、默认凭据和优先级由外置插件自己解释；Lux 只保存并传递该插件的专属配置文件，任何凭据都不返回 API 或写入日志。
- 媒体库的有序刮削器列表为空表示不进行在线刮削、只使用本地元数据；插件安装状态与媒体库选择、顺序和角色均持久化，服务重启后保持不变。对旧客户端继续返回首位 `scraperId`，新 Lux API 使用带有 `scraperId`、`position` 和 `role` 的有序列表。
- 片头片尾插件的 `libraryIds` 不再是媒体库归属配置；旧配置只用于一次性迁移到对应媒体库的
  `chapterSourceId`，迁移后调度只读取媒体库字段。
- 插件列表 API 必须分页并设置服务端上限。插件安装和媒体库刮削器选择必须经过管理员鉴权与 CSRF 校验。
- 全局策略的服务器设置不得返回任何凭据；插件凭据仍只在插件管理页面配置。播放进度阈值继续属于服务器设置，不在媒体库策略页重复管理。

### 3.16 章节与片头片尾

- 章节标记绑定具体 `media_source`，同一逻辑条目的不同版本分别保存。
- 当前唯一章节来源是片头片尾检测插件，只保存 Emby 兼容的隐藏标记 `IntroStart`、`IntroEnd` 和
  `CreditsStart`。不产生普通 `Chapter`，也不虚构 `CreditsEnd`；片尾区间延伸到媒体结束。
- Lux 不主动读取容器内嵌章节，现有本地媒体 `ffprobe` 不增加 `-show_chapters`。也不从 NFO 或 EDL
  导入普通章节；播放、详情和列表请求不得为章节打开媒体文件。
- 隐藏标记的权威运行时副本保存在数据库。Lux 不修改 MKV、MP4 或其他媒体容器，也不把检测结果默认写入
  NFO 或 EDL。
- Emby 条目 DTO 与 `PlaybackInfo.MediaSources` 按公开 `ChapterInfo` 形状返回章节：
  `StartPositionTicks`、可选 `Name`、可选 `ImageTag`、`MarkerType` 和 `ChapterIndex`。
- 自动片头片尾章节由独立 `chapter_detector` 插件提供。本地音频检测插件在后台对已校验的本地媒体运行
  ffmpeg/chromaprint；在线章节源插件只接收已保存的 provider ID、季号、集号和时长，从固定远程服务
  获取已标注结果。每个章节插件必须在 manifest 的 `supportedMediaSourceKinds` 中声明自己支持的
  `LOCAL_FILE`/`STRM_URL` 媒体源，宿主按声明筛选候选，不按插件 ID 推断。在线章节源可以声明两者，
  不读取媒体路径或 `.strm` 目标；指纹检测合同当前只能声明 `LOCAL_FILE`。两种插件都不能接收数据库
  或任务对象。
- 检测插件按季度批次比较至少两个可用分集，返回 `IntroStart`、`IntroEnd`、`CreditsStart` 候选。
  Lux 校验时间范围、顺序、数量和来源后原子替换 `provider_id` 等于该插件 ID 的隐藏标记；低置信度结果不落库。
- 媒体文件指纹变化时，旧检测标记失效；重新检测只在后台任务中发生。
- 检测标记不得改变媒体字节、直放 URL、运行时或用户播放进度。
- 章节来源状态按 `(media_source, plugin_id)` 持久化。新入库分集只有在本季达到门槛后才进入任务：本地 ffmpeg/chromaprint 来源至少 3 集，在线来源至少 1 集；本地新增单集可复用同季已保存的音频指纹上下文，不重复运行 ffmpeg。成功结果 30 天内不刷新；无结果 7 天后重试；失败 1 天后重试；媒体输入指纹或检测参数变化、管理员显式 `forceRefresh` 或任务重试会立即重新处理。
- 媒体库切换或清除 `chapterSourceId` 不删除历史来源标记；运行时输出只返回当前选择来源的标记，
  重新选择旧来源即可恢复其历史结果。混合库只对其中的 EPISODE 媒体条目输出片头片尾标记，电影条目不输出。

---

## 4. 明确不在当前范围

- `.strm` 的服务端 Remux、音频转码、视频转码、HLS 或媒体字节代理。
- 服务端字幕格式转换、字幕烧录、DRM 和多码率自适应 HLS。浏览器端对已授权本地文本字幕的临时、无写回 cue 归一化不属于服务端转换能力。
- Lux 宿主内置在线字幕搜索、字幕下载或 OCR（ADR-055 插件平台 v2 已向外部独立进程插件开放 `subtitle.*` 扩展插槽，由用户显式安装启用，不进入核心宿主）。
- 直播电视、DVR、DLNA、Chromecast 控制。
- 未经插件包格式、路径、manifest、文件哈希、权限声明和独立进程监督的任意外部代码执行。
- Emby Connect、Quick Connect 或官方云账户。
- 公网穿透、自动端口映射和自动证书申请。
- 音乐库、照片库、有声书库和游戏库。
- 完整复刻所有 Emby API。
- 绕过 Emby Premiere、客户端付费或授权机制。
- 使用 Emby 的商标、图标、网页资产或服务端源代码。
- 内置备份恢复。
- 无管理员资源策略、并发上限、临时目录配额和低磁盘保护的无限制在线转码。

---

## 5. 非功能需求和性能目标

### 5.1 基准环境

正式性能报告必须记录真实硬件，不允许只写“很快”。初始参考环境：

- x86_64 飞牛 NAS。
- 4 核 CPU 或更高。
- 8 GB 内存。
- 媒体位于 NAS HDD。
- Lux 配置目录和 SQLite 数据库位于本机 SSD 或 NAS 本机文件系统，不放在 SMB/NFS 网络挂载上。
- 测试数据至少 10,000 部电影、50,000 集剧集，包含 NFO、图片、外挂字幕和一部分多版本。

### 5.2 API 服务级目标

在数据库已预热、单页 50 条、扫描任务同时运行的情况下：

| 场景 | 目标 |
|---|---:|
| 登录后首页聚合 | p95 小于 400 ms |
| 单媒体库首屏 | p95 小于 300 ms |
| 标题/别名搜索 | p95 小于 500 ms |
| 单条详情 | p95 小于 200 ms |
| 继续观看 | p95 小于 300 ms |
| 图片命中本地缓存 | p95 小于 150 ms，不含网络传输时间 |
| API 错误率 | 小于 0.1%，不含合法 4xx |
| 扫描期间前台 p95 | 不超过空闲时 2 倍，并保持小于 1 秒 |

这些目标不是用单个开发者电脑的偶然结果验收，必须使用可重复的基准脚本。

### 5.3 扫描目标

- 文件事件经防抖后 10 秒内进入队列。
- 排除 TMDb 网络等待，单个新增电影或剧集目录通常在 60 秒内出现在索引中。
- 未变化文件不得重复运行 ffprobe、解析 NFO 或下载图片。
- 全量校验可暂停、恢复和取消。
- 服务重启时，遗留的未完成扫描作业标记为 `CANCELLED`；持久化游标只用于同一进程内的批次提交和
  管理员主动重试，不作为重启后的自动恢复依据。
- 全量校验期间首页继续读取上一份稳定快照；Manifest 差异按有界事务提交，只有全部可用根路径发现完成、差异安全应用和缺失确认完成后才原子替换首页快照。其他列表查询只读取已提交的数据库批次。
- 临时挂载失效不得立刻删除整个媒体库；先标记根路径不可用并暂停删除判定。

### 5.4 资源目标

- 空闲常驻内存目标小于 300 MB。
- 默认扫描时常驻内存目标小于 750 MB。
- 所有后台队列有界；队列满时合并事件或施加背压，不无限增长。
- 元数据补全使用独立的网络 I/O 并发策略：SQLite 和 PostgreSQL 的 worker 默认并发均为 4；`FILL_MISSING` 另有 4 路进程级上限，所有元数据 worker 的进程全局硬上限为 16。前台 p95、CPU 或内存压力升高时按 1/2、1/4 降档，默认值不是强制启动数。该限制独立于 TMDb 插件自身最多 16 路并发和每秒最多 32 次请求。
- ffprobe 自动进程预算为 `ceil(effective_cpu_cores × 4)`，范围 1 至 512；没有 cgroup 限额时使用标准库
  `available_parallelism`，Linux 可见的 v1/v2 quota 与 cpuset 共同取较小容量。新库将自动预算写入每库设置；
  已有每库配置保留，但运行时不能超过进程预算。`LUX_PROBE_CONCURRENCY` 数值覆盖自动进程预算。
  本地 ffprobe 的活动并发从约有效 CPU 核数起步，后续仅依据成功完成速率试探和回退，并结合近期前台延迟及内存保护；
  CPU 使用率不参与 probe 控制，进程全局硬上限为 512。ffprobe 只处理本轮 fingerprint 变化或新增的 source，未变化 source 不得重复探测；首次播放触发的单源探测只针对仍为 `PENDING` 的本地 source，成功后状态变为 `READY`，不会再次探测。
- TMDb 请求必须经过 `org.lux.tmdb` 插件；插件统一限制最多 16 个并发请求、每秒最多发起 32 次请求，并实现指数退避和抖动。
- SQLite 写事务短小，批次默认 100 至 500 项；禁止把整个库放入单个事务。

### 5.5 可靠性

- 进程异常退出后数据库保持可打开。
- 数据库迁移可重复运行并有版本记录。
- 扫描任务和元数据任务幂等。
- NFO 和图片回写失败不会破坏原文件。
- 单个坏 NFO、损坏媒体或 TMDb 错误只影响对应条目。
- 正常关机等待正在提交的小事务完成，并停止接收新任务。

---

## 6. 技术栈

### 6.1 核心服务端

- Rust stable，仓库提交 rust-toolchain.toml 固定工具链。
- Tokio：异步网络、定时器、进程和有界通道。
- Axum：HTTP 路由、中间件和请求提取。
- Tower / tower-http：追踪、压缩、超时、请求 ID、CORS 和静态文件。
- Serde / serde_json：Lux API 与 Emby 兼容 DTO。
- SQLx（SQLite + PostgreSQL）：双后端异步数据库访问与内嵌迁移；SQL 集中在 `src/storage/`，通过 `scripts/check-migration-parity.py` 与 `scripts/check-backend-branches.py` 保证双后端一致。
- quick-xml：宽容读取和写入 NFO。
- notify：Linux inotify 实时监听；无法可靠监听时回退 PollWatcher 或定时校验。
- reqwest + rustls：Lux 自身需要的 HTTPS 请求；TMDb/豆瓣 HTTPS client 属于各自外置插件，不属于 Lux 核心依赖。
- tracing / tracing-subscriber：结构化日志。
- argon2：密码哈希，使用 Argon2id。
- uuid：内部 ID，优先 UUIDv7；Emby DTO 只暴露字符串。
- ffprobe：本地媒体由核心服务用于技术信息、时长和内嵌轨道；片头片尾指纹由独立章节检测后台任务提取，核心服务不读取容器内嵌章节。`.strm` 远程媒体只能由管理员显式创建的后台任务通过受监督的 `media_probe` 插件探测，不得进入用户请求路径。

依赖版本不在本文档写死。项目初始化时选择当前稳定版本并提交 Cargo.lock；升级必须单独执行、单独验证。

### 6.2 Web

核心服务端全部使用 Rust。Web 前端采用（ADR-006）：

- React 19 + TypeScript。
- Vite + Vitest + jsdom（单元测试）与定向浏览器冒烟脚本（`scripts/*-smoke.mjs`）。
- TanStack Query 与 TanStack Virtual。
- React Router。
- 自有 `LuxPlayer`（基于原生 HTML `<video>`、`hls.js` 与受控客户端解码回退）。
- Rust DTO → TypeScript 绑定由可选 `ts-bindings` feature 与 `scripts/generate-api-types.sh` 生成，并由 `scripts/check-api-types.sh` 守门。

### 6.3 数据库选择

首次安装引导允许管理员在以下两种后端中选择：

- 内置 SQLite：单文件 `/config/lux.db`，开启 WAL、外键、busy_timeout，并在后台执行受控 checkpoint。
- 外部 PostgreSQL：管理员提供已运行的 PostgreSQL 连接信息，Lux 只负责验证连接、运行迁移和使用该数据库，不负责启动或管理 PostgreSQL 服务。

默认仍推荐内置 SQLite，因为 Lux 首版是单实例、前台高读、后台短批量写入的 NAS 服务，60,000 级媒体条目在合理容量内。外部 PostgreSQL 面向需要更高并发写入、集中数据库管理或已有 PostgreSQL 基础设施的部署。

数据库选择只发生在首次初始化、创建第一个用户之前。选择 PostgreSQL 并测试成功后，Web 初始化页提供一次性的“重启 Lux”操作；Lux 在同一容器内优雅关闭并重新执行服务进程，启动时运行 PostgreSQL migrations，再继续管理员初始化。当前版本不支持已初始化实例在线切换后端，也不自动执行 SQLite 到 PostgreSQL 的数据迁移；后续如需迁移，必须提供显式导出、导入和回滚流程。

限制：

- SQLite 数据库文件必须位于容器本机持久化卷，不得放在 SMB/NFS 上。
- PostgreSQL 地址、用户名和密码属于敏感配置，不得进入日志、普通 API 响应或错误详情。
- PostgreSQL 连接失败时不得自动回退到 SQLite，避免形成两套数据。
- SQLite 和 PostgreSQL 必须各自从空数据库运行完整 migration；搜索实现可以使用后端专用索引，但不得改变 Lux API 语义。
- 数据库连接池默认上限为 SQLite 8、PostgreSQL 8；`LUX_DB_MAX_CONNECTIONS` 可在 1-100 范围内覆盖当前进程的后端连接池上限，未设置或为空时使用默认值，其他非法值必须在启动时报告配置错误。SQLite 增加连接不会改变单写者约束，PostgreSQL 部署还必须确保数据库实例和账号的连接配额足够。
- 本地文件索引并发默认 4 路；Docker 镜像和 Compose 默认注入 `LUX_SCAN_CONCURRENCY=4`、`LUX_FFMPEG_CONCURRENCY=2`。ffprobe 默认按有效 CPU 容量自动设置进程预算为 `ceil(CPU 核数 × 4)`，上限 512；Compose 未设置 `LUX_PROBE_CONCURRENCY` 时传空值启用自动预算。活动并发从约 CPU 核数起步，再按本地 ffprobe 成功完成速率自适应调整；首页延迟或 cgroup 内存压力升高时保护性降档，不依赖 CPU 使用率。管理员可通过 `LUX_PROBE_CONCURRENCY` 显式覆盖预算。`LUX_SCAN_CONCURRENCY` 只限制同一时刻活动的文件扫描任务/扫描工作项上限，不是 Tokio runtime 使用的 OS 线程总数；`LUX_PROBE_CONCURRENCY` 和 `LUX_FFMPEG_CONCURRENCY` 独立控制 ffprobe 和 ffmpeg 子进程。`LUX_SCAN_CONCURRENCY` 的范围为 1-1024，`LUX_PROBE_CONCURRENCY` 为 1-512，`LUX_FFMPEG_CONCURRENCY` 为 1-4；设置扫描环境变量后优先于媒体库保存的 `scanConcurrency`。非容器部署未设置扫描环境变量时，新建媒体库索引默认 4 路，SQLite 入库继续遵循单写者约束。

### 6.4 Docker

- 生产镜像为多阶段构建。
- 运行时包含 luxd、Web 静态资源、Jellyfin `jellyfin-ffmpeg7` v7.1.4-3 和必要 CA 证书；不安装普通 Debian `ffmpeg`。
- 以 root 用户运行，使 bind-mounted NAS 目录无需 PUID/PGID 交接或递归修改所有权即可读写。
- /config 为可写持久化卷。
- 媒体目录必须按需求以读写方式挂载，因为 Lux 要回写 NFO 和默认图片；媒体目录中的本地资源仍需可读。
  元数据策略可选择额外将 Lux 管理的 NFO 和图片写入 /config/metadata/library。
- 默认容器端口建议 8097，避免与现有 Emby 的 8096 冲突；可通过环境变量修改。

---

## 7. 总体架构

Lux 采用模块化单体：一个 Rust 宿主进程（`luxd`）、可配置的 SQLite 或外部 PostgreSQL 存储、一个同源 Web 静态前端、多个有界后台 worker，以及按 ADR-055 运行在受监督独立进程中的外置插件。Cargo Workspace 同时包含共享插件协议库（`crates/lux-plugin-protocol`）和插件开发 CLI（`crates/lux-plugin-cli`）。

~~~text
VidHub / SenPlayer / Infuse             Browser
              |                           |
              | Emby-compatible API       | Lux /api/v1 + Web
              +-------------+-------------+
                            |
                      Axum HTTP Server
                            |
             +--------------+---------------+
             |                              |
       Emby Compatibility              Lux API / Web
          DTO + Routes                 DTO + Routes
             |                              |
             +--------------+---------------+
                            |
                    Application Services
     auth / catalog / playback / users / metadata / plugins
                            |
        +-------------------+--------------------+
        |                   |                    |
   Storage Layer      Background Workers    Supervised Plugins
 (SQLite / Postgres)  (scan/probe/image/    (Plugin Platform v2
                       HLS/writeback)        stdin/stdout RPC)
        |                   |                    |
        +-------------------+--------------------+
                            |
                  NAS paths and .strm files
~~~

### 7.1 模块边界

以下依赖方向由 [`scripts/check-arch-boundaries.py`](../scripts/check-arch-boundaries.py) 在 CI 中自动强制检查：

- `src/domain/`：纯叶子领域模型与核心规则，不依赖其他内部模块。
- `src/clock.rs`、`src/security.rs`：纯叶子工具模块。
- `src/config/`、`src/network.rs`：配置、环境变量、出站代理与网络边界，不向上依赖 `api`/`application`/`auth`/`storage`。
- `src/storage/`：SQLite/PostgreSQL 双后端 repository、事务、迁移与后端分支封装（允许清单见 `docs/backend-branches.json`），不向上依赖 `api`/`application`/`auth`。
- `src/auth/`：密码、会话、令牌与访问策略辅助。
- `src/application/`：用例编排、扫描/索引、元数据/NFO/图片、播放会话、任务调度、插件宿主运行时与权限校验；不向上依赖 `api`，也不直接按 `DatabaseBackend::` 分支。
- `src/api/`：Axum 路由、提取器、中间件与 DTO 映射（Lux `/api/v1` 与 Emby 兼容层分离）；禁止导入 `sqlx`，并受 `.database()` 棘轮上限约束，持续向 `src/application/` 收口。
- `src/observability/`、`src/discovery.rs`、`src/library.rs`：结构化日志、健康观测、局域网发现与库级基础工具。

HTTP handler 不写 SQL，不执行全库扫描，不直接调用外部刮削器；只完成协议解析、边界验证、调用 application service 和 DTO 映射。

### 7.2 并发与背压

- HTTP 请求、文件扫描、ffprobe、TMDb、图片下载和 NFO 回写使用不同并发配额。
- 元数据任务最多使用 16 路有界 worker；同一插件进程通过 request ID 多路复用 pending RPC，允许不同媒体条目的请求并行执行。
- 所有通道使用有界容量。
- 同一路径事件以路径为键合并。
- 同一媒体条目同一时刻最多有一个元数据匹配或写回任务。
- 前台读查询使用独立连接池配额。
- 数据库写入通过短事务和必要的写协调器减少 SQLITE_BUSY。
- 任何 CPU 或阻塞文件任务不得长时间占用 Tokio 核心 worker；使用 spawn_blocking 或专用线程池。

---

## 8. 项目结构

当前仓库结构：

~~~text
lux/
├── AGENTS.md                   # 工程护栏与协作工作流（CLAUDE.md 符号链接至此）
├── Cargo.toml                  # Workspace 根配置（luxd + crates/*）
├── Cargo.lock
├── rust-toolchain.toml
├── rustfmt.toml
├── clippy.toml
├── .env.example
├── Dockerfile
├── compose.yaml
├── crates/
│   ├── lux-plugin-protocol/    # 共享插件 manifest/RPC/Schema 协议库
│   └── lux-plugin-cli/         # 插件开发/校验/模拟调测 CLI
├── migrations/                 # SQLite 迁移（与 migrations-postgres 成对校验）
├── migrations-postgres/        # PostgreSQL 迁移
├── schemas/                    # 导出的插件 JSON Schema
├── src/
│   ├── main.rs / lib.rs
│   ├── api/                    # Lux /api/v1 与 Emby 兼容层路由和 DTO
│   ├── application/            # 服务编排、扫描、元数据、播放、调度、插件宿主
│   ├── auth/
│   ├── config/
│   ├── domain/
│   ├── observability/
│   ├── storage/                # SQLite / PostgreSQL 双后端存储层
│   └── clock.rs / discovery.rs / library.rs / macros.rs / network.rs / security.rs
├── tests/
│   ├── common/ & fixtures/
│   ├── <group>/main.rs         # 12 个领域分组集成测试 target（见 docs/TEST-TARGETS.md）
│   └── <standalone>.rs         # 8 个必须独占进程的集成测试 target
├── web/
│   ├── package.json            # React 19 + Vite + Vitest
│   ├── pnpm-lock.yaml
│   ├── src/                    # app / components / features / lib（含 api/generated）
│   └── tests/
├── scripts/                    # lux-env.sh、check-all.sh、边界/迁移/类型校验与冒烟脚本
├── tools/                      # catalog-fixture、compatibility-probe、各类校验器单测
└── docs/
    ├── LUX-DEVELOPMENT.md      # 现行产品与架构规格
    ├── TEST-TARGETS.md         # 窄测试与分组指南
    ├── COMPATIBILITY.md
    ├── PERFORMANCE.md
    ├── BUILD-OUTPUT-LOCATIONS.md
    ├── API-TYPES-SYNC.md
    ├── PLUGIN-SDK.md / PLUGIN-DEVELOPER-GUIDE.md
    ├── migration-map.json / backend-branches.json
    ├── decisions/              # ADR-001 至 ADR-055+
    └── archive/                # LUX-000–LUX-919 历史任务归档
~~~

---

## 9. 开发命令

运行任何构建或测试命令前，必须先在同一 shell 中加载外置盘环境（详见 §9.1）：

~~~bash
source scripts/lux-env.sh

# Rust 工作区构建与窄测试（迭代期）
cargo build --workspace --locked
cargo test --locked --test <group> <module>::
cargo test --locked --lib <module-or-filter>
cargo test --locked -p lux-plugin-protocol -p lux-plugin-cli --all-targets

# 格式、静态分析与全量测试（收口期）
cargo fmt --all -- --check
cargo clippy --workspace --locked --all-targets --all-features -- -D warnings
cargo test --workspace --locked --all-targets

# 架构边界、双库迁移、后端分支与 API TS 类型校验
python3 scripts/check-arch-boundaries.py
python3 scripts/check-migration-parity.py
python3 scripts/check-backend-branches.py
scripts/check-api-types.sh
scripts/check-proxy-config.sh

# Web 安装、单测与构建
pnpm --dir web install --frozen-lockfile
pnpm --dir web test
pnpm --dir web build

# 本地开发
cargo run --bin luxd
pnpm --dir web dev

# 发布前完整门禁（整合以上全部 Rust / Python / Shell / Web 检查）
./scripts/check-all.sh

# Docker
docker compose build
docker compose up
~~~

本地开发时由 Vite（`http://127.0.0.1:5173`）提供 React Web 页面；Rust 服务只从 `web/dist` 或显式配置的
`LUX_WEB_DIR` 提供静态文件。需要从 Rust 服务同源访问 Web 页面时，先运行 `pnpm --dir web build`。

`scripts/check-all.sh` 不隐藏错误、不自动修改工作树文件。

### 9.1 构建产物和临时文件位置

本项目位于外置盘 `/Volumes/Toshiba/mywork/Lux`，构建空间充足；内置 SSD 长期只剩 20–30 GiB，
承载 GB 级增量构建和测试临时数据时会持续高 I/O 并令整机卡死。因此：

- 所有构建产物、缓存、测试 fixture、基准工作目录、日志和截图必须写在项目文件夹内：
  Rust 用 `target/`，Web 用 `web/node_modules/`、`web/dist/`，临时数据统一用 `.tmp/`。
- 禁止把项目文件、构建输出或实验目录写到 `/tmp`、`/private/tmp`、`/var/tmp`、
  `/var/folders`、`~/Library/Caches`、`~/.cache` 等内置盘位置。
- 运行上述任何命令前先加载 `scripts/lux-env.sh`，它导出 `CARGO_TARGET_DIR`、`TMPDIR`、
  `SQLITE_TMPDIR`、`XDG_CACHE_HOME`、`PNPM_HOME`、`PLAYWRIGHT_BROWSERS_PATH` 到项目目录。
- 新建脚本的临时目录使用 `mktemp -d "${LUX_ROOT}/.tmp/<用途>.XXXXXX"`，不用裸 `mktemp -d`。
- Docker 构建缓存位于 Docker Desktop 虚拟磁盘映像内，大规模构建前先把映像迁到外置盘或构建后
  `docker builder prune -af`，不要用 `/private/tmp` 存放 build context 或导出镜像。

完整规则、各工具落盘位置、验证命令和清理流程见 `docs/BUILD-OUTPUT-LOCATIONS.md`。

---

## 10. 代码风格和工程边界

### 10.1 Rust 风格

- rustfmt 为唯一格式规范。
- clippy 警告视为错误。
- 生产代码禁止随意 unwrap、expect 和 panic。
- 错误在模块边界转换，并保留可诊断 cause。
- 领域 ID 使用新类型，避免 UserId、ItemId、LibraryId 混用。
- 公共函数和兼容 DTO 有文档。
- async 函数中不得直接进行长时间阻塞 I/O。
- SQL 只出现在 storage 模块。
- 文件路径永远使用 Path/PathBuf，不把未验证用户文本直接拼接成路径。

示例：

~~~rust
pub async fn get_item(
    service: &CatalogService,
    actor: &Actor,
    item_id: ItemId,
) -> Result<MediaItem, CatalogError> {
    let item = service.repository().find_item(item_id).await?
        .ok_or(CatalogError::NotFound(item_id))?;

    service.authorizer().ensure_can_view(actor, &item)?;
    Ok(item)
}
~~~

### 10.2 API 风格

- Lux 自有 API 使用 /api/v1。
- Lux API JSON 字段采用 camelCase。
- Lux API 错误统一为：

~~~json
{
  "error": {
    "code": "LIBRARY_PATH_NOT_WRITABLE",
    "message": "媒体目录不可写",
    "requestId": "..."
  }
}
~~~

- Emby 兼容 API 必须遵循 Emby 的路由、字段名、状态码和可观察行为，不强行套用 Lux 错误格式。
- 输入和输出 DTO 分离。
- 所有列表端点分页并设置上限；Emby `/Persons` 按兼容合同接受任意正整数 `Limit`，不额外施加服务端上限。
- 添加字段优先，删除或改变类型必须写兼容性 ADR。

### 10.3 永远执行

- 行为变更、协议修改与缺陷修复必须配套自动化测试；内部重构与性能优化分别依赖回归测试、边界检查与可复现度量。
- 迭代期跑最窄测试目标，收口期执行格式、Clippy、相关边界/同步脚本与完整检查。
- 所有外部输入在边界验证。
- 第三方刮削响应、NFO XML、ffprobe JSON 均视为不可信数据。
- 兼容性结论必须记录客户端版本、请求和实际结果。
- 数据库结构变化必须成对更新 SQLite 与 PostgreSQL 迁移，并登记 `docs/migration-map.json`。

### 10.4 必须先询问

- 增加大型核心依赖或替换框架。
- 改变数据库核心关系。
- 改变 NFO 写回格式。
- 破坏 Emby API 已验证的响应字段或状态码。
- 突破 `.strm` 直连边界或引入无界转码、云服务、遥测、外部云账户。
- 引入内置备份恢复、直播/DVR 或超出范围的媒体库大类。

### 10.5 永远禁止

- 提交密码、用户 TMDb/豆瓣 token、真实 .strm URL 或用户数据；第三方 provider 凭据只能通过受保护的插件配置或 secrets 注入，绝不写入 API、日志或版本库。
- 在日志中输出访问令牌、Cookie、完整查询令牌或 .strm 地址。
- 为了通过测试删除失败测试或降低断言。
- 在媒体扫描时加载整个库到内存。
- 在 API 请求中同步执行全库扫描。
- 复制 Emby 服务端代码、品牌资产或冒充官方 Emby Server。
- 实现绕过付费客户端或 Emby Premiere 的逻辑。

---

## 11. 核心数据模型

下表是逻辑模型，具体 SQL 在实现任务中确定。所有表包含必要的 created_at、updated_at，并使用 UTC。

### 11.1 身份和权限

#### users

- id
- username_normalized，唯一
- display_name
- password_hash
- is_disabled
- is_admin
- can_manage_server
- can_remote_access
- can_download
- created_at
- last_login_at

#### user_library_access

- user_id
- library_id
- can_view
- 唯一键 user_id + library_id

#### access_tokens

- id
- token_hash，只存哈希
- user_id
- device_id
- client_name
- device_name
- client_version
- device_type，可空；客户端平台（例如 `macOS`、`Windows`），旧令牌为空
- created_at
- last_seen_at
- revoked_at

#### user_item_state

- user_id
- item_id，指向逻辑媒体条目
- position_ticks
- is_played
- is_favorite
- play_count
- last_played_at
- version，用于并发更新
- 唯一键 user_id + item_id

### 11.2 媒体库与路径

#### libraries

- id
- name
- kind：MOVIE、SERIES、MIXED
- cover_image_path，可空，指向配置目录下由服务端生成的封面文件名
- cover_image_content_type，可空
- cover_image_size，可空
- cover_image_tag，可空
- is_enabled
- realtime_watch_enabled，默认开启；关闭后不创建该媒体库根目录的实时文件监控
- incremental_schedule（兼容保留，始终为空，不参与调度）
- reconciliation_schedule
- metadata_schedule，首版可为空或手动
- realtime_metadata_auto_match_enabled，默认开启；仅控制实时增量扫描完成后的受影响条目 `FILL_MISSING` 自动补全，不控制实时监听本身
- scan_concurrency
- probe_concurrency
- last_scan_at

#### library_scrapers

- library_id
- scraper_id
- position：从 0 开始，位置 0 必须是 `PRIMARY`
- role：`PRIMARY`、`SUPPLEMENT`、`BACKUP` 或 `BOTH`
- created_at、updated_at
- 唯一键 library_id + scraper_id 和 library_id + position

`libraries.scraper_id` 作为旧 API/旧任务配置的兼容镜像，始终等于 position 0 的 scraper ID；新代码以
`library_scrapers` 为事实来源。历史单值配置迁移为 position 0、`PRIMARY`。

#### library_roots

- id
- library_id
- canonical_path
- display_path
- is_available
- is_writable
- last_checked_at
- unavailable_since
- scan_cursor

同一路径不得重复加入同一媒体库。跨库重复路径必须警告，因为会产生重复条目。

### 11.3 文件和逻辑媒体

#### filesystem_entries

- id
- library_root_id
- relative_path
- entry_kind
- size
- modified_at
- inode，可空且不作为唯一身份
- fingerprint
- last_seen_generation
- is_missing

#### media_items

- id
- library_id
- item_type：MOVIE、SERIES、SEASON、EPISODE、BOX_SET、FOLDER、UNRESOLVED
- parent_id
- series_id
- season_number
- episode_number
- absolute_number，可空
- title
- sort_title
- original_title
- overview
- production_year
- premiere_date
- runtime_ticks
- provider_ids_json
- metadata_provenance_json
- locked_fields_json
- identification_status：LOCAL_CONFIRMED、ONLINE_CONFIRMED、PENDING、FAILED
- added_at
- removed_at，可空

查询热字段必须是独立列，不得只存在 JSON 中。provider ID、别名和人物关系使用关联表或生成列支持索引。

#### media_sources

- id
- item_id
- source_kind：LOCAL_FILE、STRM_URL
- filesystem_entry_id
- edition_name
- quality_label
- container
- size
- bitrate
- duration_ticks
- external_url：兼容字段；对 `.strm` 保存首个非空原始目标
- strm_target_kind：可空，URL、PATH、OPAQUE、EMPTY；旧数据为空时按原始目标词法回退
- is_default
- probe_status

根据已确认需求，.strm URL 需要保留并可用于播放。首版按明文保存，因为有权限的客户端仍需看到原始 Path；播放时 `DirectStreamUrl` 使用 Lux 入口，由 Lux 用播放器 User-Agent 解析有限重定向后返回 307，媒体字节不经过 Lux。必须保证数据库文件权限和日志脱敏。

#### media_streams

- id
- media_source_id
- stream_index
- stream_type：VIDEO、AUDIO、SUBTITLE
- codec
- language
- title
- is_default
- is_forced
- is_external
- external_path
- width、height、channels 等技术字段

#### media_chapters

- id
- media_source_id
- start_position_ticks
- name，可空；隐藏标记默认不设置名称
- marker_type：INTRO_START、INTRO_END、CREDITS_START
- chapter_index：同一媒体源内稳定、从 0 开始
- provider_id：检测插件 ID，非空
- confidence：范围 0 到 1，非空
- created_at、updated_at
- 唯一键 media_source_id + provider_id + marker_type

同一插件对同一媒体源最多保存三个章节标记。读取始终按 `start_position_ticks`、标记优先级和 ID
稳定排序；检测插件只能替换自己生成的隐藏标记。当前不保存容器章节、普通章节或手工章节。

#### danmaku_tracks

- id
- media_source_id
- relative_path：相对媒体库根路径的同名 `.xml` 旁车路径
- format：首版固定 XML
- provider
- provider_anime_id，可空
- provider_episode_id，可空
- fingerprint
- status：READY、MISSING、INVALID、FAILED
- last_checked_at
- created_at
- updated_at

#### danmaku_match_jobs

- id
- library_id
- overwrite
- concurrency
- status：PENDING、RUNNING、COMPLETED、FAILED、CANCELLED
- total_count
- processed_count
- success_count
- skipped_count
- failed_count
- error
- created_at、started_at、finished_at、updated_at

#### danmaku_match_job_items

- id
- job_id
- media_source_id
- status：PENDING、RUNNING、MATCHED、WRITTEN、SKIPPED、FAILED、CANCELLED
- provider_anime_id，可空
- provider_episode_id，可空
- error_code，可空
- error_message，可空且必须脱敏
- attempts
- updated_at

### 11.4 元数据和图片

#### item_aliases

- item_id
- alias
- language
- alias_normalized

#### item_images

- id
- item_id
- image_type
- index
- local_path
- width
- height
- file_size
- content_tag
- source
- source_url，可空；在线图片写入时用于跨主/备用/补充来源按 URL 去重
- language

#### collections / collection_items

- collection item 本身也可作为 media_items 的 BOX_SET。
- collection_items 保存合集与电影关系、排序和来源。
- 自动合集来源记录 TMDb collection ID。

#### metadata_candidates

- item_id
- provider
- provider_id
- candidate_json
- score
- status
- expires_at

### 11.5 任务与状态

#### jobs

- id
- job_type
- library_id，可空
- item_id，可空
- dedupe_key
- state：QUEUED、RUNNING、RETRY_WAIT、SUCCEEDED、FAILED、CANCELLED
- priority
- progress_current
- progress_total
- cursor_json
- attempt
- max_attempts
- next_run_at
- last_error_code
- last_error_summary
- created_at、started_at、finished_at

#### scheduled_task_configs

- owner_type：GLOBAL、LIBRARY
- owner_id
- task_type
- task_name、task_description
- source_type：SYSTEM、PLUGIN
- plugin_id（可空）
- cron_or_interval
- is_enabled
- resource_limit_json

#### scheduled_task_plans

- id
- task_type
- plan_name
- task_name、task_description
- source_type：SYSTEM、PLUGIN
- plugin_id，可空
- cron_or_interval，可空
- is_enabled
- resource_limit_json
- scope_type：GLOBAL、LIBRARY
- is_default
- created_at、updated_at

#### scheduled_task_plan_libraries

- plan_id
- library_id
- created_at

同一任务类型下，一个媒体库只能属于一个 `LIBRARY` 作用域的执行计划。`scheduled_task_configs.plan_id`
作为旧媒体库级配置到执行计划的镜像关系；旧 API 继续可读写，但执行计划更新必须同步镜像。

#### job_events

- job_id
- level
- event_code
- message
- details_json，必须脱敏
- created_at

### 11.6 搜索

- SQLite FTS5 索引标题、排序标题、原始标题和别名。
- 中文首版可使用 unicode61 tokenizer；必须通过真实中文片名测试。
- 年份、类型、库、已看和收藏通过关系表/普通索引过滤，不塞进全文字符串。
- 搜索结果先做权限过滤，再返回。
- FTS 索引由数据库事务或可靠 outbox 同步，不能长期漂移。

---

## 12. 扫描与索引设计

### 12.1 两类独立任务

文件索引任务：

- 实时监听触发的局部增量扫描。
- 实时事件只读取和比较受影响文件；不得因为单文件事件遍历整个媒体库。
- 管理员手动扫描指定媒体库或目录。
- 每个库独立频率的全量调和，用于兜底实时事件丢失或索引与文件系统不一致。
- 实时增量任务可以在全量调和运行期间持久化入队；文件扫描锁仍保持容量为 1，但全量任务在检测到待处理实时任务时于当前批次结束后让出锁，实时增量任务优先领取下一批。

在线元数据任务：

- 新条目缺失字段时触发。
- 管理员手动刷新缺失字段。
- 管理员重新匹配元数据条目。
- 与文件全量调和完全分离。

### 12.2 增量事件流程

~~~text
inotify/notify event
  -> 路径规范化
  -> 防抖和同路径合并
  -> 找到最近的媒体边界目录
  -> 建立带 dedupe_key 的持久任务
  -> 比较文件指纹
  -> 只解析变化文件
  -> 小批量事务更新索引并登记受影响 source/item 目标
  -> 后台 ffprobe 只消费本次任务中新增/变化的本地 source；不探测全库或 `.strm`
  -> 按独立策略安排本地 NFO/图片、在线元数据和定向 `.strm` 插件探测
~~~

媒体边界示例：

- 电影库：电影目录或单文件。
- 剧集库：剧集目录、季度目录或受影响的单集。
- 混合库：先判断存在 tvshow.nfo 或明确季集命名，再选择边界。

### 12.3 文件指纹

快速指纹至少包含：

- 规范化相对路径。
- 文件大小。
- 修改时间，使用足够精度。
- 可用时包含 inode/device，但不能依赖其稳定性。

对时间戳不可靠的文件系统，可选计算文件头尾小片段哈希。首版不对所有大文件做全文件哈希。

### 12.4 全量调和

全量调和仍需要遍历目录，这是无法消除的 O(n) 操作。Lux 的优化目标是：

- 只做 readdir/stat 和指纹比较。
- 未变化项不做 NFO 解析、ffprobe、TMDb 或图片处理。
- 每批保存扫描 generation 和游标。
- 可暂停和恢复。
- 低优先级运行。
- 根路径不可用时停止删除判定。
- 本轮完整看到根路径后，才将未出现条目标为 missing。
- 可设置宽限期后再从普通视图移除，避免临时磁盘故障清空媒体库。

### 12.5 混合库分类

优先顺序：

1. NFO 根元素和 provider 信息。
2. 目录中的 tvshow.nfo 或季度结构。
3. 明确的 SxxExx、季/集等命名模式。
4. 明确的电影目录和年份模式。
5. 无法确定时建立 UNRESOLVED 条目，进入待处理。

不允许一个不确定的混合库条目被静默误归类。

### 12.6 大库监听限制

Linux inotify 对 watch 数量有限制，且极大目录可能丢事件。因此：

- 启动时检查并记录 fs.inotify.max_user_watches 等限制。
- 监听失败在控制台明确显示。
- 支持 PollWatcher 或定时调和回退。
- 实时监听永远不是删除判断的唯一事实来源。

---

## 13. NFO、元数据与图片流水线

### 13.1 NFO 读取

- 宽容 XML 解析，未知字段不导致整个条目失败。
- 单个字段解析错误进入诊断，不丢弃其他字段。
- 读取并匹配 provider ID、标题、原标题、sort title、年份、日期、简介、类型、标签、流派、评分、季集号、演员等常用字段。
- 首版查询不需要的人物字段也可保留在 canonical metadata 中，以免写回丢失。
- 所有 XML 外部实体禁用，防止 XXE。

### 13.2 元数据字段合并

每个字段独立决策，不使用“一份来源覆盖整个对象”：

~~~text
locked local value
  > existing NFO/local image
  > confirmed scraper localized value
  > filename/probe fallback
~~~

空字符串不应覆盖有效值。TMDb 语言回退按选定语言组顺序逐字段补全，而不是整条记录一次性切换语言；详情使用一次 `append_to_response=translations`，回退开关关闭时忽略翻译载荷，首选语言已获得的字段不会被覆盖。

TMDb 插件可选启用“原语言”模式。电影和剧集的标题优先使用 TMDb `original_title`/`original_name`，简介、tagline、网站和季/集文字从同一次详情响应的 `translations` 中选择 `original_language` 对应语言；对应翻译缺失时保留首选语言结果。启用时跳过中文标题别名替换。原语言图片按原语言、无语言、英语的顺序优先，已有详情图片在本地筛选，不因该选项重复请求详情。季/集的原语言继承父剧；插件可为冷缓存的父剧补一次详情请求，并在进程内缓存结果。

### 13.3 刮削器客户端

- TMDb 外置插件的客户端同时兼容 v3 API Key 和历史 v4 Read Access Token。管理员通过 TMDb 插件详情配置自己的 API Key。
- TMDb 插件自行决定默认凭据、管理员 API Key 和历史 token 的优先级；Lux 不内置、不解析这些凭据，也不在自身 API 或日志中返回它们。
- TMDb 插件配置包括首选语言组、语言回退开关、有序回退语言组列表和默认关闭的原语言开关，由宿主保存于 `/config/plugin-config/org.lux.tmdb.json` 并通过 `LUX_PLUGIN_CONFIG_PATH` 传给外置插件；宿主和插件都会将旧的地区 locale 归一化为 canonical 语言组，敏感字段仍不可返回。
- 主进程的元数据匹配、候选搜索、图片候选和合集请求统一通过媒体库有序刮削器协议；主进程不得直接访问第三方元数据 API。主刮削器先处理全部请求能力，备用刮削器按能力逐项接管主来源空、无效、不支持或重试失败的项目；补充刮削器只对已确认条目继续补全和合并内容，不重新决定媒体身份。
- 插件内部使用统一 HTTP client、超时、16 并发配额、每秒 32 次请求限流、重试和 User-Agent。
- 插件 stdin/stdout RPC 支持有界多路复用；响应按 request ID 分发并允许乱序返回，插件进程故障或超时会结束其全部 pending 请求。
- 404、429、5xx、网络超时分类处理。
- 搜索候选短期缓存，详情较长时间缓存。
- 响应 schema 验证后进入领域层。
- 自动匹配和手动重新匹配共用候选模型；候选的 provider ID、provider 名称和实际 scraper 来源必须一致。补充候选不得静默改变已确认的媒体身份。
- 管理员手动搜索候选时，按媒体库配置顺序查询 `PRIMARY`、`BACKUP` 和 `BOTH`，并按来源分组展示成功候选；单个来源失败不丢弃其他来源的成功结果。`SUPPLEMENT` 不参与身份候选。
- 电影和剧集候选同时携带 0-10 的来源评分；确认候选后保存评分及其刮削器来源，Lux Web 目录和详情海报在右上角显示“来源 + 评分”。

### 13.4 NFO 和图片写回

写回必须：

1. 检查目标目录仍在允许的媒体库根路径内。
2. 检查目录可写。
3. 在同目录创建唯一临时文件。
4. 写入并刷盘。
5. 原子重命名替换目标。
6. 更新数据库指纹和任务状态。
7. 失败时保留原文件并记录可重试错误。

图片下载先写临时文件，并验证 MIME、文件签名和合理大小后再替换。

### 13.5 重新匹配

管理员流程：

1. 打开待处理或错误条目。
2. 输入标题、年份或所选刮削器的 provider ID。
3. 查看候选海报、标题、年份和简介。
4. 选择候选。
5. 选择“仅补缺”或“刷新未锁定在线字段”。
6. 预览将发生的字段变化。
7. 确认。
8. 写回 NFO/图片并重新索引该条目。

重新匹配或元数据匹配写回电影、剧集 NFO 时，必须同时刷新该条目的本地 NFO 详情投影；详情页应在本次选择完成后直接展示新字段，不要求管理员再扫描媒体库或所在文件夹。投影由已确认的候选内容与仍有效的本地详情生成，并与候选选择结果在同一数据库事务中提交；不得在详情请求中解析 NFO。

指定条目的批量重新识别仍使用持久化任务队列：管理员一次提交 1-100 个条目，服务端去重后以 `QUEUED` 创建任务并在后台逐条处理；每条记录 `PENDING/RUNNING/COMPLETED/FAILED`、候选数量和稳定错误代码，任务通过 `GET /api/v1/admin/metadata/reidentify/{jobId}` 查询。条目级失败不会把整批伪装成基础设施失败，父任务以 `COMPLETED_WITH_ISSUES` 完成；只有任务无法收尾等基础设施故障才使用 `FAILED`。刮削器暂不可用的批次可以使用 `DEFERRED` 表示延后。该指定条目接口只负责重新搜索并生成 pending 候选，供管理员处理；失败、有问题或延后的任务可通过 `POST /api/v1/admin/metadata/reidentify/{jobId}` 重新排队未完成条目。

每个元数据任务持久化 `job_scope`（`ITEMS` 或 `LIBRARY`）和可选的 `library_id`；指定条目任务明确使用 `ITEMS`，同库条目仍记录其媒体库身份，整库任务明确使用 `LIBRARY` 和真实媒体库身份。历史任务默认按 `ITEMS` 处理，不根据条目数量推断范围。单进程内同一时刻只允许一个活动的整库元数据任务。服务重启标记为 `CANCELLED` / `SERVER_SHUTDOWN` 的元数据任务，在下次启动时恢复原任务 ID，只将未完成子项重新排队；已完成子项和管理员主动取消的任务保持原状。`FILL_MISSING` 仅在媒体库仍启用且仍选中刮削器时恢复；没有可用刮削器的库不得创建待运行任务。

自动 `FILL_MISSING` 因刮削器暂不可用而 `DEFERRED` 时，调度服务按持久化的 item 退避截止时间独立轮询并重排到期失败项，不依赖媒体库扫描或用户计划任务；只有自动来源、仍启用且选中刮削器的媒体库、未消费的带快照 `SCRAPER_UNAVAILABLE` 失败项可自动重试。每项仍按既有 5 分钟、30 分钟、最多 6 小时退避，成功后停止，持续不可用则继续延期。

自动识别结果必须区分“没有找到候选”和“找到候选但分数不足”：前者以 `NO_CANDIDATE` 和候选数 0 记录；后者以 `LOW_CONFIDENCE` 记录实际候选数，候选及媒体识别状态保留为 `PENDING` 供管理员复核。两种情况都让父任务显示 `COMPLETED_WITH_ISSUES`，条目本身仍为 `COMPLETED`。达到现有自动匹配门槛的结果仍自动确认；本任务不调整门槛或评分算法。

媒体库级“整库元数据匹配”使用同一持久化队列，但默认以 `FILL_MISSING` 自动处理：逐条先使用所属媒体库的主刮削器处理全部能力，某项能力为空、无效、不支持或重试失败时再由按顺序启用的备用刮削器接管该项；身份达到高置信度后自动选择最佳候选，再调用补充刮削器合并单值缺失项和去重后的多值项，按媒体库图像策略下载图片并原子写回 NFO/图片；低置信度条目只保留候选并进入待处理状态。新建媒体库首次扫描完成后也自动提交该队列。

实时增量扫描默认更新索引并为受影响条目提交 `FILL_MISSING` 元数据任务；媒体库关闭 `realtime_metadata_auto_match_enabled` 后才只更新索引，不再自动补全。不论开关状态，任务都只处理本次受影响且仍可用的媒体条目，不对整库重新刮削。NFO、图片和其他旁车文件的写回事件不得直接导致同一条目无限重复提交；已完整补全的条目由元数据任务跳过。

全局元数据刷新使用同一持久化队列，模式为 `FILL_MISSING` 或 `FULL_REFRESH`。仅补全只写入缺失的未锁定 NFO 字段和图片，并按主、备用、补充角色执行；完整刮削刷新主来源的未锁定在线字段，备用来源只接管主来源失败的能力，补充来源再合并去重后的多值字段和背景图，但不覆盖锁定字段、更高优先级来源或已确认身份。未配置刮削器的条目跳过在线请求并保留本地结果。

管理员也可以从首页或媒体库入口对整个媒体库发起批量元数据匹配或元数据刷新；服务端为一次操作创建一个持久化任务并立即返回。任务内部最多 16 路异步 worker 并行处理条目，条目状态、失败重试和短事务仍逐条记录，前端不得等待匹配完成。

---

## 14. 播放与文件传输

### 14.1 本地文件直放

- 支持 GET、HEAD。
- 支持单 Range 请求和正确的 200、206、416。
- 返回 Accept-Ranges、Content-Length、Content-Range、Content-Type、ETag、Last-Modified。
- 令牌可通过 X-Emby-Token 或兼容 query 参数传入。
- 流式读取使用固定上限缓冲，不将文件装入内存。
- 客户端断开时及时取消读取。
- 不在日志中记录含令牌的完整 URL。
- 路径必须由数据库中的 source ID 解析，客户端不能提交任意磁盘路径。
- `.strm` 下载读取首个非空行并按目标类型分流：URL 型直接 302 到原始目标，SMB/FTP 经插件解析器后 302，路径型按本地文件由 Lux 提供；Lux 不对 URL 型目标做上游流式转发，也不访问目标、不做 SSRF 校验。
- Emby 兼容下载入口（`/Items/{Id}/Download`）与 Lux 自有入口（`/api/v1/items/{id}/download`）共用播放同款 `.strm` 路线，只多 `can_download` 检查：URL 型原样 302（内网地址也原样交接），SMB/FTP 经插件解析器后 302，路径型由 Lux 提供本地文件；均不转发上游媒体字节，避免双倍流量。Web 以 `<a href download>` 导航触发，浏览器跟随 302。

多 Range 可在实际客户端证明确有需要时加入；不要首版预先实现复杂 multipart/byteranges。

### 14.2 .strm

- 读取文件的首个非空行并 trim BOM 与首尾空白，保存为原始播放目标。
- 目标只做词法分类：HTTP(S) URL、路径、未知/其他目标；不在扫描或 PlaybackInfo 请求中访问目标。
- URL 和路径型目标都保留原始 `Path`；`PlaybackInfo` 对这两类目标使用标准带短期 Lux 播放票据的 `DirectStreamUrl`，并使用 `Protocol=File`、`IsRemote=false` 的代理兼容表示。为兼容所有可能忽略 `AddApiKeyToDirectStreamUrl` 的第三方播放器，URL/路径型目标统一将该字段设为 `true`，并从本次标准 Emby 鉴权提取用户 token 作为 `api_key` 写入签名 URL；本地文件和 SMB/FTP 解析源不携带长期 token。无论该提示取值如何，Lux 都要求绑定用户、条目和媒体源的短期 HMAC 票据，由外部代理从原始 `Path` 执行映射或 302 解析。直接请求 Lux 时，路径型目标按本地文件处理，URL 型目标仍可由 Lux 使用入站播放器 User-Agent 有限跟随重定向并返回 307；该回退不改变扫描和 `PlaybackInfo` 不访问目标的边界，含 token 的兼容 URL 不得进入公开日志。
- 下载路径对 URL 型目标只做重定向交接，不能把路径型目标直接当作远程 URL 请求。

### 14.3 PlaybackInfo

只声明实际能力：

- SupportsDirectPlay = true。
- SupportsDirectStream 按首版实际播放入口实现返回 true；本地媒体在 Emby `PlaybackInfo`
  POST 声明 `EnableTranscoding=true` 且未启用直放、或同时声明直放/转码但由 `DeviceProfile` 确认直放
  profile 不匹配且存在 HLS 转码 profile、或携带 `forceTranscode=true` 时返回服务端转码能力；顶层布尔值
  全部省略时也按 `DeviceProfile` 协商。源容器或 codec 缺失/待探测时视为未知，不因此自动认定直放不兼容；
  URL/路径型 `.strm` 为兼容外部 Emby 播放代理返回 `SupportsTranscoding=true`，但 Lux 不为这两类源创建本地 HLS 转码会话或伪造 `TranscodingUrl`；本地媒体仍按实际 HLS 能力返回该字段。
- MediaSources 包含版本、容器、码率、大小、时长、流列表、章节和直放 URL。
- `PlaybackInfo` 响应顶层和每个 `MediaSources[]` 返回完整 `RunTimeTicks`；优先使用选中 source 的探测时长，
  缺失时回退到媒体项时长。Emby 兼容 HLS 清单按完整媒体时长生成 VOD 时间轴、完整分片列表和
  `ENDLIST`；`PlaybackInfo` 和已知总时长的完整清单只登记会话，首个 init 或媒体分片请求才替换同 source
  的旧会话、取得 FFmpeg 名额并按请求的逻辑位置启动。总时长未知时允许 `index.m3u8` 请求启动 FFmpeg 并
  回退到物理清单。各 generation 使用独立 init，init 与媒体分片并发请求跟随当前 generation；尚未生成的
  分片请求由服务端等待。Lux Web 的内部 HLS 清单仍保持动态追加和立即启动，不复用 Emby VOD 清单。
- 每个媒体版本的章节独立返回；条目级 `Chapters` 使用默认媒体源的章节。
  `IntroStart`、`IntroEnd`、`CreditsStart` 隐藏标记映射为 Emby `ChapterInfo`。
- `.strm` 的容器、时长和流列表可来自受限旁车或已完成的后台 STRM 探测；PlaybackInfo 请求本身不主动读取外部源，首次播放由 Lux 撷取上游响应头并返回 307，媒体内容仍由客户端直接访问最终地址。符合 LUX-840 条件时实际播放可异步排入当前来源的后台媒体信息补探测，播放请求不等待插件。
- 不伪造客户端能播放的编码。
- 选择默认版本使用稳定策略，并允许客户端显式选择 source ID。

### 14.4 字幕

- ffprobe 索引内嵌字幕。
- 扫描同目录外挂字幕并识别语言、forced、default 等文件名标记。
- API 列出内嵌和外挂字幕。
- 外挂字幕可由受鉴权端点直接读取。
- Web 播放器首先尝试浏览器实际暴露的 in-band `TextTrack`；该路径不产生额外字幕请求，也不改变媒体 URL。
- 本地媒体的内嵌 SRT、ASS、SSA 在浏览器未暴露轨道时，可由 source-scoped 字幕端点按需做无转码抽取，再交给已有的
  Worker 文本解析器；不写回媒体、不烧录、不生成永久缓存。
- 远程 HTTP(S) `.strm` 的 Matroska/WebM 默认使用原生 `<video>`，保持字幕功能改动前的 Direct Play 行为。未选择字幕时不启动
  客户端 Matroska Worker、Range、MSE 或字幕专用连接。
- 用户明确选择远程内嵌 SRT/ASS/SSA 后，才由浏览器直接对媒体源 `externalUrl` 发起带 CORS 的有限 Range 读取，使用已有的客户端
  Matroska/WASM 管线解码音视频和字幕；远程音视频 fallback 的 MSE 输出、字幕 cue 和音频均由浏览器完成，Lux 不接收媒体字节。
  不会预先抽取、落盘或生成外挂文件。上游不支持 CORS/Range、索引或客户端 codec 时只报告能力不足，不回退到 Lux Relay。
- Range、索引、codec、MSE 或字幕解析失败时，只清除远程字幕并恢复同一播放计划的原生视频，不停止或重建播放会话，不切换服务端 HLS。
- PGS/SUP 图形字幕不属于本阶段承诺；完整 ASS/SSA 样式、字幕烧录和 HLS 字幕组另行处理。

### 14.5 弹幕兼容

- Lux 提供独立的 `/api/danmu/{itemId}` 和 `/api/danmu/{itemId}/raw` 读取端点，使用 Emby token 和媒体库 ACL。
- XML 来自已登记、已通过媒体根路径约束的同名旁车；请求不执行上游搜索、整库扫描或 XML 写回。
- `option=Refresh` 只刷新已登记旁车的索引；`option=GetJsonById` 作为已知 Emby 弹幕插件兼容别名，不承诺把 XML 转成通用 JSON。
- 支持弹幕接口的客户端以真实兼容性测试为准；不支持弹幕接口的客户端继续按自身能力处理或忽略该 XML。

### 14.6 Web 播放

- Web 播放通过独立的 `/api/v1/playback/sessions` 会话接口创建一次播放计划；Web API 与 Emby 播放接口、DTO 和领域类型分离。
- 会话计划使用 `tier: 0..4` 和 `plan.kind: DIRECT | SERVER_HLS | UNSUPPORTED` 的判别联合；普通 Direct Play 和 HLS 地址为短期签名 URL，不能要求 `<video>` 或 HLS 请求携带 Lux Cookie；路径型 `.strm` 的 `DIRECT` 计划继续额外返回标准 `/Videos/...` `proxyUrl`，Web 播放器优先使用它并在代理鉴权/映射失败时回退到签名 `url`。远程 HTTP(S) `.strm` 的 Web 媒体则直接使用 `MediaSources[].externalUrl`，忽略 `proxyUrl`、`rangeUrl` 和 Lux Direct。
- 档位 0 使用原生 Range 直放或现有客户端 fallback；档位 1～4 使用服务端 fMP4/CMAF HLS。Safari 使用原生 HLS，其他支持 MSE 的浏览器使用 Web HLS 播放器。
- 创建会话时固定媒体源、音频/字幕选择、起播位置和服务端计划；seek 必要时切换会话生成代次，不把客户端任意路径或外部 URL 交给服务端执行。
- `.strm` 只能返回档位 0；URL/路径型外部代理接管、URL 型 Lux 直连回退或本地安全读取失败时直接展示错误，不创建 ffmpeg 进程。
- 内嵌文本字幕是独立于媒体计划的能力：浏览器原生轨道或客户端 overlay 只能复用当前媒体资源，不能改变 `.strm` 的
  Direct 规则。远程 HTTP(S) STRM 的客户端读取必须直连 `externalUrl`，不使用 Lux 的 `rangeUrl`。
- 记录开始、定时进度、暂停、心跳和停止；事件带有幂等 `eventId` 与单调 `sequence`，服务端使用数据库媒体时长计算已看状态。
- 服务端 HLS 会话必须有界：独立进程组、stderr drain、临时目录配额、Remux/硬件/软件并发限制、心跳超时回收、孤儿目录清理和低磁盘拒绝策略。
- 不实现 DRM、服务器字幕转换/烧录、多码率自适应 HLS 或 `.strm` 服务端代理。LUX-212 的浏览器文本 cue
  归一化不生成或写回媒体文件，不能扩展为服务端转码能力。
- LUX-203 至 LUX-208 建立 LuxPlayer 的独立产品层；Web 弹幕、完整 ASS/SSA 渲染和更复杂的字幕/轨道能力只能在对应任务中实现。
- LUX-184 允许提供独立的浏览器媒体能力探针，用于实测原生 video、MediaCapabilities 和 WebCodecs；探针不接入
  正式播放路径，不读取或保存用户媒体数据。
- LUX-185 可为 MP4/fMP4 的 HEVC 媒体增加浏览器端 WASM 解码、H.264 客户端编码和 MSE 播放 fallback；重型工作
  必须在 Web Worker 中执行。本地媒体继续使用 Lux 的受保护 Range；远程 HTTP(S) `.strm` 的原始媒体字节由浏览器
  直接从 `MediaSources[].externalUrl` 读取，要求上游自行提供 CORS、Range 和稳定资源校验，Lux 不作为媒体代理。
- 客户端解码增强的目标包括具备相应硬件能力的 4K HEVC 8-bit、10-bit 和 HDR10；Dolby Vision 不属于当前承诺。
- 若后续新增 WebCodecs 或 WASM 播放引擎，必须单独修改本节、补充 ADR，并通过实际浏览器性能阶段门；不得把
  “浏览器报告支持”直接等同于 4K 实时播放能力。

### 14.7 下载权限的限制

can_download 控制下载按钮和下载端点，但任何获准直放本地文件的用户理论上都能保存收到的字节。因此它是产品权限，不是 DRM 安全边界。文档和 UI 不得做虚假承诺。

---

## 15. Emby 兼容层

### 15.1 原则

- 兼容层采用 clean-room 的协议重实现方式。
- 只依据公开 API 文档、自己控制的 Emby 实例响应和目标客户端实际请求。
- 不复制 Emby 服务端源代码或品牌资源。
- Lux 对外品牌始终是 Lux；兼容字段中的版本号和产品名通过实际客户端测试确定，不能用来冒充官方产品。
- 同时接受带 /emby 前缀和不带前缀的常用 API 路径。
- HTTP header 名大小写不敏感。
- Emby DTO 与 Lux 领域模型完全分离。
- 未实现端点返回可诊断结果并记录客户端、版本、路径和脱敏参数。

### 15.2 兼容性验证方法

为每个目标客户端维护：

- 客户端名称、版本、平台版本和设备。
- 添加服务器结果。
- 登录结果。
- 首页请求序列。
- 浏览、搜索、详情、播放、进度、收藏、版本选择结果。
- 实际调用端点和所需响应字段。
- 已知差异与临时兼容行为。

COMPATIBILITY.md 是唯一兼容性事实来源。不能因为实现了官方 Swagger 中的端点就宣称客户端兼容。

### 15.3 首版端点优先级

#### P0：连接与登录

- GET /System/Info/Public
- GET/POST /System/Ping
- GET /System/Info
- GET /Users/Public
- POST /Users/AuthenticateByName
- POST /Sessions/Logout

#### P1：首页、库和详情

- GET /Users/{UserId}/Views
- GET /Users/{UserId}/Items
- GET /Users/{UserId}/Items/{Id}
- GET /Users/{UserId}/Items/Latest
- GET /Users/{UserId}/Items/Resume
- GET /Users/Query
- GET /Items/Counts
- GET /Items
- GET /Items/Filters2，若目标客户端实际调用
- GET /Shows/{Id}/Seasons
- GET /Shows/{Id}/Episodes
- GET /Shows/NextUp
- GET /Persons?ParentId={LibraryId}&Recursive=true&PersonTypes=Actor
- GET /Search/Hints
- GET/HEAD /Items/{Id}/Images/{Type}
- GET/HEAD /Items/{Id}/Images/{Type}/{Index}
- GET/POST /Items/{Id}/PlaybackInfo
- GET /Library/MediaFolders?LibraryId={LibraryId}&StartIndex=0&Limit=100
- POST /Items/{FolderId}/Refresh

#### P1：播放、状态和收藏

- GET/HEAD /Videos/{Id}/stream
- GET/HEAD /Videos/{Id}/stream.{Container}
- GET /Items/{Id}/Download
- GET /Videos/{Id}/{MediaSourceId}/Subtitles/{Index}/Stream.{Format}
- POST /Sessions/Playing
- POST /Sessions/Playing/Progress
- POST /Sessions/Playing/Stopped
- POST/DELETE /Users/{UserId}/PlayedItems/{Id}
- POST/DELETE /Users/{UserId}/FavoriteItems/{Id}
- GET/POST /Sessions/Capabilities，按客户端请求实现

#### P2：体验完善

- DisplayPreferences 相关端点。
- Years、Genres、Tags 等筛选辅助端点。（Years、Genres、Studios、OfficialRatings 已实现，见 `docs/COMPATIBILITY.md`；Tags 已由 LUX-900 的 TAG 投影提供，Lux 原生 `GET /api/v1/tags` 与 Emby `/Tags` 读取同一数据；`/Items` 的标签筛选仍未实现。）
- Collections 与合集成员。
- 多版本选择所需的 AlternateSources 等端点。
- 管理员任务、条目刷新、识别（RemoteSearch）与远程图片端点，仅在目标客户端确有依赖时实现。
  （**已因 Yamby/Hills 实现**：Yamby 2.1.0.11 的条目菜单与“管理服务器”面板会点
  `POST /Items/{id}/Refresh`、`POST /Items/RemoteSearch/*`、`GET /Items/{id}/RemoteImages`、
  `GET /ScheduledTasks` 与 `POST /ScheduledTasks/Running/{id}`，Hills 1.11.0 另有媒体库列表与删除；
  LUX-916/917 实现了前者，媒体库删除与服务器重启/日志仍缺，见 `docs/COMPATIBILITY.md`。）
- Sessions WebSocket 或实时消息，仅在目标客户端确有依赖时实现。（**已因 Yamby 实现**：Yamby 2.1.0.11 的「服务器状态」页固定连接 `/embywebsocket` 并依赖 `Sessions`/`ScheduledTasksInfo` 推送，失败后无退避重连，见 `docs/COMPATIBILITY.md` 的 LUX-891 一节与 `docs/reviews/2026-11-06-hills-yamby-static-analysis.md` §9.6。其余实时消息类型仍按"仅在有依赖时实现"处理。）
- 图片变体、尺寸和索引端点。

#### 明确不实现

- LiveTv、Sync、Dlna、Packages、Plugins、Encoding、Connect 等首版无关端点。

### 15.4 必须正确的 Emby 查询语义

- UserId、ParentId、Ids。
- `GET /Items` 的 `Ids` 严格匹配条目 ID；为兼容使用媒体源 ID 查询路径的 Emby 代理，也可匹配 `MediaSourceId` 并返回其所属条目。完全未知的 ID 返回空列表，不得回退为未过滤目录页。
- `GET /Items/{Id}` 的 `Id` 正常匹配媒体条目；为兼容使用媒体源 ID 获取详情的 Emby 代理，也可将 `MediaSourceId` 解析到所属条目并返回该条目的 `MediaSources`。完全未知的 ID 返回 404，不得返回其他条目。
- IncludeItemTypes、ExcludeItemTypes。
- Recursive。
- StartIndex、Limit。
- Emby `GET /Items` 与 `GET /Users/{UserId}/Items` 在 `EnableTotalRecordCount=true` 时接受 `Limit=0` 作为只计数请求，返回空 `Items` 和完整 `TotalRecordCount`；未启用总数（未传标志或为 `false`）时，`Limit=0` 返回最多 1000 条的首个分页，以兼容将零值用作未分页请求的 Emby 客户端。其他 `Limit` 仍须为 1..=1000。
- SortBy、SortOrder。
- Filters、IsPlayed、IsFavorite。
- Years。
- Fields。
- EnableImages、ImageTypeLimit。
- `GET /Library/MediaFolders` 只返回已经建立的物理 `FOLDER` 条目，使用 `LibraryId` 或 `ParentId` 筛选并按 `StartIndex`/`Limit` 分页；`POST /Items/{FolderId}/Refresh` 将具体 FOLDER ID 映射到其媒体库根目录和相对路径，只创建局部 `INCREMENTAL_SCAN`。媒体库 ID 可作为未解析到具体 FOLDER 时的根目录级增量兜底，不得退化为同步整库扫描。
- `/Persons` 使用 `ParentId` 指定媒体库；`Recursive=true` 聚合媒体库所有后代媒体条目，`Recursive=false` 只聚合直接子条目，未传 `Recursive` 时按递归查询处理以兼容旧客户端；`PersonTypes` 包含 `Actor` 时返回去重后的演员。`SortBy=SortName` 与 `SortBy=Name` 都按人物姓名排序，另支持 `DateCreated`。人物 DTO 使用 `Type=Person`，并提供 `ServerId`、`ImageTags`、`BackdropImageTags`。响应必须保持 Emby 的 `Items`、`TotalRecordCount` 结构且不额外返回 `StartIndex`；接受任意正整数 `Limit`，不额外施加服务端上限；`Fields`、`SortBy`、`SortOrder` 必须在数据库分页前生效；`DateCreated` 使用演员首次出现在该媒体库媒体条目中的最早 `added_at`。人物关系由持久化索引提供，不能在请求中扫描 metadata 目录。
- TotalRecordCount 与 Items 的一致性。

人物详情兼容合同：

- `GET /Persons/{PersonIdOrName}` 与 `/emby/Persons/{PersonIdOrName}` 返回单个人物 DTO；路径参数优先按
  人物 ID 匹配，未匹配时按精确人物姓名匹配。两条路径使用与 `/Persons` 相同的 `Name`、`ServerId`、`Id`、
  `Type`、`ImageTags`、`BackdropImageTags` 结构，并按 `Fields` 投影 `Overview`、`Role`、`BirthDate`、
  `DeathDate`、`KnownForDepartment`、`PlaceOfBirth`、`DateCreated`。
- 人物详情只从持久化人物关系索引读取，不在请求中扫描 metadata 目录、解析 NFO 或调用 TMDb；人物没有
  图片时仍返回 JSON，图片标签为空，调用方可以使用占位图。
- 人物查询遵守当前 Emby 用户的媒体库 ACL；没有任何可访问媒体库中的出演关系时返回 `404`。

Limit 默认 50；Emby `/Persons` 接受任意正整数，不设置服务端硬上限，其他列表接口继续遵循各自的服务端上限。

### 15.5 核心 DTO

BaseItemDto 至少按场景提供：

- Id、ServerId、Name、SortName、OriginalTitle。
- Type、MediaType、IsFolder、ParentId、SeriesId、SeasonId。
- IndexNumber、ParentIndexNumber。
- Overview、ProductionYear、PremiereDate、RunTimeTicks。
- ProviderIds。
- ImageTags、BackdropImageTags。
- UserData：Played、PlaybackPositionTicks、IsFavorite、PlayCount；Series/Season 另提供按当前用户统计的 `UnplayedItemCount`。
- MediaSources、MediaStreams。

字段是否必填以实际目标客户端契约测试为准。不要返回内部数据库路径，除非特定兼容行为明确且经过安全评审。

### 15.6 鉴权兼容

- 接受 Emby Authorization header 中的 Client、Device、DeviceId、Version 和 UserId。
- 登录成功返回 AccessToken 和 User。
- 后续接受 X-Emby-Token。
- 为兼容媒体 URL，可接受 api_key 查询参数。
- 令牌为高熵随机值，数据库仅保存哈希。
- logout 撤销当前设备令牌。
- 401 表示令牌缺失、无效或撤销；403 表示用户已认证但无权限。

Lux 自有 `/api/v1` 的媒体、搜索、首页、图片、播放和用户状态接口除 Web session 外，接受同一用户的
Emby AccessToken：推荐使用 `X-Lux-Token`，并兼容 `X-Emby-Token`、`X-MediaBrowser-Token` 和
`Authorization: Bearer`。令牌仍按用户执行媒体库 ACL；显式令牌请求不依赖 Cookie CSRF。`X-Lux-Api-Key`
和 `api_key` 查询参数保留给 LUX-182 共享管理员 API Key，不授予普通用户管理员权限。

---

## 16. Lux 自有 API

Web 和管理控制台使用 /api/v1，不直接依赖 Emby DTO；第三方 Lux 客户端可以使用用户级客户端令牌调用
同一份 Lux JSON 合同。

### 16.1 初始化和认证

- GET /api/v1/setup/status
- POST /api/v1/setup/complete
- POST /api/v1/auth/login
- POST /api/v1/auth/logout
- GET /api/v1/auth/me

Web 使用 HttpOnly、Secure（HTTPS 下）、SameSite Cookie。改变状态的 Cookie 请求需要 CSRF 防护。初始化完成后 setup/complete 永久关闭，除非管理员通过本地恢复流程重置。

### 16.2 媒体目录

- GET /api/v1/home
- GET /api/v1/libraries
- GET /api/v1/libraries/{id}/items（支持 `metadataStatus=PENDING` 待确认筛选）
- GET /api/v1/items/{id}
- GET /api/v1/people
- GET /api/v1/people/{personId}
- GET /api/v1/people/{personId}/items
- GET /api/v1/search
- GET /api/v1/items/{id}/playback
- POST /api/v1/items/{id}/progress
- PUT /api/v1/items/{id}/favorite
- GET /api/v1/people/{personId}
- PUT /api/v1/people/{personId}/favorite

Lux 自有列表优先使用游标分页。游标包含稳定排序键和 ID，并进行签名或不可伪造编码。

### 16.3 管理

- GET/POST/PATCH/DELETE /api/v1/admin/libraries
- POST/DELETE /api/v1/admin/libraries/{id}/roots
- POST /api/v1/admin/libraries/{id}/scan
- POST /api/v1/admin/libraries/{id}/reconcile
- GET /api/v1/admin/jobs
- POST /api/v1/admin/jobs/{id}/cancel
- POST /api/v1/admin/jobs/{id}/retry
- GET/POST/PATCH/DELETE /api/v1/admin/users
- PATCH /api/v1/admin/users/{id}/policy
- GET /api/v1/admin/metadata/pending（兼容接口；Web 控制台通过媒体库待确认筛选处理）
- GET /api/v1/admin/items/{id}/identify/candidates
- POST /api/v1/admin/items/{id}/identify/candidates
- POST /api/v1/admin/items/{id}/identify/candidates/{candidateId}/select
- POST /api/v1/admin/metadata/reidentify
- GET /api/v1/admin/metadata/reidentify/{jobId}
- POST /api/v1/admin/metadata/reidentify/{jobId}
- POST /api/v1/admin/libraries/{libraryId}/metadata/refresh
- POST /api/v1/admin/libraries/{libraryId}/danmaku/match
- GET /api/v1/admin/danmaku/match-jobs
- GET /api/v1/admin/danmaku/match-jobs/{jobId}
- POST /api/v1/admin/danmaku/match-jobs/{jobId}/cancel
- POST /api/v1/admin/danmaku/match-jobs/{jobId}/retry
- PATCH /api/v1/admin/items/{id}/metadata
- POST /api/v1/admin/items/{id}/metadata/refresh
- DELETE /api/v1/admin/items/{id}
- GET/PATCH /api/v1/admin/settings
- GET /api/v1/admin/health
- GET /api/v1/admin/logs

`GET/PATCH /api/v1/admin/settings` 的 `danmaku` 配置只返回脱敏的地址和配置状态；地址中的 token、query secret 和完整外部 URL 不进入日志、审计事件或普通用户 API。

所有管理端点均在服务端检查 can_manage_server。敏感操作写审计事件。删除媒体源时，即使媒体文件已被外部删除，也会清理 Lux 中的媒体源记录；没有其他媒体源时同时标记逻辑条目移除。
`DELETE /api/v1/admin/items/{id}` 未指定 `sourceId` 时，若 `{id}` 是剧集，则删除该剧集及其季度、分集树下的全部本地/STRM 媒体源和同名旁车文件，并标记整棵层级移除；指定 `sourceId` 时仍只删除当前条目下的该媒体源。

---

## 17. Web 产品界面

### 17.1 初始化向导

1. 欢迎和语言。
2. 创建首个管理员用户名与密码。
3. 创建第一个媒体库，可跳过。
4. 显示 Docker 目录可读写检查。
5. 完成并进入登录页。

初始化未完成时只开放健康检查、静态资源和 setup API。部署指南要求在暴露到公网前完成初始化。

### 17.2 普通用户页面

- 登录。
- 首页：继续观看、媒体库入口、搜索。
- 账户设置可调整首页媒体库顺序；顺序按用户持久化到服务端，并同步用于 Web 与 Emby 兼容视图。
- 管理员可以在服务器设置中开启“媒体库顺序强制按照管理员排序”。普通用户的个人设置默认开启“按照管理员顺序排序”；开启时使用管理员账号的首页媒体库顺序，关闭后可以使用自己的顺序。服务器强制项开启后，普通用户的该项始终有效且不可取消，Web 与 Emby 兼容视图都必须使用管理员顺序。
- 媒体库列表：类型、年份、已看、收藏筛选；名称、最近添加、发行日期、评分排序。
- “最近添加”排序中，剧集使用自身入库时间与其最新可播放分集入库时间中的较新者：剧集新增分集后会重新排到媒体库列表最前，已移除或文件缺失的分集不参与；电影、季和分集仍按各自入库时间排序。Lux 与 Emby 使用同一排序语义。
- 搜索结果。
- 演员搜索结果可进入人物详情；人物详情显示当前用户有权限访问的全部参演电影和剧集，分
  页加载并按发行日期倒序。分集出演关系聚合为所属剧集，同一剧集只展示一次。
- 电影详情：海报、背景、简介、年份、时长、版本、字幕信息、播放、收藏。
- 电影和剧集详情显示本地 NFO 或所选刮削器提供的主要演员；演员姓名和角色不要求存在 provider ID，
  无头像时显示姓名首字母占位。已确认的人物身份和头像使用规范人物资源，可由 TMDb、IMDb、豆瓣等
  多个 provider 身份共同引用；已确认人物的可用简介、出生/去世日期、出生地和职业领域也保存到人物资料，
  未确认身份的演员只保存出演关系，不创建人物目录或发起人物图片请求。
- 剧集详情：季度、单集、下一集、进度。
- 合集详情。
- Web 播放页。
- 账户和当前设备会话。

### 17.3 管理页面

- 仪表盘。
- 媒体库列表和编辑；媒体库卡片封面可单击直接打开编辑弹窗。
- 全局策略：元数据、图像和字幕默认值，刮削模式，以及应用范围和存储预估。
- 路径选择/输入、读写检测。
- 扫描计划与元数据计划，明确分开。
- 扫描/任务页。
- 任务与日志页按“任务类型 → 执行计划”集中查看所有计划、运行记录和脱敏日志。任务类型只能由 Lux 系统或插件注册；管理员只能维护已注册类型下的执行计划，不能凭空创建任务类型。
- 空库初始没有计划。创建媒体库时由系统原子注册“全量校验媒体库”和“元数据刮削”任务类型，并将媒体库加入匹配的默认执行计划；插件安装或启用后注册插件提供的任务类型和默认计划。每个执行计划支持立即执行、独立 Cron、启停和资源配置；实时增量扫描由文件系统监听触发，不注册为计划任务。
- 同一任务类型下，一个媒体库只能属于一个执行计划。一个计划触发后按媒体库创建独立运行任务，运行记录仍可分别取消、重试和查看；共享全量扫描资源的计划按现有扫描锁串行执行。
- 待处理匹配页。
- 元数据编辑与锁定。
- 图片管理。
- 用户与权限。
- 服务端设置。
- 日志与健康。

普通用户访问管理 URL 时，服务端返回 403；前端同时隐藏入口。

### 17.4 可访问性和响应式

- 键盘可操作。
- 表单有 label 和错误关联。
- 图片有替代文本。
- 焦点状态清晰。
- 支持桌面、平板和手机。
- 大列表使用分页或虚拟滚动，不一次渲染数千节点。

---

## 18. 调度、日志与健康

### 18.1 任务类型

- INCREMENTAL_SCAN（内部实时事件任务，不注册为计划任务）
- RECONCILE_LIBRARY（扫描 job 类型；注册计划使用 `RECONCILIATION_SCAN`）
- PROBE_MEDIA
- PARSE_NFO
- DISCOVER_IMAGES
- FETCH_TMDB
- WRITE_NFO
- DOWNLOAD_IMAGE
- AUTO_LIBRARY_COVER（每个媒体库首次达到海报阈值时注册并自动执行一次；注册后与其他任务一样支持管理员手动执行和 Cron 计划重跑）
- DANMAKU_MATCH（全局插件注册任务；每次按所选媒体库创建弹幕匹配作业）
- WRITE_DANMAKU_XML
- REBUILD_SEARCH
- PURGE_MISSING

任务使用 dedupe_key，例如 library_id + normalized_path + job_type。重复事件合并。

管理员计划使用独立的计划 ID 作为调度游标键；计划到点只产生一次批次语义的派发请求，目标媒体库
仍各自进入对应运行队列。全量扫描索引默认最大并发为 1；一个库完成索引后即可释放共享索引资源，
其后处理可以与下一个库的索引重叠。实时增量扫描在批次边界优先领取资源；计划未完成时下一次触发
不得重复创建同一媒体库的活动运行任务。

### 18.2 重试

- 本地确定性错误，如 XML 格式错误：不无限重试，进入失败并等待文件变化或人工操作。
- 临时 I/O、TMDb 429/5xx：指数退避加随机抖动。
- 权限错误：立即失败并在控制台突出显示。
- 最多尝试次数按任务类型配置。

### 18.3 日志

- JSON 结构化日志为默认容器输出。
- Lux 同时将同一份 JSON 结构化日志按 UTC 日期写入配置目录的 `logs/lux.YYYY-MM-DD.log`；日志目录随 `/config` 持久化，容器重启后保留历史文件。管理员选择单日时下载原始 `.log` 文件，选择多日时下载包含每日文件的 ZIP。
- 活动 JSONL 段达到 50 MiB 或 UTC 日期切换后会压缩到 `/config/logs/archive/`；归档包最多保留 20 个，新包成功验证后才删除最旧包。管理员日志导出按日期合并活动文件和归档分段。
- 字段包含 timestamp、level、target、requestId、jobId、libraryId、itemId、errorCode、durationMs。
- 不记录密码、token、Cookie、完整外部 URL。
- 路径在管理员日志中可显示相对路径；对普通用户不显示磁盘路径。
- 登录失败以适合 Fail2Ban 或其他日志工具解析的稳定事件码记录。
- 管理员可以按 UTC 起止日期导出日志；单日返回原始 `.log` 文件，多日返回 ZIP；导出最多覆盖 31 天，只包含已存在的日文件，不提供普通用户访问。

### 18.4 健康

- /health/live：进程事件循环可响应。
- /health/ready：数据库迁移完成、配置可读、必要目录可访问。
- 管理健康页额外检查 SQLite WAL、任务延迟、根路径状态和 ffprobe 可用性；具体 metadata provider 的状态通过插件管理接口查看。

---

## 19. 安全设计

- 密码使用 Argon2id，参数在真实 NAS 上基准后设置，并在哈希中保存参数。
- 登录、令牌和媒体端点有速率限制，但媒体字节传输不使用会显著拖慢直放的全局小限额。
- 访问令牌至少 256 bit 随机熵，只显示原值一次。
- 数据库仅保存 token 哈希。
- Web Cookie 和 Emby token 分离管理。
- 所有对象访问都执行用户与媒体库 ACL 检查，防止修改 ID 越权。
- 下载、图片、字幕、媒体流端点同样执行 ACL。
- 反向代理头只信任配置的代理网段。
- 路径解析后必须 canonicalize 并验证位于媒体库根内。
- 防止符号链接逃逸；策略需记录并测试。
- NFO 禁止外部实体。
- 图片验证大小和类型，防止超大文件或伪装内容。
- 管理编辑输出在 Web 中转义，防止 NFO/TMDb 文本造成 XSS。
- CORS 默认同源；第三方客户端不依赖浏览器 CORS。
- Docker 默认只暴露一个 HTTP 端口；为兼容不同 NAS bind mount 的 UID/GID，当前镜像与 Compose 以 root 运行 Lux，因此必须严格保护 `/config`（数据库、密钥与凭据配置）、插件目录与媒体挂载目录的宿主机权限与访问边界，禁止将管理端口或未受保护的 `/config` 暴露给不可信用户，也不要在未授权的情况下将容器目录直接共享给低权限不可信进程。
- 外部远程使用必须由 Tailscale 或 HTTPS 反向代理保护。

---

## 20. 测试策略

### 20.1 单元测试

重点模块：

- 文件和目录命名分类。
- 混合库判断。
- 文件指纹和事件合并。
- NFO 解析、字段合并、锁定与写回。
- 刮削器候选评分。
- 版本聚合。
- ACL 和远程访问判断。
- Range 解析。
- 进度阈值和乱序上报。
- Emby DTO 映射。

### 20.2 集成测试

- 每个测试使用临时 SQLite 数据库和临时媒体目录。
- migration 从空库运行。
- 创建库、扫描 fixture、查询、播放和写回完整路径。
- 模拟根路径临时不可用。
- 模拟 NFO 损坏、图片损坏、ffprobe 失败和 TMDb 超时。
- 验证服务重启时未完成作业被取消且不会自动恢复；管理员主动重试仍可重新排队。

### 20.3 协议契约测试

- 从自己控制的 Emby 测试实例获取脱敏响应样本。
- 只保存结构和非敏感 fixture。
- 对 P0/P1 端点做 golden/shape 测试。
- JSON 字段顺序不作为契约；字段存在、类型、值语义和状态码是契约。
- 每个目标客户端至少保留一组实际请求序列回归测试。

### 20.4 Web 测试

- 组件/逻辑单元测试。
- Playwright：初始化、管理员登录、创建用户、创建媒体库、普通用户首页、搜索、详情、播放错误提示。
- 测试普通用户无法访问管理 API 和页面。
- 测试大列表分页与筛选。

### 20.5 性能测试

提供可重复生成器：

- 10,000 部电影。
- 1,000 部剧集、50,000 集或等价规模。
- 多版本、NFO、图片、字幕、待处理和 .strm 的混合比例。

基准包括：

- 首页、库列表、搜索、详情、继续观看。
- 50 并发短 API 请求。
- 扫描同时运行。
- 4 个本地文件 Range 直放连接。
- 任务恢复和数据库 checkpoint。

每次性能优化都记录硬件、数据集、命令、提交和前后结果到 docs/PERFORMANCE.md。

### 20.6 覆盖率

- 核心领域规则目标行覆盖率不低于 80%。
- ACL、路径安全、NFO 合并、进度和 Range 必须覆盖成功与失败分支。
- 不能为了覆盖率写无断言测试。

---

## 21. Docker 与运维

基线配置以仓库根目录 [`compose.yaml`](../compose.yaml) 为准，核心结构如下：

~~~yaml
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
    # GPU 硬件转码（VAAPI/QSV 映射 /dev/dri，NVIDIA 启用 gpus/runtime）按宿主环境取消注释
    restart: unless-stopped
  # 需要外部 PostgreSQL 时使用 `--profile postgres` 启用 compose.yaml 中的 postgres 服务
~~~

要求：

- /config 与媒体路径分开。
- SQLite 文件位于 /config。
- 启动时验证 /config 可写。
- 运行数据库迁移后才 ready。
- 收到 SIGTERM 时优雅退出。
- 提供 amd64 镜像。
- 镜像版本不可只使用 latest；发布使用语义化版本和 immutable digest。

反向代理必须转发 Range、Content-Length、Content-Range，并关闭会破坏视频流的响应缓冲。部署文档分别给出 Tailscale 和常见反向代理的示例，但 Lux 自身不管理它们。

---

## 22. Emby 数据迁移

迁移是后续增强，不阻塞首版。该能力以独立插件 `org.lux.emby-migration`
提供，方向固定为 Emby → Lux，永远不实现 Lux → Emby。

优先迁移：

- 一个或多个用户的用户资料、启用/禁用状态和媒体库访问权限。
- 已看状态、播放位置、播放次数、最近播放时间和收藏。
- 用户级人物/演员收藏；通过 Emby Person 的 TMDb、IMDb、TVDb 或其他 Provider ID 匹配，缺少身份时按规范化姓名唯一匹配，冲突和无法匹配的条目进入迁移报告。
- 如果当前 Emby 版本通过公开 API 提供原始播放事件，则迁移按时间排序的播放历史事件；
  不得用条目聚合状态伪造历史事件。

策略：

- 不直接读取或修改 Emby 内部数据库。
- 通过管理员 API key 调用公开 Emby API；插件只运行在独立受监督进程中。
- Emby 基础地址、API key 和局域网访问许可在 `org.lux.emby-migration` 插件设置页面配置；连接测试、迁移选项、任务进度和报告也全部在该插件配置页面操作，不设置独立的 Emby 迁移控制台入口。API key
  作为敏感插件配置保存，不进入普通 API 响应、日志或插件包。测试连接或创建任务时，宿主读取并校验
  插件配置；创建任务会将经过校验的来源快照保存到该任务的受保护 secret，插件调用时临时接收。
- 用户不需要手动逐个创建 Lux 账户；插件按规范化用户名自动创建并绑定用户。
- Emby 密码不能从公开 API 读取。Lux 创建待迁移密码账户，用户首次登录时由插件向 Emby
  验证原密码，成功后只在 Lux 本地写入新的 Argon2 哈希；原密码不持久化。
- Emby 管理员不因迁移自动获得 Lux 管理员权限。
- 使用 TMDb ID、其他 provider ID，其次规范化标题+年份映射 Lux item。
- 不能唯一匹配的记录输出报告，不自动猜测。
- 媒体库、用户和条目映射不唯一时进入报告；可在预览阶段修正后再执行。
- 默认采用合并策略：播放次数取较大值，播放状态按较新的最近播放时间合并，收藏和已看状态合并；
  同时提供覆盖和跳过选项。
- 导入幂等，可 dry-run，可取消、重试和从检查点恢复。
- 迁移任务、用户映射、条目匹配、导入记录和（若可用）播放事件均必须持久化；历史播放事件
  不得塞入 `user_item_state` 聚合表。

本地 NFO 和图片通过扫描自然继承，不需要迁移工具复制。

公开 Emby API 的历史能力必须在 LUX-190 阶段用受控实例和脱敏 fixture 验证。插件和宿主必须
声明能力等级：`ITEM_STATE` 表示只能迁移条目状态，`EVENT_HISTORY` 表示返回真实原始事件。
若源端不支持 `EVENT_HISTORY`，迁移结果明确显示“历史时间线不可用”，但不阻塞其他状态导入。

迁移插件不得连接未经管理员确认的任意地址。Emby 基础地址只接受 HTTP(S)、禁止凭据/查询参数/片段；
宿主执行超时、响应大小、重定向、解析结果和出站网络策略校验。管理员显式允许局域网 Emby 时，
才允许访问私网地址。

---

## 23. 架构决策记录

项目初始化时把以下决定分别写入 docs/decisions。

### ADR-001：模块化单体

- 状态：建议接受。
- 决定：首版单进程、单数据库，通过 Rust 模块隔离。
- 原因：NAS 部署简单、事务清晰、Codex 分步开发更容易。
- 否决：微服务会增加部署、网络和一致性成本。

### ADR-002：SQLite WAL（默认后端）

- 状态：建议接受。
- 决定：内置数据库模式使用 SQLite WAL，数据库必须位于本机卷；它仍是默认后端，但不再是唯一允许的后端。
- 原因：单机、高读低并发写、低运维。
- 风险：单写者；通过短事务、批量和写入配额缓解。需要更高并发写入的部署可在首次引导选择外部 PostgreSQL。

### ADR-003：独立 Emby 兼容边界

- 状态：必须接受。
- 决定：Emby 路由/DTO 与 Lux API/领域模型分离。
- 原因：兼容怪癖不能反向污染核心设计。

### ADR-004：直放优先的 Web 播放

- 状态：已接受；服务端播放细节由 ADR-026 补充。
- 决定：Web 播放使用 0～4 档，始终先尝试档位 0 原始 Range 直放；本地媒体必要时按顺序使用档位 1 Remux、
  档位 2 音频转码、档位 3 硬件转码或档位 4 软件转码。服务端 HLS 只使用会话级临时资源，不生成永久副本。
- `.strm` 永远只允许档位 0；直连失败时返回明确错误，不进入服务端 Remux、转码、HLS 或媒体字节代理。
- 运行时统一使用 Jellyfin 官方 `jellyfin-ffmpeg` FFmpeg 7 正式版，普通 Debian `ffmpeg` 不安装。
- 后果：本地媒体覆盖更多浏览器格式，但服务端需要会话签名、进程组、并发、磁盘配额和生命周期回收治理。

### ADR-005：本地元数据为默认来源

- 状态：已由需求确认。
- 决定：本地 NFO/图片始终读取；默认和“仅补全”只补缺失内容，显式“完整刮削”才刷新未锁定 NFO 字段并替换图片；锁定的 NFO 字段始终保留。
- 后果：媒体目录必须读写，写回可靠性成为核心功能。

### ADR-006：React Web 客户端

- 状态：已接受并实施。
- 决定：核心服务端 Rust；Web 使用 React + TypeScript + Vite。
- 原因：浏览器生态与开发效率。
- 替代：Leptos/Yew，全 Rust 但前端生态和调试成本更高。

> 完整架构决策清单（ADR-001 至 ADR-055 插件平台 v2 等）见 [`docs/decisions/`](decisions/)。

### ADR-014：统一元数据资源目录

- 状态：已由本任务接受。
- 决定：Lux 管理的图片、人物资料和后续对象资源统一放入 `/config/metadata`；数据库继续负责
  关系和查询，媒体目录中的 NFO/本地图片仍按 ADR-005 作为字段级来源。
- 后果：新布局必须支持旧 `/config/people` 只读兼容、原子写入、路径校验和可重建迁移。

### ADR-028：元数据 provider 与宿主实现彻底解耦

- 状态：已接受；由 LUX-201 实施。
- 决定：Lux 主程序只依赖 provider-neutral 的 metadata RPC 和插件目录契约；TMDb、豆瓣以及其他上游
  服务的 HTTP client、endpoint DTO、凭据读取、语言策略和图片 URL 转换全部属于各自的外置插件。
- 兼容：`tmdb`、`douban` 等 provider namespace 可以继续出现在 NFO、Emby DTO、历史 provider ID 和
  旧 `scraperId` 中，但只能由通用兼容层按字符串处理；它们不是主程序的 client、配置或网络探针依赖。
- 配置：宿主为每个插件生成并传递专属 `LUX_PLUGIN_CONFIG_PATH`，metadata 插件不得获得整个 Lux 配置根目录。
  旧共享配置在首次发现/启动时迁移到对应插件配置文件，迁移成功后不再由宿主读取上游专属字段。
- 版本：协议 v1 的 metadata 方法保持不变；TMDb 与豆瓣插件分别在解耦发布中增加一个 patch 版本。
- 原因：避免新增 provider 时修改核心依赖、数据库模型和应用服务，也避免插件读取无关凭据。

### ADR-032：内嵌文本字幕的浏览器优先与远程 STRM 隔离

- 状态：已接受；由 LUX-224 实施。
- 决定：Web 播放器先使用浏览器暴露的 in-band `TextTrack`。浏览器未暴露轨道时，本地媒体允许通过现有
  source-scoped 字幕端点按需抽取原始 SRT/ASS/SSA，复用 Lux 的 Worker 文本解析器；远程 `.strm` 不由 Lux
  拉取媒体或提供字幕代理接口。
- 远程 `.strm` 只有在浏览器本身支持内嵌字幕，或实验性的单次 `fetch`/MSE/Worker 媒体管线满足 CORS、Range、
  鉴权和生命周期条件时才尝试显示。实验失败必须回到原有 Direct Play，不得为了字幕切换到 Lux HLS、服务端
  代理或额外的远程媒体连接。
- PGS/SUP、服务器字幕烧录、HLS 字幕组、完整 ASS/SSA 样式和字幕写回不属于本决定。内嵌字幕选择不进入 Web
  播放会话创建请求，不影响 tier、媒体 URL、进度、心跳或停止接口。
- 原因：浏览器内部媒体管线可能拥有页面不可见的字幕数据；把远程 `.strm` 拉回 Lux 会破坏直连、User-Agent
  绑定和单连接语义，并扩大隐私、SSRF 和资源风险。浏览器能力必须以真实运行时暴露结果为准，不能从 ffprobe
  的轨道枚举推断浏览器一定可渲染。
- 后果：本地文本字幕可以安全提供可控的 Lux fallback；远程 `.strm` 字幕是能力型支持，不承诺所有浏览器，
  且不依赖 302/Redia 的字幕专用合同。兼容性记录必须分别记录视频请求和字幕数据来源。

---

## 24. 全局完成标准

> 集成测试按领域分为 12 个分组 binary 与 8 个独立 binary，另含 2 个 Workspace 插件子 crate；
> 窄测试命令与分组归属见 [`docs/TEST-TARGETS.md`](TEST-TARGETS.md)。

提交或收口一项改动时，按受影响范围满足以下对应标准：

- 改动目标与边界清楚，未意外破坏不相关契约。
- 行为/协议变更与缺陷修复有自动化测试；内部重构与性能优化有对应回归验证或可复现度量。
- `cargo fmt --all -- --check` 与 `cargo clippy --workspace --locked --all-targets --all-features -- -D warnings` 通过。
- 迭代期相关窄测试通过；收口或跨模块改动时通过 `./scripts/check-all.sh`（覆盖 Workspace 全部目标、`check-arch-boundaries.py`、`check-migration-parity.py`、`check-backend-branches.py`、`check-api-types.sh`、`check-proxy-config.sh` 等）。
- 涉及 Web 时，`pnpm --dir web test` 与 `pnpm --dir web build` 通过。
- 生产代码无新增未豁免的 `unwrap`/`expect`/`panic!`/`todo!`，无泄露密钥或敏感日志。
- 数据库 schema 变更同时更新 SQLite/PostgreSQL 迁移与 `docs/migration-map.json`，并可从空库跑通。
- 涉及公开 API、架构边界或 Emby 客户端实测行为变化时，同步更新对应文档、`docs/decisions/` 或 `docs/COMPATIBILITY.md`。

---

## 25. 历史分步实施计划（已归档）

早期按阶段推进的 `LUX-000` 至 `LUX-919` 任务单、验收清单与实施记录（含原第 25、28、29、30 节，合计约 20,000 行）已完整归档至 [`docs/archive/LUX-DEVELOPMENT-TASKS-HISTORY.md`](archive/LUX-DEVELOPMENT-TASKS-HISTORY.md)，保留历史脉络以便追溯。

后续迭代不再强制把每个重构、性能优化或日常修复写成 `LUX-*` 任务流水账；工作流与分级验证规则见根目录 `AGENTS.md`，重大架构变更继续以 `docs/decisions/` 下的 ADR 记录。

---

## 26. 风险与缓解

| 风险 | 影响 | 缓解 |
|---|---|---|
| Emby 客户端依赖未公开行为 | 高 | 早期 P0 探针、真实三客户端测试、独立兼容 DTO、请求序列回归 |
| 兼容范围无限膨胀 | 高 | 只承诺 VidHub、SenPlayer、Infuse 的已测试版本；端点按实际调用加入 |
| 大库全量遍历仍慢 | 高 | 实时局部事件、指纹跳过、持久游标、低优先级、前台读旧索引 |
| inotify 丢事件或 watch 上限 | 高 | 控制台健康检查、PollWatcher/定时调和回退，不以事件作为唯一事实 |
| SQLite 写竞争 | 中 | WAL、本机卷、短批量事务、有限写并发、后台 checkpoint |
| NAS 媒体目录只读 | 高 | 初始化和每库可写检查；写回失败显式展示 |
| TMDb 限流/不可用 | 中 | 本地优先、缓存、限流、退避、任务可重试 |
| 错误自动匹配污染大库 | 高 | 高置信门、候选差距、待处理、重新匹配、字段来源与锁定 |
| .strm URL 泄露令牌 | 中 | 明确产品行为、日志脱敏、只向有权限客户端返回 |
| 浏览器编码支持不足 | 高 | 先用 LUX-184 记录真实能力；4K 目标优先依赖原生/硬件 WebCodecs，不把 WASM 探测结果当作实时保证 |
| 下载权限无法形成 DRM | 已接受 | 文档说明权限边界，不做虚假安全承诺 |
| 临时 NAS 卸载导致条目删除 | 高 | 根路径 availability、完整 generation、删除宽限期 |
| Web 与 Emby API 互相绑死 | 中 | Web 使用 Lux API，二者共享 application service |
| 侵权或品牌混淆 | 高 | clean-room、Lux 品牌、仅用公开资料和自有测试、不复制资产、不绕授权 |

---

---

## 27. 参考资料

实施时优先核对官方资料，不依赖博客复制协议：

- Emby REST API 总览：https://dev.emby.media/doc/restapi/index.html
- Emby 静态 API Browser：https://swagger.emby.media/?staticview=true
- Emby 用户认证：https://dev.emby.media/doc/restapi/User-Authentication.html
- Emby API Key 认证：https://dev.emby.media/doc/restapi/API-Key-Authentication.html
- Emby Identify：https://support.emby.media/support/articles/Identify.html
- Emby Metadata Manager：https://emby.media/support/articles/Metadata-manager.html
- Emby Library Setup：https://emby.media/support/articles/Library-Setup.html
- Emby Web Client 直放说明：https://emby.media/support/articles/Web-Client.html
- Tokio 官方教程：https://tokio.rs/tokio/tutorial
- Axum Router 文档：https://docs.rs/axum/latest/axum/struct.Router.html
- SQLx SQLite 文档：https://docs.rs/sqlx/latest/sqlx/sqlite/index.html
- notify 文档与大目录限制：https://docs.rs/notify/latest/notify/
- SQLite WAL：https://www.sqlite.org/wal.html
- Lettre async SMTP transport：https://docs.rs/lettre/latest/lettre/transport/smtp/struct.AsyncSmtpTransport.html
- SQLite FTS5：https://www.sqlite.org/fts5.html
- TMDb 开发文档：https://developer.themoviedb.org/docs/getting-started
- FFprobe 文档：https://ffmpeg.org/ffprobe.html
- React：https://react.dev/
- Vite：https://vite.dev/guide/
