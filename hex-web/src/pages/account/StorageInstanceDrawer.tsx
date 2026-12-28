import { createPortal } from "react-dom"
import {
  AppWindow,
  CheckCircle2,
  KeyRound,
  Loader2,
  Play,
  PlugZap,
  Plus,
  Trash2,
  X,
} from "lucide-react"
import PluginSchemaForm from "@/components/PluginSchemaForm"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { isUnifiedLuxSpa } from "@/lib/utils"
import {
  defaultPluginHostPolicy,
  normalizePluginType,
  type PluginActionSpec,
  type PluginAuthFlowSpec,
  type PluginDescriptor,
  type PluginHostPolicy,
  type PluginInstance,
  type PluginManifest,
} from "@/lib/config"
import type { EmbyUserAccount } from "./types"
import {
  createFallbackManifest,
  getDriverBadgeColor,
  getDriverShort,
  getSchemaFieldValue,
  STANDARD_INSTANCE_KEYS,
  STREAM_MODE_FULL_LABELS,
  type StorageDrawerState,
  type StorageSandboxTarget,
  type StorageTestResult,
} from "./storagePoolUtils"

interface StorageInstanceDrawerProps {
  drawerState: StorageDrawerState
  instance: PluginInstance
  manifest?: PluginManifest
  descriptor?: PluginDescriptor
  availablePlugins: PluginManifest[]
  embyUsers: EmbyUserAccount[]
  testResult?: StorageTestResult
  isTesting: boolean
  runningActionKey: string | null
  onClose: () => void
  onChangeSubTab: (subTab: "config" | "policy") => void
  onUpdateField: (key: string, value: unknown) => void
  onUpdateInstance: (updater: (cur: PluginInstance) => PluginInstance) => void
  onUpdatePolicy: <K extends keyof PluginHostPolicy>(key: K, value: PluginHostPolicy[K]) => void
  onAddEmbyBinding: (userID: string) => void
  onRemoveEmbyBinding: (userID: string) => void
  onRemove: () => void
  onTest: () => void
  onOpenSandbox: (target: StorageSandboxTarget) => void
  onStartAuth: (pluginId: string, flow: PluginAuthFlowSpec) => void
  onRunAction: (inst: PluginInstance, action: PluginActionSpec) => void
}

export default function StorageInstanceDrawer({
  drawerState,
  instance,
  manifest: providedManifest,
  descriptor,
  availablePlugins,
  embyUsers,
  testResult,
  isTesting,
  runningActionKey,
  onClose,
  onChangeSubTab,
  onUpdateField,
  onUpdateInstance,
  onUpdatePolicy,
  onAddEmbyBinding,
  onRemoveEmbyBinding,
  onRemove,
  onTest,
  onOpenSandbox,
  onStartAuth,
  onRunAction,
}: StorageInstanceDrawerProps) {
  const drawerType = normalizePluginType(instance.type) || "webdav"
  const manifest = providedManifest || createFallbackManifest(drawerType)
  const policy = instance.host_policy ?? defaultPluginHostPolicy
  const boundUsers = policy.bound_emby_users ?? []
  const availableUsers = embyUsers.filter(u => !boundUsers.some(b => b.id === u.emby_user_id))

  const hasSettingsSchema = Boolean(manifest.settings_schema && manifest.settings_schema.sections.length > 0)
  const schemaValues: Record<string, unknown> = {}
  const savedSecretKeys: string[] = []
  if (hasSettingsSchema && manifest.settings_schema) {
    for (const sec of manifest.settings_schema.sections) {
      for (const f of sec.fields) {
        const v = getSchemaFieldValue(instance, f)
        schemaValues[f.key] = v
        if ((f.secret || f.type === "password") && v !== undefined && String(v) !== "") {
          savedSecretKeys.push(f.key)
        }
      }
    }
  }

  return createPortal(
    <div className="fixed inset-0 z-[998]">
      <div
        className="absolute inset-0 bg-slate-950/35 backdrop-blur-[2px]"
        onClick={onClose}
      />
      <aside
        role="dialog"
        aria-label="网盘插件实例配置"
        className="fixed inset-0 z-10 flex w-full flex-col overflow-hidden border-l border-border bg-card shadow-2xl sm:inset-y-3 sm:right-3 sm:left-auto sm:w-[min(540px,calc(100vw-24px))] sm:rounded-2xl sm:border"
      >
        {/* Drawer Header */}
        <div className="pt-safe flex items-center justify-between gap-3 border-b border-border/80 px-4 py-3.5">
          <div className="flex min-w-0 items-center gap-2.5">
            <div className={`grid h-8 w-8 shrink-0 place-items-center rounded-lg text-[11px] font-bold text-white ${getDriverBadgeColor(drawerType)}`}>
              {getDriverShort(drawerType, manifest.display_name)}
            </div>
            <div className="min-w-0">
              <div className="truncate text-[14.5px] font-semibold text-foreground">
                {instance.name || `插件实例 #${drawerState.index + 1}`}
              </div>
              <div className="text-[11px] text-muted-foreground">
                {manifest.display_name || drawerType} v{manifest.version} · {descriptor?.running ? "UDS 驱动在线" : "驱动状态未知"}
              </div>
            </div>
          </div>
          <div className="flex shrink-0 items-center gap-2">
            <Switch
              checked={instance.enabled}
              onCheckedChange={v => onUpdateField("enabled", v)}
              className="scale-90"
            />
            <Button variant="ghost" size="icon-sm" onClick={onClose} aria-label="关闭抽屉">
              <X className="h-4 w-4" />
            </Button>
          </div>
        </div>

        {/* Sub-tab bar */}
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border/70 px-4 py-2.5">
          <SegmentedControl
            value={drawerState.subTab}
            options={[
              {
                value: "config",
                label: (
                  <>
                    <span className="sm:hidden">连接参数</span>
                    <span className="hidden sm:inline">连接与插件参数</span>
                  </>
                ),
              },
              {
                value: "policy",
                label: (
                  <>
                    <span className="sm:hidden">限流与绑定</span>
                    <span className="hidden sm:inline">宿主限流与绑定</span>
                  </>
                ),
              },
            ]}
            onChange={v => onChangeSubTab(v as "config" | "policy")}
          />
          {testResult && (
            <span className={`inline-flex shrink-0 items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium whitespace-nowrap ${
              testResult.ok
                ? "bg-success/12 text-success"
                : "bg-destructive/12 text-destructive"
            }`}>
              {testResult.ok && <CheckCircle2 className="h-3 w-3" />}
              {testResult.ok ? "已连通" : "测试失败"}
            </span>
          )}
        </div>

        {/* Drawer Body */}
        <div className="flex-1 space-y-4 overflow-y-auto px-4 py-4">
          {drawerState.subTab === "config" ? (
            <>
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label className="text-xs">实例名称（唯一标识）</Label>
                  <Input
                    value={instance.name}
                    onChange={e => onUpdateField("name", e.target.value)}
                    placeholder={`例如：${drawerType}-main`}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label className="text-xs">插件类型</Label>
                  <Select
                    value={drawerType}
                    onValueChange={v => {
                      const nextType = normalizePluginType(v) || v
                      const targetPlugin = availablePlugins.find(plug => plug.id === nextType)
                      const nextExtra: Record<string, unknown> = {}
                      for (const f of targetPlugin?.config_schema?.fields ?? []) {
                        if (f.default !== undefined && !STANDARD_INSTANCE_KEYS.has(f.key)) {
                          nextExtra[f.key] = f.default
                        }
                      }
                      onUpdateInstance(cur => ({
                        ...cur,
                        type: nextType,
                        id: `${nextType}-${Date.now().toString(36)}`,
                        extra: nextExtra,
                      }))
                    }}
                  >
                    <SelectTrigger><SelectValue /></SelectTrigger>
                    <SelectContent>
                      {availablePlugins.map(plug => (
                        <SelectItem key={plug.id} value={plug.id}>
                          {plug.display_name || plug.id}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>

                {!hasSettingsSchema &&
                  (manifest.config_schema?.fields ?? []).map(field => {
                    const rawVal = getSchemaFieldValue(instance, field)
                    if (field.type === "boolean") {
                      return (
                        <div key={field.key} className="sm:col-span-2">
                          <label className="flex cursor-pointer items-center justify-between rounded-xl bg-muted/40 px-3 py-2 text-xs">
                            <span>{field.label}</span>
                            <Switch
                              checked={Boolean(rawVal)}
                              onCheckedChange={v => onUpdateField(field.key, v)}
                            />
                          </label>
                        </div>
                      )
                    }
                    if (field.type === "select" && Array.isArray(field.options)) {
                      const validOptions = field.options.filter(opt => opt !== "")
                      const strVal = String(rawVal ?? field.default ?? validOptions[0] ?? "")
                      return (
                        <div key={field.key} className="space-y-1.5">
                          <Label className="text-xs">{field.label}</Label>
                          <Select value={strVal} onValueChange={v => onUpdateField(field.key, v)}>
                            <SelectTrigger><SelectValue /></SelectTrigger>
                            <SelectContent>
                              {validOptions.map(opt => (
                                <SelectItem key={opt} value={opt}>
                                  {field.key === "stream_mode" ? (STREAM_MODE_FULL_LABELS[opt] || opt) : opt}
                                </SelectItem>
                              ))}
                            </SelectContent>
                          </Select>
                        </div>
                      )
                    }
                    const inputType = field.type === "password" ? "password" : field.type === "number" ? "number" : "text"
                    const spanClass = field.key === "base_url" ? "sm:col-span-2" : ""
                    return (
                      <div key={field.key} className={`space-y-1.5 ${spanClass}`}>
                        <Label className="text-xs">
                          {field.label}
                          {field.required && <span className="ml-0.5 text-destructive">*</span>}
                        </Label>
                        <Input
                          type={inputType}
                          value={String(rawVal ?? "")}
                          onChange={e => onUpdateField(
                            field.key,
                            field.type === "number" ? Number(e.target.value || 0) : e.target.value,
                          )}
                          placeholder={field.placeholder || ""}
                          autoComplete={field.type === "password" ? "new-password" : "off"}
                        />
                        {field.help && <p className="text-[11px] text-muted-foreground">{field.help}</p>}
                      </div>
                    )
                  })}
              </div>

              {hasSettingsSchema && manifest.settings_schema && (
                <PluginSchemaForm
                  pluginId={drawerType}
                  instanceId={instance.id}
                  schema={manifest.settings_schema}
                  values={schemaValues}
                  savedSecretKeys={savedSecretKeys}
                  onChange={nextVals => {
                    onUpdateInstance(cur => {
                      const updated: PluginInstance = { ...cur, extra: { ...(cur.extra ?? {}) } }
                      for (const [k, v] of Object.entries(nextVals)) {
                        if (STANDARD_INSTANCE_KEYS.has(k)) {
                          ;(updated as unknown as Record<string, unknown>)[k] = v
                        } else {
                          updated.extra = { ...(updated.extra ?? {}), [k]: v }
                        }
                      }
                      return updated
                    })
                  }}
                />
              )}

              {drawerType !== "local" && (
                <label className="flex cursor-pointer items-center justify-between rounded-xl bg-muted/40 px-3 py-2.5">
                  <div>
                    <div className="text-xs font-semibold text-foreground">使用系统代理</div>
                    <div className="text-[11px] text-muted-foreground">
                      {isUnifiedLuxSpa()
                        ? "默认直连；开启后该存储插件请求走 Lux「服务器设置 → 媒体服务 → 网络代理设置」"
                        : "默认直连；开启后该存储插件请求走「系统设置 → 出站 HTTP 代理」"}
                    </div>
                  </div>
                  <Switch
                    checked={Boolean(instance.use_proxy)}
                    onCheckedChange={v => onUpdateField("use_proxy", v)}
                  />
                </label>
              )}

              {((manifest.auth_flows?.length ?? 0) > 0 || (manifest.actions?.length ?? 0) > 0 || manifest.ui_entry?.entry_path) && (
                <div className="space-y-2 border-t border-border/70 pt-3.5">
                  <h4 className="text-xs font-semibold text-foreground">插件认证与扩展操作</h4>
                  <div className="flex flex-wrap gap-1.5">
                    {manifest.ui_entry?.entry_path && (
                      <Button
                        variant="outline"
                        size="xs"
                        onClick={() =>
                          onOpenSandbox({
                            pluginId: drawerType,
                            instanceId: instance.id,
                            manifest,
                            title: `${instance.name || manifest.display_name} · ${manifest.ui_entry?.title || "插件界面"}`,
                          })
                        }
                      >
                        <AppWindow className="h-3.5 w-3.5" />
                        {manifest.ui_entry.title || "插件界面"}
                      </Button>
                    )}
                    {(manifest.auth_flows ?? []).map(flow => (
                      <Button
                        key={flow.id}
                        variant="outline"
                        size="xs"
                        className="border-primary/30 bg-primary/10 text-primary hover:bg-primary/15"
                        onClick={() => onStartAuth(drawerType, flow)}
                      >
                        <KeyRound className="h-3.5 w-3.5" />
                        {flow.title}
                      </Button>
                    ))}
                    {(manifest.actions ?? []).map(act => {
                      const actKey = `${instance.id}:${act.id}`
                      const busy = runningActionKey === actKey
                      return (
                        <Button
                          key={act.id}
                          variant="outline"
                          size="xs"
                          disabled={busy}
                          onClick={() => onRunAction(instance, act)}
                        >
                          {busy ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Play className="h-3.5 w-3.5" />}
                          {act.title}
                        </Button>
                      )
                    })}
                  </div>
                </div>
              )}
            </>
          ) : (
            <>
              <div className="space-y-3">
                <div>
                  <h4 className="text-[13px] font-semibold text-foreground">宿主统一流控（Hexgate 核心执行）</h4>
                  <p className="text-[11px] text-muted-foreground">与具体网盘插件解耦，统一约束 API 频率、取链并发与路由权重</p>
                </div>
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <div className="space-y-1">
                    <Label className="text-xs">元数据 API QPS（0=不限）</Label>
                    <Input
                      type="number"
                      step="0.1"
                      min="0"
                      value={policy.qps ?? 0}
                      onChange={e => onUpdatePolicy("qps", Math.max(0, Number(e.target.value) || 0))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label className="text-xs">取链 Download QPS（0=跟随全局）</Label>
                    <Input
                      type="number"
                      step="0.1"
                      min="0"
                      value={policy.download_qps ?? 0}
                      onChange={e => onUpdatePolicy("download_qps", Math.max(0, Number(e.target.value) || 0))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label className="text-xs">最大并发数（0=不限）</Label>
                    <Input
                      type="number"
                      min="0"
                      value={policy.max_concurrent ?? 0}
                      onChange={e => onUpdatePolicy("max_concurrent", Math.max(0, Math.floor(Number(e.target.value) || 0)))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label className="text-xs">调度优先级（越大越优先）</Label>
                    <Input
                      type="number"
                      value={policy.priority ?? 0}
                      onChange={e => onUpdatePolicy("priority", Math.floor(Number(e.target.value) || 0))}
                    />
                  </div>
                </div>

                <label className="flex cursor-pointer items-center justify-between rounded-xl bg-muted/40 px-3 py-2.5">
                  <div>
                    <div className="text-xs font-semibold text-foreground">加入多实例负载均衡</div>
                    <div className="text-[11px] text-muted-foreground">同库多存储源时按优先级与并发自动分流</div>
                  </div>
                  <Switch
                    checked={Boolean(policy.load_balance_enabled)}
                    onCheckedChange={v => onUpdatePolicy("load_balance_enabled", v)}
                  />
                </label>
              </div>

              <div className="space-y-2 border-t border-border/70 pt-4">
                <div>
                  <h4 className="text-[13px] font-semibold text-foreground">专属 Emby 用户路由绑定</h4>
                  <p className="text-[11px] text-muted-foreground">未绑定特定用户时按存储名或默认优先级路由</p>
                </div>
                <div className="flex flex-wrap gap-1.5">
                  {boundUsers.map(user => (
                    <span
                      key={user.id}
                      className="inline-flex h-6 items-center gap-1 rounded-full bg-sky-500/12 px-2.5 text-xs font-semibold text-sky-600 dark:text-sky-400"
                    >
                      <span>{user.name || user.id}</span>
                      <button
                        type="button"
                        onClick={() => onRemoveEmbyBinding(user.id)}
                        className="opacity-70 hover:text-destructive hover:opacity-100"
                        title="解除绑定"
                      >
                        <X className="h-3 w-3" />
                      </button>
                    </span>
                  ))}
                  {availableUsers.map(user => (
                    <button
                      key={user.emby_user_id}
                      type="button"
                      onClick={() => onAddEmbyBinding(user.emby_user_id)}
                      className="inline-flex h-6 items-center gap-1 rounded-full border border-dashed border-border px-2.5 text-xs text-muted-foreground transition-colors hover:border-primary/40 hover:bg-primary/10 hover:text-primary"
                    >
                      <Plus className="h-3 w-3" />
                      {user.display_name || user.emby_user_name || user.emby_user_id}
                    </button>
                  ))}
                  {boundUsers.length === 0 && availableUsers.length === 0 && (
                    <span className="text-xs text-muted-foreground">未加载到 Emby 用户</span>
                  )}
                </div>
              </div>
            </>
          )}

          {testResult && (
            <div className={`rounded-xl border px-3 py-2 text-xs ${
              testResult.ok
                ? "border-success/30 bg-success/10 text-success"
                : "border-destructive/30 bg-destructive/10 text-destructive"
            }`}>
              {testResult.message}
            </div>
          )}
        </div>

        {/* Drawer Footer */}
        <div className="flex flex-wrap items-center justify-between gap-2 border-t border-border/80 bg-muted/30 px-4 py-2.5 pb-[calc(0.625rem+env(safe-area-inset-bottom,0px))]">
          <Button
            variant="ghost"
            size="xs"
            onClick={onRemove}
            className="text-destructive hover:bg-destructive/10 hover:text-destructive"
          >
            <Trash2 className="h-3.5 w-3.5" />
            删除实例
          </Button>
          <div className="ml-auto flex items-center gap-1.5">
            <Button
              variant="outline"
              size="xs"
              disabled={isTesting}
              onClick={onTest}
              className="border-primary/30 bg-primary/10 text-primary hover:bg-primary/15"
            >
              {isTesting ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <PlugZap className="h-3.5 w-3.5" />}
              立即测试连接
            </Button>
            <Button size="xs" onClick={onClose}>
              完成
            </Button>
          </div>
        </div>
      </aside>
    </div>,
    document.body,
  )
}
