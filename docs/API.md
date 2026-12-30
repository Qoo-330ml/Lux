# Lux API（当前实现）

Lux 自有 API 使用 `/api/v1`，响应字段使用 camelCase。错误统一为：

```json
{
  "error": {
    "code": "AUTHENTICATION_REQUIRED",
    "message": "需要登录",
    "requestId": "..."
  }
}
```

## 初始化

- `GET /api/v1/setup/status`：返回 `initialized`。
- `GET /api/v1/setup/database`：返回数据库选择状态；首次选择 PostgreSQL 后，`restartRequired` 为 `true`。
- `POST /api/v1/setup/database/restart`：仅在首次初始化、数据库配置已保存且当前进程仍使用其他后端时可用。返回 202 后，Lux 优雅关闭并在同一容器进程内重新启动；页面应等待服务恢复。该接口不接受数据库凭据，也不用于已初始化实例的在线切换。
- `POST /api/v1/setup/complete`：仅在没有用户时创建首个管理员；成功返回 201，重复或并发失败返回 `SETUP_ALREADY_COMPLETED`。201 响应体带可选布尔字段 `restarting`：`true` 表示管理员落库后已经排期重启进程（延迟约 250 ms 发出重启请求，HTTP 层先优雅排空在途请求再重新执行自身），`false` 表示当前进程没有重启句柄（嵌入式或测试构造的状态），此时 setup 本身仍然成功、需要由部署方重启；旧客户端可以忽略该字段。错误响应（含 4xx/5xx）不携带该字段。

请求体至少包含 `username` 和 `password`，可选 `displayName` 和首个媒体库信息。初始化接口不接收 TMDb 配置；TMDb API Key 在插件详情页配置。密码只以 Argon2id PHC 哈希形式写入数据库。首个媒体库的第一轮 `RECONCILE_LIBRARY` 扫描会被上述重启取消（`CANCELLED` + `SERVER_SHUTDOWN`），`201` 里的 `scanJob` 因此指向一个已被取消的任务，管理页能看到“取消 → 新任务”的链路。

新进程启动时的自动补扫不是无条件的，命中全部条件才会为该库重新排队一次扫描：该库**最近一次** `RECONCILE_LIBRARY` 任务是 `CANCELLED` 且 `error = 'SERVER_SHUTDOWN'`（即确有一次被关停打断的首次扫描记录；此后若是 `FAILED` 或已 `COMPLETED`，不再重排）、媒体库仍启用、`libraries.last_scan_at` 为空（从未成功扫描过）、存在媒体根路径且该库当前没有 `PENDING`/`RUNNING` 的扫描任务。补扫前服务会**实测**该库的根路径是否可用（单根探测上限 5 秒，超时按不可用处理并记日志；同一挂载只探测一次、并发探测上限 4，避免失联挂载占满阻塞线程池、不会卡住启动）：至少一个根可用才排队，并把过期的 `library_roots.is_available` 标志修正为可用（扫描本身会丢弃标志为不可用的根，所以这一步必须做）；全部根不可用则跳过并打一条带库 ID 与原因的日志，`libraries.last_scan_at` 保持为空，下一次启动会重新探测（标志位不会被启动流程刷新，所以判定依据是实时探测而不是该列）。单次启动最多检查并排队 512 个候选库（每页 32 个翻页读取）；达到上限时日志会记录本轮排队数与仍符合上述条件、尚未处理的剩余库数（包含同一页里排在上限之后的库），这些库在下一次启动继续处理；剩余库数的统计本身以 10000 为上限，达到该上限时日志写作 `remaining_at_least`（表示“至少”，数量已被截断），不会把下界当成精确值。客户端不需要为此补触发扫描。另有尝试上限：同一库历史上被关停打断的 `RECONCILE_LIBRARY` 记录达到 3 条且 `last_scan_at` 仍为空时停止自动补扫（`OOM`/`SIGKILL` 反复杀死进程的场景），服务会打一条带库 ID 与次数的日志，需要管理员手动扫描并检查内存与日志；手动扫描成功写入 `last_scan_at` 后该库不再受影响。

**不会自动补扫的情况**：setup 时扫描根本没有启动（`201` 的 `scanJob` 为 `null`，没有任何任务行作为恢复证据），例如服务在该步骤出错；这种库重启后不会自动排队，需要管理员在管理页手动触发一次扫描。

## Web 会话

- `POST /api/v1/auth/login`：校验用户名和密码，成功后设置 `lux_session` 与 `lux_csrf` cookie。
- `POST /api/v1/auth/invitations/accept`：公开接受管理员已发出的邀请，不需要登录或 CSRF。JSON 请求体为 `{ "token": "<邀请凭证>", "username": "<用户名>", "displayName": "<显示名称>", "password": "<密码>" }`，整体大小最多 16 KiB；未知字段、无效或过期/撤销/已消费凭证返回固定的 `400 INVALID_REQUEST`，用户名或邮箱冲突返回脱敏的 `409 INVALID_REQUEST`，过大请求返回 `413 INVALID_REQUEST`，数据库不可用返回 `503 DATABASE_UNAVAILABLE`，签名或密码服务不可用返回 `500 INTERNAL`。成功返回 `201 { "created": true }`，不返回账户、邀请快照或凭证。Token 和密码只放在 JSON 请求体中；Lux HTTP 跟踪不会记录 query 或请求体。
- `GET /api/v1/auth/registrations/settings`：匿名只读地返回 `{ "registrationMode": "INVITATION_ONLY" | "PUBLIC_EMAIL" }`，供公开注册页面判断是否显示表单。未设置、损坏或未知配置都按邀请制返回；不暴露配置版本、邮件服务状态或新用户权限。
- `POST /api/v1/auth/registrations`：公开邮箱注册提交，仅 `PUBLIC_EMAIL` 模式可用；无需登录或 CSRF。JSON 请求体 `{ "email", "username", "displayName", "password" }`，最多 16 KiB。有效、重复或已存在账户的申请均返回相同 `202 { "accepted": true, "message": "若申请符合条件，我们会发送邮件" }`；账户不会在此请求中创建。邀请模式返回 `403 PERMISSION_DENIED`；无效输入返回 `400 INVALID_REQUEST`，超过邮箱/连接 peer 频率上限返回 `429 RATE_LIMITED`，请求体过大返回 `413 INVALID_REQUEST`，设置、存储、邮件签名或密码服务不可用返回 `503`。申请验证邮箱后还需管理员批准才会创建账户。
- `POST /api/v1/auth/registrations/verify-email`：公开验证注册邮箱，无需登录或 CSRF。请求体 `{ "token": "<验证凭证>" }`，最多 16 KiB；成功返回 `200 { "verified": true, "status": "PENDING_APPROVAL" }`。无效、过期、撤销或已消费凭证均返回固定 `400 INVALID_REQUEST`，不创建账户；超过连接 peer 频率上限返回 `429 RATE_LIMITED`。
- `POST /api/v1/auth/registrations/resend`：公开重发注册验证邮件，无需登录或 CSRF。请求体 `{ "email": "..." }`，最多 16 KiB；必须提供 `Idempotency-Key` 请求头。有效与不可重发的邮箱均返回和注册提交相同的固定 `202` 响应；相同幂等键重试不会重复入队。超出速率限制返回 `429 RATE_LIMITED`；缺少/无效幂等键或请求体返回 `400 INVALID_REQUEST`，过大请求体返回 `413 INVALID_REQUEST`，队列或存储不可用返回 `503`。首次验证邮件与重发合计每邮箱每小时最多 5 封。
- `GET /api/v1/admin/user-registrations?page=1&pageSize=20`：管理员分页读取已验证且尚待审批的公开注册申请，页大小限制为 1–100。每项仅返回 `id`、`recipientEmail`、`status`、`createdAt`、`emailVerifiedAt` 和普通用户 `permissions` 快照；不返回用户名、显示名称、密码哈希或邮箱凭证。列表需要管理员权限。
- `POST /api/v1/admin/user-registrations/{requestId}/approve`：由管理员确认最终普通用户权限并批准申请。JSON 请求体为 `{ "permissions": { "libraryAccessMode", "libraryIds", "canDownload", "canPlay", "maxSimultaneousPlaybacks", "allowRemux", "allowAudioTranscode", "allowVideoTranscode" } }`；不接受管理员角色字段。仅管理员 Web session 可调用，必须携带 `X-CSRF-Token`；媒体库需存在且启用。成功返回 `200 { "approved": true, "userId": "..." }`。未验证、过期、已处理或账户冲突统一返回 `409 INVALID_REQUEST`，避免通过申请 ID 区分账户状态；权限无效返回 `400 INVALID_REQUEST`。
- `POST /api/v1/admin/user-registrations/{requestId}/reject`：拒绝已验证待审批申请；仅管理员 Web session 可调用，必须携带 `X-CSRF-Token`。成功返回 `200 { "rejected": true }`，并在事务内清除密码哈希、撤销仍有效的邮箱凭证及未发送邮件。未验证、过期或已处理申请统一返回 `409 INVALID_REQUEST`。
- 注册审批的写入会记录不含申请邮箱、密码或验证凭证的管理员审计事件。共享管理员 API Key 不能执行批准/拒绝，因为审核记录必须绑定到管理员 Web session。
- 注册密码及邮箱验证 token 只通过 JSON 请求体传输；不得放入 URL/query，HTTP 跟踪只记录路径且不记录请求体。
- `GET /api/v1/auth/login-background`：公开读取登录页背景，不要求 session。固定海报墙返回 `source: "STATIC"`；媒体库来源最多返回 40 个电影/剧集海报 URL。插件来源只有在其已安装、启用且可用并且缓存未超过 48 小时时，才返回 `PLUGIN:<pluginId>`、经校验的 `contentKind`、署名和图片 URL；接口只读持久化缓存，不启动插件或访问上游。插件不可用、缓存缺失/过期或读取失败时回退 `STATIC`。
- `GET/HEAD /api/v1/auth/login-background/custom-image`：公开读取当前自定义登录背景图片，不要求 session。只有 `org.lux.login-background` 已安装、启用、可用，且其是当前服务器背景来源、配置 `source: "CUSTOM_IMAGE"`、`customImageRightsConfirmed: true` 并存在通过校验的上传图片时才返回图像；这个许可确认由宿主独立检查，其他状态返回 404。只返回 Lux 专用配置目录中的单张文件，不接受路径参数、不做代理。返回 magic bytes 检测出的 JPEG/PNG/WebP Content-Type、`X-Content-Type-Options: nosniff`、内容 SHA-256 ETag 和 `Cache-Control: no-cache, must-revalidate`；支持 `If-None-Match` 304 和无 body 的 HEAD。
- 远程访问由用户策略 `can_remote_access` 控制：经可信 `access-IP resolver` 解析出的客户端 IP 属于本地地址（loopback、RFC1918、IPv4 链路本地、IPv6 ULA/链路本地及其 IPv4-mapped 形式）时为本地请求，其余地址（含公网与 Tailscale/CGNAT `100.64.0.0/10`）为远程请求。远程请求在 Web 登录、Web session、客户端令牌、共享管理员 API Key、管理后台、Emby 兼容接口、播放资源（含签名直链/HLS）、图片与下载以及 WebSocket 握手上统一执行该策略；远程登录被拒绝时撤销新凭证并返回 403，可信代理设置不可读或转发链畸形时返回 503 而不放行。
- 登录失败按来源和用户名限流；失败响应不区分用户不存在、密码错误或暂时封锁。
- `GET /api/v1/auth/me`：读取当前认证主体（Web session、用户级客户端令牌或共享管理员 API Key），返回用户和权限。用户认证时响应为 `{ "user": { "id", "usernameNormalized", "displayName", "isDisabled", "isAdmin", "canManageServer", "canRemoteAccess", "canDownload" }, "serverName": "...", "imageVariantsEnabled": false }`，客户端展示管理入口应以 `canManageServer`（标准管理员同时满足 `isAdmin && canManageServer`）为准；共享管理员 API Key 响应为 `{ "principal": { "type": "shared_admin_api_key", "permissions": { "canManageServer": true, "canRemoteAccess": true } }, "serverName": "...", "imageVariantsEnabled": false }`（无 `user` 字段）。`imageVariantsEnabled` 表示管理员“按显示尺寸提供图片”全局开关状态（默认 `false`，共享 API Key 固定为 `false`）；不再返回 `imageVariantsAvailable`，不读取用户偏好。
- `GET /api/v1/auth/avatar`：读取当前登录用户的自定义头像（支持 Web session 或用户级客户端令牌），返回检测出的 `image/jpeg`、`image/png` 或 `image/webp` 二进制响应；未设置头像返回 404。
- `PUT /api/v1/auth/avatar`：上传或替换当前登录用户的自定义头像（支持 Web session + `X-CSRF-Token`，或用户级客户端令牌且无需 CSRF）。仅接受原始图片二进制请求体（不支持 `multipart/form-data`），`Content-Type` 接受 `image/jpeg`、`image/png`、`image/webp` 或 `application/octet-stream`（服务端按 magic bytes 校验实际图像格式，且若显式声明图片 MIME 须与内容一致）；大小上限为 **5 MiB**（超限返回 `413 INVALID_REQUEST`，格式无效返回 `400 INVALID_REQUEST`）。服务端**不做自动裁切或缩放**，原样存储与返回，建议客户端上传前自行裁切为正方形。成功返回 `200 { "avatarUrl": "/api/v1/auth/avatar" }`。
- `GET /api/v1/auth/profile`：需要当前 Web session，只返回当前账户资料；`user` 包含当前邮箱、`emailVerifiedAt` 和可空的 `pendingEmail`，不会读取其他用户的待验证地址。响应设置 `Cache-Control: no-store`。
- `PATCH /api/v1/auth/profile`：需要当前 Web session 与 `X-CSRF-Token`，或用户级客户端令牌（无需 CSRF），接受可选的 `displayName` 和 `email`。未提供 `email` 或将其设为 `null` 时不修改邮箱；提交新的非空邮箱会创建 24 小时有效的验证 challenge 并排队发送邮件；成功响应仍返回当前已保存邮箱，同时用 `pendingEmail` 显示待验证目标。邮箱只在当前用户提交有效 token 后更新。提交空字符串可清除当前邮箱，并在同一存储事务中撤销未消费验证 challenge、取消关联的待发送邮件。重复的当前已验证邮箱不创建 challenge；无效邮箱返回 `400 INVALID_REQUEST`，请求过频返回 `429 RATE_LIMITED`，验证签名/存储不可用返回 `503`。邮箱冲突在验证时与其他不可接受凭证一样返回固定 `400 INVALID_REQUEST`。响应设置 `Cache-Control: no-store`。
- `POST /api/v1/auth/profile/email-verification/resend`：需要当前 Web session 与 `X-CSRF-Token`，或用户级客户端令牌（无需 CSRF），无请求体。为当前账户的待验证邮箱重新排队验证邮件并撤销旧 challenge；若读取后 challenge 已被替换或消费，则不创建邮件。无论有无待验证地址都返回 `202 { "accepted": true }`，不泄漏账户邮箱状态；响应设置 `Cache-Control: no-store`。请求过频返回 `429 RATE_LIMITED`。
- `POST /api/v1/auth/profile/email-verification/verify`：需要当前 Web session 与 `X-CSRF-Token`，或用户级客户端令牌（无需 CSRF），JSON 请求体 `{ "token": "<验证凭证>" }`，最多 16 KiB。只消费当前登录账户的有效 challenge；成功返回 `200 { "verified": true }`，响应禁止缓存。跨账户、无效、过期、重放及邮箱冲突统一返回固定 `400 INVALID_REQUEST`。Token 不得放入 URL/query。
- `POST /api/v1/auth/logout`：需要有效 `lux_session` 和 `X-CSRF-Token`，成功返回 204 并撤销 session。
- `PATCH /api/v1/auth/password`：需要当前 Web session 与 `X-CSRF-Token`，或用户级客户端令牌（无需 CSRF）。请求体为 `{ "currentPassword": "旧密码", "newPassword": "新密码" }`；当前密码验证成功后写入新的 Argon2id 哈希，成功返回 204，当前密码错误返回 `401 INVALID_CREDENTIALS`。改密后**保留发起本次请求的当前 Web session 或当前用户级客户端令牌**，并立即吊销该用户的其余全部 Web session 与其余客户端令牌。

`lux_session` 为 `HttpOnly; SameSite=Lax; Path=/`，数据库只保存其 SHA-256 哈希；`Secure` 按请求的实际传输方案附加：请求声明 HTTPS（`X-Forwarded-Proto: https`，通常由反向代理注入）时带 `Secure`，明文 HTTP 时**不带**，因此局域网明文地址也能完成登录。`lux_csrf` 不设置 HttpOnly，供同源 Web 客户端读取并通过 `X-CSRF-Token` header 发送；数据库保存 CSRF 哈希。session 有效期为 30 天，注销后立即失效。

cookie 的 `Secure` 属性跟随传输方案，而不是恒为 `Secure`（实现见 `src/network.rs` 的 `is_secure_request` 与 `src/api/admin/admin_common.rs` 的 `secure_cookie_for_request`，明文 HTTP 登录断言见 `tests/web_auth.rs`）。明文 HTTP 部署可用，但凭据与会话在链路上都是明文；面向公网仍应使用 HTTPS，此时会话 cookie 与 Web 端 CSRF cookie 都会带 `Secure`（`web/src/lib/api/client.ts` 只在 `https:` 源写入带 `Secure` 的 CSRF cookie）。`X-Forwarded-Proto` 只用于该传输属性判断和展示信息，不参与认证、授权或 ACL。

## Lux 客户端令牌

需要当前用户 Web session 的 Lux 媒体、搜索、首页、图片、播放和用户状态接口，也接受用户级
Emby AccessToken，因此第三方客户端不需要保存 Web Cookie：

- `X-Lux-Token: <accessToken>`：Lux 客户端推荐使用的请求头。
- `X-Emby-Token: <accessToken>` 或 `X-MediaBrowser-Token: <accessToken>`：兼容同一个用户令牌。
- `Authorization: Bearer <accessToken>`：兼容 Bearer 客户端。

AccessToken 通过 `POST /Users/AuthenticateByName` 获取，按用户执行媒体库 ACL 和远程访问策略；撤销
Emby token 后上述 Lux 请求立即失效。显式携带用户令牌的请求不需要 Cookie CSRF，因为浏览器不会自动
附带这些请求头。当该用户拥有 `canManageServer == true`（标准管理员账号同时满足 `isAdmin && canManageServer`）时，同一用户级客户端令牌也可调用 `/api/v1/admin/*` 管理接口（以及 `/api/v1/items/{itemId}/images/search`、`.../images/select`、`PATCH /api/v1/items/{itemId}/metadata`），无需 Web Cookie 或 CSRF；非管理员用户携带客户端令牌调用管理接口返回 `403 PERMISSION_DENIED`，无效或缺失令牌返回 `401 AUTHENTICATION_REQUIRED`。仅 `GET|POST|DELETE /api/v1/admin/api-key*` 与 `POST /api/v1/admin/user-registrations/{requestId}/approve|reject` 等高敏端点仍限管理员 Web session 使用，不接受客户端令牌或共享 API Key。`X-Lux-Api-Key` 和 `api_key` 查询参数仍只表示 LUX-182 的共享管理员 API Key，不能
用来冒充普通用户。

数据库连接池的 `maxConnections` 默认值为 SQLite 8、PostgreSQL 8；可通过进程环境变量
`LUX_DB_MAX_CONNECTIONS` 在 1-100 范围内覆盖，未设置或为空时使用默认值。管理员健康接口的
`database.pool.maxConnections` 返回当前生效值。

## 媒体库管理（LUX-030）

以下接口要求管理员认证（有效管理员 Web session、拥有 `canManageServer` 的用户级客户端令牌，或共享管理员 `X-Lux-Api-Key`）；使用 Web session 执行写操作时还要求 `X-CSRF-Token`，客户端令牌与共享 API Key 无需 CSRF：

- `GET /api/v1/admin/libraries`：列出媒体库及其根路径。
- `POST /api/v1/admin/libraries/scan`：管理员为所有已启用媒体库排队一次全库扫描（已停用媒体库跳过；若某库已有活动扫描任务则复用该任务并返回），无需请求体。成功返回 `202` 和 `{ "scope": "ALL", "jobs": [ ... ] }`，每项字段与单库扫描的 `job` 一致；新创建的扫描任务会记录 `SCAN_STARTED` 审计事件。
- `POST /api/v1/admin/libraries`：创建媒体库。请求体为 `{ "name": "Movies", "kind": "MOVIE", "realtimeWatchEnabled": false, "scraperId": "tmdb" }`，`kind` 支持 `MOVIE`、`SERIES`、`MIXED`；`realtimeWatchEnabled` 省略时默认开启。`scraperId` 可省略或为 `null`，表示不进行在线刮削，但仍读取本地 NFO 和图片。
- `PATCH /api/v1/admin/libraries/{libraryId}`：运行时更新实时文件监控、全量校验/元数据 cron 计划、扫描/探测并发、`scraperId` 和媒体库策略覆盖。`realtimeWatchEnabled` 与 `realtimeMetadataAutoMatchEnabled` 相互独立；关闭前者会停止该媒体库根目录的实时文件监控，但不影响手动扫描、计划调和或外部刷新接口。历史 `incrementalSchedule` 字段仍会被兼容接受但始终为 `null`。字段均可省略；计划、`scraperId` 和 `mediaStrategy` 使用 `null` 清空，计划表达式必须是标准五段式 cron（分 时 日 月 周），最长 128 个字符；扫描并发范围为 1-1024，探测并发范围由探测器配置约束。设置 Docker 环境变量 `LUX_SCAN_CONCURRENCY` 后会全局覆盖媒体库的 `scanConcurrency`。例如 `{ "realtimeWatchEnabled": false, "scraperId": "tmdb", "scanConcurrency": 64, "reconciliationSchedule": "0 3 * * *", "metadataSchedule": "*/5 * * * *" }`。修改无需重启，下一次调度轮询读取最新配置；刮削器必须已安装且配置完成。
- `DELETE /api/v1/admin/libraries/{libraryId}`：管理员异步删除媒体库。服务先持久化删除任务并立即隐藏媒体库（任务停在 `PENDING`，由后台调度轮在 15 秒内领取执行，不在请求内删数据），返回 `202` 和 `{ "job": { "id", "libraryId", "libraryName", "status", "stage", "processedCount", "errorCode" } }`。状态为 `PENDING`、`RUNNING`、`COMPLETED`、`FAILED` 或 `CANCELLED`；重复提交活动任务返回已有任务。数据库内容分批清理，原媒体文件保留。
- `GET /api/v1/admin/library-deletion-jobs?page=1&pageSize=20&status=RUNNING`：分页查询媒体库删除任务，响应包含 `jobs`、`page`、`pageSize` 和筛选后的 `total`；页大小上限 100；`status` 可省略，或使用 `OPEN`（未完成，即除 `COMPLETED` 外的全部状态）、`PENDING`、`RUNNING`、`COMPLETED`、`FAILED`、`CANCELLED`。管理端媒体库页的“正在删除的媒体库”只请求 `OPEN`；已完成的删除记录不进入该视图，仍可按精确状态查询。
- `POST /api/v1/admin/library-deletion-jobs/{jobId}/retry`：重试失败或服务重启后取消的任务，返回 `202` 和 `{ "job" }`，从已提交的删除状态继续。写操作需要管理员身份及 CSRF 校验。
- `POST /api/v1/admin/libraries/{libraryId}/roots`：添加根路径。请求体为 `{ "path": "/media/movies" }`；成功后自动创建异步扫描任务并返回 `scanJob`，扫描完成后若配置刮削器会继续自动匹配元数据。
- `PATCH /api/v1/admin/users/{userId}/libraries/{libraryId}`：将媒体库加入或移出普通用户的显式访问范围。请求体为 `{ "canView": true }`，需要管理员 Web session 和 CSRF；没有任何显式允许项时，用户默认可访问全部已启用媒体库，有显式允许项时仅能访问这些媒体库。
- `POST /api/v1/admin/libraries/{libraryId}/scan`：创建并异步执行分批扫描任务，返回 202 和 job 状态。
- `POST /api/v1/admin/libraries/{libraryId}/scan-path`：管理员按媒体库根目录下的相对路径创建局部 `INCREMENTAL_SCAN`。请求体为 `{ "rootId": "<libraryRootId>", "path": "Movies/NewMovie", "recursive": true }`；单根媒体库可省略 `rootId`，多根媒体库必须提供。`path` 必须是非空的库内相对路径，不接受 `.`, `..`、绝对路径、反斜杠穿越或 Windows 盘符；当前 `recursive` 必须为 `true`。接口只入队路径并返回 202，不在 HTTP 请求中扫描目录。
- `POST /api/v1/admin/libraries/{libraryId}/refresh-local-metadata`：管理员对库内**精确目录**重新索引本地 NFO 与图片，不扫描整个根目录。用于外部工具（刮削器、Immortal 等）在视频文件未变化时写入或修复了旁车文件的场景：局部扫描只处理指纹变化的文件，全库回填要遍历根目录所有文件，两者都不适用。请求体为 `{ "rootId": "<libraryRootId>", "paths": ["Movies/NewMovie"] }`；单根媒体库可省略 `rootId`。`paths` 为库内相对目录（至少 1 个、最多 2000 个，规则同 `scan-path`），目录下任意深度的视频/STRM 文件都会被重新索引（单次最多 20000 个条目）。接口返回 202 和 `{ "scope": "LOCAL_METADATA", "directories": n, "entries": m }`，实际工作在后台串行执行；路径无效或列表为空返回 422。
- `POST /api/v1/admin/libraries/{libraryId}/reconcile`：按当前库配置创建并异步执行一次调和扫描；已停用或不存在的媒体库返回 404。
- `POST /api/v1/admin/jobs/{jobId}/cancel`：请求取消扫描任务，返回 202。
- `GET /api/v1/admin/jobs?page=1&pageSize=50&status=FAILED`：管理员分页查看扫描任务，可按 `PENDING`、`RUNNING`、`COMPLETED`、`CANCELLED` 或 `FAILED` 过滤。
- `GET /api/v1/admin/jobs/{jobId}/events?page=1&pageSize=100&level=ERROR&eventCode=SCAN_IO`：查看单个任务的结构化生命周期日志，支持级别和稳定事件代码筛选；页大小限制为 1-100。任务事件写入 `/config/logs/` JSONL 文件，查询覆盖活动文件与保留中的压缩归档；升级前的数据库历史由 LUX-315 迁出。
- `POST /api/v1/admin/jobs/{jobId}/retry`：重试已失败或已取消的扫描任务，创建新的扫描任务并返回 202。
- `GET /api/v1/admin/scheduled-tasks?page=1&pageSize=100`：分页查看所有已注册的任务，包含 `ownerType`、媒体库名称、`taskType`、`name`、`description`、`sourceType`、可空 `pluginId`、`schedule`、启用状态、资源限制和更新时间；结果也包含已停用或尚未配置计划的注册项。
- `PUT /api/v1/admin/scheduled-tasks`：只修改已注册任务的 cron 计划。媒体库任务使用 `{ "ownerType": "LIBRARY", "ownerId": "...", "taskType": "RECONCILIATION_SCAN|METADATA_PARSE", "schedule": "0 3 * * *", "isEnabled": true }`；全局 STRM 任务使用 `{ "ownerType": "GLOBAL", "ownerId": "global", "taskType": "STRM_MEDIA_INFO", "schedule": "0 3 * * *" }`；全局弹幕任务使用相同的 owner 字段和 `taskType: "DANMAKU_MATCH"`，例如 `{ "schedule": "0 2 * * *" }`；媒体库级评分同步任务使用 `{ "ownerType": "LIBRARY", "ownerId": "...", "taskType": "RATINGS_SYNC", "schedule": "0 4 * * 0" }`，计划写入 `org.lux.trakt-ratings` 插件配置的 `schedule` 字段。媒体库任务传 `schedule: null` 或 `isEnabled: false` 会清空计划；STRM、DANMAKU_MATCH、CHAPTER_DETECTION 和 RATINGS_SYNC 任务的计划必须非空，并会同步回对应插件配置。实时增量扫描（`INCREMENTAL_SCAN`）由文件系统事件触发，不属于此接口管理范围。不存在的注册项返回 404，不会因为管理请求凭空创建任务。写操作需要管理员 Web session 和 CSRF，并与对应的媒体库或插件配置保持同一份配置。Lux 按 UTC 解释 cron 表达式。
- `POST /api/v1/admin/scheduled-tasks/run`：立即执行一个已注册任务，返回 `202` 和 `{ "status": "ACCEPTED", "taskType": "...", "run": { ... } }`；`run` 的形状随任务类型变化，扫描、元数据、片头片尾和媒体库封面为 `{ "jobId" }`，STRM 信息为 `{ "operationId", "jobIds" }`，弹幕匹配为 `{ "jobIds" }`，评分同步为 `{ "runId", "libraryId" }`（`runId` 是每次运行的 UUID，只用于日志关联）。任务未注册返回 404，任务当前不可执行返回 409，同类任务已有运行中的作业（含同一媒体库的评分同步）返回 409。写操作需要管理员 Web session 和 CSRF。
- `RATINGS_SYNC`（评分同步）：媒体库级插件任务，由 `org.lux.trakt-ratings` 清单注册，默认计划为 UTC 每周日 `0 4 * * 0`。每次执行在后台分页遍历该媒体库的电影、剧集和分集，只对已有 NFO 旁车的条目向插件批量查询评分（每批 50 条），把可信结果写回旁车的 `<ratings>` 容器（保持插件给出的顺序）与平铺 `<rating>`/`<votes>`/`<criticrating>`，然后主动刷新改动目录的本地元数据。没有旁车的条目不查询、不会新建旁车；`matchedBy=title+year` 或 `lowConfidence` 的结果不写入；服务端校验插件返回的名称、分数（0-10）、票数和 `max=10`。运行没有独立的作业行和进度端点，只能通过服务端日志观测（结束时输出一行 `scanned/queried/written/unchanged/skipped_*/failed` 汇总）；服务重启会丢弃正在进行的运行，已写入的旁车保持有效。
- `GET /api/v1/admin/scheduled-task-plans?page=1&pageSize=50&taskType=...`：按任务类型分页查看执行计划，返回计划名称、计划类型、Cron、启停状态、来源、资源限制及目标媒体库摘要。计划列表不把一个计划内的多个媒体库展开成多条注册项。
- `POST /api/v1/admin/scheduled-task-plans`：创建媒体库作用域执行计划，请求体为 `{ "taskType": "RECONCILIATION_SCAN", "name": "大库组", "schedule": "0 2 * * 1", "isEnabled": true, "libraryIds": ["..."] }`。选中的媒体库会从同一任务类型的旧计划原子移动到新计划；空媒体库列表、无效任务类型或跨插件来源的媒体库组合返回结构化校验错误。
- `PATCH /api/v1/admin/scheduled-task-plans/{planId}`：更新计划名称、Cron、启停状态和媒体库范围。一个媒体库在同一任务类型下只能属于一个计划；默认计划不能把媒体库移成无计划状态。计划配置和旧媒体库级任务镜像在同一事务中更新。
- `DELETE /api/v1/admin/scheduled-task-plans/{planId}`：删除自定义媒体库执行计划，计划内媒体库和旧任务配置镜像原子回到匹配的默认计划，成功返回 204。默认计划和全局插件计划不可删除，返回结构化冲突错误。
- `POST /api/v1/admin/scheduled-task-plans/{planId}/run`：立即派发执行计划，返回已接受的媒体库运行任务 ID；未接受（已有活动任务或单库校验/服务错误）的媒体库 ID 通过 `skippedLibraryIds` 返回。运行任务仍按媒体库独立记录、取消和重试，并受全局扫描队列限制；单个媒体库失败不会阻止计划内其他媒体库派发。
 - `POST /api/v1/admin/strm-probe-jobs`：按 `org.lux.strm-media-info` 已保存的插件配置创建并异步执行 STRM 媒体信息/缩略图任务，返回 202 和按库拆分的任务；不从请求体读取媒体库或并发配置，也不返回 URL。
- `GET /api/v1/admin/strm-probe-jobs?page=1&pageSize=50&status=FAILED`：分页查看 STRM 探测任务，状态支持 `PENDING`、`RUNNING`、`COMPLETED`、`CANCELLED` 和 `FAILED`。
- `GET /api/v1/admin/strm-probe-jobs/{jobId}`：查看单个 STRM 探测任务的状态、进度、并发、旁车开关和安全错误摘要。
- `POST /api/v1/admin/strm-probe-jobs/{jobId}/cancel`：请求取消 STRM 探测任务，返回 202；worker 不再领取新媒体源。
- `POST /api/v1/admin/strm-probe-jobs/{jobId}/retry`：重试失败或已取消的 STRM 探测任务，返回新的任务并异步执行 202。
- `PUT /api/v1/admin/plugins/org.lux.intro-outro-detector/config`：只保存片头片尾插件的并发、开头/结尾窗口、匹配阈值和 Cron 参数；媒体库归属由 `chapterSourceId` 保存。旧 `libraryIds` 配置仅用于兼容迁移，不再作为调度事实来源。
- `POST /api/v1/admin/libraries`：创建媒体库时可传 `chapterSourceId`；该字段仅剧集库或混合库可设置，省略或为 `null` 表示关闭片头片尾来源。
- `PATCH /api/v1/admin/libraries/{libraryId}`：可更新 `chapterSourceId`。该字段仅剧集库或混合库可设置；值必须来自已安装、已启用且配置完整并声明 `chapters.detect` 或 `chapters.lookup` 的插件；传 `null` 清除选择。混合库仅对剧集/分集检测，运行时输出只返回当前库所选来源的章节标记，切换来源不会删除历史标记。
- `GET /api/v1/admin/chapter-sources?page=1&pageSize=50`：分页列出可供媒体库选择的片头片尾数据源。
- `POST /api/v1/admin/libraries/{libraryId}/chapter-detection`：管理员立即启动该媒体库的片头片尾检测任务，可选覆盖插件 ID、并发、窗口、阈值和 `forceRefresh`；不读取或探测容器普通章节。自动任务由媒体库选中的章节来源注册：本地音频检测默认每周运行，TheIntroDB 在线来源默认每天运行。
- `GET /api/v1/admin/chapter-detection-jobs?page=1&pageSize=50&status=FAILED`、`GET /api/v1/admin/chapter-detection-jobs/{jobId}`：分页查看或读取检测任务。
- `POST /api/v1/admin/chapter-detection-jobs/{jobId}/cancel`、`POST /api/v1/admin/chapter-detection-jobs/{jobId}/retry`：取消或重试检测任务；写操作需要管理员 Web session 和 CSRF。
- `POST /api/v1/admin/libraries/{libraryId}/danmaku/match`：管理员提交 `{ "concurrency": 2, "overwrite": false }`，为已索引的本地视频创建异步弹幕匹配任务；`concurrency` 支持 0-64，0 表示不设插件级并发限制但仍受宿主资源上限约束，成功返回 202，默认不覆盖已有同名 XML。
- `GET /api/v1/admin/danmaku/match-jobs?page=1&pageSize=50&status=FAILED`：分页查看弹幕匹配任务；详情、取消和重试分别使用 `/api/v1/admin/danmaku/match-jobs/{jobId}`、`/cancel` 和 `/retry`。
- `GET /api/v1/admin/items/{itemId}/danmaku/search?query=&sourceId=&limit=`：管理员为单个 `MOVIE`/`EPISODE` 条目搜索弹幕候选（ADR-052 P5），经已启用、配置完成且声明 `danmaku.search`/`danmaku.fetch` 的弹幕插件查询上游。`query` 缺省使用该条目自身的标题（剧集用剧名），trim 后 1-200 字符且不含控制字符；`limit` 默认 20、上限 50；`sourceId` 缺省取条目的默认媒体源。成功返回 `{ "items": [{ "provider", "animeId", "animeTitle", "episodes": [{ "episodeId", "title" }] }], "supported": true }`，候选条数受服务端上限约束（插件多返回的部分被截断）。条目不存在返回 404，条目不是可匹配的本地视频返回 400 `INVALID_REQUEST`；插件未安装/未启用/配置未完成/未声明手动匹配能力一律返回 409 `PLUGIN_UNAVAILABLE`，错误信息区分“弹幕插件不支持手动匹配”，不是 500/503；插件返回无效数据返回 503 `PLUGIN_UNAVAILABLE`。该端点只接受管理员 Web session（普通用户 403 `PERMISSION_DENIED`），并按管理员会话限流（生产默认每秒 2 次，超限 429 `RATE_LIMITED` 且带 `Retry-After: 1`），因为每次搜索都会触发上游请求。普通用户请求永远不会调用上游。
- `POST /api/v1/admin/items/{itemId}/danmaku/match`：提交 `{ "sourceId"?: string, "provider"?: string, "animeId"?: string, "episodeId": string, "overwrite": bool }`，为该条目所属媒体源创建**单条**持久化弹幕匹配作业（复用 `danmaku_match_jobs`/`danmaku_match_job_items` 与现有 Worker 池，`totalCount=1`，`libraryId` 取条目所属媒体库），成功返回 202 与现有 match-jobs 作业 DTO。作业标记为手动类型（`kind=MANUAL`），作业项记录所选 `provider`/`animeId`/`episodeId`，Worker 因此跳过 `danmaku.match`，直接 `danmaku.fetch` 取该集，并与自动匹配共用解码、`validate_danmaku_xml` 与原子写入，写入成功后才登记 `danmaku_tracks`。`provider` 是插件返回的不透明标签，缺省、空串或纯空白表示不指定；文件由 Lux 写入后它记入 `danmaku_tracks.provider`，因此该列为空的 track 在删除时视为用户自带旁车；创建、跳过、失败或取消的作业不会改动已有 track。`overwrite=false` 且已存在有效同名 `.xml` 时作业项记 `SKIPPED` 且保留原文件（作业仍算成功收尾），`overwrite=true` 覆盖。库内已有活动弹幕作业返回 409；媒体库**不需要**在弹幕插件配置的“允许媒体库”中——该选择只约束自动整库匹配（`docs/LUX-DEVELOPMENT.md` §3.7），手动匹配是管理员对单个条目的显式操作；插件未安装/未启用/配置未完成返回 409（“弹幕插件未启用或配置未完成”），未声明手动匹配能力返回 409（“弹幕插件不支持手动匹配”）。失败或取消的手动匹配作业可以 `/retry`：重试会新建同样只含一个目标的手动作业，并沿用作业项记录的 provider 与分集（因此仍走 `danmaku.fetch`，不会退回 `danmaku.match`）；作业项已不存在时返回 409，不会变成整库作业。写操作需要管理员 Web session 与 CSRF；审计事件 `DANMAKU_MANUAL_MATCH_STARTED` 只记录条目、媒体源与 `overwrite`，不记录搜索文本、上游 URL 或 token。
- `DELETE /api/v1/admin/items/{itemId}/danmaku?sourceId=&confirmUserSidecar=`：删除该媒体源已登记的旁车 `.xml` 与 `danmaku_tracks` 行，成功返回 204。仅当旁车路径通过现有媒体根与符号链接安全校验时删除文件；路径越界、旁车是符号链接或不是普通文件返回 400 `INVALID_REQUEST` 且不删除任何东西；媒体文件已不存在（被删除或被标记 missing）时无法确认路径安全，因此只清理 `danmaku_tracks` 登记、不动磁盘文件，同样返回 204；未登记该媒体源返回 404 `NOT_FOUND`；旁车文件已不存在但登记仍在时只清理登记。`danmaku_tracks.provider` 为空表示用户自带旁车，必须带 `confirmUserSidecar=true`，否则返回 409 `INVALID_REQUEST`。手动匹配在创建作业时**不会改写已存在的 track 行**：只有作业真正写入（`WRITTEN`）且该源的 track 行由作业创建时才记录 provider；因此对已有 track 行（含用户自带旁车）发起手动匹配后，即使覆盖写入成功，`provider` 仍为空，删除时仍需确认。扫描器重新扫描把 Lux 写入的旁车 provider 重置为空是既有行为，同样只会多要一次确认。文件删除使用异步 `tokio::fs`，不在 Tokio 核心线程做阻塞 IO；写操作需要管理员 Web session 与 CSRF，审计事件 `DANMAKU_SIDECAR_DELETED`（`targetId` 为实际解析出的媒体源 ID，`metadata.sourceId` 同为该 ID）。
- `GET/PATCH /api/v1/admin/settings`：读取或调整 `serverName`、兼容保留的 `resumePlayedPercent`、`resumeMinTicks`（非负）、`forceAdminLibraryOrder`、`loginBackgroundSource` 和 `mediaStrategy`。`loginBackgroundSource` 支持 `STATIC`、`RECENTLY_ADDED` 或 `PLUGIN:<pluginId>`；插件来源仅接受已安装、启用、可用且声明登录背景能力的插件。响应包含不泄露插件异常详情的 `loginBackgroundSourceStatus`；当前选择的插件失效时仍保留原选择，未提交该字段的其他设置可以继续保存。`forceAdminLibraryOrder` 默认 `false`；开启后普通用户的有效媒体库顺序固定为管理员账号的首页媒体库顺序。自动标记已看的个人阈值请使用 `/api/v1/auth/settings`；`resumePlayedPercent` 不再控制个人自动已看或继续观看。`serverName` 会去除首尾空格，长度限制为 1-80 个字符，不接受控制字符。媒体策略的图像开关为 `poster`、`logo`、`thumbnail`、`banner`、`disc`、`artwork`、`wallpaper`，另有元数据/图片语言、地区、默认刮削器、`metadataRefreshMode`（`FILL_MISSING` 或 `FULL_REFRESH`）、最大背景图数量、字幕默认值和 `applyScope`（`NEW_CONTENT`、`SELECTED_CONTENT`、`ALL_CONTENT`）。最小下载宽度已移除（LUX-884，宽度选择归刮削器插件）：旧请求里的 `images.minDownloadWidth` 与层级单元格的 `minWidth` 仍被接受但忽略，响应不再返回这两个键。`images.variantCache` 为可选的按显示尺寸图片缓存配置：`enabled`（默认 `false`）、`maxFiles`（100–1,000,000，默认 20,000）、`maxBytes`（64 MiB–64 GiB，默认 2 GiB）和 `concurrency`（1–4，默认 2）；旧策略 JSON 缺少该对象时默认关闭，不需要 migration。旧策略 JSON 缺少新增字段时默认按 `FILL_MISSING` 处理。网络代理设置通过 `networkProxyUrl` 写入，支持 `http`、`https`、`socks4`、`socks4a`、`socks5` 和 `socks5h`；传 `null` 清除。响应中的 `networkProxy` 只返回脱敏地址、是否配置认证、来源和重启提示，不返回认证信息。URL 型 `.strm` 的播放解析走 Lux 的直连请求，不经过 Lux 的全局出站代理；Lux 会把播放器 User-Agent 转发给上游。写操作需要管理员 Web session 和 CSRF，响应不包含任何插件凭据。
- `GET/PATCH /api/v1/admin/settings` 还提供 `trustPrivateProxies` 与 `trustedProxyCidrs`：`trustPrivateProxies` 为布尔开关，默认 `true`，开启时自动将私网及环回地址段（`127.0.0.0/8`、`10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`、`::1/128`、`fc00::/7`）并入可信代理集合，关闭后仅信任显式 `trustedProxyCidrs` 与容器默认网关；`trustedProxyCidrs` 未配置时返回 `[]`，PATCH 省略字段时保留，传 `[]` 清除，最多接受 100 个 IPv4/IPv6 地址或 CIDR，并按网络地址规范化、拒绝非法或重复项。该设置由管理员 Web session 与 CSRF 保护，并同步到嵌入式 HexGate，用于全部访问判定（IP/CIDR 黑名单、`can_remote_access` 的本地/远程区分与播放/审计 IP 解析）：服务端从连接对端地址开始，仅当对端属于已配置可信代理时才读取完整 `X-Forwarded-For` 链，并从右向左去除可信代理跳点；不可信对端不能用转发头伪造 ACL 地址或本地身份。它不使用 `X-Real-IP`、`Forwarded` 或 `X-Forwarded-Proto` 作 ACL 判定。
- `GET/PATCH /api/v1/auth/settings`：读取或调整当前登录用户的 `playedPercent`（1-100，默认 95）和 `useAdminLibraryOrder`（普通用户默认 `true`）。响应中的 `preferencesVersion` 是同一账户偏好版本；PATCH 修改 `playedPercent` 时可带 `expectedVersion`，陈旧版本返回 409 `VERSION_CONFLICT`，省略版本的旧客户端由服务端读取当前版本后作 CAS 写入。只改 `useAdminLibraryOrder` 不推进偏好版本。响应中的 `libraryOrderForced` 表示服务器强制项是否锁定该个人选项；强制时有效值始终为 `true`，写入 `false` 也不会改变有效状态。写操作需要当前用户 Web session 和 CSRF，或用户级客户端令牌。
- `GET/PATCH /api/v1/auth/account-preferences`：读取或更新当前登录用户跨设备同步的主题、强调色、首页区块、音轨/字幕语言、自动连播、个人媒体库顺序和自动标记已看阈值。图片优化仅由管理员全局开关控制；不再返回或接受 `optimizedImages`，旧客户端提交该字段返回 400，需刷新 Web 资源。GET 还返回 `version`（无版本化记录时为 `0`）和 `updatedAt`；版本为 `0` 时，媒体库顺序和阈值读取旧服务端设置。PATCH 需提供 `expectedVersion` 与基本偏好字段；`libraryOrder` 和 `playedPercent` 可省略以保持旧值。媒体库顺序只接受当前用户可访问的媒体库 ID，响应会过滤不可访问的 ID。所有这些字段与 `/settings`、`/library-order` 的兼容写入口共用 CAS 版本；首次写入版本为 `0`，成功响应返回递增的 `version` 和服务端 `updatedAt`。陈旧版本返回 409 `VERSION_CONFLICT`，客户端应重新读取后提示用户处理冲突；非法设置返回 400。写操作需要当前用户 Web session 和 CSRF，或用户级客户端令牌（无需 CSRF）。`audioLanguage` / `subtitleLanguage` 服务端按最长 64 字符且无控制字符保存，为兼容现有 Web 界面维持推荐词表：
  - `audioLanguage` 推荐取值：`"原始音轨"`（默认）、`"简体中文"`、`"English"`、`"日本語"`（客户端可按需与 ISO 639-1/2 如 `zh`/`en`/`ja` 做双向映射）。
  - `subtitleLanguage` 推荐取值：`"关闭字幕"`、`"简体中文"`（默认）、`"繁體中文"`、`"English"`（历史兼容取值 `"关闭"`；客户端可按需与 ISO 639-1/2 及关闭态做双向映射）。
- `GET/PATCH /api/v1/auth/library-order`：读取或调整当前登录用户的媒体库顺序；写入 `{ "libraryOrder": ["<libraryId>", ...] }`，可选传 `expectedVersion`。只接受当前用户可访问的媒体库 ID，未提交的可访问媒体库稳定追加到末尾；成功响应包含 `preferencesVersion`。带陈旧版本返回 409 `VERSION_CONFLICT`；省略版本的旧客户端由服务端读取当前版本后作 CAS 写入。普通用户有效开启 `useAdminLibraryOrder` 或服务器强制项时，读取和排序消费返回管理员账号的顺序，写入不会覆盖个人顺序；否则使用当前用户自己的顺序。写操作需要当前用户 Web session 和 CSRF，或用户级客户端令牌。该有效顺序同时用于 Lux Web 和 Emby `Views`、虚拟根目录、`VirtualFolders` 及 `OrderedViews`。
- 弹幕插件 `org.lux.danmaku` 的配置通过通用 `PUT /api/v1/admin/plugins/{pluginId}/config` 保存；除 `providerBaseUrl` 外还支持 `concurrency`（0-64，默认 2；0 表示不设插件级限制）和 `overwrite`（默认 `false`，勾选后每次运行覆盖已有同名 XML）；`providerBaseUrl` 只在插件配置响应中以脱敏值展示，主设置页不再保存弹幕配置。
- `transcoding` 是 `GET/PATCH /api/v1/admin/settings` 中的服务端转码策略，字段为 `enabled`、`hardwareEncoder`（`NONE`、`h264_nvenc`、`h264_qsv`、`h264_vaapi`、`h264_videotoolbox`）、`remuxSessions`（封装转换与音频转码共用，0 禁用这两档）、`hardwareSessions`、`softwareSessions`、`sessionQuotaMb`（单会话，0 不限）、`globalBudgetMb`（所有 HLS 会话合计，0 不限）、`minFreeSpaceMb`（0 关闭保护）、`maxVideoBitrateKbps`（0 使用编码器默认，不会调高客户端请求的更低码率）、`softwarePreset`（`ultrafast`…`medium`）、`maxOutputHeight`（0 保持原始，否则按比例缩小、不放大）、`audioBitrateKbps`（32–512）、`hardwareDevice`（VAAPI/QSV 的 DRM 渲染节点，默认 `/dev/dri/renderD128`）和 `hardwareDecode`（默认关闭，开启后在输入前注入厂商 `-hwaccel`）。PATCH 省略该对象时保留原值；越界、未知 preset、未知编码器或非法设备路径返回 400 `服务端转码设置无效` 且不落库。保存后对新建会话生效，运行中的会话保持原参数。响应另含只读 `transcodingOptions`（`hardwareEncoders`、`softwarePresets`）与 `transcodingStatus`（`encoder`、`available`、`checkedAt`、`error`）。部署层 `LUX_HLS_HW_ENCODER` 与 `LUX_HLS_GLOBAL_DISK_BUDGET_BYTES` 优先于此处设置。
- `transcodingStatus` 来自硬件编码器自检：启动、保存设置和 `POST /api/v1/admin/settings/transcoding/probe` 时，用与真实转码相同的厂商参数跑一次单帧编码。`available=false` 时 Web 与 Emby 计划不会选择硬件档，改用软件转码；硬件档启动失败（进程退出、无清单或并发许可不足）会自动用软件档重启同一会话，并把会话档位更新为实际值。该自检不验证硬件解码，也不代表 4K 实时能力。
- 关闭 `transcoding.enabled` 时，Web 播放计划对需要服务端处理的媒体返回 `UNSUPPORTED` + `reason=SERVER_TRANSCODING_DISABLED`，Emby `PlaybackInfo` 不再声明可转码也不再强制关闭直放；`.strm` 行为不变。该开关只作用于实时播放的 HLS 转码，不影响缩略图/截图、媒体信息探测、章节检测等仍由 FFmpeg/FFprobe 承担的后台任务。
- `newUserPermissions` 是 `GET/PATCH /api/v1/admin/settings` 中的新账号默认权限快照，包含 `libraryAccessMode`（`ALL`、`SELECTED`、`NONE`）、`libraryIds`、`canDownload`、`canPlay`、`maxSimultaneousPlaybacks`、`allowRemux`、`allowAudioTranscode` 和 `allowVideoTranscode`。未配置时默认为 `NONE`、空媒体库列表、禁止下载、允许播放、同时播放上限 2，并允许封装/音频/视频转换。PATCH 提交完整对象；`SELECTED` 空列表保存为 `NONE`，`ALL/NONE` 必须使用空 `libraryIds`，指定项必须是唯一且已启用的普通媒体库 ID，播放上限不得为负。无效对象返回 400。Lux 管理 API `POST /api/v1/admin/users` 和 Emby 管理员 `POST /Users/New` 创建账号时会原子应用当前快照；Emby 显式复制选项随后按其请求覆盖对应策略或配置。设置读取失败时创建返回 503 且不创建账号。PATCH 需要管理员 Web session 和 `X-CSRF-Token`。
- `GET /api/v1/admin/transcoding/sessions`：管理员只读接口，返回当前活动的服务端 HLS 会话（最多 24 条）与汇总
  `summary`（`activeCount`、`hardwareCount`、`softwareCount`、`streamCopyCount`、`outputBytes`）。每个会话包含
  用户、条目标题、档位、容器、音视频 codec、编码时间与 `progress`（`fps`、`speed`、`latestSegmentBitrateKbps`、
  `averageBitrateKbps`、`directoryBytes`、`outTimeSeconds`、`droppedFrames`、`finished`、`updatedAt`）；
  尚未启动 FFmpeg 的会话 `progress` 为 `null`。该接口只读取数据库与内存进度，会按会话目录统计输出字节。
- `DELETE /api/v1/admin/transcoding/sessions/{sessionId}`：管理员停止一个活动的服务端 HLS 会话，等同该会话本人发送
  `STOPPED`；成功 204，会话不是 `SERVER_HLS` 或已经结束返回 404。要求管理员 Web session 与 CSRF，并记录
  `TRANSCODING_SESSION_STOPPED` 审计事件。停止前会采集 FFmpeg 快照写入历史。
- `GET /api/v1/admin/transcoding/history?page=1&pageSize=10`：分页返回完成、失败与过期的服务端转码历史，
  `pageSize` 上限 50。每条包含条目/用户、档位、`outcome`（`COMPLETED`、`FAILED`、`EXPIRED`）、`startedAt`、
  `finishedAt`、`wallSeconds`、`encodedSeconds`、`averageSpeed`（编码时长 ÷ 墙钟时长）、`lastFps`、
  `outputBytes` 与 `failureReason`。记录在会话结束/失败/过期时写入，每个会话最多一条，保留 30 天。
- `POST /api/v1/admin/settings/transcoding/probe`：立即重新执行硬件编码器自检，需要管理员 Web session 与 CSRF；返回 `{ "transcodingStatus": { "encoder": "...", "available": true, "checkedAt": 1792888660271, "error": null } }`。检测超时上限 15 秒，失败原因只保留最后一行 FFmpeg 错误（最多 240 字符）。
- `POST /api/v1/admin/settings/network-proxy/test`：管理员检测当前输入或已生效的网络代理；服务端只请求百度、Google 和 Cloudflare 三个固定目标，返回逐站延迟/HTTP 状态、网络出口 IP 和 Cloudflare 返回的两位国家/地区代码。具体 provider 的连通性由其插件自身的健康状态负责。需要管理员 Web session 和 CSRF；认证信息不会出现在响应或日志中。
- `GET/PATCH /api/v1/admin/settings/registration`：管理员读取或更新注册模式，GET 返回 `{ "registrationMode": "INVITATION_ONLY", "version": 0 }`。默认邀请制；可选值仅 `INVITATION_ONLY`、`PUBLIC_EMAIL`。PATCH 使用 `{ "registrationMode": "PUBLIC_EMAIL", "version": 0 }`，必须带当前版本，成功返回新模式及递增版本；空对象不修改配置，字段显式为 null、未知字段、无效模式/版本返回 400，版本冲突返回 409 `VERSION_CONFLICT`，请求体上限 4 KiB。Web 写请求需管理员会话和 CSRF，沿用管理员 API Key 的既有授权语义。响应不包含 SMTP 配置或凭据，切换模式不改已发邀请。此设置本身不开放注册端点。
- `GET/PUT /api/v1/admin/settings/mail`：读取或完整替换 SMTP `host`、`port`、`tlsMode`（`SMTPS` 或强制 `STARTTLS`）、`senderName`、`senderEmail` 和 `siteUrl`。GET 返回 `{ "configured": true, "credentialsConfigured": true, "settings": { ... } }`；未配置时 `settings` 为 `null`。设置响应不含 SMTP 用户名或密码，更新设置不会覆盖认证凭据。写操作需要管理员 Web session 和 CSRF。
- `PUT/DELETE /api/v1/admin/settings/mail/credentials`：以 `{ "username": "...", "password": "..." }` 一起写入或删除 SMTP 凭据。凭据不回显；Unix 文件权限为 `0600`。写操作需要管理员 Web session 和 CSRF。
- `POST /api/v1/admin/settings/mail/test`：以已保存设置建立 TLS SMTP 连接并发送 `NOOP`，不发送测试邮件。请求需要管理员 Web session 和 CSRF；成功返回 `{ "reachable": true }`，连接失败返回通用 `502 SMTP 连接失败`，不包含邮件服务器错误详情或凭据。SMTP 网络检查有 8 秒总超时。
- `GET /api/v1/admin/health`：返回管理员可见的运行诊断，包括 schema、SQLite WAL 与实际写探针结果（`database.status`、`database.writable`）、连接池当前快照（`database.pool.maxConnections`、`size`、`idle`、`inUse`、`saturated`）、配置目录实际写入能力、ffprobe、媒体库根路径和后台任务计数；同时返回 `runtime.seconds`、`resources.cpu`、`resources.memory` 和 `resources.mediaStorage`。具体 metadata provider 不在主程序健康响应中探测，插件状态请通过插件管理接口查看。CPU/内存只读取 Lux 容器 cgroup，`mediaStorage` 只读取容器内 `/media` 挂载点的文件系统容量；不回退到宿主机整体资源，不返回本地配置路径或密钥。CPU 返回 `usageCores`、`capacityCores` 和按该容量归一化到 0-100 的 `usagePercent`；有 cgroup 配额时容量为配额核数，没有配额时容量为进程可见的 CPU 核数。`limitCores` 保留为实际 cgroup 配额字段，没有配额时为 `null`。指标不可用时 `available` 为 `false`，数值字段为 `null`。写入能力失败时整体 `status` 为 `degraded`，但仍返回可诊断的安全状态。
- `GET /api/v1/admin/database-diagnostics`：读取临时数据库体检状态；`WAITING`、`RUNNING`、`READY`、`FAILED` 表示状态。已有数据库配置的 Lux 启动约 5 分钟后开始只读检查，目标在启动 10 分钟内完成；仍在运行时继续采集，单次最长 15 分钟后超时。报告只存进程内存，服务重启后重新生成。PostgreSQL 返回数据库及表/索引大小、估算行数、dead tuple 和 vacuum/analyze 统计；SQLite 返回文件/WAL/page/freelist 以及 `dbstat` 可用时的表/索引页大小。PostgreSQL 另包含 `queryStatistics`：`AVAILABLE` 时列出当前数据库累计执行时间最高的 20 条 statement 的 `queryId`、调用数、总/均值/最大执行时间、行数及 shared block hit/read；报告不含 SQL 文本或参数。未预加载、未安装 extension、权限不足或查询超时会返回明确状态和空列表；SQLite 为 `NOT_APPLICABLE`。
- `POST /api/v1/admin/database-diagnostics/run`：立即开始首次体检或重新采集；采集中重复请求返回 409。重新采集时上一份报告保持可下载，直至新报告成功替换。手动启动先于启动延迟任务时，延迟任务会跳过。
- `GET /api/v1/admin/database-diagnostics/export`：下载最新可用 JSON 报告；首次体检未就绪时返回 409。状态、启动和导出接口接受共享管理员 `X-Lux-Api-Key` 请求头或管理员 session；使用 session 发起 POST 时还需 CSRF。该临时功能通过终端/API 调用，不在 Web 设置页展示。报告不含行数据、媒体路径或数据库连接信息。
- `GET /api/v1/admin/performance-metrics`：返回按路由模板聚合的进程内请求指标，含每个模板的请求数、5xx 数、p50/p90/p95/p99、平均/最大耗时与最后出现时间，以及 `totalRequests`、`trackedRoutes` 和 `startedAt`/`generatedAt`（Unix 秒）。最多跟踪 256 条路由，超出与超长模板归入 `OTHER/other`；每路由只保留最近 512 个耗时样本，因此分位为近似值且服务重启后清零。响应不含实际路径参数、查询串、请求 ID、用户信息或凭据，使用 `Cache-Control: no-store, max-age=0`；只接受管理员 session 或共享 `X-Lux-Api-Key`。

PostgreSQL 管理员如需启用 SQL 聚合统计，应在服务端 `shared_preload_libraries` 中加入 `pg_stat_statements` 并重启 PostgreSQL，再在 Lux 使用的数据库执行 `CREATE EXTENSION IF NOT EXISTS pg_stat_statements;`。Lux 只读取已启用的统计，不会修改 PostgreSQL 配置或创建 extension。统计累计值受 `pg_stat_statements_reset()` 影响，报告不返回原始 SQL。
- `GET /api/v1/admin/dashboard`：返回仪表盘聚合数据，包括 `server`（名称、Lux 版本、commit 和 schema）、`stats`（已启用媒体库中未移除的 `movieCount`、`seriesCount`，以及未禁用用户的 `userCount`）、`health`、最多 24 个 `nowPlaying` 会话和最多 24 条 `activity`。近期登录/播放活动来自用户活动索引（`user_activity_events`），只包含最近 30 天内的记录，受活动保留期（默认 7 天）约束；用户名称与媒体标题只从当前数据库记录补全，已删除目标显示为空。剧集目标额外返回可空的 `targetSeriesTitle`、`targetSeasonNumber` 和 `targetSeriesSeasonCount`，供管理台按剧名、（多季时）季号、集名展示。正在播放数据只返回安全的媒体/轨道摘要、可空的 `remoteIp` 客户端来源 IP，以及可空的 `remoteIpLocation`（`location`、`district`、`street`、`isp`）。归属地只读取进程内缓存；首次遇到公网 IP 时由后台异步查询 Hiofd，失败或未完成时为 `null`，不返回服务器路径、外部播放 URL 或认证信息；接口要求管理员认证（管理员 Web session、管理员用户级客户端令牌或共享管理员 API Key）。
- `GET /api/v1/ws`：Lux Web 的实时失效通道，WebSocket 协议（ADR-054）。它是唯一的实时失效通道：历史上的两条服务器推送端点已在同一发布版本中随 LUX-897 删除，不存在并存版本，旧客户端继续请求会得到 `404`。
  - **握手**：只接受 `GET` 加合法 `Upgrade: websocket` / `Connection: upgrade`；普通 GET 由 handler 显式返回 `426 Upgrade Required`（响应带 `Upgrade: websocket`），不返回 200 空响应，也不依赖框架提取器的 400。查询串不参与协议：服务端忽略全部查询参数，**不**从 `?token=`、`?api_key=` 读取任何凭据。
  - **同源校验**：只比较 `Origin` 的 host[:port] 与请求 `Host` 的 host[:port]，都转小写、80 与 443 一律视为无端口（两侧用同一组默认端口；`Host` 不带 scheme，比较也不涉及 scheme）、其余端口必须一致；**不比较 scheme**，**不读取** `X-Forwarded-Proto`、`Forwarded`、`X-Forwarded-Host` 等任何转发头。`Origin` 与 `Host` 不一致返回 `400`；`Sec-Fetch-Site: cross-site` 一律 `400`。`Origin` 缺失、为字面量 `null`、语法非法或带多个值时按“缺失”处理：session cookie 的握手返回 `401`，仅客户端令牌（脚本、非浏览器客户端）放行。该端点在反向代理后需要转发 `Upgrade`/`Connection`，并在上游保留浏览器看到的 `Host` 完整 authority（含非默认端口），否则握手会失败、前端回落到既有轮询；反向代理的 nginx 样例见 `docs/DEPLOYMENT.md`（LUX-896），本节只描述端点契约，不包含部署指令。
  - **认证与 CSRF**：凭证是 `lux_session` session cookie 或客户端令牌（`X-Lux-Token` / `X-Emby-Token` / `X-MediaBrowser-Token` / `Authorization: Bearer`），判定与其它 Lux API 相同；共享管理员 `X-Lux-Api-Key` 不适用于本端点（`401`）。**本端点不要求也不接受 CSRF 令牌，改由 Origin 校验**；等价防护是 cookie 的 `SameSite=Lax` 加上上面的同源校验。未认证 `401`、无权限或被设备/客户端规则拒绝 `403`、预算超限 `429`，全部在 Upgrade 之前用普通 HTTP 响应返回。
  - **频道**：一条连接承载 `user` 频道；握手主体 `canManageServer` 为真时同一连接额外承载 `admin` 频道。频道完全由服务端按握手主体决定，**客户端不发订阅/退订消息**，服务端也不接受频道声明。
  - **下行信封**：连接建立后先发一次 `{"type":"ready","version":1}`；之后只有 `{"type":"invalidate","channel":"user|admin","scope":"…"}`，`scope` 取值逐字不变（用户 `home|item|library|favorites|progress`，管理 `all|dashboard|jobs|libraries|plugins|users|metadata|settings`）。`itemId` 可选，当前只有用户侧 `progress` 携带（上限 256 字符，超长整帧丢弃）；帧内**不**携带媒体库 ID、用户 ID、标题、路径或任何业务数据，服务端**不发送** `libraryId`。广播丢帧时用户频道降级为 `home`、管理频道降级为 `all`，降级帧不带 `itemId`。不做断线续传（无 `seq`/`Last-Event-ID`），重连即全量失效。
  - **上行**：只识别 `{"type":"ping"}`，它只重置服务端空闲计时，服务端**不回** `pong` 帧；未知 `type` 与非法 JSON 忽略且不断开。文本消息超过 4 KiB 以 `1009` 关闭；二进制消息一律以 `1003` 关闭，**包括超过 4 KiB 的二进制消息**——`1003` 先于大小判定，不会得到 `1009`。传输层另有 64 KiB 的帧/消息上限（作为 4 KiB 契约上限之上的缓冲上界）：超过时连接被直接断开，**没有** close 帧（浏览器侧只会看到 `1006`），也不会先收到 `1009`。
  - **资源与预算**：用户频道 128 条总上限 / 每用户 16 条，管理频道 64 / 8，两者是独立预算（Emby 的 `/embywebsocket` 32 / 4 也与之分开）。一条连接按握手主体归入其中一个预算，不重复计数；超限在 Upgrade 前返回 `429` + `Retry-After: 30`，已有关闭的连接不受影响。服务端每 25 s 发协议级 ping、120 s 内没有任何入站帧（含 pong）即关闭、每 45 s 重新校验主体权限；写超时 10 s、写缓冲上限 4 MiB 与 `/embywebsocket` 共用同一套基础设施。
  - **权限变化**：周期重校验发现不再是管理员时只停止 `admin` 帧，连接与 `user` 帧继续；会话撤销、登出或失效以 `1008` 关闭；重校验暂时失败（5xx）只跳过本次并限频告警，连接保留。进程关停时以 `1001` 关闭并有界排空，关停开始后新握手返回 `503`。
  - **客户端行为**：连接不可用（含握手被拒、`1006`）时按指数退避重连，`1008` 不重连并回到登录页；`1001`/`1000` 至少等 5 s；隐藏标签页与断网时暂停重连。连接不可用期间沿用既有的轮询兜底（用户面 30 秒，管理面 2 s/5 s/15 s）。
- `GET /api/v1/admin/logs`：返回脱敏的管理员审计和近期活动事件，与 `/api/v1/admin/audit` 兼容；只读 `/config/logs/` 活动 JSONL 与保留归档，按创建时间和 ID 倒序分页，支持 `page`、`pageSize`。LUX-316 启动迁移完成后不再查询数据库日志表。
- `GET /api/v1/admin/logs/export?from=YYYY-MM-DD&to=YYYY-MM-DD`：管理员按 UTC 日期导出持久化 JSON 日志；单日范围返回按时间拼接的原始 JSONL，多日范围返回包含每日文件的 ZIP。不传日期时默认最近 7 个 UTC 日，日期范围最多 31 天，可读取活动日文件及 `/config/logs/archive/` 中保留的分段。

## 插件与刮削器（LUX-142、LUX-162）

以下接口要求 `canManageServer`；写操作还要求 `X-CSRF-Token`：

- `GET /api/v1/admin/plugin-store`：读取当前插件商店来源和默认来源。`urls` 返回按顺序保存的来源数组，`url` 保留为首个来源的兼容字段；默认来源为 `https://github.com/Qoo-330ml/Lux-plugins`，GitHub 仓库地址解析为 `main/index.json`；读取需要管理员权限。
- `PUT /api/v1/admin/plugin-store`：管理员发送 `{ "urls": ["https://example.com/lux/index.json", "https://plugins.example.com/index.json"] }` 保存最多 10 个插件目录来源，需要 CSRF。重复地址会自动去重；空数组回退默认来源。旧客户端仍可发送 `{ "url": "..." }`。每项只接受无凭据、无 fragment、无控制字符且不超过 2048 个字符的 HTTPS 地址；成功返回 `urls`、首个来源的兼容字段 `url` 和 `defaultUrl`。多个目录按插件 ID 合并，同一 ID 以最高 SemVer 版本为准。
- `GET /api/v1/admin/plugins?page=1&pageSize=50`：分页返回当前插件商店目录和 `/config/plugins` 本地发现的插件包及 `installed`、`enabled`、`running`、`configured`、`available`、`configurable`、`configFields`、非敏感 `configValues`、`configSource`、`version`、`runtime`、`capabilities`、`status` 和脱敏 `lastError` 状态。`configFields` 包含输入类型、是否多选、默认值、数值范围和选项来源；`media-libraries` 选项由当前媒体库动态填充。敏感配置值不会返回。目录不可用时，已发现的本地插件仍可用于已安装管理页。
- 插件 manifest 可通过 `scheduledTasks` 声明宿主计划任务。每项至少包含 `taskType`、`ownerType`、`name`、`description`、`scheduleConfigKey` 和五段式 `defaultSchedule`，还可以声明 `requiredConfigKeys` 与 `resourceLimit`；`GLOBAL` 任务使用 `global` owner，`LIBRARY` 任务必须通过 `ownerConfigKey` 指向多选媒体库配置。安装、启停、配置更新和服务启动均由 Lux 通用机制同步这些声明，不按具体插件 ID 注册任务；配置无效或插件未启用时任务记录保留但停用。
- `POST /api/v1/admin/plugins/{pluginId}/install`：安装本地发现的插件，或下载当前插件商店目录声明的 `.zip` 包并校验大小、路径、manifest、平台入口和 SHA-256 后原子写入 `/config/plugins`，默认启用。首次安装返回 201，重复请求返回 200；下载失败或未知插件返回相应错误，不改变安装状态。
- `PATCH /api/v1/admin/plugins/{pluginId}/enabled`：更新已安装插件的启用状态，请求体为 `{ "enabled": true }` 或 `{ "enabled": false }`。禁用只改变运行/选择状态，不删除安装记录；已安装管理列表仍会返回该插件。未安装或未知插件返回相应错误，成功返回更新后的插件状态。
- `PUT /api/v1/admin/plugins/{pluginId}/config`：按该插件 manifest 的 `configFields` 替换或更新配置；宿主将
  配置保存到插件专属文件，并在 metadata 插件启动时只传递 `LUX_PLUGIN_CONFIG_PATH`。TMDb、豆瓣等 provider
  的上游字段由插件自己解释，Lux API 不再定义 TMDb 专用请求结构或读取 TMDb 配置文件；敏感字段仍不在响应中
  返回。`org.lux.strm-media-info` 仍接受其 manifest 声明的媒体信息和缩略图配置，其中
  `thumbnailPositionPercent` 范围为 1-99。
- `PUT /api/v1/admin/plugins/{pluginId}/config/image/{fieldKey}`：管理员以原始图片 body 上传/替换 manifest 声明的托管 image 配置字段；需要管理员权限与 CSRF，body 最多 5 MiB。该配置目前只允许 `org.lux.login-background` 声明一个可选 `type: "image"` 字段；仅接受 JPEG/PNG/WebP 文件签名与不超过 20 MP 的图像头。成功返回 `assetId: "sha256:<64 位小写十六进制>"`、检测出的 `contentType` 和 `configured: true`。新内容按原字节保存并原子切换；无效上传不改动旧图。接口不接收 filename/path/URL，插件配置只存不透明 SHA-256 资源 ID，不暴露服务端路径或图像字节。
- `POST /api/v1/admin/plugins/org.lux.strm-media-info/run`：按已保存的 strm-media-info 插件配置创建 STRM 探测任务，返回 202；不接受媒体库、并发等宿主覆盖参数。
- 插件包必须是 `.zip` 或开发用解压目录，根目录包含 `manifest.json`。Lux 启动时校验包格式、协议版本、平台架构、文件哈希和签名；校验失败的包不会运行。
- 插件通过独立进程和 JSON-RPC 风格协议提供 `plugin.hello`、`plugin.health`、`metadata.search`、`metadata.get`、`metadata.images`、`metadata.externalIds`、`metadata.trailers` 和 `plugin.shutdown`。
- `media_probe` 插件必须声明 `category: "MEDIA"` 和 `capabilities: ["media.probe"]`。`org.lux.strm-media-info` 的 `media.probe` 只处理单个由宿主校验的不透明 STRM 目标，可为媒体信息和缩略图分别设置开关；目标可以是私网地址、公网地址、域名或路径。宿主负责并发、超时、取消、恢复、落库和可选旁车写回。PlaybackInfo 和媒体浏览不触发该 RPC；符合 LUX-840 条件的实际播放只可排入有界的单来源后台任务，RPC 仍由后台任务执行，播放请求不等待插件。
- `chapter_detector` 插件必须声明 `category: "MEDIA"`，并至少声明 `chapters.detect` 或 `chapters.lookup`。`org.lux.intro-outro-detector` 使用 `chapters.detect` 比较宿主提取的有界音频指纹；`org.lux.theintrodb-chapter-source` 使用 `chapters.lookup`，只把已保存的 TMDb/TVDb/IMDb ID、季号、集号和可选时长交给在线插件，由插件访问固定的 TheIntroDB API。两者都不接收媒体路径或任务对象，宿主负责并发、超时、取消、恢复、结果落库和 Emby 章节映射。
- 未安装、未启用、无可用凭据、运行失败或未知的插件不能作为媒体库的 `scraperId`；选择不可用插件返回 `PLUGIN_UNAVAILABLE`。

## 通知器插件（LUX-183）

- `GET /api/v1/admin/notification-providers?page=1&pageSize=50`：分页返回已发现的
  `type: "notification"` 插件及其安装、启用、可用状态和配置字段。`configFields` 是每条通知目标自己的设置；
  provider 声明 manifest `secret` 字段时，该字段不进入 `configFields`/`configValues`，而是以
  `secretField`（`key`、`label`、`type`、`required`、`sensitive`、`description`）单独返回。
- `GET/POST/PATCH/DELETE /api/v1/admin/notification-destinations`：继续兼容原有 Webhook 目标；创建或更新时可
  传 `providerPluginId` 和非秘密 `providerConfig`。省略时使用 `builtin.webhook`。外部 provider 不需要 URL。
  声明了 `secret` 字段的 provider 在创建时必须提供 `secret`，更新时 `secret` 为空或省略表示不修改；该值只
  写入目标 secret，不进入 `providerConfig`、事件、普通列表或日志。更换 `providerPluginId` 时不沿用旧凭据：
  新 provider 声明了 `secret` 字段就必须在同一次 PATCH 里重新提交 `secret`（否则返回 400），切换到
  `builtin.webhook` 会重新生成 HMAC secret，切换到未声明该字段的 provider 会清除旧值。`providerConfig` 按
  provider manifest 的 `configFields` 校验，未知键、缺少 required 值、类型/选项/范围不合法都返回 400。
- `POST /api/v1/admin/notification-destinations/{id}/rotate-secret`：`builtin.webhook` 生成新的 HMAC secret；
  声明了 `secret` 字段的 provider 用请求体 `{ "secret": "..." }` 覆盖已保存的凭据，缺少该值时返回 400。
  `secret` 只在创建和轮换响应中返回一次。
- 通知插件必须声明 `notification.send`，宿主通过独立进程 RPC 投递；插件结果 `DELIVERED`、`RETRYABLE`、
  `FAILED` 由统一 outbox worker 处理超时、退避、恢复和失败记录。

插件包不从任意未登记的远程 URL 自动下载；远程安装只使用当前插件商店目录声明的 Release 包地址。插件 API、媒体库 API 和日志不返回插件配置中的敏感值；TMDb API Key 和 Read Access Token 只存在受限配置或外置插件运行时中。

## 元数据候选管理（LUX-053）

以下接口要求管理员认证（管理员 Web session、拥有 `canManageServer` 的用户级客户端令牌，或共享管理员 `X-Lux-Api-Key`）；使用 Web session 执行写操作时需 `X-CSRF-Token`，客户端令牌与共享 API Key 无需 CSRF：

- `GET /api/v1/admin/metadata/pending?page=1&pageSize=50`：兼容接口，管理员分页查看 pending 候选；页大小限制为 1-100。Web 控制台不再提供独立元数据纠错页面，实际处理入口是媒体库的 `metadataStatus=PENDING` 筛选和媒体详情页。
- `GET /api/v1/admin/items/{itemId}/identify/candidates?q=关键词&page=1&pageSize=50`：管理员按 provider ID 或候选 JSON 搜索指定条目的 pending 元数据匹配候选，并返回 `fieldDiffs` 预览。
- `POST /api/v1/admin/items/{itemId}/identify/candidates`：管理员发送 `{ "query": "标题", "year": 2020, "providerIds": { "Tmdb": "603" } }`（`query` 在提供匹配当前刮削器的非空 `providerIds` 时可省略，直接按外部 ID 精确获取候选），按条目所属媒体库的刮削器顺序搜索元数据匹配候选；`PRIMARY` 成功返回候选后停止，搜索失败或无候选时继续尝试 `BACKUP`/`BOTH`，`SUPPLEMENT` 不参与身份搜索。候选的 provider ID 必须来自实际成功的刮削器，最多写入 20 个带 24 小时过期时间的 pending 候选，并返回当前条目的候选页。需要管理员认证（Web session 需 `X-CSRF-Token`，客户端令牌与共享 API Key 免 CSRF）；所有刮削器不可用或请求失败不会改变本地条目。失败时按真实原因返回：媒体库没有可用刮削器、插件未安装、插件已停用、插件配置未完成、插件不支持 `metadata.search`、上游鉴权失败（401/403）等配置类原因返回 `409 PLUGIN_UNAVAILABLE`（家庭视频条目返回 `409 INVALID_REQUEST`）；插件超时、进程退出、启动失败、返回无法解析的数据、上游不可达或限流返回 `503 PLUGIN_UNAVAILABLE`；数据库不可用返回 `503 DATABASE_UNAVAILABLE`。`error.message` 用宿主自有文案说明原因，并在已知插件显示名时点名该插件；插件返回的 `error.message`（可能包含上游 URL 或凭据）不会出现在响应或日志中。失败日志记录条目 ID、稳定原因码和脱敏的 scraper ID。
- `POST /api/v1/admin/items/{itemId}/identify/candidates/{candidateId}/select`：管理员选择元数据匹配候选并发送 `{ "mode": "fillMissing" }` 或 `{ "mode": "refreshUnlocked" }`，需要 `X-CSRF-Token`。前者只补空元数据字段和缺失图片，后者刷新未锁定字段和图片；候选中的每类图片只使用第一张，所属媒体库未启用的类型不写回，找不到的类型跳过；NFO/图片写回全部成功后才返回 `ONLINE_CONFIRMED`，失败时候选保持 pending。I/O 或真实并发修改返回可重试错误；本地 NFO 过大返回 413，NFO/演职员数据无效返回 422，媒体或配置路径越界、软链接等不安全路径返回 403，不再把这些永久性错误描述成“可重试”。写回失败日志包含条目 ID、稳定错误类别以及可用的本地路径和 I/O 类型，不记录候选内容或外部 URL。
- `POST /api/v1/admin/metadata/confirm`：管理员发送 `{ "itemIds": ["..."] }` 批量确认每条目的最高分 pending 候选，数量为 1-100，需要 `X-CSRF-Token`。多条请求返回 `confirmedCount/failedCount/failedItemIds`，单条失败不中止其他条目；详情页使用的单条请求在实际写回失败时返回与候选选择相同的结构化错误，便于直接显示不可重试的具体原因，候选不存在或已处理仍返回上述计数结果以触发页面刷新。同一条目的手动确认、候选选择和后台选择按完整写回顺序串行执行，同一 NFO 的 Lux 进程内原子写也串行执行；外部工具真实修改文件仍由并发修改检查拒绝覆盖。
- `POST /api/v1/admin/metadata/reidentify`：管理员发送 `{ "itemIds": ["..."] }` 创建指定条目的候选搜索任务；条目去重后限制为 1-100 个，任务持久化为 `QUEUED/RUNNING/COMPLETED/FAILED`，需要 `X-CSRF-Token`。任务使用条目所属媒体库的刮削器获取对应 provider ID；路径中的 `reidentify` 为兼容标识，不自动确认候选。
- `GET /api/v1/admin/metadata/reidentify?page=1&pageSize=50&status=RUNNING`：管理员分页查看元数据匹配和元数据刷新任务；支持 `QUEUED`、`RUNNING`、`COMPLETED`、`FAILED`、`CANCELLED` 过滤，返回模式、`jobScope`、媒体库身份、进度和稳定错误代码；摘要只聚合当前页任务。
- `GET /api/v1/admin/metadata/reidentify/{jobId}`：管理员读取批量元数据匹配任务及逐条状态、候选数量和稳定错误代码；前端可按任务 ID 轮询。
- `POST /api/v1/admin/metadata/reidentify/{jobId}/cancel`：管理员请求取消 `QUEUED` 或 `RUNNING` 的元数据任务，需要 `X-CSRF-Token`，返回 202；worker 在当前批次完成后停止领取新条目并将任务标记为 `CANCELLED`。
- `POST /api/v1/admin/metadata/reidentify/{jobId}`：管理员对 `FAILED` 或 `CANCELLED` 任务重新排队未完成条目，保留已经成功的条目，需要 `X-CSRF-Token`；其他状态返回冲突。
- `POST /api/v1/admin/items/{itemId}/metadata/refresh`：管理员发送 `{ "mode": "FILL_MISSING" | "FULL_REFRESH" }` 刷新一个条目的元数据；创建一个持久化后台任务并立即返回。Web 端按条目所在媒体库生效的“元数据刮削模式”（媒体库自己的策略优先，其次全局策略，默认 `FILL_MISSING`）提交：菜单显示“补全缺失元数据”时发送 `FILL_MISSING`，显示“全量刷新元数据”时发送 `FULL_REFRESH`；模式尚未解析出来时显示“刷新元数据”并按 `FILL_MISSING` 提交。电影或单集刷新自身，季刷新该季及其单集，剧集刷新该剧、所有季和所有单集；`FILL_MISSING` 会补写缺失的季海报和单集横向剧照，同时保留已有本地字段和图片，`FULL_REFRESH` 则刷新未锁定的字段并替换已有图片。
- `POST /api/v1/admin/libraries/{libraryId}/reidentify`：管理员从媒体库入口发起整库元数据匹配；服务端创建一个持久化后台任务并立即返回 `{ "totalCount": 125, "job": { ... } }`。任务使用条目所属媒体库的刮削器，以 `FILL_MISSING` 自动选择高置信度最佳候选；SQLite 默认最多 4 路、PostgreSQL 默认最多 8 路，进程硬上限为 16 路并按前台/CPU/内存压力降档；按媒体库图像策略下载图片并写回 NFO/图片，低置信度条目保留 pending 候选供后台处理。
- `POST /api/v1/admin/libraries/{libraryId}/metadata/refresh`：管理员发送 `{ "mode": "FILL_MISSING" }` 或 `{ "mode": "FULL_REFRESH" }`，每次媒体库操作创建一个持久化后台任务并立即返回。前者只补缺失的未锁定 NFO 字段和图片，后者刷新未锁定 NFO 字段并替换已有图片；锁定的 NFO 字段始终保留。任务使用 SQLite 默认 4 路、PostgreSQL 默认 8 路、进程硬上限 16 路的有界并发策略，并按压力降档；未配置刮削器时不发起在线请求并保留本地元数据。

根路径会先 canonicalize，再检查目录存在且可读；`isWritable` 独立返回。只读目录可以保存，但返回 `LIBRARY_PATH_NOT_WRITABLE` 警告。同一库的重复/重叠路径分别返回冲突/不可处理实体错误，跨库重叠返回结构化警告。

## Emby 认证（LUX-024）

- `GET /Users/Public`：返回未禁用用户的公开登录信息。
- `GET /Users/Me`：返回当前 Emby Token 对应用户的 Emby 用户 DTO（字段与 `GET /Users/{Id}` 一致，支持根路径与 `/emby` 前缀）；未携带用户级令牌或账号已禁用返回 401。
- `GET /Users/Query`：管理员查询用户列表；支持 `StartIndex`、`Limit`、`IsDisabled`、`IsHidden`、`NameStartsWithOrGreater` 和 `SortOrder`，返回 Emby 的 `Items` 与 `TotalRecordCount`。
- `POST /Users/New`：仅服务器管理用户可创建无密码账号；名称可来自查询参数或请求体的 `Name`，并可用 `CopyFromUserId` 与 `UserCopyOptions` 请求复制策略或用户配置。创建时原子应用 `newUserPermissions` 默认快照，随后应用请求的复制选项。成功返回 Emby 用户 DTO；名称缺失或无效返回 400，重复名称返回 409，权限不足返回 403，默认设置无法读取时返回 503 且不创建账号。
- `POST /Users/AuthenticateByName`：读取 `Username`/`Pw`，解析 `Authorization`、`X-Emby-Authorization` 或 `X-Emby-Authentication` 中的 `Client`、`Device`、`DeviceId`、`Version`，返回 `AccessToken`、`ServerId`，以及包含 `ServerId`、`Configuration`、`Policy` 等兼容字段的 `User` 和 `SessionInfo`。
- `POST /Sessions/Logout`：接受 `X-Emby-Token` 或 `api_key`，撤销对应 token，成功返回 204。
- `System/Info`：需要有效的 `X-Emby-Token` 或 `api_key`；`System/Info/Public` 和 `System/Ping` 不要求认证。
- `GET /DisplayPreferences/{displayPreferencesId}`：需要有效 Emby token/API Key，并接受 `userId` 与 `client`；当前返回 Emby 兼容的默认显示偏好，支持根路径和 `/emby` 前缀。

Emby access token 与 Web session 完全分离。access token 是高熵随机值，只在认证响应中返回；数据库只保存 SHA-256 哈希以及设备元数据。认证失败响应不区分“用户不存在”和“密码错误”。

## 共享管理员 API Key（LUX-182）

Lux 提供一个服务器级共享管理员 API Key，行为与 Emby API Key 兼容。所有拥有服务器管理权限的管理员看到同一个当前 Key；Key 调用按服务器管理员权限执行，不能区分具体管理员身份。

- `GET /api/v1/admin/api-key`：管理员 Web session 查看当前 Key。响应为 `{ "configured": true, "apiKey": "lux_..." }`；没有 Key 时 `apiKey` 为 `null`。需要管理员权限。
- `POST /api/v1/admin/api-key/rotate`：生成新 Key 并立即撤销旧 Key，需要管理员 Web session 和 `X-CSRF-Token`。
- `DELETE /api/v1/admin/api-key`：撤销当前 Key，需要管理员 Web session 和 `X-CSRF-Token`。
- API Key 认证支持 `X-Emby-Token`、`X-Lux-Api-Key`、`Authorization: Bearer <key>`，以及兼容的 `api_key` 查询参数。
- 共享 Key 同时适用于已实现的 `/api/v1` 和 Emby 兼容路由。Key 本身不能查看、轮换或撤销 API Key；这些操作必须使用 Web session。
- Key 持久化于 `/config/lux_admin_api_key` 的受限文件，至少使用 256 bit 随机熵。明文不会写入数据库、日志、审计事件或错误响应；轮换会使所有旧调用方立即失效。

## 用户邀请管理与邮件（LUX-790、LUX-793）

以下写操作要求管理员权限；使用 Web session 时还需要 `X-CSRF-Token`：

- `GET /api/v1/admin/user-invitations?page=1&pageSize=20&status=pending`：分页列出邀请，返回 `invitations`、`page`、`pageSize`、`totalCount`；页大小默认 20、上限 100。`status` 可省略或为 `all`、`pending`、`accepted`、`revoked`、`expired`。列表仅返回邀请状态、邮箱、预设快照摘要和时间，不返回邀请凭证。
- `POST /api/v1/admin/user-invitations`：以 `{ "recipientEmail": "person@example.com", "presetId": "<presetId>" }` 创建邀请，成功返回 `201`、`invitation`、`invitationUrl` 和 `{ "emailQueued": true }`。邀请绑定指定邮箱、单次使用、默认 7 天有效；创建时快照所选预设的权限，包含其媒体库范围，API 不单独选择媒体库。邀请链接只在创建响应中返回；相同邮箱已有待处理邀请返回冲突。
- `POST /api/v1/admin/user-invitations/{invitationId}/revoke`：撤销尚可撤销的邀请，成功返回 `{ "revoked": true }`；无效、已处理或不可撤销的邀请返回对应错误。
- `POST /api/v1/admin/user-invitations/{invitationId}/resend`：请求头必须包含 `Idempotency-Key`（1–256 个非空且不含控制字符的字符）；有效的待处理邀请会将原挑战关联邮件加入持久化队列，返回 202 和 `{ "emailQueued": true }`。此操作不会更改邀请期限、创建新凭证或再次返回邀请链接。相同幂等键重试不会重复入队；同邮箱一小时内超过 5 封邀请邮件时返回 `429 RATE_LIMITED`。不存在的邀请返回 404，不可重发的邀请或跨请求复用幂等键返回 409。

## 当前边界

`GET /health/ready` 在数据库可读但事务写入探针失败时返回 503 和 `reason=database_write_unavailable`；`/api/v1` 的写入接口统一返回 `DATABASE_UNAVAILABLE` 错误契约并包含 requestId。

上述接口是 LUX-021/LUX-022 的基础能力。媒体库、Emby 兼容、用户管理和进度接口按开发规格后续任务逐项增加；未实现端点不应被客户端兼容性声明引用。

## 电影查询（LUX-034）

Lux 电影查询要求有效 Web session 或用户级客户端令牌：

- `GET /api/v1/libraries`：返回已启用媒体库的基本信息，不暴露服务器路径。
- `GET /api/v1/libraries/{libraryId}/items?page=1&pageSize=50`：按稳定标题顺序分页返回条目；支持 `itemType`、`year`、`isPlayed`、`isFavorite`、`metadataStatus=PENDING`、`sortBy=Name|DateCreated|PremiereDate|CommunityRating` 和 `sortOrder=Ascending|Descending`（同时兼容下划线参数名），筛选、排序和分页在 SQLite 查询中完成；发行日期排序优先使用完整 `premiere_date`，缺少发行日期时回退到 `production_year`，两者都缺少的条目稳定排在最后；评分排序将无评分条目稳定放在有评分条目之后。`metadataStatus=PENDING` 返回仍有待确认候选的条目。可选 `fields=card` 返回卡片投影：保留 `id`、`libraryId`、`itemType`、`title`、`productionYear`、`rating`、`runtimeTicks`、`addedAt`、`episodeCount`、`seriesId`、`parentId`、`imageTags`、`userData`、`defaultDurationTicks`、`metadataPending`、`localMetadataPending`，省略 `mediaSources`、`overview`、`providerIds` 等完整详情字段；缺省 `fields` 时响应与旧版一致，其他值返回 `400 INVALID_REQUEST`。可选 `count=false` 跳过每页 `COUNT(*)`，响应省略 `total` 并返回 `hasNext`；缺省或 `count=true` 仍返回 `total`。Emby 路由始终使用完整计数。
- `GET /api/v1/libraries/{libraryId}/latest`：返回该可见媒体库最新的最多 12 条资源，按有效入库时间倒序；剧集使用自身加入时间与最新可用分集加入时间的较大值。
- `GET /api/v1/home/libraries/latest?libraryId=<id>&libraryId=<id>`：批量返回最多 100 个当前用户可访问媒体库的最新资源，每库最多 12 条；也接受虚拟合集库 ID `00000000-0000-7000-8000-000000000538`，并按当前用户可见的来源媒体库过滤合集、按最近更新时间倒序排列。响应为 `{ "libraries": [{ "libraryId": "...", "items": [...] }] }`，空库也返回空 `items`。重复 ID 去重并保留首次出现顺序；缺少 ID、无效 ID 或超过上限返回 400，普通媒体库 ID 不可访问或合集库没有当前用户可见合集时返回 403。每条资源包含当前用户状态、图片标记及元数据待处理标记；合集卡片还包含 `memberCount` 和 `posterItemId`。
- `GET /api/v1/favorites?page=1&pageSize=50`：返回当前用户跨可见媒体库的收藏条目，按最近添加倒序分页；服务端执行用户状态和媒体库 ACL。
- `GET /api/v1/search?q=关键词&page=1&pageSize=50`：搜索标题、原标题和别名，默认只返回电影和整剧，不返回季度或单集；结果执行媒体库 ACL。剧集季度/单集通过条目层级接口读取。
- `GET /api/v1/home/carousel`：返回当前用户最多 7 条推荐轮播资源（`recommended`），执行媒体库 ACL。服务端只缓存这一组推荐数据，并按用户、权限与可见媒体库范围隔离；`home` 更新事件会使其失效。
- `GET /api/v1/continue-watching?page=1&pageSize=10`：分页返回当前用户继续观看条目和准确总数，执行媒体库 ACL；`pageSize` 上限为 100。
- `DELETE /api/v1/continue-watching/{itemId}`：将指定条目从当前用户的继续观看列表隐藏（设置 `user_item_state.hide_from_resume = 1` 并同步刷新 `user_series_next` 派生指针），保留播放进度、收藏和观看历史；再次上报该条目的播放进度时会自动恢复可见。需要当前 Web session 和 CSRF（或用户级客户端令牌），不可见或不存在返回 404，成功返回 `204 No Content`，并推送当前用户的 `home` 实时失效事件。
- `GET /api/v1/watch-history?page=1&pageSize=24`：分页返回当前用户看过的电影、单集和其他视频，按最近观看时间（`user_item_state.last_played_at`）倒序，同一时间按标题和 ID 保持稳定顺序；数据来自当前用户自己的播放状态，服务端执行媒体库 ACL 和内容限制，因此不会返回他人记录或不可访问媒体库的条目。响应与收藏、继续观看同属 `lux_catalog_page_json_for_user` 的形状（`items`、`page`、`pageSize`、`hasNext`、`total`），每条带 `userData.positionTicks` / `isPlayed` / `lastPlayedAt` 供前端显示进度与观看时间。`hide_from_resume` 只影响继续观看，不影响观看历史；`pageSize` 上限为 100，越界或 `page<1` 返回 400。
- Lux 媒体条目的 `userData.lastPlayedAt` 为当前用户最近播放该条目的 Unix 秒时间戳；未知或从未播放时为 `null`。该字段随首页、继续观看、媒体目录和详情中的 Lux 媒体条目返回，不改变 Emby 响应。
- `GET /api/v1/home`：保留兼容响应，包含继续观看、推荐、可见媒体库和每库最新资源；所有内容执行媒体库 ACL，`recentlyAdded` 字段继续保留。Lux Web 首页改用轮播、继续观看、媒体库及每库条目的独立查询；此兼容接口只有推荐轮播使用服务端缓存，其余区块每次实时读取。
- Catalog 聚合接口排队超过 2 秒时返回 503 和 `error.code=CATALOG_BUSY`，并附 `Retry-After: 2`。`/api/v1/home` 与 `/api/v1/home/carousel` 使用独立的有界 worker 池，避免搜索和目录请求占满轮播 worker；两类 Lux 请求超过排队上限时返回相同错误。Emby 兼容路由保留原来的空 503 响应形状并附相同重试提示。
- `GET /api/v1/items/{itemId}/playback`：读取当前 Web 用户的播放位置、已看、收藏状态，以及该条目的活动播放状态（`state`、`isPaused`、`lastEventAt`）。
- `POST /api/v1/items/{itemId}/progress`：写入播放事件，需要当前 Web session 和 CSRF，或用户级客户端令牌。请求体为 `{ "positionTicks": 1200000000, "durationTicks": 7200000000, "state": "PLAYING" }`；`state` 可为 `PLAYING`、`PAUSED` 或 `STOPPED`，省略时兼容为 `PLAYING`。
- `PUT /api/v1/items/{itemId}/favorite`：设置当前 Web 用户的收藏状态，需要当前 Web session 和 CSRF，或用户级客户端令牌。
- `PUT /api/v1/items/{itemId}/played`：设置当前 Web 用户的已看状态，请求体为 `{ "played": true }`，需要当前 Web session 和 CSRF，或用户级客户端令牌。
- `GET /api/v1/items/{itemId}`：返回电影详情、媒体源和已探测轨道。
- `GET /api/v1/items/{itemId}`：返回媒体详情、媒体源和已探测轨道，并以 `addedAt`（Unix epoch 秒）返回条目加入 Lux 媒体库的时间；顶层 `path` 为默认文件型媒体源的服务端规范化绝对本地路径（`.strm` 条目为已索引的 `.strm` 文件路径），无本地文件时为 `null`。`path` 只在该详情接口返回，受同一媒体库 ACL 保护（无权或不存在仍为 404），列表、搜索与卡片接口不返回；服务端不记录该字段。`mediaSources[].externalUrl` 保持不变；若已完成在线刮削，还返回 `rating`（0-10）、`ratingSource`、`premiereDate`、`lastAirDate`、`status`、`originalLanguage`、`providerIds`、`seasonCount` 和 `episodeCount`。剧集统计字段使用当前可见且未移除的季度/单集计算。
- `GET /api/v1/items/{itemId}/similar?limit=50&page=1`：返回当前用户可访问范围内与条目同类型（电影/剧集）且至少共享一个 Genre 的相似条目，排序与 Emby `/Items/{id}/Similar` 完全一致（共享 Genre 数量降序，再按标题、ID 升序），排除条目自身、被媒体库 ACL 排除以及被内容限制屏蔽的条目。响应为 Lux 列表信封 `{items,page,pageSize,hasNext,total}`，`items` 为 Lux 媒体条目 DTO（不使用 Emby DTO）；`page` 为请求页码（1 起，默认 1），`pageSize` 为生效的 `limit`，`total` 是有界候选池（最多 10 个源 Genre × 每个 200 个候选，即最多 2000）内的去重总数，与 Emby `TotalRecordCount` 同义。服务端按 `offset=(page-1)*limit` 在已排序的有界候选并集上分页，`hasNext = offset + items.len() < total`；`offset` 超出候选池时返回 200 和空 `items`。`limit` 默认 50、允许 1-1000；空值按未提供，`0`、负数、非整数或超过 1000 返回 400 `INVALID_REQUEST`。`pageSize` 是 `limit` 的别名（Web 客户端使用该名字），同样受 1-1000 约束；两者都提供但数值不同返回 400，只提供其一以它为准，两者都为空视为未提供。`page` 为 0、负数或非整数返回 400，空值按未提供。条目不存在或对当前用户不可见返回 404 `NOT_FOUND`，未鉴权 401。该接口是相似条目的权威实现；Emby `GET /Items/{id}/Similar` 只是它的协议适配层，仍只接受 `Limit`（默认 50、上限 1000）且不接收 `page`，对外行为不变。
- `GET /api/v1/tags?libraryId=...&itemType=...&page=1&pageSize=50`：分页返回当前用户可见条目上的去重标签（TAG facet），按不区分大小写的名称键升序；`Star Wars` 与 `star wars` 合并为一项，显示名取字节序最小的拼写。每项只含 `name`，不返回条目数或内部 `name_key`。响应为 `{tags:[{name}],page,pageSize,total}`，`page`、`pageSize`、`total` 与其它 `/api/v1` 列表同名同义，`total` 是去重后的标签总数（`offset=(page-1)*pageSize`）。`page` 默认 1；`pageSize` 默认 50、允许 1-1000；`page<1`、非整数、`pageSize` 越界或非整数返回 400 `INVALID_REQUEST`，空值按未提供；`page`、`pageSize`、`libraryId` 任一参数重复出现同样返回 400 `INVALID_REQUEST`（只有 `itemType` 可以重复）。`libraryId` 可省略（全部可见库）；不可见、不存在或格式非法的库 ID 都返回 404 `NOT_FOUND`，不区分二者以避免泄露库是否存在；虚拟合集库没有标签，传入其 ID 同样返回 404。`itemType` 接受逗号分隔或重复参数（`itemType=MOVIE,SERIES`、`itemType=MOVIE&itemType=SERIES`），大小写不敏感，解析与 `/api/v1/libraries/{libraryId}/items` 的同类参数一致：空值表示全部类型，全部无法识别时返回 200 空列表与 `total=0`。列表执行媒体库 ACL 和内容限制（管理员跳过内容限制），只读取 TAG facet 投影，不解析 NFO、不扫描媒体库；该路由与其它目录聚合接口共用有界 worker 池，排队超过 2 秒返回 503 `CATALOG_BUSY`。未鉴权返回 401 `AUTHENTICATION_REQUIRED`。Emby `/Tags` 读取同一份 TAG 投影（同一个 `CatalogService::list_tags`），可见范围、去重与排序与 `GET /api/v1/tags` 一致；它沿用 Emby `/OfficialRatings` 的查询参数与 `NameIdPair` 信封（`Items[].Name`/`Id`/`ServerId`），作为兼容适配层不进入上面的目录聚合闸门。
- `GET /api/v1/items/{itemId}/children?itemType=SEASON|EPISODE&seasonId=...`：Web 同源读取剧集季度/单集或合集成员，结果执行当前用户 ACL。媒体条目响应同时返回 `parentId`、`seriesId`、`parentIndexNumber`（季号）和 `indexNumber`（集号），用于保持剧集层级导航。
- `GET /api/v1/collections/{collectionId}`：返回可访问 BOX_SET 及按媒体库 ACL 过滤后的成员。
- `GET|POST /api/v1/admin/users`、`PATCH|DELETE /api/v1/admin/users/{userId}`：管理员管理用户、权限和禁用状态；`POST` 创建账号时原子应用当前 `newUserPermissions` 快照并返回 201，`email` 可选；`PATCH` 携带 `isDisabled: true` 只禁用账户并保留数据，`DELETE` 永久删除账户及关联数据并返回 204；最后一个启用的服务器管理账户受保护。
- `GET /api/v1/admin/users/{userId}`：返回单个账号详情，包括 `email`、`emailVerifiedAt`、删除状态字段和预设来源快照；旧账号未设置邮箱时 `email` 为 `null`。
- `GET /api/v1/admin/users/{userId}/account-preferences`：管理员读取该账号的账户偏好快照，响应字段与 `GET /api/v1/auth/account-preferences` 相同，未保存过偏好时返回应用默认值及版本 `0`。`libraryOrder` 只包含目标用户当前可访问的媒体库；接口只读、要求管理员认证、无需 CSRF，成功响应返回 `Cache-Control: private, no-store`。用户 ID 格式错误返回 400，不存在的用户返回 404。
- `GET /api/v1/admin/users/{userId}/sessions?page=1&pageSize=50`：管理员分页读取该用户未撤销且未过期的 Web 会话摘要，响应包含 `sessions`、`page`、`pageSize` 和 `totalCount`；页大小默认为 50，服务端最大 100。会话项仅返回 ID、创建/更新时间、过期时间、最近活动时间和 `isCurrent`，不返回 Cookie、session token 或 CSRF token。无效用户 ID 返回 400，目标账号不存在返回 404。
- `DELETE /api/v1/admin/users/{userId}/sessions/{sessionId}`：管理员使用 Web 会话和 CSRF 撤销目标用户的一条有效 Web 会话，成功返回 204 并记录审计事件。不能撤销当前管理员会话（400）；会话 ID/用户 ID 格式错误返回 400，未知用户、非目标用户会话、已撤销或过期会话返回 404。其余会话保持有效。
- `GET /api/v1/admin/users/{userId}/emby-sessions?page=1&pageSize=50`：管理员分页读取该用户未撤销的 Emby 登录凭证摘要，返回 `sessions`、`page`、`pageSize` 和 `totalCount`；页大小默认 50、服务端限制 1–100。会话项仅含记录 ID、设备 ID/名称/类型、客户端名称/版本、创建/更新时间和最近访问时间；不返回 token、token hash 或密码。用户 ID 格式错误返回 400，账号不存在返回 404。
- `DELETE /api/v1/admin/users/{userId}/emby-sessions/{sessionId}`：管理员使用 Web session 和 CSRF 撤销目标用户的一条有效 Emby 登录凭证，成功返回 204 并记录脱敏审计事件；格式错误返回 400，用户不存在、凭证不存在、已撤销或不属于该用户返回 404。后续使用该凭证的请求不再通过认证。
- `DELETE /api/v1/admin/users/{userId}/emby-sessions`：管理员使用 Web session 和 CSRF 撤销该用户全部有效 Emby 登录凭证，返回 `{ "revokedCount": 2 }`；只在实际撤销至少一项时写入脱敏审计事件。无效用户 ID 返回 400，账号不存在返回 404。三个 Emby 管理端点均不暴露原始 token 或 hash。
- `GET /api/v1/admin/users/{userId}/activity?page=1&pageSize=20&eventType=PLAYBACK_STARTED&from=...&to=...`：管理员分页读取该用户活动索引，返回 `{ "events", "page", "pageSize", "totalCount" }`。页码缺省 1 且最小为 1，页大小缺省 20 并限制为 1–100；`eventType` 为精确事件类型，`from`/`to` 是包含端点的 Unix 秒。活动项包含记录 ID、活动用户/操作者 ID、事件类型、目标引用、脱敏 `metadata` 对象和发生时间。格式错误的用户 ID、负时间、反向时间范围、空/超长/控制字符事件类型返回 400；不存在的用户返回 404。读取只访问活动索引，不扫描归档日志。
- `GET /api/v1/admin/playback-sessions?page=1&pageSize=20`：管理员分页读取全服务器最近 90 秒内且尚未停止的活跃播放会话（支持管理员 Web session、管理员用户级客户端令牌或共享管理员 API Key），返回 `{ "sessions", "page", "pageSize", "totalCount" }`，会话字段与 Dashboard `nowPlaying` 一致并额外包含 `canStop`（仅活动 `SERVER_HLS` 会话为 `true`）。
- `DELETE /api/v1/admin/playback-sessions/{playbackId}`：管理员停止全服务器任一活动的 Lux `SERVER_HLS` 播放会话，成功返回 204 并写入 `USER_PLAYBACK_STOPPED` 审计事件；非服务端 HLS 返回 `409 INVALID_REQUEST`，不存在或已停止返回 `404 NOT_FOUND`。
- `GET /api/v1/admin/users/{userId}/playback-sessions?page=1&pageSize=20`：管理员分页读取该用户最近 90 秒内且尚未停止的播放会话，返回 `{ "sessions", "page", "pageSize", "totalCount" }`。页码缺省 1 且最小为 1，页大小缺省 20 并限制为 1–100；会话使用与管理员 Dashboard 相同的媒体、进度、客户端、设备和来源 IP 摘要，并增加 `canStop`，仅当前关联的活动 `SERVER_HLS` 会话为 `true`。用户 ID 格式错误返回 400，用户不存在返回 404。
- `GET /api/v1/admin/users/{userId}/devices?page=1&pageSize=20`：管理员分页读取该用户设备清单，返回 `{ "devices", "page", "pageSize", "totalCount" }`。页码缺省 1 且最小为 1，页大小缺省 20 并限制为 1–100；设备按最近活动倒序、设备 ID 正序排列。设备项返回 `deviceId`、`deviceName`、`deviceType`、`clientName`、`clientVersion`、`firstSeenAt`、`lastSeenAt`、`lastRemoteIp` 和可空的 `lastRemoteIpLocation`；后者仅含缓存可用时的 `country`、`province`、`city`、`isp`，缓存未命中由后台异步查询，未安装位置插件、私有地址或查询失败时为 `null`。不包含登录凭证或原始 provider 响应。用户 ID 格式错误返回 400，用户不存在返回 404；读取需要管理员认证，不需要 CSRF。
- `GET|POST /api/v1/admin/access-blacklist/global` 与 `GET|POST /api/v1/admin/users/{userId}/access-blacklist`：管理员按范围分页读取或创建设备、客户端、IP/CIDR 黑名单规则。查询参数 `page` 默认 1、`pageSize` 默认 20 且最大 100。创建请求为 `{ "ruleType": "DEVICE|CLIENT|IP_CIDR", "matchValue": "...", "isEnabled": true }`；`isEnabled` 可省略且默认 `true`。值按规则类型校验和规范化，成功返回规则 ID、范围、规范化值、启用状态、创建者与时间。无效类型/值或用户 ID 返回 400，重复规则返回 409，目标用户不存在返回 404。
- `PATCH|DELETE /api/v1/admin/access-blacklist/global/{ruleId}` 与 `PATCH|DELETE /api/v1/admin/users/{userId}/access-blacklist/{ruleId}`：管理员在指定范围启停或删除规则；PATCH 请求为 `{ "isEnabled": true|false }`，删除成功返回 204。跨范围规则 ID 按不存在处理并返回 404。所有规则写操作需要管理员 Web session 和 `X-CSRF-Token`，共享管理员 API Key 按既有管理员认证合同处理。规则会在适用的 Web/Emby 认证、已有会话与已签发播放票据访问时重新检查；IP/CIDR 仅以可信代理访问 IP 解析器的结果匹配，参见 `trustedProxyCidrs`。
- `DELETE /api/v1/admin/users/{userId}/playback-sessions/{playbackId}`：管理员使用 Web session 和 CSRF 停止该用户一个仍活动的 Lux `SERVER_HLS` 播放会话；成功返回 204 并写入不含凭证的 `USER_PLAYBACK_STOPPED` 审计事件。`playbackId` 必须是 UUID；非服务端 HLS（含直放或外部 `.strm` 播放）返回 409 `INVALID_REQUEST` 且不修改播放状态。无效用户/播放会话 ID 返回 400；用户不存在、会话不存在、已停止或不属于该用户返回 404。
- `PATCH /api/v1/admin/users/{userId}/profile`：管理员以 `{ "displayName": "...", "email": "..." }` 更新资料，需要管理员 Web session 和 CSRF。字段可省略；空邮箱清除邮箱。邮箱会去除首尾空白并归一化为小写，格式错误返回 400，重复邮箱（忽略大小写）返回 409。邮箱实际变更会清除 `emailVerifiedAt`；只更新显示名称或提交等价邮箱不会伪造或丢失验证状态。
- 用户列表项和 `GET /api/v1/admin/users/{userId}` 详情中的 `presetSource` 为最近应用的预设名称；`presetSourceDetails` 返回 `{ "id", "name", "version", "appliedAt" }` 来源快照。未应用预设时两字段为 `null`；删除自定义预设不会删除用户已有来源记录。
- `GET /api/v1/admin/users/{userId}/libraries`：返回 `{ "libraryAccessMode": "ALL|SELECTED|NONE", "libraryIds": [...] }`；`ALL` 表示全部已启用普通媒体库，`SELECTED` 表示仅允许 `libraryIds` 中的库，`NONE` 表示无媒体库访问。不存在的用户返回 404，不返回服务器路径。
- `PUT /api/v1/admin/users/{userId}/libraries`：管理员以 `{ "libraryAccessMode": "ALL|SELECTED|NONE", "libraryIds": [...] }` 原子替换媒体库访问范围，需要 CSRF。`SELECTED` 的 ID 必须是不重复且已启用的普通媒体库；空选择规范化为 `NONE`。`ALL` 和 `NONE` 会清空选择列表。无效模式或重复 ID 返回 400，不存在或未启用的媒体库返回 404，不存在的用户返回 404。
- `PATCH /api/v1/admin/users/{userId}/libraries/{libraryId}`：兼容的逐库授权更新，需要 CSRF；至少存在一个正向授权时模式为 `SELECTED`，清除最后一个正向授权后恢复 `ALL`。需要无媒体库权限时使用上面的整组 PUT 设置 `NONE`。
- `GET /api/v1/admin/users/{userId}/content-restrictions`：管理员读取单用户内容限制，返回 `{ "policy": null }` 表示尚未配置（保持现有无限制行为），否则返回分级体系、最大等级、未分级规则、允许/禁止标签、版本及更新时间。不存在用户返回 404。
- `PUT /api/v1/admin/users/{userId}/content-restrictions`：管理员以 `{ "expectedVersion": 0, "ratingSystem": "MPA|TVPG|BBFC", "maximumRating": "PG-13", "allowUnrated": false, "allowedTags": [], "blockedTags": [] }` 完整替换策略，需要管理员 Web session 和 CSRF。创建使用版本 0，成功响应 `{ "policy": ... }` 带版本 1；更新需提交当前版本，冲突返回 409。最大等级必须属于所选分级体系；标签会去除首尾空白并转为小写，重复（规范化后）、空、超长、控制字符或单类超过 100 项均返回 400。缺失/不可用用户返回 404。成功写入记录审计摘要，不记录标签值、凭证或 Cookie。
- `GET /api/v1/admin/user-permission-presets`：管理员读取管理员/普通用户内置预设和自定义预设，返回 `{ "presets": [...] }`。预设包含 `id`、`name`、`description`、`version`、`isBuiltin`、`isAdmin`、`canManageServer` 与 `permissions` 快照；非管理员返回 403。
- `POST /api/v1/admin/user-permission-presets`：管理员创建自定义预设，接收 `{ "name", "description", "isAdmin", "canManageServer", "permissions" }` 并返回 `{ "preset": ... }`、状态 201。名称不区分大小写且最多 100 项；空 `SELECTED` 归一化为 `NONE`。需要管理员 Web session 和 CSRF。
- `PUT /api/v1/admin/user-permission-presets/{presetId}`：管理员完整替换自定义预设，接收创建字段及 `version`，成功返回新版本的 `{ "preset": ... }`。版本不匹配、内置预设或名称冲突返回 409；无效权限、管理角色组合或版本号返回 400；不存在返回 404。需要 CSRF。
- `DELETE /api/v1/admin/user-permission-presets/{presetId}?version={version}`：管理员按当前版本删除自定义预设，成功返回 204；版本不匹配或内置预设返回 409，缺少/无效版本返回 400，不存在返回 404。需要 CSRF。
- `POST /api/v1/admin/users/{userId}/permission-preset`：管理员以 `{ "presetId": "..." }` 将内置或自定义权限快照原子应用到指定用户，成功返回 204，需要管理员 Web session 和 CSRF。无效用户 ID/快照返回 400，用户或预设不存在返回 404，降权会移除最后一个有效服务器管理员时返回 409；成功后写入以目标用户为对象、详情包含预设 ID 和版本的审计事件。应用结果与预设后续修改/删除无继承关系。
- `POST /api/v1/admin/users/batch/permission-preset`：管理员以 `{ "userIds": ["..."], "presetId": "..." }` 对明确选择的用户逐项原子应用同一预设，成功返回 200 和 `{ "preset": { "id", "name", "version" }, "results": [{ "userId", "success", "errorCode" }] }`。单批需包含 1–100 个不同目标 ID；空列表、重复 ID 或超限返回 400。每项按输入顺序返回；失败码为 `INVALID_USER_ID`、`USER_NOT_FOUND`、`LAST_MANAGER`、`INVALID_SNAPSHOT` 或 `STORAGE_UNAVAILABLE`，失败项不回滚其他项。需要管理员 Web session 和 CSRF；每个成功目标各写一条与单用户应用相同的脱敏审计事件。未知预设返回 404，预设快照无效返回 400。
- `POST /api/v1/admin/users/account-preferences/copy/preview`：管理员以 `{ "sourceUserId", "targetUserIds": ["..."], "groups": { "appearance", "home", "playback", "libraryOrder" } }` 预览账户偏好复制。`libraryOrder` 可省略并按 `false` 处理，兼容旧客户端。目标为 1–100 个不同、非来源账号的有效 ID，至少选择一个偏好组；成功返回源账号版本和所选组的源快照；播放组含音轨、字幕、自动连播和已看阈值。选择媒体库排序组时，源快照含来源个人排序，且每个目标额外返回按其当前可访问媒体库过滤的 `libraryOrder` 预览。每个目标同时返回当前偏好版本；未选择的组不返回。该只读请求需要管理员认证，不需要 CSRF。
- `POST /api/v1/admin/users/account-preferences/copy`：管理员以 `{ "sourceUserId", "sourceExpectedVersion", "targets": [{ "userId", "expectedVersion" }], "groups": { "appearance", "home", "playback", "libraryOrder" } }` 应用预览结果。目标请求只包含用户 ID 和偏好版本，服务端在写入时按目标当前可访问媒体库重新过滤来源个人排序；个人偏好更新不会改变管理员强制排序选项。需要管理员 Web session 和 CSRF。源版本变化返回 409 且不写入；目标逐项按版本比较并返回 `success` 与 `errorCode`（`VERSION_CONFLICT`、`USER_UNAVAILABLE`、`INVALID_PREFERENCES` 或 `STORAGE_UNAVAILABLE`），失败目标不回滚其他成功目标。成功目标各写一条审计事件，包含来源账号 ID 和所选组标志，不记录偏好值、凭证或 Cookie；无效请求返回 400，源/目标不可用返回 404。
- `POST /api/v1/admin/users/permission-copy/preview`：管理员以 `{ "sourceUserId", "targetUserIds": ["..."], "groups": { "library": true, "content": false, "playback": true } }` 预览权限复制。来源和 1–100 个不同目标都必须是有效用户 ID，且至少选择一个组；空组、空目标、自我复制、重复/无效 ID 或额外字段返回 400，账号不可用返回 404。响应返回 `sourceUserId`、来源 `sourceVersion`、仅含所选字段的 `sourceSnapshot`、逐目标 `{ "userId", "expectedVersion" }` 和选择的 `groups`。未选择字段省略；选择 Content 但来源未设置策略时返回 `"content": null`。来源/目标版本为绑定规范用户 ID 与所选权限快照的 64 位小写十六进制不透明值。该只读请求需要管理员认证，不需要 CSRF。
- `POST /api/v1/admin/users/permission-copy`：管理员以 `{ "sourceUserId", "sourceVersion", "targets": [{ "userId", "expectedVersion" }], "groups": { "library": true, "content": false, "playback": true } }` 应用预览结果。需要管理员 Web session 和 CSRF。来源版本变化返回 409 且不修改任何目标；来源/目标不可用返回 404；格式或来源策略无效返回 400；存储不可用返回 503。成功返回 `{ "sourceUserId", "sourceVersion", "results": [{ "userId", "success", "errorCode" }] }`；目标逐项返回 `USER_UNAVAILABLE`、`VERSION_CONFLICT`、`INVALID_SNAPSHOT` 或 `STORAGE_UNAVAILABLE`，单项目标失败不回滚其他成功目标。成功目标各写一条 `USER_PERMISSION_GROUPS_COPIED` 审计事件，只包含来源账号 ID 和所选组标志，不记录权限值、凭证或 Cookie。服务器管理角色、预设来源、账号资料、偏好和用户数据不属于可复制组。
- `GET /api/v1/admin/audit?page=1&pageSize=50`：管理员分页读取管理操作审计与近期登录/播放活动。新事件及详情存储于 `/config/logs/` JSONL 与压缩归档，敏感 metadata 会脱敏；LUX-316 启动迁移旧审计后，接口只读活动文件与保留归档。
- `GET /api/v1/admin/jobs/{jobId}`：管理员读取单个扫描任务详情，包括状态、进度、游标和错误。
- `GET /api/v1/admin/items/{itemId}/images`、`PUT /api/v1/admin/items/{itemId}/images/{imageType}`、`DELETE /api/v1/admin/items/{itemId}/images/{imageId}`：管理员查看、上传或删除媒体根目录内的图片及索引（支持管理员 Web session、管理员用户级客户端令牌或共享管理员 API Key）；Web session 写操作要求 CSRF，响应不暴露本地路径。`PUT` 上传原始图片二进制请求体（`image/jpeg`、`image/png`、`image/webp` 或 `application/octet-stream` 按 magic bytes 校验，大小上限 **5 MiB**，超限返回 `413 INVALID_REQUEST`），`imageType` 支持 `POSTER`/`FANART`/`BACKDROP`/`LOGO`/`THUMB`/`BANNER`/`DISC`/`ART`/`WALLPAPER`（`FANART`/`BACKDROP` 自动追加索引，单槽位类型覆盖索引 0），原子写回媒体目录（及可选镜像目录），写入 `IMAGE_UPLOADED` 审计事件并返回 `200 { "image": { ... } }`。
- `DELETE /api/v1/admin/items/{itemId}`：管理员删除指定媒体源及其同名旁车文件；若媒体文件已被外部删除，仍会清理 Lux 中的媒体源记录，没有其他媒体源时同时标记逻辑条目移除。支持通过 `sourceId` 选择版本，Web session 写操作要求 CSRF（同步支持管理员用户级客户端令牌及共享管理员 API Key）。
- `POST /api/v1/admin/items/merge`：管理员把同一启用媒体库中 2–100 个同类型（`MOVIE` 或 `SERIES`）条目合并为一个多版本条目，发送 `{ "itemIds": ["..."], "primaryItemId": "..." }`，需要 CSRF。媒体文件不删除；媒体源、播放进度、收藏和已看状态并入主条目，剧集按季号和集号合并层级，主剧集缺少的季或集重新挂到主剧集；被合并的根条目从目录、首页和搜索隐藏，后续扫描仍归入主条目。合并写入可撤销的溯源记录；数量、重复 ID 或 ID 格式无效返回 400，跨库、类型不同或条目已被合并返回 409。
- `GET /api/v1/admin/items/{itemId}/merges?offset=0&limit=50`：管理员读取该主条目的合并记录，返回 `records[]`，每项含 `id`、`mergedItemId`、`mergedItemTitle`、`itemType`、`origin`（`MANUAL` 或 `AUTO`）、`mergedAt`、`undoneAt` 和 `sourceCount`。只读接口，不返回路径或 URL；页大小服务端限制为 1–100，默认 50。
- `POST /api/v1/admin/items/unmerge`：管理员拆分一次合并，发送 `{ "primaryItemId": "...", "mergedItemId": "..." }`，需要 CSRF。恢复被合并根条目、季/集层级、媒体源归属和默认源；被合并条目自身的用户状态原值不恢复，进度、已看和收藏保留在主条目，响应中 `userStateRestored` 为 `false`。ID 无效返回 400，没有活动合并记录或条目已不处于合并状态返回 409。
- `GET /api/v1/auth/sessions`、`DELETE /api/v1/auth/sessions/{sessionId}`：当前用户查看并撤销已登录设备会话（同时包含 Web 会话 `sessionKind: "WEB"` 与客户端令牌登录会话 `sessionKind: "CLIENT_TOKEN"`，后者附带 `deviceId`、`deviceName`、`deviceType`、`clientName`、`clientVersion`）；支持 Web session（删除需 CSRF）或用户级客户端令牌（无需 CSRF）。当前正在使用的 Web 会话或客户端令牌不可通过此接口撤销（返回 `400 INVALID_REQUEST`），撤销后对应凭证立即失效并返回 204，不存在返回 404。
- `GET /api/v1/items/{itemId}/images`：读取条目当前已保存的图片索引 `{ "images": [{ "id", "itemId", "imageType", "imageIndex", "source", "language", "fileSize", "contentTag", "url" }] }`；支持 Web session 或用户级客户端令牌，并执行媒体库 ACL。
- `GET /api/v1/items/{itemId}/metadata`：读取单条媒体基础元数据，返回 `{ "title", "originalTitle", "overview", "productionYear", "lockedFields" }`；支持 Web session 或用户级客户端令牌，并执行媒体库 ACL（无权或不存在返回 404）。
- `PATCH /api/v1/items/{itemId}/metadata`：管理员更新单条媒体基础元数据并原子回写旁车 NFO，请求体为 `{ "title": "...", "originalTitle": null | "...", "overview": null | "...", "productionYear": null | 2024, "lockedFields": ["title", "overview"] }`（支持管理员 Web session + CSRF、管理员用户级客户端令牌或共享管理员 API Key）；写入 `METADATA_EDITED` 审计事件，成功返回 `200` 及更新后的同一元数据对象。
- `POST /api/v1/items/{itemId}/images/search`：管理员以 `{ "imageType": "LOGO", "language": "zh-CN", "source": "" }` 搜索在线图片候选，`imageType` 取 `POSTER`、`LOGO`、`THUMB`、`BANNER`、`DISC`、`ART` 或 `WALLPAPER`，`language` 为空字符串表示不限语言，`source` 为空表示不限来源；需要管理员 Web session（带 CSRF）或管理员用户级客户端令牌（`canManageServer == true`，无需 CSRF），以及条目查看权限（不支持共享 API Key）。响应 `{ "images": [...], "availableLanguages": ["en", "ko"], "filteredByLanguage": 2, "availableImageTypes": ["LOGO", "POSTER"], "source": "TMDb 元数据插件" }`：`images` 最多 50 条，`availableLanguages` 是该图片类型在语言过滤前的刮削器语言码（最多 8 个、已排序去重），`filteredByLanguage` 是语言过滤丢掉的数量，`availableImageTypes` 是本次刮削器返回的图片类型（`POSTER`/`LOGO`/`BACKDROP`），`source` 是实际应答的刮削器显示名（未知时省略），供 Web 解释空结果。图片请求按条目已保存的 provider ID 命名空间选择对应的已配置刮削器（例如 `Tmdb` 发给 TMDb 插件、`Douban` 发给豆瓣插件），没有匹配项时才用媒体库顺序里的第一个。家庭视频、文件夹等没有在线图片来源的条目返回 `409 INVALID_REQUEST`；条目未完成元数据匹配返回 `409 INVALID_REQUEST`；刮削器失败按原因返回（配置类 `409 PLUGIN_UNAVAILABLE`、超时/进程退出/上游不可达等 `503 PLUGIN_UNAVAILABLE`、数据库 `503 DATABASE_UNAVAILABLE`），消息为宿主文案并点名插件，不返回插件原始消息或 URL。
- `POST /api/v1/items/{itemId}/images/select`：管理员以 `{ "imageType": "POSTER|BACKDROP|FANART|LOGO|THUMB|BANNER|DISC|ART|WALLPAPER", "url": "https://..." }` 从刮削器候选下载并设置条目图片（支持管理员 Web session + CSRF、管理员用户级客户端令牌或共享管理员 API Key）；写入 `IMAGE_SELECTED` 审计事件，成功返回 `200 { "image": { "id", "itemId", "imageType", "imageIndex", "source", "language", "fileSize", "contentTag", "url" } }`；URL 不安全或参数非法返回 `400 INVALID_REQUEST`，条目不存在返回 `404 NOT_FOUND`。
- `GET|HEAD /api/v1/items/{itemId}/images/{type}`、`/{type}/{index}`：读取本地 poster/fanart，支持 ETag 和 `If-None-Match`。可选 `w=360|720|1280` 请求按长边缩放的派生 JPEG 变体：仅当管理员全局 `variantCache.enabled` 开启时对所有用户生效，且只对 POSTER、THUMB、FANART 按需生成；未开启、宽度非法但开关关闭、尺寸本就更小、生成失败或缓存不可写时一律回退原图。变体成功响应为 `image/jpeg`、`ETag: "<content_tag>-w<width>"`、`Cache-Control: private, max-age=31536000, immutable`；原图响应保持 `private, max-age=3600`。主开关开启时非法 `w` 返回 `400 INVALID_REQUEST`；关闭时忽略 `w` 以兼容第三方客户端。Emby 兼容图片路由始终返回原图。缓存位置为 `/config/image-cache/v1/<SHA256(item_id)前两位>/<item_id>/<content_tag>-w<width>.jpg`，分片与 `metadata/library` 一致；同一条目的不同图片/原图版本用内容标签区分。启动时清理可识别的旧版扁平变体，之后按需重新生成。

Emby 目录查询要求有效 `X-Emby-Token` 或 `api_key`：

- `GET /Items/Counts`：返回当前用户可见媒体条目的 Emby 统计字段；支持 `UserId` 指定目标用户和 `IsFavorite=true|false` 按目标用户收藏状态过滤。Lux 当前支持电影、剧集、单集和合集计数，其余 Emby 类型返回 0；`ItemCount` 为过滤后所有可见目录条目（包含季度等层级条目）的总数。
- `GET /Library/VirtualFolders`：管理员获取 Emby 兼容的媒体库列表；返回完整的 `VirtualFolderInfo` 主要字段，包括 `Name`、`Locations`、`CollectionType`、`LibraryOptions`、`Id`、`Guid`、`ItemId`、`PrimaryImageItemId` 和刷新状态。`Id`、`Guid`、`ItemId` 使用同一个稳定的媒体库 ID，`LibraryOptions` 包含 `PathInfos`、`TypeOptions`、NFO/字幕/图片策略以及播放恢复阈值，并从 Lux 的全局或媒体库策略映射。支持根路径及 `/emby` 前缀，并接受共享 API Key。
- `GET /Library/SelectableMediaFolders`：管理员获取 Emby 兼容的可选媒体目录数组；每个媒体库返回稳定的 `Id`/`Guid`，并在 `SubFolders` 中列出已配置根目录的名称、稳定 ID 和路径。支持根路径及 `/emby` 前缀，并接受共享 API Key。
- `GET /Library/MediaFolders?LibraryId={libraryId}&StartIndex=0&Limit=100`：管理员获取指定媒体库中已经登记的物理 `FOLDER` 条目，返回分页的 `Items`、`TotalRecordCount` 和 `StartIndex`。每个条目提供稳定的 Emby `Id`、`Name`、`ParentId`、`Path` 和 `Type=Folder`；`LibraryId`/`ParentId` 均可作为媒体库筛选参数，根路径及 `/emby` 前缀均支持。该接口只读取 Lux 索引，不为尚未扫描过的新目录临时创建 FOLDER。
- `GET /ScheduledTasks`：管理员获取 Emby 兼容的媒体库扫描状态；`/emby/ScheduledTasks` 同样支持。响应包含 `Key=RefreshLibrary` 的标准任务项（LUX-916 由 `RefreshMediaLibrary` 更名，以匹配 Yamby 等客户端的键白名单）；Lux 有排队或运行中的非增量扫描时返回 `State=Running`，否则返回 `Idle`。该接口只报告状态，不会在请求中启动扫描。
- `POST /ScheduledTasks/Running/{taskId}`：管理员或共享 API Key 启动唯一的扫描任务，行为等同 `POST /Library/Refresh`（为每个启用库排队或复用全库校验任务），成功返回 `204`；`taskId` 接受 `lux-refresh-media-library` 或 `RefreshLibrary`，大小写不敏感；未知任务 404，普通用户 403，服务未就绪 503。
- `POST /Items/{itemId}/Refresh`：管理员或共享管理员 API Key 异步触发刷新，按客户端意图分流。`Recursive=false` 返回 422。
  - `MetadataRefreshMode=FullRefresh`、`ImageRefreshMode=FullRefresh`、`ReplaceAllMetadata=true` 或 `ReplaceAllImages=true` → 入队条目元数据刷新（`FULL_REFRESH`），返回 202 与 `{ "scope": "ITEM_METADATA", "job": ... }`；不在请求内扫描或调用刮削器，条目不存在 404，视频条目 422。
  - 其余（Yamby 的“扫描”发 `MetadataRefreshMode=Default`）→ 文件系统扫描：已登记 `FOLDER` 只扫描该目录及后代并返回 `scope: "FOLDER"`；普通条目扫描其媒体源所在文件夹并返回 `scope: "ITEM_FOLDER"`；媒体库 ID 按所有配置根目录做根目录级增量兜底并返回 `scope: "LIBRARY_ROOT"`。三者都只入队增量扫描，不会同步扫描、不做在线刮削，也不创建整库调和任务。
- `GET /Persons?ParentId={libraryId}&Recursive=true&PersonTypes=Actor&StartIndex=0&Limit=50`：返回指定媒体库中去重后的演员列表，使用 Emby 风格的 `Items` 和 `TotalRecordCount`；顶层不额外返回 `StartIndex`。支持 `Fields`、`SortBy=Name|DateCreated`、`SortOrder=Ascending|Descending`，`Limit` 接受任意正整数且不设置服务端硬上限；演员项使用 `Type=Person`，并包含 `ServerId`、`ImageTags`、`BackdropImageTags`、`Name`、稳定 `Id`、`Role`、`DateCreated`、人物简介/生日等字段和可用的 `PrimaryImageTag`。`Recursive=true` 聚合媒体库所有后代条目，`Recursive=false` 只聚合直接子条目；未传 `Recursive` 时为兼容旧客户端按递归查询处理。支持根路径及 `/emby` 前缀，接受 Emby token 或共享 API Key；`ParentId` 必须是当前用户可访问的媒体库 ID，列表查询使用持久化人物关系索引，不在请求中扫描媒体目录。
- `GET /Users/{userId}/Views`：返回电影媒体库视图。
- `GET /Users/{userId}/Items/Root`、`GET /Items/Root?userId={userId}`：返回用户虚拟根目录；将该根 ID 作为 `ParentId` 并请求 `IncludeItemTypes=CollectionFolder` 时返回当前用户可见的媒体库文件夹。
- `GET /Users/{userId}/Items`、`GET /Items`：支持 `ParentId`、`Recursive`、`StartIndex`、`Limit`、`IncludeItemTypes` 和 `ExcludeItemTypes`，`ParentId` 可指向虚拟根、媒体库、物理媒体目录、剧集或季度；电影扫描会为物理媒体目录建立稳定的 `FOLDER` 条目，普通电影列表和统计不会把这些内部目录项当成电影。网易爆米花首页使用的无 `ParentId`、无 `Recursive=true`、无 `IncludeItemTypes` 但带 `ExcludeItemTypes` 请求返回当前用户可见的媒体库 `CollectionFolder`，再按媒体库 ID 请求 `Items/Latest`；递归查询按排除类型过滤；默认从 0 开始、每页 50 条，单页上限 100。
- `GET /Users/{userId}/Items`、`GET /Items`：另支持 `SearchTerm`、`IsPlayed`、`IsFavorite`、`Years`、`SortBy` 和 `SortOrder`，筛选后再分页；`SearchTerm` 使用标题、原始标题和别名搜索，并执行当前用户 ACL；未指定 `IncludeItemTypes` 时默认只返回 `Movie`、`Series`，显式指定 `IncludeItemTypes=Season` 或 `Episode` 时保留对应层级搜索；`SortBy=DateCreated,SortName` 按 `DateCreated` 主排序并以标题稳定收尾。
- `GET /Users/{userId}/Items/{itemId}`、`GET /Items/{itemId}`：返回 Emby 兼容电影、剧集和季度详情 DTO；目录和详情条目使用标准 `SortName`、`SeasonId`、`IndexNumber`、`ParentIndexNumber`、`PremiereDate`、`ProviderIds` 和用户权限相关的 `CanDownload` 字段，旧客户端使用的 `Index` 别名继续保留；带 `Fields` 的列表按请求投影可选字段，缺失值不序列化为 JSON `null`，日期字段按 Emby 列表使用的 UTC ISO 时间格式输出；请求列表 `Fields=Chapters` 时返回章节数组（当前无本地章节数据时为空数组），章节元素使用 `StartPositionTicks`、`Name`、`MarkerType` 和 `ChapterIndex`。电影列表的 `ImageTags` 支持已索引的 `Primary`、`Logo`、`Thumb`、`Banner`、`Disc`、`Art` 和 `Wallpaper`，`BackdropImageTags` 保留所有背景图标签。文件夹类型返回 `ChildCount`/`RecursiveItemCount`，`UserData` 在没有播放位置时省略 `PlayedPercentage`，其余字段包含 `PlaybackPositionTicks`、`Played`、`IsFavorite` 和 `PlayCount`；剧集/季度额外返回按当前用户可播放分集计算的 `UnplayedItemCount`。
- `POST /Items/{itemId}`：支持编辑人物（`Person`）与媒体条目（`Movie`/`Series`/`Season`/`Episode` 等）元数据：
  - `Person`（显式 `Type=Person` 或路径 ID 非媒体 UUID/128 位公开 ID）保留既有演职员元数据更新，返回 `200` 与人物 DTO。
  - 媒体条目要求服务器管理权限（`canManageServer == true` 或共享管理员 API Key，否则 `403`）；接收 Emby `BaseItemDto` 局部更新（兼容 PascalCase/camelCase，自动忽略未建模字段如 `Genres`/`Studios`/`People`），可编辑 `Name`、`OriginalTitle`、`Overview`、`ProductionYear`、`LockData` 与 `LockedFields`：缺失键保持原值，显式 `null` 清空可选字段。为避免标准 Emby DTO 默认 `LockData: false, LockedFields: []` 误删管理员在 Lux 设定的锁，Emby 侧字段锁采用只增不减语义（`LockData: true` 锁定全部 4 个可编辑字段；未改动的字段保留原有 `provenance` 不降级为 `LocalNfo`）。写入成功后记录 `METADATA_EDITED` 审计事件并返回 `204`；无效参数/ID 不匹配返回 `400`、越界路径 `403`、条目不存在 `404`、NFO 超限 `413`、NFO 格式/限制无法写回 `422`、存储异常 `503`。
- `DELETE /Items/{itemId}`：Emby 管理权限用户可删除指定媒体源及其同名旁车文件；支持 `MediaSourceId`（以及常见大小写/`SourceId` 别名）选择版本，不传时删除该条目及剧集后代的全部可删除媒体源。成功返回 204，条目或媒体源不存在返回 404，普通用户返回 403；该兼容路由使用 Emby token 或 `api_key` 认证，不使用 Lux Web 的 CSRF 会话。详情 DTO 对拥有同一管理权限的用户返回 `CanDelete=true`，其他用户返回 `false`。
- `DELETE /Items/{itemId}/Delete`：与 `DELETE /Items/{itemId}` 等价的别名（Yamby 使用带 `/Delete` 后缀的写法）。两个路由都会先把 DTO 的公共条目 id（十进制 u128）与 `MediaSourceId`（STRM 的 32 位十六进制）还原成内部标识，再交给删除服务。
- `POST /Items/RemoteSearch/{Movie|Series}`：管理员或共享 API Key 按 Emby `RemoteSearchQuery` 形状（`ItemId` + `SearchInfo.Name/Year/ProviderIds`，兼容 camelCase）搜索在线元数据候选，返回 `RemoteSearchResult[]`，字段为 `Id`（Lux 候选行 id，供 Apply 回传）、`Name`、`OriginalTitle`、`Overview`、`ProductionYear`、`PremiereDate`、`ImageUrl`、`ProviderIds`、`SearchProviderName`、`SearchProviderId`。同时传入 `Name` 与 `ProviderIds` 时执行名称搜索并将匹配的 `ProviderIds` 候选置顶；省略/留空 `Name` 但提供非空 `ProviderIds`（如 `Tmdb`/`Imdb`）时走精确 ID 直查；未知条目 404；标题与 `ProviderIds` 均为空或非法类型 400；视频条目 422；媒体库没有可用刮削器 409；刮削器全部失败 503。空数组只表示“搜到但无候选”，配置问题不会伪装成空结果。
- `POST /Items/RemoteSearch/Apply/{itemId}`：管理员回传客户端选中的 `RemoteSearchResult`，服务端先按 `Id`、再按 `ProviderIds` 的值匹配该条目的 pending 候选；候选已过期时用 body 的 `Name`/`ProductionYear` 重新搜索一次并选中首个候选。选中复用 Lux 管理 API 的同一用例（NFO/图片写回、锁定字段、低置信度规则一致），成功返回 204，仍无匹配返回 404。
- `GET /Items/{itemId}/RemoteImages`：管理员列出刮削器候选图片。`Type` 接受 Primary/Backdrop/Logo/Thumb/Banner/Disc/Art（大小写不敏感），映射到 Lux 的 POSTER/BACKDROP/LOGO/THUMB/BANNER/DISC/ART；返回 `{ "Images": [{ "Url", "Type", "Language", "ProviderName", "Width", "Height", "ImageIndex" }], "TotalRecordCount" }`。`StartIndex`/`Limit` 服务端限幅（默认 100，上限 1000）；非法类型 400；条目不存在 404；条目尚未完成元数据匹配或库无刮削器沿用图片搜索的 409。`IncludeAllLanguages` 被忽略：图片语言来自媒体库策略。
- `POST /Items/{itemId}/RemoteImages/Download`：管理员写入一张候选图片，body `{ "Type", "ImageUrl" }`（`Url` 亦可），成功 204；缺 URL 或非法类型 400。
- `DELETE /Items/{itemId}/Images/{type}/{index}` 与 `DELETE /Items/{itemId}/Images/{type}/{index}/Delete`：管理员按类型与序号删除已存储图片，成功 204；类型无法映射或序号非数字 400；没有对应图片 404。
- `GET /Shows/{seriesId}/Seasons`：按用户媒体库权限返回季度。
- `GET /Shows/{seriesId}/Episodes?SeasonId={seasonId}&StartIndex=0&Limit=50`：返回剧集，可省略 `SeasonId` 获取整部剧集，支持分页；对齐 Emby 语义，省略 `StartIndex` 和 `Limit` 时返回完整剧集列表（Lux 设置 4,096 集安全上限），显式传入 `Limit` 时按该值分页。
- `GET /Users/{userId}/Items/NextUp`：按该用户的播放状态返回未看完单集。
- `GET /Shows/NextUp?UserId={userId}`：返回与 Emby 客户端兼容的用户未看完单集列表，支持 `StartIndex`、`Limit` 和 `Fields`。
- `GET|HEAD|POST /Items/{itemId}/Images/{Type}`、`/{Type}/{Index}`：读取（GET/HEAD）或上传（POST）本地图片，支持 `X-Emby-Token` 或 `api_key`。
  - 读取：带 `maxWidth`/`maxHeight` 或 `width`/`height`（大小写不敏感）时，在管理员全局图片变体缓存开启的情况下按显示框返回对应档位（长边 360/720/1280）的 JPEG 变体，ETag 带宽度；无尺寸参数、`format` 不是 `jpg`/`jpeg`，或带 `blur`、`percentPlayed`、`unplayedCount`、`addPlayedIndicator` 等叠加参数时返回原图。
  - 上传（POST）：保留 Library 封面（`POSTER` 原图，需 `canManageServer`）与人物头像（`POSTER` 原图或 Base64）既有行为；对普通媒体条目要求 `canManageServer`（非管理员 403），支持 `Primary`/`Backdrop`/`Fanart`/`Logo`/`Thumb`/`Banner`/`Disc`/`Art`/`Wallpaper`，兼容**原始图片字节**与 **Base64 文本请求体**（按像素 magic bytes 检测格式，解码后上限 **5 MiB**，路由层预留 Base64 4/3 膨胀与 CRLF 折行余量，超限返回 `413`），写入 `IMAGE_UPLOADED` 审计并返回 `204`。带索引路径 `/{Type}/{Index}` 对 `Backdrop`/`Fanart` 支持按 `0..=100` 原地替换对应槽位，单图类型传入 `> 0` 索引返回 `404`，负值或非数字索引返回 `400`；无索引 `POST .../Backdrop` 继续追加下一索引。
- `GET /api/danmu/{itemId}`：返回旁车 XML 的兼容信息和读取地址；支持 `option=Refresh`、`option=GetJsonById` 别名，但不会在客户端请求中访问上游。
- `GET /api/danmu/{itemId}/raw`：读取同目录同 basename 的有效 `.xml` 旁车，返回 `application/xml; charset=utf-8`；需要 `X-Emby-Token` 或 `api_key`，并执行媒体库 ACL。
- `GET /Users/{userId}/Items/Resume`：按用户播放位置、已看状态和服务器 Resume 阈值返回继续观看列表。
- `GET /Users/{userId}/Items/Latest`：按最近添加顺序返回当前用户可见媒体；返回裸数组，`GroupItems` 默认开启，根目录或媒体库范围内默认只返回电影/剧集根条目，剧集/季度结果按剧集聚合并返回 `ChildCount`，传 `GroupItems=false` 可通过 `ParentId` 获取剧集单集；`Limit` 按请求值生效。
- `GET /Search/Hints?SearchTerm=关键词&StartIndex=0&Limit=50`：返回 Emby 搜索提示，默认只返回 `Movie`、`Series`，不返回季度或单集；结果执行当前用户 ACL。
- `GET|HEAD /api/v1/items/{itemId}/subtitles/{streamIndex}`：读取指定外挂字幕流；需要 Web session 或用户级客户端令牌，并执行媒体库 ACL。
- `GET|HEAD /api/v1/items/{itemId}/stream`：读取默认本地媒体源；可通过 `sourceId` 选择媒体源，需要 Web session 或用户级客户端令牌和媒体库 ACL。
- `GET|HEAD /Videos/{itemId}/{mediaSourceId}/Subtitles/{streamIndex}/Stream`：按指定媒体源读取外挂字幕。
- `GET|HEAD /Items/{itemId}/Subtitles/{streamIndex}/Stream`：按条目读取默认媒体源的外挂字幕。
- `GET|HEAD /Videos/{itemId}/stream`、`/Videos/{itemId}/stream.{container}`：读取默认媒体源；同时接受客户端常用的小写 `/videos` 变体。
- `GET|HEAD /Videos/{itemId}/{mediaSourceId}/stream`、`/stream.{container}`：读取指定媒体源；本地源返回文件流，HTTP `.strm` 源由 Lux 使用入站播放器 User-Agent、`Range: bytes=0-0` 请求原始地址并有限跟随重定向，最后返回 `307 Location`。若首个响应已经是媒体 `200/206`，Location 保持原始地址；如果上游返回 302，则 Location 为最终 CDN 地址。Lux 不代理媒体字节；路径型/其他 `.strm` 源按解析器结果返回 `307 Location`。
- `GET|HEAD /Items/{itemId}/Download`：需要 `can_download` 和媒体库 ACL，返回所选单个媒体源的附件下载流；不打包同目录旁车文件。`mediaSourceId` 可选择源，`LOCAL_FILE` 直接读取库内文件，`STRM_URL` 读取 `.strm` 的首个非空 URL 后由 Lux 流式转发远程资源。
- `GET|HEAD /api/v1/items/{itemId}/download`：Lux 下载端点，需要 Web session 或用户级客户端令牌、`can_download` 和媒体库 ACL；返回所选单个媒体源，不打包 ZIP。`sourceId` 可选择源；本地源（含路径型 `.strm`）直接流式读取，支持 Range。`.strm` 按目标类型分流：URL 型 302 到原始地址、SMB/FTP 经插件解析器解析后 302；Lux 不访问 URL 型目标、不做 SSRF 校验、不转发上游媒体字节，也不返回 `.strm` 文本。Emby 的 `/Items/{Id}/Download` 使用同一规则。
- `GET|POST /Items/{itemId}/PlaybackInfo`：返回可访问媒体源、媒体流、DirectPlay 能力和服务端生成的 `PlaySessionId`；支持 `MediaSourceId` 显式选择，支持 DirectPlay/DirectStream。GET 或空 body 的 POST 保持 Direct Play 行为；带 `EnableDirectPlay`、`EnableDirectStream`、`EnableTranscoding`、`AllowVideoStreamCopy` 和 `AllowAudioStreamCopy` 的 POST 会为选中的本地媒体源按最低成本选择服务端 HLS Remux、音频转码、硬件转码或软件转码。客户端也可按 Emby 标准在 `DeviceProfile.DirectPlayProfiles` 与 `DeviceProfile.TranscodingProfiles` 中声明能力；当客户端允许转码、源媒体信息已知且直放 profile 确认不匹配，并声明 HLS 转码 profile 时，Lux 会选择服务端转码；当 `MaxStreamingBitrate`（顶层或 `DeviceProfile` 内）低于已知源码率时也会选择服务端转码；缺失或待探测的容器/codec/码率信息视为未知，不据此判定不兼容并启动转码。顶层布尔值全部省略时也按此规则协商，省略的播放开关按启用处理。若 HLS profile 限定视频或音频 codec，Lux 只复制兼容的流，否则升级到视频或音频转码档位。存在 HLS 转码 profile 的本地 source 会返回 `SupportsTranscoding=true`；实际选择转码时返回 `TranscodingUrl`，并将 `SupportsDirectPlay`/`SupportsDirectStream` 置为 `false`，防止客户端继续打开直放 URL。`EnableTranscoding=true` 且 `EnableDirectPlay` 未设置或为 `false` 时按客户端明确选择进入转码；若两者都为 `true`，则只在 `DeviceProfile` 确认直放 profile 不匹配或码率超过限制且 HLS 转码可用时进入转码。POST 查询参数 `forceTranscode=true` 可覆盖 `EnableDirectPlay=true`。转码响应返回 `SupportsTranscoding`、`TranscodingUrl`、`TranscodingSubProtocol=hls`；未明确容器时默认返回 `TranscodingContainer=ts`/`TranscodingMimeType=video/mp2t` 和 MPEG-TS 分片，客户端明确 `mp4`/`fmp4` 时返回 `TranscodingContainer=mp4`/`TranscodingMimeType=video/mp4` 和 fMP4 分片。为兼容实时增长的 HLS 清单，响应顶层及每个 `MediaSources[]` 均返回可用的 `RunTimeTicks`，优先使用选中媒体源时长并回退到媒体项时长。每个媒体源可带 `Edition`/`Quality` 版本标签；`.strm` 始终不声明服务端转码。
- 当客户端没有发送 `StartTimeTicks` 时，若用户存在未标记为已播放的保存进度，Lux 会把该进度作为转码 URL 的兼容提示；客户端显式发送的有效值（包括代表从头播放的 `0`）优先于保存进度。总时长已知时，等于或超过总时长的值会被忽略，避免 init 请求从 EOF 启动失败。该提示不会把续播点的媒体内容伪装为逻辑第 `0` 段。
  Emby HLS 清单本身按完整 `RunTimeTicks` 返回从 `MEDIA-SEQUENCE:0` 开始的 VOD 时间轴；客户端请求哪个逻辑分片，Lux 就从该分片对应的媒体时间提供内容。`RunTimeTicks` 同时保留在响应中供客户端协议兼容和进度回调使用。
- 实际返回转码 offer 时，`TranscodingUrl` 使用 Emby 标准 `DeviceId`、`MediaSourceId`、`PlaySessionId`、`VideoCodec`、`AudioCodec`、码率、轨道索引、`SegmentContainer`、`MinSegments`、`BreakOnNonKeyFrames` 和 `TranscodeReasons` 参数；设备 ID 按请求 query、`X-Emby-Device-Id`/`X-MediaBrowser-Device-Id`、Emby 鉴权头顺序取得，缺失时使用 `unknown`。Lux 额外附加短期 HMAC 参数，并让转码 offer 的 `DirectStreamUrl` 与 `TranscodingUrl` 指向同一个签名 HLS 清单，以兼容依赖前者选择媒体地址的客户端；不会把长期 API token 写入转码 URL。
- `GET|HEAD /Videos/{itemId}/master.m3u8`：读取 `PlaybackInfo` 返回的签名 Emby HLS VOD 清单；媒体总时长已知时，清单立即列出全部 `/Videos/{itemId}/transcoding/{sessionId}/{asset}` 分片并包含 `ENDLIST`。默认 MPEG-TS 清单直接列出 `.ts` 分片且不含 `EXT-X-MAP`；明确选择 fMP4 时，每个逻辑 `segment_N.m4s` 前都有对应的 `EXT-X-MAP` `init_N.mp4`，客户端不能把不同逻辑分片的 init 混用。`PlaybackInfo` 和这份完整 VOD 清单只登记并保留会话，不占用 FFmpeg 并发名额，也不替换同一 source 正在播放的旧会话；第一个 init（仅 fMP4）或媒体分片资源请求才替换旧会话、取得名额并启动 generation 0。首个媒体分片直接决定实际起点；若 init 先到，则 `StartTimeTicks` 只作为 generation 0 的首选起点。generation 被 seek 替换前会给旧 init 一个短暂的落盘窗口，避免客户端同时请求 init 和新位置时得到空 init。媒体总时长未知、无法生成完整 VOD 清单时，`index.m3u8` 请求会作为首个实际资源请求启动 FFmpeg，并回退到其物理清单。尚未生成且远离当前输出窗口的逻辑分片会让同一会话的 FFmpeg 从该分片对应的媒体位置重启；视频转码档位按四秒关键帧节奏输出，复制视频流的档位仍可能按源关键帧落点。不同 generation 的逻辑分片绑定到首次生成它的 generation；fMP4 init 和 segment 使用隔离的内部文件名，不能跟随后来 seek 的 generation，未完成且被更新 seek 取代的旧请求返回 superseded。两类资源不要求 Web Cookie，仍绑定用户、条目、媒体源、转码会话和过期签名；也接受 `/emby`、小写 `/videos` 兼容前缀。
- 本地媒体源的 `MediaSources.Container` 使用实际文件扩展名（例如 `mkv`、`mp4`），不暴露 ffprobe 的复合 `format_name`。`DirectStreamUrl` 通过 `MediaSourceId` 定位源；`stream.{container}` 的后缀仅作兼容性后缀，服务端仍按媒体源记录读取文件。
- `.strm` 条目的 `Path` 和 `MediaSources.Path` 均返回旁车记录中的原始媒体目标，供外部 Emby 代理执行路径映射或 302 解析；`MediaStreams` 除基础轨道字段外，还返回旁车中的分辨率、画面比例、码率、色深、帧率、Profile、像素格式、声道布局和采样率等已验证字段。
- `MediaStreams` 不返回 Matroska/MP4 中标记为 `attached_pic` 的封面附加图轨，避免客户端将封面误认为可播放视频轨。
- `GET /Items/{collectionId}/Children`：返回按当前用户媒体库权限过滤的合集成员。
- `PlaybackInfo` 的五个播放开关也兼容放在 POST URL 查询参数中；部分第三方客户端将开关放在查询参数、将 `DeviceProfile` 放在 JSON body。

`.strm` 媒体源在 PlaybackInfo 中以 `Protocol=File`、`IsRemote=false` 返回；条目的 `Path` 和 `MediaSources.Path` 保留原始目标。对 HTTP(S) 和本地路径型 `.strm`，`MediaSources[].DirectStreamUrl` 使用当前服务的标准 `/Videos/{数字ItemId}/stream[.Container]?MediaSourceId=...` 入口并附带短期 Lux 播放票据，同时携带标准 `UserId` 作为外部代理的身份关联提示；`UserId` 不承担授权。为兼容所有可能丢失独立媒体请求鉴权的第三方播放器，Lux 会仅对 URL/路径型 `.strm` 将本次标准 Emby token 作为 `api_key` 写入同一签名 URL，并将 `AddApiKeyToDirectStreamUrl` 设为 `true`；本地文件和 SMB/FTP 解析源不写入长期 token。Lux 仍要求短期票据。外部 Emby 代理从原始 `Path` 提取映射信息并执行 302 解析，客户端不会直接连接 `.strm` 中可能存在的内网 302 地址。播放器直接访问 Lux 入口时，URL 型 `.strm` 由 Lux 使用播放器 User-Agent 请求上游并有限返回 307，路径型 `.strm` 按本地文件规则处理；Lux 不代理媒体字节，PlaybackInfo 本身不访问上游。具有媒体库访问权限的客户端仍可能获得包含令牌的原始 `Path`，因此含 token 的兼容 URL 和原始目标都应避免进入公开日志。

- `GET /Sessions`：返回当前用户的活动播放会话；管理员可查看全部活动会话。每个会话按 Emby 兼容字段返回 `Client`、`DeviceName`、`DeviceId`、`DeviceType`、`ApplicationVersion` 和 `RemoteEndPoint`；会话条目的 `Overview`、`OriginalTitle`、`ProductionYear`、层级 ID、`SeasonName`、`ImageTags`、`BackdropImageTags` 和 `ProviderIds` 来自批量 catalog 查询，缺失的数值、对象和数组分别使用 `0`、`{}` 和 `[]`，文本使用空字符串。`LastActivityDate` 返回 UTC RFC3339 字符串；无法获得的用户头像标签仍为 `null`。`ActiveWithinSeconds` 兼容 1 秒至 30 天的输入范围，但不会突破 90 秒服务端失活阈值。
- `GET /embywebsocket`（以及 `/emby/embywebsocket`，大小写不敏感）：Emby 兼容的实时通道，供 Yamby 的"服务器状态"页使用。握手凭证与其它 Emby 端点相同（query `api_key` 或标准 Emby token 头），无效 token 在握手阶段返回 `401`，播放票据 token（`luxpb_…`）被拒绝；非管理员可以连接。连接后客户端发送 `{"MessageType":"SessionsStart","Data":"初始延迟毫秒,轮询间隔毫秒,…"}` 与 `ScheduledTasksInfoStart`（`ScheduledTasksInfoStart` 对非管理员静默忽略），服务端按客户端要求的间隔推送 `{"MessageType":"Sessions","Data":[…]}` 与 `{"MessageType":"ScheduledTasksInfo","Data":[…]}`；`Data` 分别与同凭证下 `GET /Sessions`、`GET /ScheduledTasks` 的响应完全一致（同样的 ACL：非管理员只看自己的会话，计划任务只有管理员可见）。`SessionsStop`/`ScheduledTasksInfoStop` 停止对应推送，`KeepAlive` 原样应答，未知消息类型与非法 JSON 被忽略且不断开。轮询间隔被钳制到 1000–60000 ms，入站帧上限 8 KiB，超时与连接上限见 `docs/LUX-DEVELOPMENT.md` 的 LUX-891 条目。
- `POST /Sessions/Playing`、`/Sessions/Playing/Progress`、`/Sessions/Playing/Stopped`：幂等记录播放事件，并将位置单调写入用户状态；事件体中的设备/客户端字段优先，缺失时从上述认证头回填。会话时长优先使用 Lux 已探测的媒体项/媒体源时长，客户端回调中的 `RunTimeTicks` 仅在服务端没有可用时长时兜底，避免实时 HLS 客户端上报当前清单长度后污染完整进度。由 `PlaybackInfo` 返回的 `lux-emby:` `PlaySessionId` 会同时刷新对应服务端 HLS 会话，`Stopped` 立即回收 FFmpeg 进程和临时目录。
- `GET /api/v1/items/{itemId}/playback`：读取当前 Web 用户的播放状态和该条目的活动会话状态。
- `POST /api/v1/items/{itemId}/progress`：写入当前 Web 用户的播放开始、进度、暂停或停止事件；与 Emby 播放事件共用 `playback_sessions` 和 `user_item_state`。
- `PUT /api/v1/items/{itemId}/favorite`：按请求体 `{ "favorite": true }` 设置当前 Web 用户的收藏状态。
- `POST|DELETE /Users/{userId}/PlayedItems/{itemId}`、`/FavoriteItems/{itemId}`：幂等设置/清除已看和收藏状态，成功返回 HTTP 200 及 Emby `UserItemDataDto`（包含 `ItemId`、`Played`、`IsFavorite`、`PlayCount` 和 `PlaybackPositionTicks）。

本地媒体流支持完整响应和单 `Range: bytes=...` 请求，返回 200、206 或 416，并包含 `Accept-Ranges`、`Content-Length`、`Content-Range`、`Content-Type`、`ETag` 和 `Last-Modified`。媒体文件通过数据库 source ID 解析，读取前执行媒体库 ACL 和根目录路径安全检查。

字幕索引来自 ffprobe 内嵌轨和媒体文件同目录的同名外挂文件，支持 srt、ass、ssa、vtt、sub、sup；外挂字幕的语言、标题、forced 和 default 标记来自文件名，媒体流 DTO 会返回 `IsExternal`、`IsDefault` 和 `IsForced`。内嵌字幕不通过本阶段的读取端点抽取。

媒体 DTO 只返回客户端所需的标题、年份、简介、时长、容器、大小、码率和轨道信息，不返回服务器内部文件路径。图片内容端点属于 LUX-035。

媒体探测对本地文件使用 ffprobe；`.strm` 源优先读取同名 `-mediainfo.json` 和 NFO 的 `<fileinfo><streamdetails>`。管理员显式创建 STRM 探测任务后，宿主才会按 URL 安全策略调用 `org.lux.strm-media-info`，成功结果写入媒体源/媒体流并可选写回兼容旁车；LUX-840 还允许符合配置条件的实际播放将当前来源排入同一类后台任务。PlaybackInfo 请求本身不访问外部地址；HTTP `.strm` 的播放入口只请求上游响应头和有限重定向，并转发播放器 User-Agent，媒体内容仍由客户端按最终地址直连。旁车内容和插件结果只接受受限字段，不写入原始 ffprobe JSON、完整 URL 或凭据。

## Web 播放会话（LUX-198）

Web 播放使用独立于 Emby 的播放会话 API。创建和状态写入接口要求当前 Web session 或用户级客户端令牌；
使用 Web session 的写请求仍需 CSRF。除创建接口返回的计划外，媒体资源使用短期 HMAC 签名 URL，因此
`<video>`、HLS.js 或 Safari 请求资源时不需要携带 Lux Cookie。
签名只绑定当前会话、资源名称和过期时间，不能被改用于其他会话、媒体源或路径。

- `POST /api/v1/playback/sessions`：创建一次播放计划。请求体为
  `{ "itemId": "...", "sourceId": "...", "maxBitrate": 4000000, "maxHeight": 1080, "capabilities": { "directPlay": true, "hls": true, "videoCopyToFmp4": true, "audioCopyToFmp4": true, "hardwareTranscode": false, "softwareTranscode": true } }`。
  服务端先检查条目/媒体库 ACL，再按 0→4 选择最低成本计划。响应包含 `sessionId`、`playSessionId`、`tier`、
  `expiresAt`、`sourceId`、`bitrate`、`resolution` 和 `plan`。`plan.type` 为 `DIRECT`、`SERVER_HLS` 或 `UNSUPPORTED`；后者带稳定的
  `reason`，且不会创建播放会话或 FFmpeg 进程。
- `maxBitrate`（可选，单位 bps，允许 100000～200000000）：用户选择的单路输出码率上限。缺省表示不限制。
  源码率（`media_sources.bitrate`，由 ffprobe 记录）不超过上限时决策与原来完全一致；超过上限时 Direct Play、
  Remux 和音频转码都会升级为可重编码的最低成本档位（优先档位 3，其次档位 4），并把该上限作为 FFmpeg 的
  `-b:v`（管理员配置的码率上限仍会再取一次较小值）。源码率未知（未探测）时不触发升级。上限无法满足时按现有
  `UNSUPPORTED` 规则返回：不可用 HLS 为 `BROWSER_CANNOT_CONSUME_HLS`，没有可用的重编码档位为
  `NO_COMPATIBLE_SERVER_PLAN`；用户策略禁止所需档位时返回 403 `PERMISSION_DENIED`。`.strm` 继续只允许 Direct
  Play，该字段被忽略。值越界返回 400 `INVALID_REQUEST`。
- `maxHeight`（可选，单位像素，允许 144～4320）：用户选择的分辨率上限，通常对应前端画质菜单里的 `360p`/`480p`/
  `720p`/`1080p`/`1440p` 等选项。源视频高度已知且高于上限时，Direct Play、Remux 和音频转码都会升级为可重编码的
  最低成本档位（优先档位 3，其次档位 4），并以 `scale=-2:min(ih\,maxHeight)` 输出；该值与管理员
  `encoding.max_output_height` 取较小者，硬件转码路径把它放在 hwupload 之前组合成一个滤镜链。源高度未知（未探测）
  或不高于上限时决策与原来完全一致，绝不因分辨率而升级。`maxBitrate` 保持兼容，可与 `maxHeight` 同时给出，
  两者取更严格者。只按分辨率限制时，服务端按目标高度推导 `-b:v`：≤360→1 Mbps、≤480→2 Mbps、≤720→4 Mbps、
  ≤1080→8 Mbps、≤1440→12 Mbps、其余→20 Mbps，再与源码率（不得高于源）、管理员码率上限和显式 `maxBitrate`
  取最小。推导码率用的是**实际输出高度**（源高度、请求高度、管理员 `max_output_height` 三者取小），与
  `resolution.targetHeight` 一致，因此管理员把输出压到 480p 时，即使请求 1080p 也按 480p 的 2 Mbps 档取。
  编码器只接受偶数高度，奇数上限会在边界处向下规整为偶数（如 `1081`→`1080`），`scale` 滤镜、
  `resolution.targetHeight` 与码率查表都用规整后的值；请求值本身仍按原样回显在 `resolution.maxHeight`。
  上限无法满足时按既有 `UNSUPPORTED` 原因返回，用户策略禁止所需档位时返回 403 `PERMISSION_DENIED`。
  `.strm` 继续只允许 Direct Play，该字段被忽略。值越界返回 400 `INVALID_REQUEST`。
- 响应中的 `bitrate` 描述实际生效的决策：`sourceBitrate`（源码率，未探测为 `null`）、`maxBitrate`（请求的上限，
  未提供为 `null`）、`targetBitrate`（服务端实际编码的视频码率，Direct/Remux/音频转码等拷贝视频的档位为
  `null`）、`limited`（输出是否受码率上限约束）。`targetBitrate` 就是 FFmpeg 实际使用的 `-b:v`：用户上限与
  管理员配置的码率上限取较小值，没有用户上限时只受管理员上限约束（此时 `maxBitrate` 为 `null` 但
  `targetBitrate` 仍有值），两者都没有时为空。前端据此显示「原画」或「已限制到 X」。同一值写入会话输出描述，
  `GET /api/v1/playback/sessions/{sessionId}/stats` 的 `output.videoBitrate` 与之一致。
- `resolution` 描述分辨率上限实际生效的决策：`sourceHeight`（源视频高度，来自已落库的 `media_streams.details_json`
  里第一条视频流的 `Height`，未探测为 `null`）、`maxHeight`（请求的上限，按客户端原样回显，未提供为 `null`）、
  `targetHeight`（实际输出高度：重编码档位取源高度、请求上限与管理员 `encoding.max_output_height` 三者已知值中的
  最小值（上限按偶数向下规整）；Direct/Remux/音频转码保持源画面，因此就是源高度；`UNSUPPORTED` 不产生画面，
  为 `null`）、`limited`（是否因本字段真正发生了
  缩放/升级；源高度未知、源不高于上限或最终为 `UNSUPPORTED` 时都是 `false`）。`stats.output` 的
  `videoWidth`/`videoHeight` 描述同一画面，按运行中会话捕获的缩放上限折算；`videoWidth` 由 `scale=-2` 的等比规则
  推导，可能与 FFmpeg 的实际取整差一步。
- `POST /api/v1/playback/bootstrap` 接受与创建会话相同的 `maxBitrate` 与 `maxHeight`，语义一致。
- `DIRECT` 计划除 `url`、`proxyUrl`、`rangeUrl`（旧字段，保留一个版本）外还带有序的 `candidates`：
  `[{ "kind": "proxy|lux|origin", "url": "..." }]`。`proxy` 是标准 Emby `/Videos/{id}/stream?MediaSourceId=...` 入口，
  带 `PlaySessionId`、`DeviceId`、`UserId`、`static=true`，以及一个播放专用短期 `api_key`（`luxpb_{条目}_{随机串}`），
  供前置的 302 软件回查 `Items/{id}`；该令牌绑定当前条目、有效期不超过会话到期时间（至多 12 小时），只能访问
  `Items/{id}`、`Users/{id}/Items/{id}`、`Videos/{id}/stream|original` 与 `Auth/Keys`，会话停止后立即作废。`lux` 是
  Lux 自己的签名入口；`origin` 是 HTTP(S) `.strm` 的目标地址，仅作最后手段。令牌无法签发（黑名单命中等）时省略 `proxy`。
- 档位 0 是原始文件 Range 直放（客户端 HEVC/MKV fallback 仍属于此档）；档位 1 是视频/音频 copy 的
  fMP4/CMAF HLS；档位 2 是视频 copy、音频转码；档位 3 是管理员配置且运行时确认可用的硬件转码；档位 4 是
  Jellyfin FFmpeg 软件转码。档位 2/3/4 的 AAC 输出统一规范到 `mono`/`stereo`/`3.0`/`4.0`/`5.0`/`5.1`
  这些标准 `channelConfiguration` 布局（更宽的源降到 5.1），避免 `5.1(side)` 等布局退化成 Chromium MSE
  会拒绝的 PCE 形式；Emby 转码路径不受影响。服务端 HLS 只为当前会话生成临时 `index.m3u8`、`init.mp4`
  和 `.m4s`，不生成永久副本。
- `GET|HEAD /api/v1/playback/sessions/{sessionId}/direct?expires=...&signature=...`：读取档位 0 的本地文件，
  支持单段 Range；HTTP `.strm` 只由此入口有限重定向到浏览器目标，不代理媒体字节。
- `GET|HEAD /api/v1/playback/sessions/{sessionId}/hls/{asset}?expires=...&signature=...`：读取签名的 HLS
  清单、初始化片段或媒体片段。清单中的 URI 会被重写为同一会话的签名资源，路径穿越和未知资产返回错误。
- `POST /api/v1/playback/sessions/{sessionId}/events`：写入 `{ "eventId": "...", "sequence": 1, "state": "PLAYING|PAUSED|STOPPED", "positionTicks": 0, "durationTicks": null }`。
  `eventId` 和 `sequence` 在会话内幂等；重复事件返回 `duplicate`，乱序事件返回 `stale`，不会倒退播放位置。
  `STOPPED` 会停止会话并回收服务端 HLS 进程和临时目录。
- `POST /api/v1/playback/sessions/{sessionId}/heartbeat`：延长活动会话 TTL，返回新的 `expiresAt`。
- `GET /api/v1/playback/sessions/{sessionId}/stats`：只读播放统计，供电播放信息面板使用。只允许会话所属用户，
  他人会话、不存在或已过期会话返回 404；`GET` 不写库、不续租、不启动 FFmpeg。响应包含 `plan`、`tier`、
  `state`、`expiresAt`、`output`（`container`、`videoCodec`、`audioCodec`、`videoBitrate`、`audioBitrate`、
  `videoWidth`、`videoHeight`）
  和 `progress`。`progress` 只在服务端 HLS 有 FFmpeg 进程时非空，字段为 `fps`、`speed`、`bitrateKbps`、
  `totalSize`、`outTimeSeconds`、`duplicatedFrames`、`droppedFrames`、`finished`、`updatedAt`（毫秒时间戳），
  数据来自 FFmpeg `-progress pipe:1`，约每 0.5 秒刷新，不代表整段媒体的最终统计。HLS 封装下 FFmpeg 通常把
  `bitrate`/`total_size` 报告为 `N/A`，因此同一对象还包含服务端实测的 `latestSegmentBitrateKbps`（最新一个
  4 秒分片的实际输出码率）、`directoryBytes`（会话已输出字节，实时测量，不复用配额缓存）和
  `averageBitrateKbps`（已输出字节 ÷ 已输出时长）。
- `DELETE /api/v1/playback/sessions/{sessionId}`：停止当前用户的会话并回收服务端资源，成功返回 204。

`.strm` 永远只允许档位 0；直连失败时返回 `UNSUPPORTED`，不进入 Remux、音频/视频转码、HLS 或媒体字节代理。
字幕首阶段继续使用现有外挂字幕端点，不在本 API 中做字幕转换、烧录、DRM 或多码率自适应 HLS。

## 媒体库 ACL（LUX-036）

普通用户默认不能查看任何媒体库；管理员通过上面的管理接口授予 `canView` 后，Lux 和 Emby 的 Views、Items、详情及图片端点统一使用同一授权结果。无权库列表返回 403，已知无权条目或图片 ID 按 404 处理以避免 ID 探测。

## Emby 连接探针（LUX-023）

以下端点同时接受根路径和 `/emby` 前缀：

- `GET /System/Info/Public`
- `GET /System/Info`
- `GET|POST /System/Ping`

响应只返回 Lux 名称、版本、持久 ServerId 和必要能力字段，不返回配置目录、数据库路径或其他内部路径。LUX-023 的自动化测试是本地协议 shape 测试；VidHub、SenPlayer 和 Infuse 的真实连接证据要到 LUX-025 记录。
