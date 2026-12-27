import { useCallback, useEffect, useRef, useState } from "react"
import {
  BookOpen,
  Code2,
  Download,
  FlaskConical,
  KeyRound,
  RotateCcw,
  Trash2,
  Upload,
} from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { Textarea } from "@/components/ui/textarea"

interface SettingField {
  key: string
  label: string
  type?: string
  secret?: boolean
  required?: boolean
  placeholder?: string
  default?: string
  help?: string
}

export interface CustomPTAdapterView {
  id: string
  name: string
  version: string
  description: string
  enabled: boolean
  domains: string[]
  network_domains?: string[]
  credential_domains?: string[]
  operations: string[]
  settings_fields?: SettingField[]
  settings?: Record<string, string>
  secret_set_keys?: string[]
  has_rollback: boolean
  previous_version?: string
  updated_at?: string
}

interface PreviewItem {
  torrent_id: string
  title: string
  subtitle?: string
  size_bytes?: number
  seeders?: number
  free?: boolean
  hr?: boolean
}

interface PreviewResult {
  ok: boolean
  operation: string
  duration_ms: number
  count?: number
  items?: PreviewItem[]
  profile?: {
    username?: string
    user_level?: string
    ratio?: number
    bonus?: number
    unread_messages?: number
  }
  error?: string
}

function formatBytesShort(n?: number): string {
  if (!n || n <= 0) return "-"
  const units = ["B", "KB", "MB", "GB", "TB"]
  let v = n
  let idx = 0
  while (v >= 1024 && idx < units.length - 1) {
    v /= 1024
    idx += 1
  }
  return `${v.toFixed(idx >= 2 ? 2 : 0)} ${units[idx]}`
}

export default function CustomSiteAdapterDialog({
  open,
  onOpenChange,
  onCreateInstanceFromAdapter,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  onCreateInstanceFromAdapter?: (adapter: CustomPTAdapterView) => void
}) {
  const { toast } = useToast()
  const fileInputRef = useRef<HTMLInputElement | null>(null)
  const [adapters, setAdapters] = useState<CustomPTAdapterView[]>([])
  const [loading, setLoading] = useState(false)
  const [importOpen, setImportOpen] = useState(false)
  const [importText, setImportText] = useState("")
  const [importing, setImporting] = useState(false)

  // Settings panel state
  const [settingsTarget, setSettingsTarget] = useState<CustomPTAdapterView | null>(null)
  const [settingsDraft, setSettingsDraft] = useState<Record<string, string>>({})
  const [savingSettings, setSavingSettings] = useState(false)

  // Safe preview panel state
  const [previewTarget, setPreviewTarget] = useState<CustomPTAdapterView | null>(null)
  const [previewOp, setPreviewOp] = useState("latest")
  const [previewQuery, setPreviewQuery] = useState("")
  const [previewBaseURL, setPreviewBaseURL] = useState("")
  const [previewCookie, setPreviewCookie] = useState("")
  const [previewAPIKey, setPreviewAPIKey] = useState("")
  const [previewing, setPreviewing] = useState(false)
  const [previewResult, setPreviewResult] = useState<PreviewResult | null>(null)

  const loadAdapters = useCallback(async () => {
    setLoading(true)
    try {
      const res = await apiFetch("/api/pt/custom-adapters")
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "加载自定义适配包失败")
      setAdapters(Array.isArray(data.adapters) ? data.adapters : [])
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setLoading(false)
    }
  }, [toast])

  useEffect(() => {
    if (open) {
      void loadAdapters()
    }
  }, [open, loadAdapters])

  const handleDownloadAIGuide = async () => {
    try {
      const res = await apiFetch("/api/pt/custom-adapters/ai-instructions?format=json")
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "下载 AI 适配说明失败")
      const blob = new Blob([data.content || ""], { type: "text/markdown;charset=utf-8" })
      const url = URL.createObjectURL(blob)
      const a = document.createElement("a")
      a.href = url
      a.download = data.filename || "Hexgate-自定义站点-AI适配说明.md"
      document.body.appendChild(a)
      a.click()
      a.remove()
      URL.revokeObjectURL(url)
      toast({ variant: "success", text: "已下载《AI 适配说明》，可直接发给大模型生成站点适配包" })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err) })
    }
  }

  const handleFilePick = async (file?: File) => {
    if (!file) return
    try {
      const text = await file.text()
      setImportText(text)
      setImportOpen(true)
    } catch {
      toast({ variant: "error", text: "读取本地 JSON 文件失败" })
    }
  }

  const handleImportSubmit = async () => {
    const raw = importText.trim()
    if (!raw) {
      toast({ variant: "error", text: "请先粘贴或选择 .hexgate-site.json 内容" })
      return
    }
    setImporting(true)
    try {
      const res = await apiFetch("/api/pt/custom-adapters", {
        method: "POST",
        body: JSON.stringify({ package_json: raw }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "导入失败")
      toast({ variant: "success", text: data.message || "导入成功" })
      setImportText("")
      setImportOpen(false)
      await loadAdapters()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setImporting(false)
    }
  }

  const handleToggleEnabled = async (adapter: CustomPTAdapterView, enabled: boolean) => {
    try {
      const res = await apiFetch(`/api/pt/custom-adapters/${encodeURIComponent(adapter.id)}/enabled`, {
        method: "PUT",
        body: JSON.stringify({ enabled }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "切换状态失败")
      toast({ variant: "success", text: enabled ? `已启用 ${adapter.name}` : `已停用 ${adapter.name}` })
      await loadAdapters()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err) })
    }
  }

  const handleRollback = async (adapter: CustomPTAdapterView) => {
    try {
      const res = await apiFetch(`/api/pt/custom-adapters/${encodeURIComponent(adapter.id)}/rollback`, {
        method: "POST",
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "回退失败")
      toast({ variant: "success", text: data.message || "已回退上一版本" })
      await loadAdapters()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err) })
    }
  }

  const handleExport = async (adapter: CustomPTAdapterView) => {
    try {
      const res = await apiFetch(`/api/pt/custom-adapters/${encodeURIComponent(adapter.id)}/export`)
      if (!res.ok) {
        const d = await res.json().catch(() => ({}))
        throw new Error(d.error || "导出失败")
      }
      const text = await res.text()
      const blob = new Blob([text], { type: "application/json;charset=utf-8" })
      const url = URL.createObjectURL(blob)
      const a = document.createElement("a")
      a.href = url
      a.download = `${adapter.id}.hexgate-site.json`
      document.body.appendChild(a)
      a.click()
      a.remove()
      URL.revokeObjectURL(url)
      toast({ variant: "success", text: "已导出纯净适配包（不含本机密钥与 Cookie）" })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err) })
    }
  }

  const handleDelete = async (adapter: CustomPTAdapterView) => {
    try {
      const res = await apiFetch(`/api/pt/custom-adapters/${encodeURIComponent(adapter.id)}`, {
        method: "DELETE",
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "删除失败")
      toast({ variant: "success", text: `已删除适配包 ${adapter.name}` })
      if (previewTarget?.id === adapter.id) setPreviewTarget(null)
      if (settingsTarget?.id === adapter.id) setSettingsTarget(null)
      await loadAdapters()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err) })
    }
  }

  const openSettings = (adapter: CustomPTAdapterView) => {
    setSettingsTarget(adapter)
    setPreviewTarget(null)
    const draft: Record<string, string> = {}
    for (const f of adapter.settings_fields || []) {
      draft[f.key] = f.secret ? "" : adapter.settings?.[f.key] ?? f.default ?? ""
    }
    setSettingsDraft(draft)
  }

  const handleSaveSettings = async () => {
    if (!settingsTarget) return
    setSavingSettings(true)
    try {
      const res = await apiFetch(`/api/pt/custom-adapters/${encodeURIComponent(settingsTarget.id)}/settings`, {
        method: "PUT",
        body: JSON.stringify({ settings: settingsDraft }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "保存参数失败")
      toast({ variant: "success", text: data.message || "参数已保存" })
      setSettingsTarget(null)
      await loadAdapters()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setSavingSettings(false)
    }
  }

  const openPreview = (adapter: CustomPTAdapterView) => {
    setPreviewTarget(adapter)
    setSettingsTarget(null)
    setPreviewResult(null)
    const allowed = (adapter.operations || []).filter(op => ["latest", "search", "rss", "profile"].includes(op))
    setPreviewOp(allowed[0] || "latest")
    setPreviewBaseURL(adapter.domains?.[0] ? `https://${adapter.domains[0]}` : "")
  }

  const handleRunPreview = async () => {
    if (!previewTarget) return
    setPreviewing(true)
    setPreviewResult(null)
    try {
      const res = await apiFetch(`/api/pt/custom-adapters/${encodeURIComponent(previewTarget.id)}/preview`, {
        method: "POST",
        body: JSON.stringify({
          operation: previewOp,
          query: previewQuery,
          base_url: previewBaseURL,
          cookie: previewCookie,
          api_key: previewAPIKey,
        }),
      })
      const data = (await res.json()) as PreviewResult
      setPreviewResult(data)
      if (!res.ok) {
        toast({ variant: "error", text: data.error || "安全预览执行失败" })
      }
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setPreviewing(false)
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-3xl max-h-[86vh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Code2 className="h-4 w-4 text-primary" />
            自定义 PT 站点脚本适配（Goja 沙箱 · AI 闭环）
          </DialogTitle>
          <DialogDescription>
            支持导入 <code className="rounded bg-muted px-1">.hexgate-site.json</code> 脚本适配非标 JSON/HTML 站点。脚本在严格沙箱运行，严禁自设凭据头，新导入默认停用，安全预览确认后再启用。
          </DialogDescription>
        </DialogHeader>

        <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
          <div className="flex flex-wrap items-center gap-2">
            <Button type="button" size="sm" onClick={() => setImportOpen(v => !v)}>
              <Upload className="mr-1.5 h-3.5 w-3.5" />
              {importOpen ? "收起导入框" : "粘贴 / 导入适配包"}
            </Button>
            <Button type="button" variant="outline" size="sm" onClick={() => fileInputRef.current?.click()}>
              选择本地 JSON
            </Button>
            <input
              ref={fileInputRef}
              type="file"
              accept=".json,application/json"
              className="hidden"
              onChange={e => {
                const file = e.target.files?.[0]
                void handleFilePick(file)
                e.target.value = ""
              }}
            />
          </div>
          <Button type="button" variant="outline" size="sm" onClick={() => void handleDownloadAIGuide()}>
            <BookOpen className="mr-1.5 h-3.5 w-3.5" />
            下载 AI 适配说明
          </Button>
        </div>

        {importOpen && (
          <div className="space-y-2.5 rounded-[16px] border border-border bg-muted/35 p-3.5">
            <Label className="text-xs font-medium">粘贴 .hexgate-site.json（format_version: 1）</Label>
            <Textarea
              rows={7}
              value={importText}
              onChange={e => setImportText(e.target.value)}
              placeholder='{"format_version": 1, "id": "example-pt", "name": "Example PT", "domains": ["example.org"], "operations": ["latest", "search"], "script": "function latest(ctx) { ... }"}'
              className="font-mono text-xs"
            />
            <div className="flex flex-wrap items-center justify-between gap-2">
              <span className="min-w-0 flex-1 text-[11px] text-muted-foreground">
                导入或替换同名 ID 后将默认停用，并自动保留旧版本以便回退。
              </span>
              <Button type="button" size="sm" className="shrink-0" disabled={importing} onClick={() => void handleImportSubmit()}>
                {importing ? "校验并导入中..." : "校验并导入"}
              </Button>
            </div>
          </div>
        )}

        {settingsTarget && (
          <div className="space-y-3 rounded-[16px] border border-primary/25 bg-card p-4">
            <div className="flex items-center justify-between">
              <div className="text-sm font-semibold">
                扩展参数与本机密钥：{settingsTarget.name}
              </div>
              <Button type="button" variant="ghost" size="sm" onClick={() => setSettingsTarget(null)}>
                关闭
              </Button>
            </div>
            {(settingsTarget.settings_fields || []).length === 0 ? (
              <p className="text-xs text-muted-foreground">该适配包未声明扩展参数。</p>
            ) : (
              <div className="grid gap-3 sm:grid-cols-2">
                {(settingsTarget.settings_fields || []).map(field => {
                  const isSet = field.secret && settingsTarget.secret_set_keys?.includes(field.key)
                  return (
                    <div key={field.key} className="space-y-1">
                      <Label className="text-xs">
                        {field.label}
                        {isSet && <span className="ml-1.5 text-[10px] text-emerald-500">（已配置，留空保持不变）</span>}
                      </Label>
                      <Input
                        type={field.secret ? "password" : "text"}
                        value={settingsDraft[field.key] ?? ""}
                        onChange={e => setSettingsDraft(prev => ({ ...prev, [field.key]: e.target.value }))}
                        placeholder={field.placeholder || (field.secret ? "输入新密钥以覆盖" : "")}
                      />
                    </div>
                  )
                })}
              </div>
            )}
            <div className="flex justify-end">
              <Button type="button" size="sm" disabled={savingSettings} onClick={() => void handleSaveSettings()}>
                {savingSettings ? "保存中..." : "保存参数"}
              </Button>
            </div>
          </div>
        )}

        {previewTarget && (
          <div className="space-y-3 rounded-[16px] border border-primary/25 bg-card p-4">
            <div className="flex items-center justify-between">
              <div className="text-sm font-semibold">
                只读安全预览：{previewTarget.name}（绝不触发下载）
              </div>
              <Button type="button" variant="ghost" size="sm" onClick={() => setPreviewTarget(null)}>
                关闭
              </Button>
            </div>
            <div className="grid gap-2.5 sm:grid-cols-3">
              <div className="space-y-1">
                <Label className="text-xs">预览动作</Label>
                <select
                  value={previewOp}
                  onChange={e => setPreviewOp(e.target.value)}
                  className="h-9 w-full rounded-[10px] border border-border bg-background px-2.5 text-xs"
                >
                  {(previewTarget.operations || [])
                    .filter(op => ["latest", "search", "rss", "profile"].includes(op))
                    .map(op => (
                      <option key={op} value={op}>{op}</option>
                    ))}
                </select>
              </div>
              <div className="space-y-1">
                <Label className="text-xs">关键词（search 可选）</Label>
                <Input value={previewQuery} onChange={e => setPreviewQuery(e.target.value)} placeholder="如 沙丘 / Dune" />
              </div>
              <div className="space-y-1">
                <Label className="text-xs">站点根地址</Label>
                <Input value={previewBaseURL} onChange={e => setPreviewBaseURL(e.target.value)} placeholder="https://example.org" />
              </div>
              <div className="space-y-1 sm:col-span-2">
                <Label className="text-xs">临时 Cookie（留空则自动复用同名已接入 PT 实例凭据）</Label>
                <Input type="password" value={previewCookie} onChange={e => setPreviewCookie(e.target.value)} placeholder="可选" />
              </div>
              <div className="space-y-1">
                <Label className="text-xs">临时 API Key（可选）</Label>
                <Input type="password" value={previewAPIKey} onChange={e => setPreviewAPIKey(e.target.value)} placeholder="可选" />
              </div>
            </div>
            <div className="flex justify-end">
              <Button type="button" size="sm" disabled={previewing} onClick={() => void handleRunPreview()}>
                <FlaskConical className="mr-1.5 h-3.5 w-3.5" />
                {previewing ? "沙箱执行中..." : "运行安全预览"}
              </Button>
            </div>

            {previewResult && (
              <div className="space-y-2 rounded-xl border border-border bg-muted/30 p-3 text-xs">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className={previewResult.ok ? "min-w-0 font-medium text-emerald-500" : "min-w-0 break-words font-medium text-destructive"}>
                    {previewResult.ok
                      ? `预览成功 · ${previewResult.operation} · ${previewResult.duration_ms} ms`
                      : `执行失败：${previewResult.error}`}
                  </span>
                  {previewResult.ok && typeof previewResult.count === "number" && (
                    <Badge variant="outline" className="shrink-0">返回 {previewResult.count} 条（上限 20）</Badge>
                  )}
                </div>
                {previewResult.ok && previewResult.profile && (
                  <div className="grid grid-cols-2 gap-2 pt-1 text-[11px] sm:grid-cols-4">
                    <div>用户：{previewResult.profile.username || "-"}</div>
                    <div>等级：{previewResult.profile.user_level || "-"}</div>
                    <div>分享率：{previewResult.profile.ratio ?? "-"}</div>
                    <div>魔力：{previewResult.profile.bonus ?? "-"}</div>
                  </div>
                )}
                {previewResult.ok && Array.isArray(previewResult.items) && previewResult.items.length > 0 && (
                  <div className="max-h-48 space-y-1.5 overflow-y-auto pt-1">
                    {previewResult.items.map((it, i) => (
                      <div key={`${it.torrent_id}-${i}`} className="flex items-center justify-between gap-2 rounded-lg border border-border/60 bg-card px-2.5 py-1.5">
                        <div className="min-w-0">
                          <div className="truncate font-medium text-foreground">{it.title}</div>
                          {it.subtitle && <div className="truncate text-[11px] text-muted-foreground">{it.subtitle}</div>}
                        </div>
                        <div className="flex shrink-0 items-center gap-1.5 text-[11px] text-muted-foreground">
                          {it.free && <Badge variant="success" className="text-[10px]">Free</Badge>}
                          <span>{formatBytesShort(it.size_bytes)}</span>
                          <span>S:{it.seeders ?? 0}</span>
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            )}
          </div>
        )}

        <div className="space-y-2.5 pt-1">
          {loading ? (
            <div className="py-8 text-center text-xs text-muted-foreground">正在加载自定义脚本适配包...</div>
          ) : adapters.length === 0 ? (
            <div className="rounded-[18px] border border-dashed border-border p-8 text-center text-xs text-muted-foreground">
              暂无自定义站点适配包。点击右上角「下载 AI 适配说明」发给大模型，即可生成可导入的非标站点脚本。
            </div>
          ) : (
            adapters.map(adapter => (
              <div
                key={adapter.id}
                className="flex flex-col gap-3 rounded-[18px] border border-border bg-card p-4 shadow-[var(--hg-shadow-card)] sm:flex-row sm:items-center sm:justify-between"
              >
                <div className="min-w-0 space-y-1">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="font-semibold text-sm text-foreground">{adapter.name}</span>
                    <Badge variant="outline" className="font-mono text-[10px]">{adapter.id}</Badge>
                    <Badge variant="blue" className="text-[10px]">v{adapter.version}</Badge>
                    <Badge variant={adapter.enabled ? "success" : "outline"} className="text-[10px]">
                      {adapter.enabled ? "已启用" : "已停用"}
                    </Badge>
                  </div>
                  {adapter.description && (
                    <p className="text-xs text-muted-foreground">{adapter.description}</p>
                  )}
                  <div className="flex flex-wrap items-center gap-1.5 text-[11px] text-muted-foreground">
                    <span className="break-all">域名：{adapter.domains.join(", ")}</span>
                    <span>·</span>
                    <span>能力：{adapter.operations.join(" / ")}</span>
                  </div>
                </div>
                <div className="flex flex-wrap items-center gap-1.5 shrink-0">
                  <Switch
                    checked={adapter.enabled}
                    onCheckedChange={checked => void handleToggleEnabled(adapter, checked)}
                    aria-label={`切换 ${adapter.name} 启用状态`}
                  />
                  <Button type="button" variant="outline" size="sm" className="h-7 px-2 text-xs" onClick={() => openPreview(adapter)}>
                    <FlaskConical className="mr-1 h-3 w-3" />
                    预览
                  </Button>
                  {(adapter.settings_fields || []).length > 0 && (
                    <Button type="button" variant="outline" size="sm" className="h-7 px-2 text-xs" onClick={() => openSettings(adapter)}>
                      <KeyRound className="mr-1 h-3 w-3" />
                      参数
                    </Button>
                  )}
                  {adapter.enabled && onCreateInstanceFromAdapter && (
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      className="h-7 px-2 text-xs"
                      onClick={() => onCreateInstanceFromAdapter(adapter)}
                    >
                      接入实例
                    </Button>
                  )}
                  {adapter.has_rollback && (
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      className="h-7 px-2 text-xs"
                      title={`回退到 v${adapter.previous_version || "上一版"}`}
                      onClick={() => void handleRollback(adapter)}
                    >
                      <RotateCcw className="mr-1 h-3 w-3" />
                      回退
                    </Button>
                  )}
                  <Button type="button" variant="ghost" size="sm" className="h-7 w-7 p-0" title="导出纯净 JSON" onClick={() => void handleExport(adapter)}>
                    <Download className="h-3.5 w-3.5" />
                  </Button>
                  <Button type="button" variant="ghost" size="sm" className="h-7 w-7 p-0 text-destructive" title="删除适配包" onClick={() => void handleDelete(adapter)}>
                    <Trash2 className="h-3.5 w-3.5" />
                  </Button>
                </div>
              </div>
            ))
          )}
        </div>
      </DialogContent>
    </Dialog>
  )
}
