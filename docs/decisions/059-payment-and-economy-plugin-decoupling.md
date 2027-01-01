# ADR-059：支付与积分体系彻底剥离与外置插件化架构

- 状态：已采纳 / Accepted（Phase 1 实施中）
- 日期：2026-12-31
- 关联文档：ADR-055（插件平台 v2）、ADR-056（Lux/Hexgate 后端融合）、ADR-057（插件 STRM 与 UDS 工作台原语）、ADR-058（Emby 虚拟未入库目录与求片闭环）

---

## 背景

随着 ADR-056 将原 Hexgate 后端进程内融合进 Lux，原本内嵌的**支付与积分体系**（商品套餐、现金订单、XorPay / EPay 支付通道、支付异步回调、自动对账、积分钱包/签到/卡密/口令红包/商城兑换、邀请返利、到期宽限期与自动封禁、用户自助充值与付费门户）也一并随默认发行版预装进了主程序与控制台。

将支付与积分体系直接预装在 Lux 核心宿主中存在显著风险：

1. **合规与资金/通道风控风险极高**：收款通道对接、订单状态机、回调验签、对账补单与商业化会员计费高度敏感，不应作为默认媒体服务器核心能力随主程序强制分发。
2. **默认形态污染**：对于纯自用或家庭/小圈子部署的管理员，安装 Lux 后管理控制台、设置中心、用户详情页、公开 `/pay` 路由及 OpenAPI/MCP 清单中仍会直接暴露支付与积分入口，增加攻击面与运维心智负担。
3. **演进耦合过深**：支付与积分的业务表、配置密钥、定时调度、通知事件、日志分类与核心用户/求片逻辑交织，难以独立升级、停用或彻底移除。

与此同时，Lux 已在 ADR-055 与 ADR-057 中建成了 **`apiVersion: 3` (`lux-uds.v1`)** 受监督独立进程插件底座：支持 `0700` Unix Domain Socket HTTP/1.1 通信（`--socket`）、插件独立持久化状态目录（`--state-dir` / `LUX_PLUGIN_STATE_DIR`）、反向受控 Host Callback RPC（`--host-socket`）、显式权限审批以及 UDS 管理工作台同源代理（`ui.panel`）。这为将整个支付与积分体系彻底剥离为**完全可选、按需安装的外置插件**奠定了坚实基础。

---

## 目标、非目标与架构红线

### 目标

1. **默认零存在（Zero Footprint Before Install）**：
   - 未安装支付插件时，Lux 主程序二进制、数据库运行态表结构、管理控制台导航、用户详情页、个人中心、公开路由（`/pay*`）、配置文件 Schema 以及 OpenAPI / MCP 目录中**完全不存在**支付与积分相关功能、代码和入口。
2. **安装即动态浮现（Dynamic UI & Capability Emergence）**：
   - 管理员主动安装、授权并启用外置支付插件后，管理控制台侧边栏、用户详情扩展区、普通用户入口及受控公开支付页自动动态出现；停用或卸载后入口立即消失、零残留。
3. **宿主保持业务中立（Domain-Neutral Host Primitives）**：
   - Lux 宿主仅新增**通用插件平台原语**（动态 UI 挂载点、受控公网 Webhook 网关、受控账号生命周期 Host API、通用通知/计费扩展钩子），不向宿主写死任何支付通道、积分货币、套餐或账单概念。
4. **保留核心非商业能力**：
   - 账号基础生命周期（`expires_at` 到期时间、封禁状态、管理员手动延期/封禁、302 播放过期提示视频）、管理员邀请码注册、以及 ADR-058 的虚拟未入库目录与免费配额求片闭环，在未安装支付插件时仍完整可用。
5. **严格遵循 Lux 安全边界**：
   - 第三方支付通道密钥、商户配置与签名密钥仅存于插件独立配置（`LUX_PLUGIN_CONFIG_PATH` / `--state-dir`），绝不进入核心配置、日志或普通 API 响应。
   - 插件绝不直接连接 Lux SQLite/PostgreSQL 或 `hexgate.db`；绝不向插件透传宿主管理员 Cookie、Bearer Token、API Key 或其他插件凭据。

### 非目标

- 不在 Lux 主 SPA 中允许插件注入任意未沙箱化的第三方 JS 代码（插件界面统一通过宿主受控 UDS 代理 + 同源 `iframe` 或声明式元数据承载）。
- 不允许插件直接监听宿主机额外公网 TCP 端口绕过 Lux 反向代理与限流护栏。
- 不改变既有已验证的 Emby 客户端兼容契约（ADR-003）与 `.strm` Tier-0 Direct-only 红线（ADR-004）。

---

## 架构方案选型

| 维度 | 方案 A：独立进程 `apiVersion: 3` 外置插件（**采纳**） | 方案 B：Cargo Feature Flag 编译期隔离（**仅作可选过渡**） |
|---|---|---|
| 默认二进制是否含支付代码 | 否，代码移至独立插件仓库 | 否（默认 feature 关闭时） |
| 支持「运行时安装后自动出现」 | **支持**（标准插件安装/启停/卸载闭环） | 不支持（需重新编译/更换发行版二进制） |
| 数据库隔离 | **强隔离**（插件在 `--state-dir` 自管独立 SQLite，零污染主库） | 弱隔离（仍共享主库 Schema，易产生迁移分支） |
| 凭据与故障隔离 | 独立进程 + 独立配置目录，崩溃不影响媒体播放 | 进程内耦合 |
| 前期工程投入 | 中高（需补齐 4 项通用宿主原语 + 插件仓迁出） | 低（仅适合紧急发版止血） |

**决策**：正式架构采用**方案 A（独立 `apiVersion: 3` UDS 外置插件）**。若发版节奏要求在插件化完成前立即消除默认风险，可先临时使用方案 B 的编译期开关止血，但不将 Feature Flag 视为终态架构。

---

## 核心架构决策：新增 4 项通用宿主插件原语

基于 ADR-057 已有的 `lux-uds.v1` 与 `ui.panel`，宿主需补齐以下 4 项与具体业务无关的通用扩展能力：

### 原语 1：多挂载点动态 UI 与导航注册（扩展 `ui.panel`）

ADR-057 当前的 `ui.panel` 仅支持在插件管理卡片点击弹窗工作台。为满足「安装前控制台不存在，安装后导航/门户/用户详情自动出现」，扩展 `manifest.json` 中的 `uiPanel` 声明为通用挂载点列表 `uiMounts`（向后兼容既有单 `uiPanel`）：

```json
{
  "capabilities": ["ui.panel"],
  "uiMounts": [
    {
      "id": "console",
      "placement": "admin_nav",
      "label": "支付与积分",
      "icon": "credit-card",
      "entryPath": "/admin",
      "order": 60
    },
    {
      "id": "user-detail",
      "placement": "admin_user_detail_section",
      "label": "会员与积分",
      "entryPath": "/admin/user?userId={userId}"
    },
    {
      "id": "member-portal",
      "placement": "user_portal_nav",
      "label": "会员中心",
      "icon": "sparkles",
      "entryPath": "/portal"
    },
    {
      "id": "public-checkout",
      "placement": "public_page",
      "publicSlug": "pay",
      "entryPath": "/public/pay"
    }
  ]
}
```

1. **三类安全代理域（严格分权隔离）**：
   - **管理员域**（已有）：`ANY /api/v1/admin/plugins/{plugin_id}/ui/{*path}` — 校验 `AdminUser` / `AdminCsrfUser`，注入 `X-Lux-Actor-Id`、`X-Lux-Actor-Role: admin`。
   - **普通登录用户域**（新增）：`ANY /api/v1/user/plugins/{plugin_id}/ui/{*path}` — 校验登录态 `AuthenticatedUser` / `UserCsrf`，**仅**注入当前用户的最小身份头（`X-Lux-Actor-Id`、`X-Lux-Actor-Username`、`X-Lux-Actor-Role: user`），严禁暴露管理员权限或他人信息；仅允许访问 manifest 声明 `user_portal_nav` 允许的路径前缀。
   - **受控公开页域**（新增）：`GET/POST /api/v1/public/plugins/{plugin_id}/ui/{*path}` — 无需宿主登录态（如公开下单页、公开收银台），仅对显式声明 `public_page` 且经管理员在启用插件时**勾选确认开启公开访问**的插件放行；强制 IP 限流与严格 CSP，不注入任何宿主用户上下文。
2. **前端动态路由与菜单发现**：
   - 宿主暴露只读聚合接口：
     - `GET /api/v1/admin/plugins/ui-mounts`（管理端侧边栏 `AdminLayout` + 用户详情页 `AdminUserDetailPage` 使用）
     - `GET /api/v1/user/plugins/ui-mounts`（普通用户 `LuxShell` / `AccountPage` 使用）
     - `GET /api/v1/public/plugins/ui-mounts`（公开页外壳 `/p/{plugin_id}/{slug}/*` 使用）
   - 前端渲染通用 `PluginUiFrame` 容器（同源 `iframe` + `X-Frame-Options: SAMEORIGIN` + `frame-ancestors 'self'` + 无 `Set-Cookie` 透传），按挂载点动态注入侧边栏菜单与通用路由 `/admin/p/:pluginId/:mountId`、`/portal/p/:pluginId/:mountId`、`/p/:pluginId/:slug/*`。
   - 未安装或停用插件时，上述清单为空，界面与路由完全不可见。
3. **插件 UI 套件 v1（2027-01-01 补充，Owner 已选定「宿主提供公共样式与主题参数」方案）**：
   - 宿主新增通用、与业务无关的公开静态资源：`GET /api/v1/public/plugins/ui-kit/v1.css`（原样嵌入 `web/src/styles/01-tokens.css` 令牌 + `assets/plugin-ui-kit/lux-ui-kit.css` 的 `lux-kit-*` 组件层）和 `GET /api/v1/public/plugins/ui-kit/v1.js`（主题桥）。两者都在编译期嵌入，不含用户数据，不要求登录。
   - 主题参数：插件页通过同源父页面的 `data-lux-theme` / `data-lux-accent`（实时监听）或 `?luxTheme=&luxAccent=` 获取深色/浅色与强调色。宿主不向插件注入 JS，也不在主 SPA 中执行插件代码，是否采用由插件页自行引用决定。
   - `PluginUiFrame` 对写入 `<html data-lux-autosize="true">` 的同源套件页按文档高度撑开 iframe，并去掉边框，使插件页在控制台中直接、无缝地呈现；其余页面维持固定高度 iframe。安全头（`SAMEORIGIN`、`frame-ancestors 'self'`、`nosniff`）不变。
   - 开发约定见 `docs/PLUGIN-DEVELOPER-GUIDE.md` §7.4.1。

### 原语 2：受控公网 Webhook / 回调网关（`http.public_webhook`）

支付渠道（如 XorPay、EPay）需要向服务端发送异步支付通知，必须在不暴露内网服务或开放裸端口的前提下完成安全接入：

1. **Manifest 声明与权限审批**：
   - 新增能力常量 `HTTP_PUBLIC_WEBHOOK_CAPABILITY = "http.public_webhook"`（仅限 `apiVersion >= 3` 且 `uds_http` 运行时）。
   - Manifest 需显式声明 `publicWebhooks: [{ id, pathPrefix, methods: ["POST", "GET"] }]`，管理员在启用插件时须显式授权公网回调入口。
2. **宿主网关路由**：
   - `ANY /api/v1/public/plugins/{plugin_id}/webhook/{*path}`
   - 插件 UDS 上游固定挂载于 `/webhook/{*path}`（与 `/v1/rpc/*`、`/ui/*` 严格物理路径隔离）。
3. **宿主侧硬护栏**：
   - 按 `access-IP` 解析器（严格遵守 `AGENTS.md` 受信任代理链规则）施加独立 IP 令牌桶限流；
   - 请求体严格上限（默认 256 KiB）与超时控制（默认 10s）；
   - 完整透传原始请求体字节流、查询串及常见签名头（供插件本地做 HMAC/MD5/RSA 验签），**剥离**所有宿主内部认证头与 `Cookie`；
   - 日志脱敏：宿主访问日志仅记录 `plugin_id`、路径模板与状态码，**绝不记录完整查询串或请求体**（遵守 `AGENTS.md` 安全红线）。

### 原语 3：受控账号生命周期与基础设施 Host API

插件拥有自己的独立 SQLite 数据库（存于 `--state-dir/payment.db`），不触碰宿主库；所有对 Lux 用户的读/写以及发送系统告警都通过受权限审批的 Host Callback RPC 完成：

| Host API 权限 | Host RPC 方法 | 能力说明与安全约束 |
|---|---|---|
| `users.read` | `host.users.get` / `host.users.list` / `host.users.resolveByUsername` | 查询用户脱敏资料（ID、用户名、角色、状态、`expiresAt`、用户组 ID、封禁状态），**绝不返回密码哈希、Token、邮箱明文（除非额外授权）或密钥**。 |
| `users.lifecycle` | `host.users.create` / `host.users.setExpiration` / `host.users.setBanState` / `host.users.setGroup` | 供插件在「付款开号」「续费延期」「到期宽限期结束自动封禁」「套餐升级切换用户组」时调用；**严禁修改管理员账号（`role == admin`）状态或提权**，每次写操作均自动写入宿主审计日志。 |
| `notifications.send` | `host.notifications.send` | 允许插件复用 Lux 统一通知渠道（企业微信/Telegram/Webhook）发送结构化管理告警（如对账异常、宽限期预警），强制带 `pluginId` 命名空间与频控限制。 |
| `runtime.public_url` | `host.runtime.getPublicBaseUrl` | 只读获取管理员在系统设置中配置的站点公网基址，供插件拼接支付回调地址与外链，无需读取完整系统配置。 |

### 原语 4：可插拔配额/计费扩展钩子（服务求片等核心业务）

ADR-058 的「Emby 虚拟未入库目录与点收藏求片」属于核心媒体能力，但其中包含可选的「按积分扣减与拒审/撤回退还」。为实现完全解耦：

1. 新增可选能力 `quota.charge_hook`（提供插件 RPC `quota.reserve` / `quota.commit` / `quota.refund` / `quota.balance`）。
2. 核心 `media_requests` 服务仅维护免费的基础次数限额（待审上限、日限、周限）与通用的 `charge_receipt_id: Option<String>`（外部扣费凭证号）：
   - **未安装计费插件时**：核心跳过扣费钩子，完全按免费次数配额运行，管理界面不展示任何积分成本字段。
   - **安装并启用支持 `quota.charge_hook` 的插件后**：创建求片时携带幂等键调用 `quota.reserve`，审批/入库时 `quota.commit`，管理员拒绝或用户撤回时凭 `charge_receipt_id` 调用 `quota.refund`。

---

## 全仓解耦边界与清理清单

经全仓逐模块审计，以下为 Phase 3 从 Lux 主仓库剥离/改造的精确清单：

### 1. 后端支付与积分核心服务、路由、调度与 MCP

| 范围 | 文件路径 | 处置动作 |
|---|---|---|
| 积分与支付服务实现 | `crates/hexgate-services/src/economy.rs`<br>`crates/hexgate-services/src/payment.rs` | **整文件迁出**至外置支付插件仓库，主库删除 |
| 服务聚合装配 | `crates/hexgate-services/src/lib.rs` (L5, L14, L27–33, L96–101, L125–149) | 移除 `economy` / `payment` 模块导出与 `HexgateServices` 字段 |
| HTTP 路由 | `crates/hexgate-server/src/routes/economy_pay.rs`<br>`crates/hexgate-server/src/routes/mod.rs` (L14, L592) | 迁出并删除 `.merge(economy_pay::routes())` |
| 状态与后台循环 | `crates/hexgate-server/src/state.rs` (L695–696, L3527, L3640, L3687–3688)<br>`crates/hexgate-server/src/scheduler.rs` (L1026, L1133, L15312–15397) | 删除 `grace_worker`、`payment_reconciler`、`wire_host_users` 装配及 `run_economy_and_payment_loop`（由插件进程自行调度） |
| OpenAPI 与 MCP 清单 | `crates/hexgate-server/src/routes/hexpool_pt_mcp.rs` (L12151–12261, L12920–12921) | 删除全部 `tag: "economy"` / `tag: "payment"` 接口注册与标签说明 |

### 2. 数据库 Schema 与数据表归属

- **10 张支付/积分专属表（迁入插件独立 SQLite，主库清理）**：
  - `wallet_transactions`、`daily_checkins`、`redeem_codes`、`emby_invite_rebates`、`membership_plans`、`payment_orders`、`payment_order_events`、`points_shop_items`、`points_redemptions`、`promo_coupons`、`promo_coupon_claims`（位于 `crates/hexgate-db/src/schema.rs` 及 `repos.rs` / `models.rs`）。
- **混合共享表的精确拆解**：
  - `emby_user_accounts`：**保留** `id` / `username` / `expires_at` / `group_id` / `status` 等核心账号生命周期字段；**迁出** `granules`、`membership_tier`、`grace_period_started_at`、`invited_by_user_id`（其中邀请归因若需插件返利，由插件通过邀请/开号流程在插件自有库维护，或仅保留中性 `invited_by` 只读元数据）。
  - `emby_invite_codes`：**保留**核心管理员邀请码功能（用于受邀注册/开号）；**移除** `granules_bonus` 与 `inviter_rebate_granules` 商业字段。
  - `media_requests` 与 `media_request_group_policies`：**保留**核心求片与免费配额字段；将 `cost_granules` / `granules_cost` 替换为通用可选 `charge_receipt_id`（详见原语 4）。
  - `emby_user_ban_states`：**完全保留**在主库（核心封禁/限流与 302 拦截依赖它）。

### 3. 用户管理、账号中心与邀请系统

| 模块 | 文件路径 | 处置动作 |
|---|---|---|
| 管理端用户列表 | `web/src/features/admin/AdminUsersPage.tsx`<br>`web/src/features/admin/users/hex-membership.ts`<br>`web/src/features/admin/users/UserRowAndMenu.tsx` | 移除积分余额/会员档位列及对 `/api/emby/users/{id}/granules` 的直接调用；保留核心到期时间、状态与封禁操作 |
| 管理端用户详情 | `web/src/features/admin/user-management/detail/AdminUserDetailPage.tsx`<br>`web/src/features/admin/user-management/detail/MembershipPointsSection.tsx` | 删除硬编码 `MembershipPointsSection.tsx`，改为在详情页提供通用 `admin_user_detail_section` 插件挂载槽位 |
| 普通用户壳与账号页 | `web/src/components/layout/LuxShell.tsx`<br>`web/src/features/account/AccountPage.tsx` | 移除静态「会员中心 / `/portal`」链接与积分卡片，改为读取 `user_portal_nav` 动态渲染 |
| 后端 Emby 用户路由 | `crates/hexgate-server/src/routes/emby_segments.rs` (L5845–5945, L7310–7370, L7555–7600)<br>`crates/hexgate-services/src/embymonitor.rs` | 移除积分调整路由、钱包明细、会员档位拼装与邀请返利逻辑；保留核心账号创建、到期与封禁管理 |

### 4. 求片与虚拟未入库目录（ADR-058）

- **保留在核心**：`src/application/virtual_catalog/mod.rs`、`crates/hexgate-server/src/routes/media_requests.rs`、`crates/hexgate-db/src/repos_media_requests.rs`、`web/src/features/admin/user-management/detail/MediaRequestPolicySection.tsx`（去积分字段）以及所有 Emby 虚拟搜索/收藏求片闭环。
- **「我的求片」用户前端落点**：原 `hex-web/src/pages/MyMediaRequestsSection.tsx` 寄生在付费门户 `MyPortal.tsx` 内；剥离 `MyPortal.tsx` 后，将「我的求片」迁移并入 Lux 原生账号中心（`web/src/features/account/AccountPage.tsx` 的独立 Tab 或 `/requests` 页面），确保无支付插件时用户也能正常查看/撤回自己的求片记录。

### 5. 配置项、通知、日志与 302 过期提示

| 模块 | 文件路径 | 处置动作 |
|---|---|---|
| 配置与密钥 | `crates/hexgate-core/src/config.rs` (L73, L2606–2675, L3121–3128, L3495–3575, L3662–3664, L3816–3817, L4053–4054)<br>`crates/hexgate-server/src/routes/auth_sys.rs` (L885, L2576–2586, L2686–2693, L6933–7202)<br>`crates/hexgate-server/src/state.rs` (L6506–6540) | 删除 `PaymentConfig`、`system.payment_secret` 及脱敏/防覆盖守卫；反序列化对旧配置文件未知字段保持宽容忽略（配合迁移工具平滑升级） |
| 通知与日志 | `crates/hexgate-server/src/state.rs` (L835, L853, L1074–1075, L3293–3450)<br>`crates/hexgate-services/src/notification.rs` (L1901–1983)<br>`src/application/hexgate_bridges/notifications.rs` (L34) | 删除 `GraceWorker` / `PaymentReconciler` Hook、`payment_anomaly` / `economy` 映射与日志分类硬编码；改由原语 3 的 `host.notifications.send` 承载 |
| 302 过期提示 | `crates/hexgate-server/src/redirect302.rs` (L322–344, L1731–1800)<br>`crates/hexgate-server/src/emby_proxy.rs` (L2282–2312 等)<br>`src/api/hexgate_mount.rs` (L26, L205, L314)<br>`crates/hexgate-server/assets/expired_notice.mp4` | **运行时零耦合，全部保留**；仅改写 `emby_proxy.rs` 单元测试夹具（不再经由 `services.economy` 造数据），并**核查替换 `expired_notice.mp4` 视频文案**为中性提示（避免出现「续费/购买会员」字样） |

### 6. Lux Web 与旧 `hex-web` 壳残留

- **Lux Web (`web/`)**：
  - 删除 `web/src/features/hex/AdminPaymentsPage.tsx`、`PortalPage.tsx`、`PublicHexPages.tsx` 中的 `PublicPayPage`（保留 `PublicInvitePage`）；
  - 删除 `web/src/app/App.tsx` (L80–97, L262, L280) 中的 `/pay*`、`/portal`、`/admin/payments` 静态路由；
  - 删除 `web/src/features/admin/admin-nav-items.ts` (L24) 与 `admin-navigation.ts` (L11, L26) 的静态「支付」导航项；
  - 修正 `web/src/features/admin/AdminSettingsPage.tsx` (L386) 站点公网基址提示语，移除「支付回调」字样。
- **旧 `hex-web/` 独立外壳**：
  - 迁出/删除 `PaymentAdmin.tsx`、`payment-admin/`、`Pay.tsx`、`MyPortal.tsx`、`PayQRCode.tsx`、`lib/economy.ts`、`lib/payment.ts`、`economyData.ts`、`paymentData.ts`；
  - 清理 `hex-web/src/App.tsx`、`Layout.tsx` (L42, L51)、`CommandPalette.tsx` (L72, L107–121) 与 `SettingsCenter.tsx` (L100–104) 中的支付/积分入口。

### 防误删清单（经核查与支付插件完全无关）

以下三处同名/相近标识符属于其他独立领域，实施剥离时**严禁误删**：

1. `hex-web/src/components/QRCodeModal.tsx` 中的 `alipaymini`：属于 **115 网盘扫码登录**渠道，非支付接口。
2. `src/application/hexgate_bridges/deletion.rs` 与 `RetentionSettings.tsx` 中的 `grace window` / `userDeletionGraceDays`：属于**文件与用户删除保留宽限期**，非会员到期宽限期。
3. `PTKeepaliveTab.tsx`、`MediaResourceSearchDrawer.tsx` 等处的「积分 / points」：属于 **PT 站点保号积分**，与本系统经济体无关。

---

## 存量老数据与老配置平滑迁移策略

对于已在线上使用旧版内嵌支付与积分系统的实例，必须保证升级到剥离版 Lux 时**既不因配置变更启动失败，也不丢失历史订单与积分余额**：

1. **配置宽容升级（Zero-Break Startup）**：
   - `Config` 反序列化对历史上遗留在配置文件中的 `payment` 与 `system.payment_secret` 键不报错（不开启 `deny_unknown_fields`），同时在启动日志中打印一次性迁移提示（绝不打印任何密钥值）。
2. **两阶段数据库过渡**：
   - **Stage A（冻结并导出）**：外置插件提供一次性离线/CLI 导入工具（例如 `lux-plugin-payment import-legacy --hexgate-db <path> --legacy-config <path> --state-dir <dir>`），以只读方式将旧 `hexgate.db` 中的 10 张支付/积分表及 `emby_user_accounts` 积分余额/宽限期数据无损导入插件自管的 `--state-dir/payment.db`，并将旧 `payment` 配置迁入插件受保护配置目录。
   - **Stage B（主库清理）**：对于**全新安装**的数据库，主库自始至终不再创建任何支付/积分表与列；对于**升级实例**，旧表在主库中不再被读写（休眠），待管理员确认插件迁移校验通过后，可通过显式清理命令或后续大版本迁移安全 `DROP`。

---

## 分阶段实施路线与验收门禁

### Phase 1：Lux 宿主通用插件原语（本仓库）

1. 扩展 `crates/lux-plugin-protocol`：
   - 新增 `uiMounts`、`HTTP_PUBLIC_WEBHOOK_CAPABILITY`、`QUOTA_CHARGE_HOOK_CAPABILITY`、`users.read` / `users.lifecycle` / `notifications.send` / `runtime.public_url` 权限与 RPC DTO；补充 JSON Schema 与完整单测。
2. 扩展 `crates/lux-plugin-supervisor` 与宿主运行时：
   - 支持用户域 `/api/v1/user/plugins/{id}/ui/*`、公开域 `/api/v1/public/plugins/{id}/ui/*` 及公网回调网关 `/api/v1/public/plugins/{id}/webhook/*`（含 IP 限流、请求体上限、签名头透传与脱敏日志）；
   - 实现 4 组受控 Host Callback RPC 与审计日志记录。
3. 扩展 Lux Web (`web/`) 通用动态承载骨架：
   - `AdminLayout`、`AdminUserDetailPage`、`LuxShell` 接入动态 `ui-mounts` 查询；新增通用 `PluginUiFrame` 与动态路由。
4. 门禁：通过协议单测、集成测试、API 类型生成校验（`scripts/check-api-types.sh`）与前端构建。

### Phase 2：外置支付与积分插件实现（独立插件仓库 `Lux-plugins`）

1. 将剥离出的 `economy.rs`、`payment.rs`、`economy_pay.rs`、对账/宽限期调度、独立 SQLite 仓储及前端管理台/收银台/会员中心打包为标准 `apiVersion: 3` UDS 插件（如 `org.lux.payment-economy`）。
2. 所有用户状态变更与告警通知全部改走 Phase 1 的 Host Callback RPC；所有通道密钥落盘在插件独立配置目录。
3. 实现 `import-legacy` 存量数据与配置迁移工具。

### Phase 3：Lux 主仓库彻底剥离与回归验证（本仓库）

1. 按上述全仓清单移除所有内嵌支付/积分后端代码、路由、调度循环、配置字段、OpenAPI/MCP 条目、前端静态页与文案；将「我的求片」迁入原生账号中心；核查替换 `expired_notice.mp4` 中性文案。
2. 端到端四态验证：
   - **未安装态**：空库启动零支付表、控制台无支付入口、`/pay*` 与旧支付 API 返回 `404`、OpenAPI/MCP 无支付声明、免费求片与账号过期 302 提示正常工作。
   - **安装启用态**：安装并授权插件后，控制台侧边栏、用户详情扩展区、会员中心与公开收银台自动出现，完整跑通下单 → Webhook 回调验签 → 自动延期/开通 → 对账告警 → 求片扣费与退款闭环。
   - **停用/卸载态**：入口与路由立即消失、宿主日志零报错、不残留支付配置与路由。
3. 运行全量质量门禁 `./scripts/check-all.sh` 与架构边界/双库迁移检查。

---

## 已拍板决策记录（Owner Sign-off — 2026-12-31 已采纳）

项目所有者已按推荐方案确认以下 4 项决策，作为 Phase 1–3 实施契约：

1. **「我的求片」页面归属**：并入 Lux 原生账号中心（`AccountPage` 独立标签页），保证未安装支付插件时用户求片体验完整。
2. **求片积分扣费处理**：保留并实现**原语 4 可插拔计费钩子（`quota.charge_hook`）**；未安装插件时纯免费次数配额运行，安装启用插件后无缝恢复求片扣积分与拒审/撤回自动退款。
3. **实施节奏**：直接按 **Phase 1 → Phase 2 → Phase 3** 一步到位实施 `apiVersion: 3` 外置 UDS 插件，不额外引入临时 Feature Flag 过渡分支。
4. **旧 `hex-web` 独立前端处置**：在 Phase 3 同步清理 `hex-web` 中的支付与积分相关页面及入口。
