import { FolderSearch } from "lucide-react"
import PluginSchemaForm from "@/components/PluginSchemaForm"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Badge } from "@/components/ui/badge"
import { Switch } from "@/components/ui/switch"
import { isUnifiedLuxSpa } from "@/lib/utils"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import {
  DOWNLOADER_TOP_LEVEL_KEYS,
  type DownloaderFormState,
} from "./downloaderPanelUtils"
import type {
  DownloaderPathDetectResult,
  PluginDescriptor,
  PluginSchemaField,
} from "./types"

export function DownloaderPickerDialog({
  open,
  plugins,
  onOpenChange,
  onSelectPlugin,
}: {
  open: boolean
  plugins: PluginDescriptor[]
  onOpenChange: (open: boolean) => void
  onSelectPlugin: (desc: PluginDescriptor) => void
}) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <DialogTitle>添加下载器</DialogTitle>
          <DialogDescription>选择下载器类型并填写连接信息</DialogDescription>
        </DialogHeader>
        <div className="grid gap-3 sm:grid-cols-2">
          {plugins.map(desc => {
            const isQB = desc.id === "qbittorrent"
            return (
              <button
                key={desc.id}
                type="button"
                onClick={() => {
                  onOpenChange(false)
                  onSelectPlugin(desc)
                }}
                className="flex flex-col items-start rounded-xl border border-border bg-card p-3.5 text-left transition-all hover:border-primary hover:bg-primary/5 cursor-pointer"
              >
                <div
                  className={`flex h-9 w-9 items-center justify-center rounded-xl text-xs font-bold ${
                    isQB
                      ? "bg-emerald-500/12 text-emerald-600 dark:text-emerald-400"
                      : "bg-amber-500/12 text-amber-600 dark:text-amber-400"
                  }`}
                >
                  {isQB ? "qB" : "TR"}
                </div>
                <div className="mt-2.5 flex items-center gap-1.5">
                  <span className="text-xs font-semibold text-foreground">{desc.manifest.display_name || desc.id}</span>
                  <Badge variant={desc.running ? "success" : "outline"} className="px-1.5 py-0 text-[10px]">
                    {desc.running ? `v${desc.manifest.version}` : "待启动"}
                  </Badge>
                </div>
                <p className="mt-1 text-[11px] text-muted-foreground">
                  支持挑集下载、整包扩选、换源与同盘硬链
                </p>
              </button>
            )
          })}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)}>取消</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export function DownloaderEditDialog({
  open,
  editingIsNew,
  form,
  activeDesc,
  detectResult,
  saving,
  testing,
  detecting,
  onOpenChange,
  onFormChange,
  onNotifyInfo,
  onTestDraft,
  onDetectDraftPath,
  onSave,
}: {
  open: boolean
  editingIsNew: boolean
  form: DownloaderFormState | null
  activeDesc?: PluginDescriptor
  detectResult: DownloaderPathDetectResult | null
  saving: boolean
  testing: boolean
  detecting: boolean
  onOpenChange: (open: boolean) => void
  onFormChange: (updater: (prev: DownloaderFormState | null) => DownloaderFormState | null) => void
  onNotifyInfo: (text: string) => void
  onTestDraft: () => void
  onDetectDraftPath: () => void
  onSave: () => void
}) {
  const renderSchemaField = (field: PluginSchemaField) => {
    if (!form) return null
    const isTop = DOWNLOADER_TOP_LEVEL_KEYS.has(field.key)
    const rawVal = isTop ? (form as Record<string, unknown>)[field.key] : form.extra[field.key]
    const setVal = (v: unknown) => {
      if (isTop) {
        onFormChange(prev => (prev ? { ...prev, [field.key]: v } : prev))
      } else {
        onFormChange(prev => (prev ? { ...prev, extra: { ...prev.extra, [field.key]: v } } : prev))
      }
    }
    return (
      <div key={field.key} className="space-y-1">
        <Label className="text-xs">
          {field.label}
          {field.required && <span className="ml-0.5 text-rose-500">*</span>}
        </Label>
        <Input
          type={field.type === "password" ? "password" : field.type === "number" ? "number" : "text"}
          placeholder={field.placeholder}
          value={rawVal === undefined || rawVal === null ? "" : String(rawVal)}
          onChange={e => setVal(field.type === "number" ? Number(e.target.value) : e.target.value)}
        />
        {field.help && <p className="text-[11px] text-muted-foreground">{field.help}</p>}
      </div>
    )
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-lg max-h-[85vh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle className="text-base">
            {editingIsNew ? `新增 ${activeDesc?.manifest.display_name || form?.type || ""}` : `编辑下载器：${form?.name}`}
          </DialogTitle>
          <DialogDescription className="text-xs">
            所有下载器凭证保存在本机配置中，Hexgate 通过宿主连接池统一调度
          </DialogDescription>
        </DialogHeader>
        {form && (
          <div className="space-y-3 py-1">
            <div className="flex items-center justify-between rounded-md border border-border px-3 py-2">
              <Label className="text-xs">启用此下载器实例</Label>
              <Switch checked={form.enabled} onCheckedChange={v => onFormChange(prev => (prev ? { ...prev, enabled: v } : prev))} />
            </div>
            <label className="flex cursor-pointer items-center justify-between gap-3 rounded-md border border-border px-3 py-2">
              <div>
                <div className="text-xs font-medium text-foreground">使用系统代理</div>
                <div className="text-[11px] text-muted-foreground">
                  {isUnifiedLuxSpa()
                    ? "默认直连；开启后连接该下载器时走 Lux「服务器设置 → 媒体服务 → 网络代理设置」"
                    : "默认直连；开启后连接该下载器时走「系统设置 → 出站 HTTP 代理」"}
                </div>
              </div>
              <Switch checked={form.use_proxy} onCheckedChange={v => onFormChange(prev => (prev ? { ...prev, use_proxy: v } : prev))} />
            </label>
            <div className="space-y-1">
              <Label className="text-xs">实例名称 *</Label>
              <Input value={form.name} onChange={e => onFormChange(prev => (prev ? { ...prev, name: e.target.value } : prev))} />
            </div>
            {activeDesc?.manifest.settings_schema && activeDesc.manifest.settings_schema.sections.length > 0 ? (
              <PluginSchemaForm
                pluginId={form.type}
                instanceId={form.id || undefined}
                schema={activeDesc.manifest.settings_schema}
                values={{
                  ...form.extra,
                  base_url: form.base_url,
                  username: form.username,
                  password: form.password,
                  insecure_tls: form.insecure_tls,
                  use_proxy: form.use_proxy,
                }}
                savedSecretKeys={!editingIsNew && form.password ? ["password"] : []}
                onChange={nextVals => {
                  onFormChange(prev => {
                    if (!prev) return prev
                    const nextExtra: Record<string, unknown> = { ...prev.extra }
                    let nextBaseURL = prev.base_url
                    let nextUsername = prev.username
                    let nextPassword = prev.password
                    let nextInsecure = prev.insecure_tls
                    let nextUseProxy = prev.use_proxy
                    for (const [k, v] of Object.entries(nextVals)) {
                      if (k === "base_url") nextBaseURL = String(v ?? "")
                      else if (k === "username") nextUsername = String(v ?? "")
                      else if (k === "password") nextPassword = String(v ?? "")
                      else if (k === "insecure_tls") nextInsecure = Boolean(v)
                      else if (k === "use_proxy") nextUseProxy = Boolean(v)
                      else nextExtra[k] = v
                    }
                    return {
                      ...prev,
                      base_url: nextBaseURL,
                      username: nextUsername,
                      password: nextPassword,
                      insecure_tls: nextInsecure,
                      use_proxy: nextUseProxy,
                      extra: nextExtra,
                    }
                  })
                }}
              />
            ) : (
              (activeDesc?.manifest.config_schema?.fields || []).map(renderSchemaField)
            )}
            {detectResult && (
              <div
                className={`space-y-1.5 rounded-md border p-2.5 text-xs ${
                  detectResult.detected
                    ? "border-emerald-500/40 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300"
                    : "border-amber-500/40 bg-amber-500/10 text-amber-800 dark:text-amber-300"
                }`}
              >
                <div className="flex flex-wrap items-center justify-between gap-1.5 font-medium">
                  <span>{detectResult.detected ? "路径自动匹配成功" : "未自动命中容器目录"}</span>
                  <Badge variant="outline" className="text-[10px]">
                    {detectResult.method === "hash_probe"
                      ? "反向哈希探针"
                      : detectResult.method === "fingerprint"
                        ? "已完成文件指纹"
                        : "候选目录推荐"}
                  </Badge>
                </div>
                <p className="text-[11px] leading-relaxed">{detectResult.message}</p>
                {detectResult.detected && detectResult.remote_save_path && (
                  <p className="break-all font-mono text-[11px]">
                    {detectResult.remote_save_path} → {detectResult.local_save_path || detectResult.remote_save_path}
                    {detectResult.same_path ? "（同路径已自动留空）" : "（已自动回填）"}
                  </p>
                )}
                {!detectResult.detected && detectResult.candidates && detectResult.candidates.length > 0 && (
                  <div className="space-y-1 pt-1">
                    <p className="text-[11px] font-medium">点击以下已挂载目录可直接填入「本机对应路径」：</p>
                    <div className="flex flex-wrap gap-1.5">
                      {detectResult.candidates.map(cand => (
                        <button
                          key={cand.local_path}
                          type="button"
                          className="rounded border border-border bg-background px-2 py-0.5 font-mono text-[11px] transition-colors hover:border-primary hover:text-primary"
                          title={cand.reason || cand.local_path}
                          onClick={() => {
                            onFormChange(prev => {
                              if (!prev) return prev
                              const remote = String(prev.extra.default_save_path || detectResult.remote_save_path || "")
                                .trim()
                                .replace(/\/+$/, "")
                              const same = remote !== "" && remote === cand.local_path.replace(/\/+$/, "")
                              return {
                                ...prev,
                                extra: {
                                  ...prev.extra,
                                  default_save_path: remote || detectResult.remote_save_path || "",
                                  local_save_path: same ? "" : cand.local_path,
                                },
                              }
                            })
                            onNotifyInfo(`已填入本机对应路径：${cand.local_path}`)
                          }}
                        >
                          {cand.local_path}
                        </button>
                      ))}
                    </div>
                  </div>
                )}
              </div>
            )}
          </div>
        )}
        <DialogFooter className="gap-2">
          <Button variant="outline" size="sm" onClick={onTestDraft} disabled={testing || detecting || saving}>
            {testing ? "测试中..." : "测试连接"}
          </Button>
          <Button variant="outline" size="sm" onClick={onDetectDraftPath} disabled={detecting || testing || saving}>
            <FolderSearch className={`mr-1 h-3.5 w-3.5 ${detecting ? "animate-pulse" : ""}`} />
            {detecting ? "匹配中..." : "自动匹配路径"}
          </Button>
          <Button size="sm" onClick={onSave} disabled={saving || detecting}>
            {saving ? "保存中..." : "保存配置"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
