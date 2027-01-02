import { useEffect, useState } from "react"
import { AlertCircle, Loader2, RefreshCw } from "lucide-react"
import SlidePanel from "@/components/SlidePanel"
import RemoteFolderPicker from "@/components/RemoteFolderPicker"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { useToast } from "@/lib/toast"
import { apiFetch } from "@/lib/utils"
import {
  type ConfigData,
  defaultConfig,
  getErrorMessage,
  hasActiveCloudStorage,
  isStoragePluginInstance,
  listCloudDriverOptions,
  mergeDefaults,
  resolveCloudDriverOptionValue,
} from "@/lib/config"

type UploadTaskConfig = ConfigData["upload"]["tasks"][number]

const VIDEO_EXT_PRESET = [".mkv", ".mp4", ".avi", ".mov", ".wmv", ".flv", ".ts", ".m2ts", ".rmvb", ".webm", ".iso"]
const METADATA_EXT_PRESET = [".nfo", ".jpg", ".jpeg", ".png", ".webp", ".srt", ".ass", ".ssa", ".sub", ".sup", ".txt"]
const EXCLUDE_DIR_PRESET = ["BDMV", "CERTIFICATE", "@eaDir", "#recycle", "extrafanart", "extrathumbs"]

function parseExtInput(raw: string): string[] {
  const seen = new Set<string>()
  const out: string[] = []
  for (const token of raw.split(/[,;\s]+/)) {
    const trimmed = token.trim().toLowerCase()
    if (!trimmed) continue
    const ext = trimmed.startsWith(".") ? trimmed : `.${trimmed}`
    if (seen.has(ext)) continue
    seen.add(ext)
    out.push(ext)
  }
  return out
}

function parseDirRuleInput(raw: string): string[] {
  const seen = new Set<string>()
  const out: string[] = []
  for (const token of raw.split(/[,;\n\r]+/)) {
    const cleaned = token
      .trim()
      .replace(/\\/g, "/")
      .replace(/^\/+|\/+$/g, "")
    if (!cleaned || cleaned === ".") continue
    const segs = cleaned.split("/").map(s => s.trim()).filter(s => s && s !== ".")
    if (segs.length === 0 || segs.includes("..")) continue
    const rule = segs.join("/")
    const key = rule.toLowerCase()
    if (seen.has(key)) continue
    seen.add(key)
    out.push(rule)
  }
  return out
}

function parseCooldownMinutesInput(raw: string): number[] {
  const out: number[] = []
  for (const token of raw.split(/[,;\s]+/)) {
    const trimmed = token.trim()
    if (!trimmed) continue
    const num = Math.floor(Number(trimmed))
    if (!Number.isFinite(num) || num <= 0) continue
    out.push(Math.min(num, 24 * 60))
    if (out.length >= 10) break
  }
  return out
}

function normalizeRapidCooldownMode(mode?: string): "deferred" | "immediate" | "rapid_only" {
  switch ((mode || "").trim().toLowerCase()) {
    case "immediate":
    case "none":
    case "off":
    case "disabled":
      return "immediate"
    case "rapid_only":
    case "rapid-only":
    case "only_rapid":
      return "rapid_only"
    default:
      return "deferred"
  }
}

const emptyTask = (nextNumber: number): UploadTaskConfig => ({
  name: `上传任务 ${nextNumber}`,
  enabled: true,
  local_path: "",
  remote_path: "",
  conflict_mode: "skip",
  driver_name: "",
  watch: true,
  rapid_upload: true,
  generate_strm: false,
  strm_task_index: -1,
  include_exts: [],
  exclude_exts: [],
  exclude_dirs: [],
  delete_after_upload: false,
  rapid_cooldown_mode: "deferred",
  rapid_cooldown_minutes: [],
})

type UploadTaskDrawerProps = {
  open: boolean
  taskIndex: number | null // null = create new
  onClose: () => void
  onSaved: () => void
}

export default function UploadTaskDrawer({ open, taskIndex, onClose, onSaved }: UploadTaskDrawerProps) {
  const { toast } = useToast()
  const [config, setConfig] = useState<ConfigData>(defaultConfig)
  const [draft, setDraft] = useState<UploadTaskConfig>(() => emptyTask(1))
  const [includeExtsText, setIncludeExtsText] = useState("")
  const [excludeExtsText, setExcludeExtsText] = useState("")
  const [excludeDirsText, setExcludeDirsText] = useState("")
  const [cooldownMinutesText, setCooldownMinutesText] = useState("")
  const [loading, setLoading] = useState(false)
  const [loaded, setLoaded] = useState(false)
  const [loadError, setLoadError] = useState("")
  const [reloadTick, setReloadTick] = useState(0)
  const [saving, setSaving] = useState(false)

  useEffect(() => {
    if (!open) {
      setLoaded(false)
      setLoadError("")
      return
    }
    let active = true
    setLoading(true)
    setLoaded(false)
    setLoadError("")
    apiFetch("/api/config")
      .then(async r => {
        const data = await r.json().catch(() => ({}))
        if (!r.ok || !data?.data) throw new Error(data?.error || "加载配置失败")
        return mergeDefaults(data.data)
      })
      .then(merged => {
        if (!active) return
        setConfig(merged)
        if (taskIndex !== null && merged.upload.tasks[taskIndex]) {
          const existing = { ...merged.upload.tasks[taskIndex] }
          setDraft({
            ...existing,
            rapid_cooldown_mode: normalizeRapidCooldownMode(existing.rapid_cooldown_mode),
          })
          setIncludeExtsText((existing.include_exts ?? []).join(", "))
          setExcludeExtsText((existing.exclude_exts ?? []).join(", "))
          setExcludeDirsText((existing.exclude_dirs ?? []).join(", "))
          setCooldownMinutesText((existing.rapid_cooldown_minutes ?? []).join(", "))
        } else {
          setDraft(emptyTask(merged.upload.tasks.length + 1))
          setIncludeExtsText("")
          setExcludeExtsText("")
          setExcludeDirsText("")
          setCooldownMinutesText("")
        }
        setLoaded(true)
      })
      .catch(err => {
        if (!active) return
        const msg = getErrorMessage(err, "加载上传任务配置失败")
        setLoadError(msg)
        toast({ text: msg, variant: "error" })
      })
      .finally(() => {
        if (active) setLoading(false)
      })
    return () => { active = false }
  }, [open, taskIndex, reloadTick, toast])

  const driverOptions = listCloudDriverOptions(config)
  const customStorageNames = new Set(
    (config.plugins?.instances ?? [])
      .filter(inst => isStoragePluginInstance(inst) && inst.type !== "115")
      .map(inst => inst.name?.trim())
      .filter((name): name is string => Boolean(name))
  )
  const selectedDriver = resolveCloudDriverOptionValue(driverOptions, draft.driver_name)
  const hasMatchedDriver = selectedDriver !== "" && driverOptions.some(opt => opt.value === selectedDriver)
  const isCustomStorage = selectedDriver !== "" && customStorageNames.has(selectedDriver)
  const folderBrowseDisabledReason = hasActiveCloudStorage(config)
    ? ""
    : "未配置可用的 115 Cookie 或 WebDAV / OpenList 存储，仍可手动输入路径。"

  const patch = (next: Partial<UploadTaskConfig>) => setDraft(prev => ({ ...prev, ...next }))

  const handleSave = async () => {
    if (!loaded) return
    if (!draft.local_path.trim() || !draft.remote_path.trim()) {
      toast({ text: "请填写本地监控路径和云端目标目录", variant: "error" })
      return
    }
    setSaving(true)
    try {
      const rapidMode = normalizeRapidCooldownMode(draft.rapid_cooldown_mode)
      const normalizedTask: UploadTaskConfig = {
        ...draft,
        include_exts: parseExtInput(includeExtsText),
        exclude_exts: parseExtInput(excludeExtsText),
        exclude_dirs: parseDirRuleInput(excludeDirsText),
        delete_after_upload: Boolean(draft.delete_after_upload),
        rapid_cooldown_mode: rapidMode,
        rapid_cooldown_minutes: rapidMode === "deferred" ? parseCooldownMinutesInput(cooldownMinutesText) : [],
      }
      const nextTasks = [...config.upload.tasks]
      if (taskIndex !== null && nextTasks[taskIndex]) {
        nextTasks[taskIndex] = { ...normalizedTask, name: draft.name.trim() || `上传任务 ${taskIndex + 1}` }
      } else {
        nextTasks.push({ ...normalizedTask, name: draft.name.trim() || `上传任务 ${nextTasks.length + 1}` })
      }
      const nextConfig: ConfigData = {
        ...config,
        upload: { ...config.upload, tasks: nextTasks },
      }
      const res = await apiFetch("/api/config", {
        method: "PUT",
        body: JSON.stringify({ data: nextConfig }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "保存上传任务失败")
      toast({ text: taskIndex !== null ? "上传任务已更新" : "上传任务已创建", variant: "success" })
      onSaved()
      onClose()
    } catch (err) {
      toast({ text: getErrorMessage(err, "保存上传任务失败"), variant: "error" })
    } finally {
      setSaving(false)
    }
  }

  return (
    <SlidePanel
      open={open}
      onClose={onClose}
      title={
        taskIndex !== null
          ? loaded
            ? `编辑 · ${draft.name || `上传任务 #${taskIndex + 1}`}`
            : `编辑上传任务 #${taskIndex + 1}`
          : "新建上传监控任务"
      }
      description="监控本地目录并自动上传到云端网盘"
      width="500px"
    >
      {loading ? (
        <div className="flex items-center justify-center py-12 text-xs text-muted-foreground">
          <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          加载配置中...
        </div>
      ) : loadError || !loaded ? (
        <div className="space-y-4 py-6">
          <div className="flex items-start gap-2.5 rounded-xl border border-destructive/30 bg-destructive/10 p-3.5 text-xs text-destructive">
            <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
            <div className="min-w-0 space-y-1">
              <div className="font-medium">加载配置失败，已禁止编辑与保存以防覆盖服务器配置</div>
              <div className="break-words opacity-90">{loadError || "未能获取当前配置"}</div>
            </div>
          </div>
          <div className="flex items-center justify-end gap-2">
            <Button type="button" variant="outline" size="sm" onClick={onClose}>
              关闭
            </Button>
            <Button type="button" size="sm" onClick={() => setReloadTick(t => t + 1)}>
              <RefreshCw className="mr-1.5 h-3.5 w-3.5" />
              重试
            </Button>
          </div>
        </div>
      ) : (
        <div className="space-y-4">
          <div className="space-y-1.5">
            <Label>任务名称</Label>
            <Input
              value={draft.name}
              onChange={e => patch({ name: e.target.value })}
              placeholder="例如：qB 完成目录秒传"
            />
          </div>

          <div className="space-y-1.5">
            <Label>本地监控路径</Label>
            <Input
              value={draft.local_path}
              onChange={e => patch({ local_path: e.target.value })}
              placeholder="/downloads/completed"
              className="font-mono"
            />
          </div>

          <div className="space-y-1.5">
            <Label>目标云存储</Label>
            <Select
              value={selectedDriver || "__auto__"}
              onValueChange={v => patch({ driver_name: v === "__auto__" ? "" : v })}
            >
              <SelectTrigger><SelectValue /></SelectTrigger>
              <SelectContent>
                <SelectItem value="__auto__">默认存储（优先 115）</SelectItem>
                {driverOptions.map(opt => (
                  <SelectItem key={opt.value} value={opt.value}>{opt.label}</SelectItem>
                ))}
                {selectedDriver && !hasMatchedDriver && (
                  <SelectItem value={selectedDriver}>{selectedDriver}（未匹配到已启用配置）</SelectItem>
                )}
              </SelectContent>
            </Select>
          </div>

          <div className="space-y-1.5">
            <Label>云端目标目录</Label>
            <RemoteFolderPicker
              value={draft.remote_path}
              driverName={selectedDriver}
              placeholder="/待整理"
              browseDisabledReason={folderBrowseDisabledReason}
              onChange={path => patch({ remote_path: path })}
            />
          </div>

          <div className="divide-y divide-border overflow-hidden rounded-xl border border-border bg-secondary/25">
            <label className="flex cursor-pointer items-center justify-between gap-3 px-4 py-3 text-sm">
              <span>启用任务</span>
              <Switch checked={draft.enabled} onCheckedChange={v => patch({ enabled: v })} />
            </label>
            <label className="flex cursor-pointer items-center justify-between gap-3 px-4 py-3 text-sm">
              <span>实时监控目录变更</span>
              <Switch checked={draft.watch} onCheckedChange={v => patch({ watch: v })} />
            </label>
            {!isCustomStorage && (
              <label className="flex cursor-pointer items-center justify-between gap-3 px-4 py-3 text-sm">
                <span>115 秒传优先</span>
                <Switch checked={draft.rapid_upload} onCheckedChange={v => patch({ rapid_upload: v })} />
              </label>
            )}
            <label className="flex cursor-pointer items-center justify-between gap-3 px-4 py-3 text-sm">
              <span>上传后自动生成 STRM</span>
              <Switch checked={draft.generate_strm} onCheckedChange={v => patch({ generate_strm: v })} />
            </label>
            <label className="flex cursor-pointer items-center justify-between gap-3 px-4 py-3 text-sm">
              <div>
                <div>传完删除本地文件</div>
                <div className="text-[11px] text-muted-foreground">
                  仅在上传成功或云端 SHA1 一致后删除本地文件/硬链并清理空子目录
                </div>
              </div>
              <Switch checked={Boolean(draft.delete_after_upload)} onCheckedChange={v => patch({ delete_after_upload: v })} />
            </label>
          </div>

          <AdvancedSection
            title="高级选项"
            summary={[
              `冲突策略：${draft.conflict_mode === "overwrite" ? "覆盖" : "跳过已存在"}`,
              !isCustomStorage && draft.rapid_upload
                ? `秒传未命中：${
                    normalizeRapidCooldownMode(draft.rapid_cooldown_mode) === "immediate"
                      ? "立即转普通上传"
                      : normalizeRapidCooldownMode(draft.rapid_cooldown_mode) === "rapid_only"
                        ? "仅秒传"
                        : parseCooldownMinutesInput(cooldownMinutesText).length > 0
                          ? `延迟冷却(${parseCooldownMinutesInput(cooldownMinutesText).join("/")}m)`
                          : "延迟冷却(30/90m)"
                  }`
                : "",
              parseExtInput(includeExtsText).length > 0 ? `白名单 ${parseExtInput(includeExtsText).length} 项` : "",
              parseExtInput(excludeExtsText).length > 0 ? `黑名单 ${parseExtInput(excludeExtsText).length} 项` : "",
              parseDirRuleInput(excludeDirsText).length > 0 ? `排除目录 ${parseDirRuleInput(excludeDirsText).length} 项` : "",
            ].filter(Boolean).join(" · ")}
          >
            <div className="space-y-4">
              {!isCustomStorage && draft.rapid_upload && (
                <div className="space-y-3 rounded-lg border border-border/70 bg-secondary/20 p-3">
                  <div className="space-y-1.5">
                    <Label>秒传未命中处理策略</Label>
                    <Select
                      value={normalizeRapidCooldownMode(draft.rapid_cooldown_mode)}
                      onValueChange={v => patch({ rapid_cooldown_mode: v })}
                    >
                      <SelectTrigger><SelectValue /></SelectTrigger>
                      <SelectContent>
                        <SelectItem value="deferred">延迟冷却重试（默认 30/90 分钟，单文件独立计时不阻塞队列）</SelectItem>
                        <SelectItem value="immediate">免冷却，队尾立即转普通上传</SelectItem>
                        <SelectItem value="rapid_only">仅秒传（未命中跳过普通上传）</SelectItem>
                      </SelectContent>
                    </Select>
                    <p className="text-[11px] text-muted-foreground">
                      批量及实时监控均会优先放行后续可秒传文件；冷却中的文件独立计时，不会阻塞队列中的其他资源。
                    </p>
                  </div>

                  {normalizeRapidCooldownMode(draft.rapid_cooldown_mode) === "deferred" && (
                    <div className="space-y-1.5">
                      <Label>自定义冷却间隔（分钟，留空默认 30, 90）</Label>
                      <Input
                        value={cooldownMinutesText}
                        onChange={e => setCooldownMinutesText(e.target.value)}
                        placeholder="30, 90"
                        className="font-mono text-xs"
                      />
                      <p className="text-[11px] text-muted-foreground">
                        逗号或空格分隔多轮等待分钟数（例如 15, 60）；每轮复用本地 SHA1 缓存，不重复读盘。
                      </p>
                    </div>
                  )}
                </div>
              )}

              <div className="space-y-1.5">
                <Label>远端同名文件冲突处理</Label>
                <Select
                  value={draft.conflict_mode || "skip"}
                  onValueChange={v => patch({ conflict_mode: v })}
                >
                  <SelectTrigger><SelectValue /></SelectTrigger>
                  <SelectContent>
                    <SelectItem value="skip">跳过已存在文件</SelectItem>
                    <SelectItem value="overwrite">覆盖已存在文件</SelectItem>
                  </SelectContent>
                </Select>
              </div>

              <div className="space-y-1.5">
                <div className="flex items-center justify-between gap-2">
                  <Label>仅上传以下后缀（白名单，留空则不限制）</Label>
                  <Button
                    type="button"
                    variant="ghost"
                    size="xs"
                    className="h-6 px-2 text-[11px]"
                    onClick={() => setIncludeExtsText(VIDEO_EXT_PRESET.join(", "))}
                  >
                    填入常见视频
                  </Button>
                </div>
                <Input
                  value={includeExtsText}
                  onChange={e => setIncludeExtsText(e.target.value)}
                  placeholder=".mkv, .mp4, .ts, .iso"
                  className="font-mono text-xs"
                />
                <p className="text-[11px] text-muted-foreground">
                  逗号或空格分隔；配置后仅监控并上传匹配后缀的文件，忽略其他杂项。
                </p>
              </div>

              <div className="space-y-1.5">
                <div className="flex items-center justify-between gap-2">
                  <Label>排除以下后缀（黑名单，优先级高于白名单）</Label>
                  <Button
                    type="button"
                    variant="ghost"
                    size="xs"
                    className="h-6 px-2 text-[11px]"
                    onClick={() => setExcludeExtsText(METADATA_EXT_PRESET.join(", "))}
                  >
                    排除刮削/字幕
                  </Button>
                </div>
                <Input
                  value={excludeExtsText}
                  onChange={e => setExcludeExtsText(e.target.value)}
                  placeholder=".nfo, .jpg, .png, .srt"
                  className="font-mono text-xs"
                />
                <p className="text-[11px] text-muted-foreground">
                  黑名单中的文件不会触发监控、也不会被上传。
                </p>
              </div>

              <div className="space-y-1.5">
                <div className="flex items-center justify-between gap-2">
                  <Label>排除目录（目录名或相对路径）</Label>
                  <Button
                    type="button"
                    variant="ghost"
                    size="xs"
                    className="h-6 px-2 text-[11px]"
                    onClick={() => setExcludeDirsText(EXCLUDE_DIR_PRESET.join(", "))}
                  >
                    排除原盘/系统目录
                  </Button>
                </div>
                <Input
                  value={excludeDirsText}
                  onChange={e => setExcludeDirsText(e.target.value)}
                  placeholder="BDMV, CERTIFICATE, @eaDir, #recycle, extrafanart"
                  className="font-mono text-xs"
                />
                <p className="text-[11px] text-muted-foreground">
                  逗号或分号分隔；填目录名可全局排除任意层级的同名目录，填相对路径（如 Movies/Extras）可精确排除子树，同时跳过目录监听。
                </p>
              </div>
            </div>
          </AdvancedSection>

          <div className="flex items-center justify-end gap-2 border-t border-border pt-4">
            <Button type="button" variant="outline" size="sm" onClick={onClose}>
              取消
            </Button>
            <Button type="button" size="sm" onClick={handleSave} disabled={saving || !loaded}>
              {saving && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
              保存任务
            </Button>
          </div>
        </div>
      )}
    </SlidePanel>
  )
}
