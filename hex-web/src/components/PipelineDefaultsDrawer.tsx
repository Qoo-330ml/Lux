import { useEffect, useState } from "react"
import { AlertCircle, Check, Copy, Loader2, RefreshCw } from "lucide-react"
import SlidePanel from "@/components/SlidePanel"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { useToast } from "@/lib/toast"
import { apiFetch, copyText, fetchEmbeddedLuxTokenForScope, isEmbeddedInLux } from "@/lib/utils"
import {
  type ConfigData,
  type ConfigValue,
  DEFAULT_TRANSFER_INBOX_DIR,
  defaultConfig,
  getErrorMessage,
  mergeDefaults,
  normalizePublicHost,
  updateConfigByPath,
} from "@/lib/config"

type PipelineDefaultsDrawerProps = {
  open: boolean
  onClose: () => void
  onSaved?: (config: ConfigData) => void
}

export default function PipelineDefaultsDrawer({ open, onClose, onSaved }: PipelineDefaultsDrawerProps) {
  const { toast } = useToast()
  const [config, setConfig] = useState<ConfigData>(defaultConfig)
  const [loading, setLoading] = useState(false)
  const [loaded, setLoaded] = useState(false)
  const [loadError, setLoadError] = useState("")
  const [reloadTick, setReloadTick] = useState(0)
  const [saving, setSaving] = useState(false)
  const [apiPathCopied, setAPIPathCopied] = useState(false)
  const [embeddedShareToken, setEmbeddedShareToken] = useState<string | null>(null)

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
        if (!r.ok || !data?.data) throw new Error(data?.error || "加载管线规则失败")
        return mergeDefaults(data.data)
      })
      .then(merged => {
        if (!active) return
        setConfig(merged)
        setLoaded(true)
      })
      .catch(err => {
        if (!active) return
        const msg = getErrorMessage(err, "加载管线规则失败")
        setLoadError(msg)
        toast({ text: msg, variant: "error" })
      })
      .finally(() => {
        if (active) setLoading(false)
      })
    if (isEmbeddedInLux()) {
      void fetchEmbeddedLuxTokenForScope("share_transfer").then(token => {
        if (active) setEmbeddedShareToken(token)
      })
    }
    return () => { active = false }
  }, [open, reloadTick, toast])

  const updateConfig = (path: string[], value: ConfigValue) => {
    setConfig(prev => updateConfigByPath(prev, path, value))
  }

  const updateExtList = (field: "strm_exts" | "metadata_exts", raw: string) => {
    const list = raw
      .split(/[,，\s]+/)
      .map(s => s.trim())
      .filter(Boolean)
      .map(s => (s.startsWith(".") ? s : `.${s}`))
    updateConfig(["strm", field], list)
  }

  const handleSave = async () => {
    if (!loaded) return
    setSaving(true)
    try {
      const res = await apiFetch("/api/config", {
        method: "PUT",
        body: JSON.stringify({ data: config }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "保存失败")
      toast({ text: "管线全局规则已保存", variant: "success" })
      onSaved?.(config)
      onClose()
    } catch (err) {
      toast({ text: getErrorMessage(err, "保存管线规则失败"), variant: "error" })
    } finally {
      setSaving(false)
    }
  }

  const embedded = isEmbeddedInLux()
  const webhookKey = embedded ? embeddedShareToken : config.system.webhook_api_key
  const encodedKey = webhookKey
    ? encodeURIComponent(webhookKey)
    : (embedded ? "<请先在服务器设置→API 令牌中创建“分享转存”令牌>" : "<外部接口 API Key>")
  const publicHost = normalizePublicHost(config.system.public_host)
  const originFallback = embedded && typeof window !== "undefined" ? window.location.origin : ""
  const apiPrefix = embedded ? "/api/hex" : "/api"
  const shareTransferAPIPath = `${publicHost || originFallback}${apiPrefix}/share-transfer?key=${encodedKey}&link=<分享链接>`

  const copyShareTransferAPIPath = async () => {
    try {
      await copyText(shareTransferAPIPath)
      setAPIPathCopied(true)
      setTimeout(() => setAPIPathCopied(false), 1600)
    } catch (err) {
      toast({ text: getErrorMessage(err, "复制失败"), variant: "error" })
    }
  }

  return (
    <SlidePanel
      open={open}
      onClose={onClose}
      title="管线全局默认规则"
      description="STRM 默认参数与 115 分享转存默认策略"
      width="520px"
    >
      {loading ? (
        <div className="flex items-center justify-center py-12 text-xs text-muted-foreground">
          <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          加载中...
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
        <div className="space-y-5">
          <section className="space-y-3">
            <div className="text-xs font-semibold text-muted-foreground">STRM 全局参数</div>
            <div className="grid gap-3.5 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label>默认输出目录</Label>
                <Input
                  value={config.strm.output_dir}
                  onChange={e => updateConfig(["strm", "output_dir"], e.target.value)}
                  placeholder="/strm"
                  className="font-mono"
                />
              </div>
              <div className="space-y-1.5">
                <Label>云端扫描延迟 (ms)</Label>
                <Input
                  type="number"
                  min={0}
                  value={config.strm.api_delay_ms}
                  onChange={e => updateConfig(["strm", "api_delay_ms"], Math.max(0, Number(e.target.value) || 0))}
                />
              </div>
            </div>

            <AdvancedSection
              title="扩展名白名单"
              summary={`视频 ${config.strm.strm_exts.length} 种 · 元数据 ${config.strm.metadata_exts.length} 种`}
              contentClassName="space-y-3"
            >
              <div className="space-y-1.5">
                <Label>视频与音频扩展名</Label>
                <Input
                  value={config.strm.strm_exts.join(", ")}
                  onChange={e => updateExtList("strm_exts", e.target.value)}
                  placeholder=".mkv, .mp4, .avi, .iso"
                  className="font-mono text-xs"
                />
              </div>
              <div className="space-y-1.5">
                <Label>元数据扩展名</Label>
                <Input
                  value={config.strm.metadata_exts.join(", ")}
                  onChange={e => updateExtList("metadata_exts", e.target.value)}
                  placeholder=".ass, .srt, .nfo, .jpg, .png"
                  className="font-mono text-xs"
                />
              </div>
            </AdvancedSection>
          </section>

          <section className="space-y-3">
            <div className="text-xs font-semibold text-muted-foreground">115 分享链接转存策略</div>
            <div className="hg-inset-group divide-y divide-border">
              <label className="flex cursor-pointer items-center justify-between gap-4 p-3.5 text-sm">
                <div>
                  <div className="font-medium text-foreground">启用分享转存自动化</div>
                  <div className="text-xs text-muted-foreground">支持通过顶栏「链接提交」或外部接口自动转存 115 分享链接</div>
                </div>
                <Switch
                  checked={config.organizer.share_transfer.enabled}
                  onCheckedChange={v => updateConfig(["organizer", "share_transfer", "enabled"], v)}
                />
              </label>
              {config.organizer.share_transfer.enabled && (
                <>
                  <div className="flex items-center justify-between gap-3 p-3.5 text-xs text-muted-foreground">
                    <span>统一转存收件箱</span>
                    <span className="font-mono text-foreground">{DEFAULT_TRANSFER_INBOX_DIR}</span>
                  </div>
                  <label className="flex cursor-pointer items-center justify-between gap-4 p-3.5 text-sm">
                    <span>转存后自动识别整理</span>
                    <Switch
                      checked={config.organizer.share_transfer.auto_organize}
                      onCheckedChange={v => updateConfig(["organizer", "share_transfer", "auto_organize"], v)}
                    />
                  </label>
                  <label className="flex cursor-pointer items-center justify-between gap-4 p-3.5 text-sm">
                    <span>整理后自动生成 STRM</span>
                    <Switch
                      checked={config.organizer.share_transfer.auto_generate_strm}
                      onCheckedChange={v => updateConfig(["organizer", "share_transfer", "auto_generate_strm"], v)}
                    />
                  </label>
                  <div className="space-y-2 p-3.5">
                    <div className="flex flex-col gap-0.5">
                      <Label className="text-xs font-medium text-foreground">外部转存接口</Label>
                      <span className="text-[11px] text-muted-foreground">GET 直接拼接参数；POST 可提交 JSON：{"{ link, key }"}</span>
                    </div>
                    <div className="flex items-center gap-2">
                      <Input readOnly value={shareTransferAPIPath} className="min-w-0 flex-1 font-mono text-xs" />
                      <Button
                        type="button"
                        variant="outline"
                        size="icon"
                        onClick={copyShareTransferAPIPath}
                        title="复制接口地址"
                        className="shrink-0 bg-card hover:bg-[var(--color-surface-hover)]"
                      >
                        {apiPathCopied ? <Check className="h-3.5 w-3.5" /> : <Copy className="h-3.5 w-3.5" />}
                      </Button>
                    </div>
                  </div>
                </>
              )}
            </div>
          </section>

          <div className="flex items-center justify-end gap-2 border-t border-border pt-4">
            <Button type="button" variant="outline" size="sm" onClick={onClose}>
              取消
            </Button>
            <Button type="button" size="sm" onClick={handleSave} disabled={saving || !loaded}>
              {saving && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
              保存规则
            </Button>
          </div>
        </div>
      )}
    </SlidePanel>
  )
}
