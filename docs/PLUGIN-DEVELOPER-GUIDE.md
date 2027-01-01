# Lux 服务端插件开发文档（Plugin Platform v2 / v3）

本文档面向第三方与内部插件开发者，基于 Lux 当前实时源码（`crates/lux-plugin-protocol`、`crates/lux-plugin-supervisor`、`crates/lux-plugin-cli`、`src/application/plugin_runtime.rs`、`src/application/plugins/` 以及 ADR-055 / ADR-057 / ADR-059）编写，说明如何从零构建、调试、测试并发布一个现代 Lux 服务端插件。

> **权威契约说明**：
> - 协议结构体、常量与校验规则以单一事实源 [`crates/lux-plugin-protocol/src/lib.rs`](../crates/lux-plugin-protocol/src/lib.rs) 为准；
> - JSON Schema 可通过 `lux-plugin schema` 实时导出；
> - v1 字段级兼容细节见 [`docs/PLUGIN-SDK.md`](PLUGIN-SDK.md)，插件商店发布流程见 [`docs/PLUGIN-STORE-PUBLISHING.md`](PLUGIN-STORE-PUBLISHING.md)。

---

## 1. 核心架构与三代协议版本

Lux 插件始终是**受监督的独立进程（Process Isolation）**，绝不作为动态库加载进主进程，也绝不能直接连接 Lux 的 SQLite / PostgreSQL 数据库、直接读写媒体根目录或读取其他插件的凭据。

当前宿主统一支持三个 `apiVersion`，按需选型：

| `apiVersion` | 传输协议（`runtime.transport`） | 典型场景 | 核心能力 |
|---|---|---|---|
| **`1`**（兼容保留） | `stdio-jsonrpc`（每行一条 JSON） | 轻量无状态领域插件（旧版刮削器、简单通知、IP 归属地等） | 单向 Host → Plugin RPC，单帧上限 4 MiB；不强制 `plugin.hello` 握手 |
| **`2`**（通用原语） | `stdio-jsonrpc`（全双工多路复用） | 观影同步、字幕源、自动化任务、通用 `type: "general"` 插件 | `plugin.hello`/`health`/`shutdown`/`config_changed` 生命周期、`events.subscribe`、`tasks.run`、双向 Host RPC、专属 `LUX_PLUGIN_STATE_DIR` |
| **`3`**（推荐·完整平台） | **`uds-http`**（`lux.uds.v1`，Unix Domain Socket HTTP/1.1） | 带管理/用户/公开界面的富交互插件、支付/求片/云盘虚空 STRM、公网 Webhook 回调、大响应载荷 | HTTP/1.1 over `0700` UDS、单响应上限 **32 MiB**、独立 `--host-socket` 反向 Host RPC、**多挂载点沙箱 UI 代理（`ui.panel`）**、**受控公网 Webhook 网关（`http.public_webhook`）**、独立 `--state-dir` 状态目录 |

### 两层扩展模型

1. **第一层：领域能力插槽（Capability-First Dispatch）**  
   宿主完全按 `capabilities` 发现并调度插件，已清除运行时对 `org.lux.*` 官方 ID 的硬编码。任何第三方只要实现对应能力，安装启用后即可与官方插件平权被调度。
2. **第二层：通用扩展原语（零改宿主创造新能力）**  
   不绑定传统领域插槽的插件可声明 `type: "general"`，自由组合「事件钩子 + 通用定时任务 + 双向 Host API + 独立状态目录 + 沙箱 UI + 公网 Webhook」。

---

## 2. 开发者工具链（`lux-plugin-cli`）

Lux 工作区自带官方插件开发 CLI（`crates/lux-plugin-cli`），覆盖脚手架、离线校验、JSON Schema 导出、Mock 宿主调测与一致性测试：

```bash
# 在 Lux 仓库根目录构建或直接运行 CLI（也可在 CI 中编译成独立二进制）
source scripts/lux-env.sh
cargo run --locked -p lux-plugin-cli -- --help
```

### 常用子命令

| 命令 | 用途 | 示例 |
|---|---|---|
| `init` | 生成可运行插件骨架（支持 `rust` / `python` / `go` 与 `general` / `danmaku` / `metadata` / `subtitle` 模板） | `lux-plugin init --lang python --template general --id org.example.sync --name "观影同步" --out-dir ./org.example.sync` |
| `validate` | 使用与 Lux 服务端完全一致的规则离线校验目录、`manifest.json` 或 `.zip` 包（含大小、文件数、SHA-256、能力约束） | `lux-plugin validate ./org.example.sync --json` |
| `schema` | 导出 `manifest` 与 `rpc` 的 JSON Schema（v1 / v2）供 IDE 补全与类型生成 | `lux-plugin schema --out-dir ./schemas` |
| `dev` | 启动内置 Mock 宿主（含内存 KV、模拟媒体库、实时打印 `stderr`），单次调用指定 RPC | `lux-plugin dev ./org.example.sync --method plugin.health --params '{}' --config ./dev-config.json` |
| `conformance` | 运行标准一致性套件（生命周期、畸形 JSON、未知方法、stdout 洁净度、错误码规范、超时与优雅退出） | `lux-plugin conformance ./org.example.sync --timeout-ms 5000` |

---

## 3. 快速开始

### 3.1 最小 `apiVersion: 2` 通用插件（Python `stdio-jsonrpc`）

适合事件订阅、定时任务、字幕/弹幕/通知等纯后端插件，零第三方依赖：

```text
org.example.watch-sync/
├── manifest.json
└── binaries/
    ├── linux-x86_64/plugin.py
    └── linux-aarch64/plugin.py
```

`manifest.json`：

```json
{
  "formatVersion": 2,
  "id": "org.example.watch-sync",
  "name": "观影进度同步示例",
  "description": "监听播放停止事件并将游标持久化到宿主隔离 KV",
  "version": "1.0.0",
  "apiVersion": 2,
  "runtime": {
    "kind": "process",
    "entrypoint": "binaries/${platform}-${arch}/plugin.py",
    "transport": "stdio-jsonrpc"
  },
  "type": "general",
  "category": "AUTOMATION",
  "capabilities": ["events.subscribe"],
  "subscribedEvents": ["PLAYBACK_STOPPED"],
  "permissions": {
    "network": [],
    "filesystem": [],
    "hostApi": ["kv.self", "catalog.read"]
  },
  "files": []
}
```

`binaries/linux-x86_64/plugin.py`（记得 `chmod +x`）：

```python
#!/usr/bin/env python3
"""Lux apiVersion 2 插件示例：每行一条 JSON，日志只写 stderr。"""
import json
import sys


def handle(method: str, params: dict) -> dict:
    if method == "plugin.hello":
        return {
            "protocolVersion": 2,
            "maxInflight": 8,
            "supportsConfigReload": True,
            "supportsBidirectionalRpc": False,
        }
    if method == "plugin.health":
        return {"status": "OK", "summary": "ready"}
    if method == "plugin.config_changed":
        return {"reloaded": True}
    if method == "plugin.shutdown":
        return {"ok": True}
    if method == "event.dispatch":
        event_type = params.get("eventType")
        print(f"[watch-sync] received event: {event_type}", file=sys.stderr, flush=True)
        return {"handled": True}
    raise ValueError("PLUGIN_INVALID_REQUEST")


def main() -> None:
    for raw in sys.stdin:
        line = raw.strip()
        if not line:
            continue
        req_id = None
        should_exit = False
        try:
            req = json.loads(line)
            req_id = req.get("id")
            method = req.get("method", "")
            params = req.get("params") or {}
            result = handle(method, params)
            resp = {"id": req_id, "result": result}
            should_exit = method == "plugin.shutdown"
        except ValueError as err:
            code = str(err) if str(err).startswith("PLUGIN_") else "PLUGIN_INVALID_REQUEST"
            resp = {"id": req_id, "error": {"code": code, "message": "invalid request"}}
        except Exception as err:
            print(f"[watch-sync] internal error: {err}", file=sys.stderr, flush=True)
            resp = {"id": req_id, "error": {"code": "PLUGIN_INTERNAL_ERROR", "message": "internal error"}}
        sys.stdout.write(json.dumps(resp, ensure_ascii=False) + "\n")
        sys.stdout.flush()
        if should_exit:
            break


if __name__ == "__main__":
    main()
```

### 3.2 最小 `apiVersion: 3` 插件（`uds-http` / `lux.uds.v1`）

适合需要**管理工作台 / 用户页 / 公开页（`ui.panel`）**、**公网 Webhook 回调（`http.public_webhook`）**、**插件 STRM（`lux-plugin://`）** 或 **大响应体（最高 32 MiB）** 的现代插件。

`manifest.json` 关键配置：

```json
{
  "formatVersion": 2,
  "id": "org.example.workbench",
  "name": "示例工作台插件",
  "description": "基于 lux.uds.v1 的管理工作台与 STRM 示例",
  "version": "1.0.0",
  "apiVersion": 3,
  "runtime": {
    "kind": "process",
    "entrypoint": "binaries/${platform}-${arch}/lux-plugin-workbench",
    "transport": "uds-http"
  },
  "type": "general",
  "category": "UTILITY",
  "capabilities": ["ui.panel"],
  "uiPanel": {
    "title": "示例工作台",
    "entryPath": "/admin"
  },
  "uiMounts": [
    {
      "id": "console",
      "placement": "admin_nav",
      "label": "示例工作台",
      "icon": "wrench",
      "entryPath": "/admin",
      "order": 80
    }
  ],
  "permissions": {
    "network": [],
    "filesystem": [],
    "hostApi": ["kv.self", "runtime.public_url"]
  },
  "files": []
}
```

宿主启动 `uds-http` 进程时会自动传入以下命令行参数与环境变量：

```text
<entrypoint> \
  --socket /path/to/run/<stem>-<id>.sock \
  --state-dir /config/plugin-state/<plugin-id> \
  --watch-stdin \
  --host-socket /path/to/run/host_rpc-<id>.sock
```

- `LUX_PLUGIN_MAGIC=lux.uds.v1`（同时注入 `HEXGATE_PLUGIN_MAGIC=hexgate.vfs.v1` 保持生态兼容）
- `LUX_PLUGIN_CONFIG_PATH=/config/plugin-config/<plugin-id>.json`
- `LUX_PLUGIN_STATE_DIR=/config/plugin-state/<plugin-id>`（插件可在此自管独立 SQLite / 缓存文件）
- `LUX_HOST_CALLBACK_TOKEN=<per-process-random-token>`（用于调用 `--host-socket` 的 Bearer Token）
- `--watch-stdin`：宿主保持子进程 `stdin` 打开，停止时关闭 `stdin`；插件监听 `stdin` EOF 即可安全自退，杜绝孤儿进程。

---

## 4. Manifest 完整字段参考

`manifest.json` 必须位于插件目录或 ZIP 包的**根目录**，体积上限 **1 MiB**。字段名采用 `camelCase`：

| 字段 | 必填 | 说明与校验规则 |
|---|---|---|
| `formatVersion` | 是 | `1` 或 `2`（整数，推荐 `2`） |
| `id` | 是 | 仅允许 ASCII 字母、数字、`.`、`-`、`_`，最长 128 字符，推荐反向域名如 `org.example.demo` |
| `name` | 是 | 展示名称，最长 256 字符 |
| `description` | 否 | 插件简介 |
| `icon` | 否 | 包内相对路径，最长 256 字节、文件 ≤ 512 KiB，仅限 `svg`/`png`/`webp`/`jpg`/`jpeg`/`ico` |
| `version` | 是 | 严格 SemVer（如 `1.2.0`） |
| `apiVersion` | 是 | 整数 `1`、`2` 或 `3`（**不能**写字符串） |
| `runtime` | 是 | `{ kind: "process", entrypoint: "binaries/${platform}-${arch}/...", transport?: "stdio-jsonrpc" \| "uds-http" }` |
| `type` | 是 | 14 种内置类型之一（见第 5 节） |
| `category` | 是 | 11 种分类之一：`SCRAPER`、`MEDIA`、`NETWORK`、`NOTIFICATION`、`MIGRATION`、`UTILITY`、`AUTOMATION`、`INTEGRATION`、`STORAGE`、`SOURCE`、`DOWNLOADER` |
| `providerKey` | 否 | 元数据/评分提供方短键（最长 64 字符） |
| `aliases` | 否 | 历史别名列表 |
| `supportedItemTypes` | 否 | 元数据插件支持的条目类型：`Movie`、`Series`、`Season`、`Episode`、`Person`、`BoxSet` |
| `supportedMediaSourceKinds` | 否 | 章节检测插件必填：`LOCAL_FILE` / `STRM_URL`（`chapters.detect` 仅支持 `LOCAL_FILE`） |
| `compatibleEditions` | 否 | 兼容发行版：`["lux"]` / `["lux-hexgate"]`；省略或空数组表示全版本通用 |
| `capabilities` | 是 | 能力标识数组（驱动宿主发现与调度） |
| `subscribedEvents` | 否 | 仅 `apiVersion >= 2` 且声明 `events.subscribe` 时必填（10 种事件见第 7 节） |
| `embyRoutes` | 否 | 声明 `emby.route` 时的扩展路由声明 |
| `configFields` | 否 | 声明式后台配置表单字段（`key`/`label`/`type`/`required`/`sensitive`/`multiple`/`options`/`optionsSource`/`defaultValue`/`minimum`/`maximum`）；`optionsSource: "media-libraries"` 可动态下拉媒体库 |
| `scheduledTasks` | 否 | 计划任务定义数组（见第 7.2 节） |
| `permissions` | 否 | `{ network: string[], imageHosts?: string[], filesystem: string[], hostApi?: string[] }` |
| `uiPanel` | 否 | 仅 `apiVersion >= 3` + `uds-http` + `ui.panel` 可用：`{ title?, entryPath? }` |
| `uiMounts` | 否 | 最多 16 个动态 UI 挂载点（仅 `apiVersion >= 3` + `uds-http` + `ui.panel`） |
| `publicWebhooks` | 否 | 最多 16 个公网 Webhook 前缀声明（仅 `apiVersion >= 3` + `uds-http` + `http.public_webhook`） |
| `files` | 否 | 包内文件校验清单 `[{ path, sha256 }]` |

---

## 5. 全部 14 种插件类型与能力约束

宿主在加载与校验 `manifest.json` 时会严格强制 `type`、`category`、`apiVersion` 与 `capabilities` 的组合：

| `type` | 允许 `category` | 最低 `apiVersion` | 必需 / 可选 `capabilities` | 核心说明 |
|---|---|---|---|---|
| `metadata` | 任意（常用 `SCRAPER`） | `1` | `metadata.search` / `get` / `bundle` / `images` / `credits` / `externalIds` / `trailers`；或只读评分 `ratings.lookup` / `batch` / `search` | 刮削与元数据提供方；实现 `ratings.*` 时可不实现 `metadata.search` |
| `media_probe` | `MEDIA` | `1` | 必需 `media.probe` | 媒体流/音视频轨道技术探测 |
| `ip_location` | `NETWORK` | `1` | 必需 `ip.location` | 客户端 IP 归属地解析 |
| `strm_resolver` | `MEDIA` | `1` | 必需 `strm.resolve` | 解析 `smb://`、`ftp://` 或专属 **`lux-plugin://<plugin_id>/...`** 为直链（透传裁剪后的 `userAgent`） |
| `chapter_detector` | `MEDIA` | `1` | `chapters.detect` 与 `chapters.lookup` **二选一** | 片头片尾指纹检测或远程查询；必须声明 `supportedMediaSourceKinds` |
| `notification` | `NOTIFICATION` | `1` | 必需 `notification.send` | 通知投递渠道；`configFields` 中可声明一个 `key: "secret", sensitive: true` 字段，由宿主安全分离并通过 RPC `secret` 参数传入 |
| `danmaku` | `MEDIA` | `1` | 必需 `danmaku.match`；可选 `danmaku.search` + `danmaku.fetch`（**必须成对声明**） | 仅接收脱敏文件名，返回受校验的 Bilibili/Dandanplay 格式 XML（Base64），旁车写入由宿主负责 |
| `subtitle` | `MEDIA` | **`2`** | 必需同时声明 `subtitle.search` 与 `subtitle.download` | 第三方字幕搜索与下载（支持 `srt`/`ass`/`ssa`/`vtt`，单文件上限 10 MiB） |
| `login_background` | `UTILITY` | `1` | 仅限 `["login_background.get"]` | 登录页背景图源；必须声明 `permissions.imageHosts` 白名单（最多 40 项、结果 ≤ 256 KiB） |
| `data_migration` | `MIGRATION` | `1` | 必需 `migration.emby` | 第三方媒体服务器（Emby / Jellyfin / Plex 等）迁移导入插件 |
| `general` | `AUTOMATION` / `UTILITY` / `MEDIA` / `INTEGRATION` | **`2`** | 至少 1 项能力（如 `events.subscribe`、`tasks.run`、`ui.panel`、`http.public_webhook`、`quota.charge_hook`、`strm.resolve` 等） | **通用扩展插件**，不绑定固定领域插槽，自由组合所有平台原语 |
| `vfs_storage` | `STORAGE` | `3`（`uds-http`） | 必需 `vfs.storage` | 扩展网盘/云存储驱动插件 |
| `vfs_source` | `SOURCE` | `3`（`uds-http`） | 必需 `vfs.source` | 扩展资源站/索引源插件 |
| `vfs_downloader` | `DOWNLOADER` | `3`（`uds-http`） | 必需 `vfs.downloader` | 扩展下载器控制插件 |

---

## 6. 两种传输协议与生命周期规范

### 6.1 传输协议 A：`stdio-jsonrpc`（`apiVersion: 1 / 2`）

- 通信介质：宿主写子进程 `stdin`，子进程写 `stdout`；**每条消息严格占一行 UTF-8 JSON**，单行响应上限 **4 MiB**，单进程并发上限 `MAX_PLUGIN_INFLIGHT = 16`。
- **绝对规则**：`stdout` 只能出现协议 JSON；所有调试和业务日志一律输出到 `stderr`（宿主实时接管 `stderr` 到结构化日志并保留最近 **200 行**环形缓冲，单行上限 **8 KiB**，可在管理端排障查看）。
- **全双工消息判别（`apiVersion: 2`）**：
  - 含 `method` 字段 → RPC 请求（Host → Plugin，或 Plugin → Host 反向调用）；
  - 含 `result` 或 `error` 字段 → RPC 响应（按 `id` 路由回对应等待者）。

```json
// 请求（Host -> Plugin 或 Plugin -> Host）
{"id":"req-1","method":"plugin.health","params":{}}

// 成功响应
{"id":"req-1","result":{"status":"OK","summary":"healthy"}}

// 错误响应
{"id":"req-1","error":{"code":"PLUGIN_INVALID_REQUEST","message":"missing itemId"}}
```

### 6.2 传输协议 B：`uds-http`（`apiVersion: 3` / `lux.uds.v1`）

插件监听 `--socket` 指定的 Unix Domain Socket（所在运行目录权限 `0700`），提供标准 HTTP/1.1 服务，且将 `stdout` 与 `stderr` 统一用于日志输出（宿主均会接管采集）：

| 端点 | 方法 | 说明 |
|---|---|---|
| `/v1/health` | `GET` | 启动就绪探针与健康检查；宿主启动后每 35ms 轮询（总超时 **8s**），返回 `{"status":"OK","summary":"..."}` 即视为就绪 |
| `/v1/manifest` | `GET` | 可选，返回插件运行时 manifest JSON |
| `/v1/lifecycle/hello` | `POST` | 启动握手，接收 `PluginHelloRpcRequest`，返回 `{ protocolVersion, maxInflight, supportsConfigReload, supportsBidirectionalRpc }` |
| `/v1/lifecycle/config-changed` | `POST` | 管理员保存配置后通知插件热重载 |
| `/v1/lifecycle/shutdown` | `POST` | 停用/升级/服务关闭前的优雅退出通知 |
| `/v1/rpc/{method}` | `POST` | 统一 RPC 入口，请求头携带 `X-Request-Id` 与 `X-Timeout-Ms`，请求体为 JSON `params`，响应体为 `{"result": ...}` 或 `{"error": {"code": "...", "message": "...", "retryable": false}}`（响应上限 **32 MiB**） |
| `/ui` 与 `/ui/{*path}` | `ANY` | 沙箱 UI 代理上游（声明 `ui.panel` 时实现） |
| `/webhook/{*path}` | `ANY` | 公网 Webhook 回调上游（声明 `http.public_webhook` 时实现） |

#### 反向 Host Callback（Plugin → Host over `--host-socket`）

`uds-http` 插件调用宿主 Host API 时，通过 `--host-socket` 指定的 UDS 发起 HTTP/1.1 请求：

```http
POST /v1/host/{method} HTTP/1.1
Host: localhost
Authorization: Bearer <LUX_HOST_CALLBACK_TOKEN>
Content-Type: application/json

{ ...params }
```

- 每进程并发上限 `MAX_HOST_CALLBACK_INFLIGHT_PER_PLUGIN = 8`，单次超时 **10 秒**；
- 进程停止时宿主立即撤销该次启动签发的 Bearer Token（RAII Guard）。

### 6.3 生命周期、重试与崩溃退避

- **启动握手**：`apiVersion >= 2` 在启动后立即调用 `plugin.hello`（超时 5s）；`apiVersion: 1` 跳过握手保持兼容。
- **优雅关闭**：停用/重载/退出时宿主先发 `plugin.shutdown`（宽限 500ms）并关闭 `stdin`（唤醒 `--watch-stdin`），等待退出（150ms）后再强杀并清理 `.sock` 文件。
- **崩溃保护**：30 秒内连续快速崩溃达 5 次时触发冷却保护（基础退避 200ms，指数退避上限 10s）。

---

## 7. 通用扩展原语详解

### 7.1 声明式事件钩子（`events.subscribe`）

`apiVersion >= 2` 插件声明 `capabilities: ["events.subscribe"]` 并在 `subscribedEvents` 列出需要订阅的事件，宿主异步投递 `event.dispatch`：

- **媒体事件**：`MEDIA_ADDED`、`MEDIA_REMOVED`、`METADATA_UPDATED`
- **扫描与任务事件**：`SCAN_COMPLETED`、`SCAN_FAILED`、`JOB_FAILED`
- **播放事件**：`PLAYBACK_STARTED`、`PLAYBACK_PAUSED`、`PLAYBACK_PROGRESS`、`PLAYBACK_STOPPED`

> 事件负载已由宿主脱敏（提供 `itemId`、`itemType`、`providerIds`、`libraryId`、播放进度、脱敏用户 ID 等），不包含物理路径、上游直链、Token 或用户邮箱。

### 7.2 通用定时任务（`tasks.run`）

在 `manifest.json` 的 `scheduledTasks` 中声明任务并配合 `capabilities: ["tasks.run"]`：

```json
{
  "taskType": "PLUGIN_TASK:org.example.sync:watch-history",
  "ownerType": "GLOBAL",
  "name": "同步观影记录",
  "description": "每 6 小时同步一次外部观影状态",
  "scheduleConfigKey": "syncCron",
  "defaultSchedule": "0 */6 * * *",
  "requiredConfigKeys": ["apiToken"],
  "resourceLimit": { "maxConcurrency": 1 }
}
```

到点或管理员手动触发时，宿主调用 `task.run`；管理员取消任务时调用 `task.cancel`；插件在任务期间可调用 `host.task.reportProgress` 上报实时进度（需申请 `task.progress` 权限）。

### 7.3 插件专属 STRM（`lux-plugin://<plugin_id>/...`）

声明 `strm.resolve` 能力的插件可处理属于自身命名空间的 `.strm` 目标：

- **唯一路由**：`lux-plugin://<plugin_id>/<opaque_path_and_query>` 仅路由给目标 `<plugin_id>`，不广播给其他插件。
- **透传 `User-Agent`**：宿主调用 `strm.resolve` 时传入 `{ "target": "lux-plugin://...", "userAgent": "<裁剪后 ≤512B>" }`，**绝不**透传 `Cookie` 或 `Authorization`。
- **Tier-0 Direct-only 红线**：插件返回合法 `http://` 或 `https://` 直链后，宿主以 302/307 重定向给播放器直接拉流，绝不代转发媒体字节或启动服务端转码；后台批量探测默认跳过插件 STRM 防风控。

### 7.4 多挂载点沙箱 UI 代理（`ui.panel` + `uiMounts`）

仅限 `apiVersion: 3` + `uds-http` 运行时。宿主通过同源受控 `iframe` 与三类严格分权的代理域承载插件界面，零前端业务耦合、停用卸载即消失：

| 挂载点 `placement` | 宿主代理入口 | 鉴权与注入头 | 说明 |
|---|---|---|---|
| `admin_nav` | `ANY /api/v1/admin/plugins/{id}/ui/{*path}` | `AdminUser` / `AdminCsrfUser`；注入 `X-Lux-Plugin-Ui-Base`、`X-Lux-Admin-Actor`、`X-Lux-Actor-Role: admin`、`X-Lux-Actor-Id` | 动态出现在管理后台侧边栏（也可仅用 `uiPanel` 在插件卡片弹窗打开） |
| `admin_user_detail_section` | `ANY /api/v1/admin/plugins/{id}/ui/{*path}` | 同管理员域 | 动态嵌入管理端「用户详情页」扩展区（`entryPath` 可含 `{userId}`） |
| `user_portal_nav` | `ANY /api/v1/user/plugins/{id}/ui/{*path}` | 登录用户 `AuthenticatedUser`；注入 `X-Lux-Plugin-Ui-Base`、`X-Lux-Actor-Id`、`X-Lux-Actor-Username`、`X-Lux-Actor-Role` | 动态出现在普通用户导航/账号中心，受 `allowedPathPrefixes` 白名单约束 |
| `public_page` | `ANY /api/v1/public/plugins/{id}/ui/{*path}` | 无需登录（需管理员启用时**显式勾选确认公开访问**）；仅注入 `X-Lux-Plugin-Ui-Base` | 公开页面（如自助页面/收银台），需配置唯一 `publicSlug`，带 IP 限流与严格 CSP |

- **安全清洗**：宿主剥离所有宿主 `Cookie`、`Authorization`、`X-Emby-Token`、`X-Api-Key` 与 hop-by-hop 头；响应强制附加 `X-Frame-Options: SAMEORIGIN`、`Content-Security-Policy: frame-ancestors 'self'`、`X-Content-Type-Options: nosniff`，禁止透传 `Set-Cookie`。
- **体积上限**：UI 代理请求体 ≤ **4 MiB**，响应体 ≤ **16 MiB**。

#### 7.4.1 Lux 插件 UI 套件 v1（统一视觉与主题）

插件页面应使用宿主提供的公共样式与主题桥，让界面和 Lux 控制台保持同一套 Apple Podcasts × Apple 系统设置风格，并自动跟随用户的深色/浅色主题和强调色：

```html
<head>
  <meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
  <link rel="stylesheet" href="/api/v1/public/plugins/ui-kit/v1.css">
  <script src="/api/v1/public/plugins/ui-kit/v1.js"></script>
</head>
<body>
  <main class="lux-kit-page">
    <section class="lux-kit-section">
      <h2 class="lux-kit-section-title">通用</h2>
      <div class="lux-kit-group">
        <div class="lux-kit-row">
          <div class="lux-kit-row-main"><span class="lux-kit-row-label">状态</span></div>
          <span class="lux-kit-badge is-success">运行中</span>
        </div>
      </div>
    </section>
  </main>
</body>
```

- **公开、免登录、版本化**：`GET /api/v1/public/plugins/ui-kit/v1.css` / `v1.js`，`Cache-Control: public, max-age=3600`，`nosniff`，不包含任何用户数据。`v1` 表示类名与全局 API 的兼容承诺，视觉细节会随 Lux 升级同步演进。
- **令牌单一来源**：`v1.css` 开头原样嵌入 Lux 前端令牌 `web/src/styles/01-tokens.css`（`--lux-*`：深色默认、`html[data-lux-theme="light"]`、`html[data-lux-accent=silver|podcast|berry|ocean|amber|mint]`），后接组件层 `assets/plugin-ui-kit/lux-ui-kit.css`。插件自定义样式只允许使用 `var(--lux-*)`，不得硬编码配色。
- **组件类**（全部以 `lux-kit-` 开头，元素基础样式用 `:where()` 包裹，插件样式总能覆盖）：页面 `lux-kit-page`(`is-narrow`)、标题 `lux-kit-header` / `lux-kit-large-title` / `lux-kit-subtitle`、分组 `lux-kit-section` + `lux-kit-group` + `lux-kit-row`、卡片 `lux-kit-card`、统计 `lux-kit-stats` / `lux-kit-stat`、按钮 `lux-kit-button`(`is-primary|is-accent|is-tinted|is-danger|is-plain|is-compact|is-large|is-block`)、分段 `lux-kit-segmented`、表单 `lux-kit-field` / `lux-kit-form-grid` / `lux-kit-switch`、选择卡 `lux-kit-option`、表格 `lux-kit-table`(`is-stacked`：移动端按 `data-label` 转卡片)、徽标 `lux-kit-badge`、提示 `lux-kit-callout`、空态 `lux-kit-empty`、二维码 `lux-kit-qr`、Toast `lux-kit-toast`；断点 720px。
- **主题桥 `v1.js`**（需在 `<head>` 同步加载，避免首帧闪烁）：依次从同源父页面（嵌入控制台时实时监听 `data-lux-theme` / `data-lux-accent`）、`?luxTheme=&luxAccent=` 查询参数、Lux 本地保存的主题、默认值（深色 + silver）解析主题，并写入插件 `<html>`。嵌入时设置 `data-lux-embedded="true"`（背景透明，和控制台画布无缝衔接）。同时暴露 `window.LuxUiKit = { version, theme, accent, embedded, autosize, onThemeChange(cb), toast(text, tone) }`。脚本不发网络请求，也不读取凭据。
- **自动高度**：宿主 `PluginUiFrame` 的 iframe 带 `data-lux-autosize="true"`。加载了 `v1.js` 的页面会写入 `<html data-lux-autosize="true">`，宿主随后按文档高度撑开 iframe，页面跟随控制台整体滚动（不再出现嵌套滚动区域）。因此套件页面不要依赖 `100vh` 全屏布局或内部滚动容器，关键流程也不要使用模态 `<dialog>`。未加载套件的页面保持原有固定高度 iframe。

### 7.5 受控公网 Webhook 网关（`http.public_webhook`）

仅限 `apiVersion: 3` + `uds-http`。声明 `capabilities: ["http.public_webhook"]` 与 `publicWebhooks` 后，宿主暴露：

- 外部入口：`ANY /api/v1/public/plugins/{plugin_id}/webhook/{*path}`
- 插件上游：`ANY /webhook/{*path}`（over UDS）
- 宿主护栏：按 `access-IP` 解析器实施独立 IP 令牌桶限流；请求体与响应体上限各 **256 KiB**；完整透传原始字节流、查询串与签名头供插件验签，但剥离宿主认证头/Cookie 且访问日志绝不打印查询串或正文。

### 7.6 可插拔计费/配额钩子（`quota.charge_hook`）

需要与核心业务（如媒体求片）做可选配额/积分扣减联动时，插件可声明 `quota.charge_hook` 并实现 4 个幂等 RPC：

- `quota.balance`：查询用户可用余额/配额
- `quota.reserve`：按幂等键预扣并返回 `chargeReceiptId`
- `quota.commit`：审批通过/入库时确认核销
- `quota.refund`：拒审或用户撤回时凭 `chargeReceiptId` 原路退回

---

## 8. 全部 15 项 Host API 权限矩阵（`permissions.hostApi`）

插件只能在 `manifest.json` 的 `permissions.hostApi` 中按需声明以下最小权限；管理员启用插件时必须显式审批权限清单，未授权调用直接返回 `HOST_PERMISSION_DENIED`：

| 权限标识 | Host RPC 方法 | 安全边界与限额 |
|---|---|---|
| `kv.self` | `host.kv.get` / `set` / `delete` / `list` | 严格按 `plugin_id` 命名空间隔离；单键名 ≤ 256 字符、单值 ≤ 64 KiB、单插件总容量 ≤ 16 MiB |
| `catalog.read` | `host.library.list` / `host.item.get` / `host.item.list` | 分页只读（每页上限 100）；返回脱敏元数据与技术摘要，**不返回物理路径与上游直链** |
| `playback.read` | `host.playback.userState` | 只读用户观看进度、已看标记与收藏状态（脱敏用户 ID） |
| `playback.write` | `host.playback.markPlayed` / `host.playback.updateProgress` | 受控写入观看状态，经宿主审计与幂等校验 |
| `sidecar.subtitle.write` | `host.sidecar.writeSubtitle` | 传 `itemId` + 语言/格式（`srt`/`ass`/`ssa`/`vtt`）+ 内容（≤ 10 MiB），宿主原子落盘并建索引 |
| `sidecar.danmaku.write` | `host.sidecar.writeDanmaku` | 传 `itemId` + XML，宿主执行 `validate_danmaku_xml` 后原子写旁车 |
| `metadata.chapters.write` | `host.item.upsertChapters` | 写入 `IntroStart` / `IntroEnd` / `CreditsStart` 等章节标记 |
| `metadata.ratings.write` | `host.item.upsertRatings` | 写入结构化评分，由宿主决定是否同步写回 NFO |
| `task.progress` | `host.task.reportProgress` | 仅在活跃 `task.run` 上下文内上报当前 `runId` 进度 |
| `strm.write` | `host.strm.upsert` / `host.strm.delete` / `host.strm.triggerScan` | 仅允许在目标库根目录内读写 `.strm`（≤ 8 KiB），且内容**必须以 `lux-plugin://<calling_plugin_id>/` 开头**；`triggerScan` 单次最多 500 条相对路径，绝不触发全库扫描 |
| `metadata.read` | `host.metadata.search` | 复用宿主已配置的元数据刮削器与缓存执行片名搜索，不泄露刮削器 API Key |
| `users.read` | `host.users.get` / `host.users.list` / `host.users.resolveByUsername` | 查询脱敏用户资料（ID、用户名、角色、到期时间、组、封禁状态），不含密码哈希/Token |
| `users.lifecycle` | `host.users.create` / `setExpiration` / `setBanState` / `setGroup` | 受控账号开通/延期/封禁/分组；**严禁修改管理员账号或提权**，所有写操作强制记入审计日志 |
| `notifications.send` | `host.notifications.send` | 复用宿主通知渠道发送带 `pluginId` 命名空间的告警，受宿主频控约束 |
| `runtime.public_url` | `host.runtime.getPublicBaseUrl` | 只读获取管理员配置的站点公网基址（如拼接回调/外链） |

---

## 9. 环境变量、配置隔离与安全红线

### 9.1 环境变量隔离

宿主启动插件进程时使用**最小白名单环境**：

- **基础环境白名单**：仅透传 `PATH`、`HOME`、`TMPDIR`、`TEMP`、`TMP`、`USER`、`LANG`、`LC_ALL`（不会把宿主数据库密码、管理员密钥等环境变量泄露给插件）。
- **配置与状态**：
  - `LUX_PLUGIN_CONFIG_PATH`：指向 `<config_dir>/plugin-config/<plugin-id>.json`（`apiVersion >= 2` 永不注入 `LUX_CONFIG_DIR`）。
  - `LUX_PLUGIN_STATE_DIR`：`apiVersion >= 2` 自动创建并注入专属持久化目录（`uds-http` 同时通过 `--state-dir` 传入）。
- **网络代理自动继承**：若管理员在 Lux 服务器设置中配置了全局代理且未对该插件绕过，宿主自动注入 `LUX_PROXY_URL`、`HTTP_PROXY`、`HTTPS_PROXY`、`ALL_PROXY`（及小写变体），插件应直接遵守标准代理变量。

### 9.2 规范错误码

插件返回错误时，应使用稳定错误码以便宿主准确映射 HTTP 状态与重试策略：

| 错误码 | 含义 |
|---|---|
| `PLUGIN_INVALID_REQUEST` | 请求参数缺失、类型错误或不支持该方法 |
| `PLUGIN_INVALID_CONFIG` | 插件未配置完成或必填配置项非法 |
| `PLUGIN_UNAUTHORIZED` | 上游凭据/Token 失效 |
| `PLUGIN_RATE_LIMITED` | 上游限流（可重试） |
| `PLUGIN_UPSTREAM_TIMEOUT` / `PLUGIN_UPSTREAM_ERROR` | 上游网络超时或服务端异常 |
| `PLUGIN_NOT_FOUND` | 请求的资源或条目不存在 |
| `PLUGIN_INTERNAL_ERROR` | 插件内部未捕获异常（诊断信息请写 `stderr`，切勿返回敏感堆栈或密钥） |
| `HOST_PERMISSION_DENIED` / `HOST_QUOTA_EXCEEDED` / `HOST_RPC_BUSY` / `HOST_RPC_NOT_ENABLED` | 宿主在反向 Host RPC 侧返回的标准错误码 |

---

## 10. 打包限制、测试与插件商店发布

### 10.1 ZIP 包结构与硬限制

```text
org.example.demo-1.0.0-linux-x86_64.zip
├── manifest.json                         # 必须位于 ZIP 根目录，≤ 1 MiB
├── binaries/
│   └── linux-x86_64/lux-plugin-demo      # 宿主解压时自动为 binaries/ 下文件补执行权限 (0700)
└── assets/
    └── icon.png                          # 可选，≤ 512 KiB
```

| 校验项 | 硬上限 |
|---|---|
| 单个 ZIP 包体积 | **128 MiB** |
| 解压后总大小 | **256 MiB** |
| 包内文件总数 | **512** |
| `manifest.json` 体积 | **1 MiB** |
| 路径安全 | 禁止绝对路径、`..` 越界路径与符号链接逃逸 |

> **重要提示**：通过 ZIP 安装时，宿主会为 `binaries/` 目录下的入口文件自动补齐可执行权限；请始终把可执行入口放在 `binaries/${platform}-${arch}/...`（`${platform}` 取 `linux`/`darwin`/`windows`，`${arch}` 取 `x86_64`/`aarch64`）。

### 10.2 发布前检查清单

1. 运行 `lux-plugin validate ./my-plugin` 与 `lux-plugin validate ./my-plugin.zip` 均返回 `OK`。
2. 运行 `lux-plugin conformance ./my-plugin` 全部通过（确保 `stdout` 无杂散日志、错误码规范、响应不超限、收到 `plugin.shutdown` 或 `stdin` 关闭能及时退出）。
3. 核对 `permissions.hostApi` 与 `permissions.network` 仅申请最小必需权限，且所有日志与错误文案均不含用户凭据、API Key 或真实直链。
4. 按 [`docs/PLUGIN-STORE-PUBLISHING.md`](PLUGIN-STORE-PUBLISHING.md) 生成多架构（`linux-x86_64`、`linux-aarch64`）ZIP 包与 SHA-256 摘要，提交至官方商店目录 `Qoo-330ml/Lux-plugins` 或自建 HTTPS `index.json` 商店源。
