# 第三方 Lux 插件开发与自建插件源发布指南

本指南面向希望独立构建、测试并发布第三方 Lux 插件（v2）的开发者，覆盖从脚手架初始化到自建 HTTPS 插件商店源（`index.json`）的完整流程。

---

## 1. 使用 `lux-plugin` CLI 快速创建插件

Lux 仓库内置开发者 CLI（`crates/lux-plugin-cli`），支持一键初始化 Rust、Python 或 Go 骨架，并内置离线校验、Mock 宿主双向调测与协议一致性检查。

```bash
# 从 Lux 仓库构建/安装 CLI
cargo install --path crates/lux-plugin-cli

# 生成可运行的 Python 通用插件骨架（general / subtitle / danmaku / metadata）
lux-plugin init --lang python --template general --id org.example.watch-sync --name "观影进度同步" --out-dir ./watch-sync

# 生成字幕插槽插件骨架（Rust 或 Go）
lux-plugin init --lang rust --template subtitle --id org.example.subtitles --name "OpenSubtitles 字幕源" --out-dir ./subtitles
lux-plugin init --lang go --template subtitle --id org.example.subtitles-go --name "Go 字幕源" --out-dir ./subtitles-go
```

生成的项目目录包含：
- `manifest.json`：已通过协议校验的 `apiVersion: 2` 清单模板；
- 可执行入口代码（Python 模板可直接运行；Rust/Go 模板编译后输出到 `binaries/plugin`）；
- `.github/workflows/release.yml`：跨架构（`linux-x86_64` + `linux-aarch64`）ZIP 打包与 SHA-256 生成流水线；
- `README.md`：本地调试与发布命令说明。

---

## 2. 本地校验、双向 Mock 调测与一致性测试

在将插件打包给 Lux 之前，使用以下三条命令完成本地闭环验收：

```bash
# 1. 导出最新 JSON Schema（供 VS Code / JetBrains 补全 manifest.json）
lux-plugin schema --out-dir ./schemas

# 2. 离线校验 manifest.json、入口文件、包大小与文件 SHA-256
lux-plugin validate ./watch-sync

# 3. 协议一致性测试（未知方法错误码、plugin.hello、plugin.health、plugin.shutdown、stdout 洁净度）
lux-plugin conformance ./watch-sync

# 4. 本地 Mock 宿主单次 RPC 调测（内置内存 KV、Mock Catalog 与全部 Phase 3 受控写回 Host RPC）
lux-plugin dev ./watch-sync --method event.dispatch --params '{"eventId":"ev-1","eventType":"PLAYBACK_STOPPED","occurredAt":1700000000,"payload":{"itemId":"item-mock-1"}}'
```

> **调试提示**：所有业务日志请输出到 `stderr`；`stdout` 必须严格只输出单行 JSON-RPC 帧（单帧上限 4 MiB）。Lux 运行时会实时采集 `stderr` 到管理后台的「插件库 → 已安装管理 → 日志」面板。

---

## 3. 打包规范（ZIP 包与校验约束）

Lux 在安装或更新插件 ZIP 时会强制校验以下约束：
1. 压缩包最大 `128 MiB`，解压总大小最大 `256 MiB`，文件总数不超过 `512`；
2. 禁止绝对路径、路径穿越（`..`）与符号链接；
3. `manifest.json` 必须位于 ZIP 根目录（或单层顶层目录内），大小不超过 `1 MiB`；
4. `runtime.entrypoint` 必须指向包内真实存在的可执行文件（Unix 平台需具备可执行权限 `0755`）；
5. 如为多平台原生二进制（Rust / Go），请分别为每个目标架构生成独立 ZIP（例如 `linux-x86_64`、`linux-aarch64`、`darwin-aarch64`）。

---

## 4. 发布自建插件商店源（`index.json`）

Lux 管理员可在后台「插件库 → 插件商店来源」中添加最多 **10 个** HTTPS 插件商店源（填写 GitHub 仓库地址如 `https://github.com/<owner>/<repo>` 时会自动解析其 `main/index.json`，也可直接填写任意 HTTPS `index.json` 完整 URL）。

### `index.json` 标准格式

```json
{
  "formatVersion": 1,
  "generatedAt": "2026-12-16T00:00:00Z",
  "plugins": [
    {
      "id": "org.example.watch-sync",
      "name": "观影进度同步",
      "description": "监听播放事件并双向同步观影进度。",
      "version": "1.0.0",
      "apiVersion": 2,
      "type": "general",
      "category": "AUTOMATION",
      "capabilities": ["events.subscribe", "tasks.run"],
      "packages": [
        {
          "platform": "linux-x86_64",
          "url": "https://github.com/example/lux-watch-sync/releases/download/v1.0.0/org.example.watch-sync-v1.0.0-linux-x86_64.zip",
          "sha256": "<64位小写十六进制SHA-256>"
        },
        {
          "platform": "linux-aarch64",
          "url": "https://github.com/example/lux-watch-sync/releases/download/v1.0.0/org.example.watch-sync-v1.0.0-linux-aarch64.zip",
          "sha256": "<64位小写十六进制SHA-256>"
        }
      ]
    }
  ]
}
```

### 发布清单与最佳实践

- **全 HTTPS 与无凭据 URL**：`index.json` 与所有 `packages[].url` 必须为公开可访问的 `https://` 地址，不得包含用户名、密码或 URL 片段（`#`）。
- **严格校验 SHA-256**：Lux 下载 ZIP 后会按 `packages[].sha256` 逐字节校验，不匹配则直接中止安装。
- **最小权限原则**：仅在 `manifest.json` 的 `permissions.hostApi` 中声明实际需要的权限。声明了 `hostApi` 的插件安装后默认处于禁用态，管理员启用时管理端会弹出权限审查清单要求显式确认；后续升级若新增权限，需管理员再次确认。
- **SemVer 版本号**：相同插件 ID 在多个插件源中同时出现时，Lux 以更高 SemVer 版本为准。
- **隔离配置读取**：v2 插件仅通过 `LUX_PLUGIN_CONFIG_PATH` 读取自身专属 JSON 配置文件，并可通过实现 `plugin.config_changed` 支持无重启热重载。
