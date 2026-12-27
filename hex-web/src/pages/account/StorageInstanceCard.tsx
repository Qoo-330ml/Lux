import type { RefObject } from "react"
import {
  AppWindow,
  CheckCircle2,
  FolderOpen,
  KeyRound,
  Loader2,
  Play,
  PlugZap,
  Plus,
  Settings,
  Trash2,
  X,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Switch } from "@/components/ui/switch"
import { shouldIgnoreCardClick } from "./cardClickUtils"
import {
  defaultPluginHostPolicy,
  normalizePluginType,
  type PluginActionSpec,
  type PluginAuthFlowSpec,
  type PluginDescriptor,
  type PluginInstance,
  type PluginManifest,
} from "@/lib/config"
import type { EmbyUserAccount } from "./types"
import {
  createFallbackManifest,
  getDriverBadgeColor,
  getDriverShort,
  hasInstanceCredentials,
  isInstanceUnconfigured,
  STREAM_MODE_LABELS,
  type StorageSandboxTarget,
  type StorageTestResult,
} from "./storagePoolUtils"

interface StorageInstanceCardProps {
  inst: PluginInstance
  index: number
  manifest?: PluginManifest
  descriptor?: PluginDescriptor
  testResult?: StorageTestResult
  isTesting: boolean
  runningActionKey: string | null
  embyUsers: EmbyUserAccount[]
  bindMenuOpen: boolean
  popoverContainerRef: RefObject<HTMLDivElement | null>
  onOpenDrawer: (subTab: "config" | "policy") => void
  onOpenFiles?: () => void
  onTest: () => void
  onToggleEnabled: (enabled: boolean) => void
  onRemove: () => void
  onToggleLoadBalance: (enabled: boolean) => void
  onAddEmbyBinding: (userID: string) => void
  onRemoveEmbyBinding: (userID: string) => void
  onToggleBindMenu: () => void
  onCloseBindMenu: () => void
  onOpenSandbox: (target: StorageSandboxTarget) => void
  onStartAuth: (pluginId: string, flow: PluginAuthFlowSpec) => void
  onRunAction: (inst: PluginInstance, action: PluginActionSpec) => void
}

export default function StorageInstanceCard({
  inst,
  index,
  manifest: providedManifest,
  descriptor,
  testResult,
  isTesting,
  runningActionKey,
  embyUsers,
  bindMenuOpen,
  popoverContainerRef,
  onOpenDrawer,
  onOpenFiles,
  onTest,
  onToggleEnabled,
  onRemove,
  onToggleLoadBalance,
  onAddEmbyBinding,
  onRemoveEmbyBinding,
  onToggleBindMenu,
  onCloseBindMenu,
  onOpenSandbox,
  onStartAuth,
  onRunAction,
}: StorageInstanceCardProps) {
  const pType = normalizePluginType(inst.type) || "webdav"
  const manifest = providedManifest || createFallbackManifest(pType)
  const policy = inst.host_policy ?? defaultPluginHostPolicy
  const boundUsers = policy.bound_emby_users ?? []
  const availableUsers = embyUsers.filter(u => !boundUsers.some(b => b.id === u.emby_user_id))
  const needsUrl = pType === "webdav" || pType === "openlist"
  const hasSecret = hasInstanceCredentials(inst, pType)
  const isUnconfigured = isInstanceUnconfigured(inst, pType)

  const policyTags: string[] = []
  if ((policy.qps ?? 0) > 0) policyTags.push(`API ${policy.qps} QPS`)
  if ((policy.download_qps ?? 0) > 0) policyTags.push(`取链 ${policy.download_qps} QPS`)
  if ((policy.max_concurrent ?? 0) > 0) policyTags.push(`并发 ${policy.max_concurrent}`)
  if ((policy.priority ?? 0) !== 0) policyTags.push(`优先级 ${(policy.priority ?? 0) > 0 ? "+" : ""}${policy.priority}`)

  const streamMode = inst.stream_mode || "auto"
  const streamChipClass = streamMode === "redirect"
    ? "bg-teal-500/12 text-teal-600 dark:text-teal-400"
    : streamMode === "proxy"
      ? "bg-warning/12 text-warning"
      : "bg-primary/10 text-primary"

  const canOpenFiles = Boolean(onOpenFiles && inst.enabled && !isUnconfigured && inst.name?.trim())

  return (
    <div
      onClick={e => {
        if (!onOpenFiles) return
        if (shouldIgnoreCardClick(e.target, e.currentTarget)) return
        if (canOpenFiles) {
          onOpenFiles()
        } else {
          onOpenDrawer("config")
        }
      }}
      className={`relative flex flex-col gap-2.5 rounded-2xl border p-3 transition-all ${
        !inst.enabled
          ? "border-destructive/35 bg-destructive/5"
          : isUnconfigured
            ? "border-dashed border-border bg-muted/20"
            : "border-border/80 bg-card shadow-xs hover:border-primary/45 hover:shadow-sm"
      } ${onOpenFiles ? "cursor-pointer" : ""}`}
    >
      {/* Row 1: Identity + Status + Quick Actions */}
      <div className="flex items-start justify-between gap-2">
        <div className="flex min-w-0 flex-1 items-center gap-2.5">
          <div className={`grid h-8 w-8 shrink-0 place-items-center rounded-lg text-[11px] font-bold text-white ${getDriverBadgeColor(pType)}`}>
            {getDriverShort(pType, manifest.display_name)}
          </div>
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-1.5">
              <span
                className="max-w-[165px] truncate text-left text-[13.5px] font-semibold text-foreground"
                title={canOpenFiles ? "点击卡片进入文件夹" : "点击完成配置"}
              >
                {inst.name || `插件实例 #${index + 1}`}
              </span>
              <span className="inline-flex h-[17px] items-center rounded-full bg-muted px-1.5 font-mono text-[10px] font-medium text-muted-foreground">
                {manifest.display_name || pType}
              </span>
              {!inst.enabled ? (
                <span className="inline-flex h-[17px] items-center rounded-full bg-destructive/12 px-1.5 text-[10px] font-semibold text-destructive">
                  已禁用
                </span>
              ) : isUnconfigured ? (
                <span className="inline-flex h-[17px] items-center rounded-full bg-warning/12 px-1.5 text-[10px] font-semibold text-warning">
                  待配置
                </span>
              ) : testResult?.ok ? (
                <span className="inline-flex h-[17px] items-center gap-1 rounded-full bg-success/12 px-1.5 text-[10px] font-semibold text-success">
                  <CheckCircle2 className="h-2.5 w-2.5" />
                  已连通
                </span>
              ) : testResult && !testResult.ok ? (
                <span className="inline-flex h-[17px] items-center rounded-full bg-destructive/12 px-1.5 text-[10px] font-semibold text-destructive">
                  异常
                </span>
              ) : descriptor && !descriptor.running ? (
                <span className="inline-flex h-[17px] items-center rounded-full bg-warning/12 px-1.5 text-[10px] font-semibold text-warning">
                  驱动离线
                </span>
              ) : null}
            </div>
            <div className="mt-0.5 truncate text-[11px] text-muted-foreground">
              {testResult
                ? testResult.message
                : `${descriptor?.running ? `驱动在线 v${manifest.version}` : (descriptor ? "驱动未运行" : `v${manifest.version}`)} · ${STREAM_MODE_LABELS[streamMode] || streamMode}`}
            </div>
          </div>
        </div>

        <div className="flex shrink-0 items-center gap-1 sm:gap-0.5">
          {canOpenFiles && (
            <Button
              variant="ghost"
              size="icon-sm"
              className="h-7 w-7 text-muted-foreground hover:text-primary sm:h-6 sm:w-6"
              title="浏览该存储文件夹"
              onClick={onOpenFiles}
            >
              <FolderOpen className="h-3.5 w-3.5" />
            </Button>
          )}
          <Button
            variant="ghost"
            size="icon-sm"
            className="h-7 w-7 sm:h-6 sm:w-6"
            disabled={isTesting}
            title="测试连接"
            onClick={onTest}
          >
            {isTesting ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <PlugZap className="h-3.5 w-3.5" />}
          </Button>
          <Button
            variant="ghost"
            size="icon-sm"
            className="h-7 w-7 sm:h-6 sm:w-6"
            title="配置参数与宿主策略"
            onClick={() => onOpenDrawer("config")}
          >
            <Settings className="h-3.5 w-3.5" />
          </Button>
          <Switch
            checked={inst.enabled}
            onCheckedChange={onToggleEnabled}
            className="mx-0.5 scale-75"
          />
          <Button
            variant="ghost"
            size="icon-sm"
            className="hidden h-6 w-6 text-muted-foreground hover:bg-destructive/10 hover:text-destructive sm:inline-flex"
            title="删除该实例"
            onClick={onRemove}
          >
            <Trash2 className="h-3.5 w-3.5" />
          </Button>
        </div>
      </div>

      {/* Row 2: Clean Endpoint / Credential Summary Strip */}
      <div className="flex min-w-0 items-center justify-between gap-2 rounded-lg bg-muted/45 px-2.5 py-1.5 text-[11px] text-muted-foreground">
        <span className="min-w-0 truncate font-mono">
          {needsUrl
            ? (inst.base_url?.trim() ? `${inst.base_url.trim()} · ${inst.root_path || "/"}` : "尚未填写服务地址 Base URL")
            : (hasSecret ? `凭据已配置 · ${inst.root_path || "/"}` : `路径 ${inst.root_path || "/"} · 点击配置填写凭据`)}
        </span>
        <span className={`shrink-0 rounded-full px-2 py-0.5 text-[10px] font-semibold ${streamChipClass}`}>
          {STREAM_MODE_LABELS[streamMode] || streamMode}
        </span>
      </div>

      {/* Row 3: Host Policy Summary Tags + Quick Plugin Actions */}
      <div className="flex flex-wrap items-center justify-between gap-1.5">
        <div className="flex flex-wrap items-center gap-1">
          {policyTags.length > 0 ? (
            policyTags.map(tag => (
              <span key={tag} className="inline-flex h-[19px] items-center rounded-md bg-muted/60 px-1.5 text-[10.5px] text-muted-foreground tabular-nums">
                {tag}
              </span>
            ))
          ) : (
            <button
              type="button"
              onClick={() => onOpenDrawer("policy")}
              className="inline-flex h-[19px] items-center rounded-md bg-muted/50 px-1.5 text-[10.5px] text-muted-foreground transition-colors hover:text-foreground"
            >
              默认不限流
            </button>
          )}
          {inst.use_proxy && (
            <span className="inline-flex h-[19px] items-center rounded-md bg-primary/10 px-1.5 text-[10.5px] text-primary">
              系统代理
            </span>
          )}
          {inst.insecure_tls && (
            <span className="inline-flex h-[19px] items-center rounded-md bg-warning/10 px-1.5 text-[10.5px] text-warning">
              忽略 TLS
            </span>
          )}
        </div>

        <div className="flex flex-wrap items-center gap-1">
          {manifest.ui_entry?.entry_path && (
            <Button
              variant="ghost"
              size="xs"
              className="h-6 px-1.5 text-[11px]"
              onClick={() =>
                onOpenSandbox({
                  pluginId: pType,
                  instanceId: inst.id,
                  manifest,
                  title: `${inst.name || manifest.display_name} · ${manifest.ui_entry?.title || "插件界面"}`,
                })
              }
            >
              <AppWindow className="h-3 w-3" />
              {manifest.ui_entry.title || "界面"}
            </Button>
          )}
          {(manifest.auth_flows ?? []).map(flow => (
            <Button
              key={flow.id}
              variant="outline"
              size="xs"
              className="h-6 border-primary/30 bg-primary/10 px-2 text-[11px] text-primary hover:bg-primary/15"
              onClick={() => onStartAuth(pType, flow)}
            >
              <KeyRound className="h-3 w-3" />
              {flow.title}
            </Button>
          ))}
          {(manifest.actions ?? []).map(act => {
            const actKey = `${inst.id}:${act.id}`
            const busy = runningActionKey === actKey
            return (
              <Button
                key={act.id}
                variant="outline"
                size="xs"
                disabled={busy}
                className="h-6 bg-background/60 px-2 text-[11px]"
                onClick={() => onRunAction(inst, act)}
              >
                {busy ? <Loader2 className="h-3 w-3 animate-spin" /> : <Play className="h-3 w-3" />}
                {act.title}
              </Button>
            )
          })}
        </div>
      </div>

      {/* Row 4: Footer — Load Balance Switch + Compact Emby User Bindings */}
      <div className="mt-auto flex flex-wrap items-center justify-between gap-2 border-t border-border/70 pt-2">
        <label className="flex cursor-pointer items-center gap-1.5 select-none">
          <Switch
            checked={Boolean(policy.load_balance_enabled)}
            onCheckedChange={onToggleLoadBalance}
            className="scale-90"
          />
          <span className="text-[11.5px] text-muted-foreground">负载均衡</span>
        </label>

        <div
          ref={bindMenuOpen ? popoverContainerRef : undefined}
          className="relative flex flex-wrap items-center justify-end gap-1"
        >
          {boundUsers.map(user => (
            <span
              key={user.id}
              className="inline-flex h-[21px] items-center gap-1 rounded-full bg-sky-500/12 px-2 text-[11px] font-semibold text-sky-600 dark:text-sky-400"
            >
              <span>{user.name || user.id}</span>
              <button
                type="button"
                onClick={() => onRemoveEmbyBinding(user.id)}
                aria-label={`解除 ${user.name || user.id} 的绑定`}
                className="opacity-70 transition-opacity hover:text-destructive hover:opacity-100"
              >
                <X className="h-3 w-3" />
              </button>
            </span>
          ))}
          <button
            type="button"
            onClick={onToggleBindMenu}
            className="inline-flex h-[21px] items-center gap-0.5 rounded-full border border-dashed border-border px-2 text-[11px] text-muted-foreground transition-colors hover:border-primary/40 hover:bg-primary/10 hover:text-primary"
          >
            <Plus className="h-3 w-3" />
            绑定 Emby
          </button>

          {bindMenuOpen && (
            <div data-stop-card-click="true" className="absolute bottom-full left-0 z-30 mb-1.5 w-44 max-w-[calc(100vw-3rem)] rounded-xl border border-border bg-card p-1.5 shadow-xl sm:right-0 sm:left-auto">
              {availableUsers.length > 0 ? (
                <div className="flex max-h-48 flex-col gap-0.5 overflow-y-auto">
                  {availableUsers.map(u => {
                    const label = u.display_name || u.emby_user_name || u.emby_user_id
                    return (
                      <button
                        key={u.emby_user_id}
                        type="button"
                        onClick={() => {
                          onAddEmbyBinding(u.emby_user_id)
                          onCloseBindMenu()
                        }}
                        className="flex items-center justify-between rounded-lg px-2 py-1.5 text-left text-xs text-foreground transition-colors hover:bg-primary/10 hover:text-primary"
                      >
                        <span className="truncate">{label}</span>
                        <span className="shrink-0 text-[10px] text-muted-foreground">绑定</span>
                      </button>
                    )
                  })}
                </div>
              ) : (
                <div className="px-2 py-1.5 text-[11px] text-muted-foreground">
                  {embyUsers.length === 0 ? "未加载到 Emby 用户" : "所有 Emby 用户均已绑定"}
                </div>
              )}
            </div>
          )}
        </div>
      </div>
    </div>
  )
}
