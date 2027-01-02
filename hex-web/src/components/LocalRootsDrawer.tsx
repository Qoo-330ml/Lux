import { useEffect, useState } from "react"
import { AlertCircle, Loader2, Plus, RefreshCw, Trash2 } from "lucide-react"
import SlidePanel from "@/components/SlidePanel"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { useToast } from "@/lib/toast"
import { apiFetch } from "@/lib/utils"
import { type ConfigData, defaultConfig, getErrorMessage, mergeDefaults } from "@/lib/config"

type LocalRoot = { name: string; path: string }

type LocalRootsDrawerProps = {
  open: boolean
  onClose: () => void
  onSaved: () => void
}

export default function LocalRootsDrawer({ open, onClose, onSaved }: LocalRootsDrawerProps) {
  const { toast } = useToast()
  const [config, setConfig] = useState<ConfigData>(defaultConfig)
  const [roots, setRoots] = useState<LocalRoot[]>([])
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
        if (!r.ok || !data?.data) throw new Error(data?.error || "加载本地根目录失败")
        return mergeDefaults(data.data)
      })
      .then(merged => {
        if (!active) return
        setConfig(merged)
        setRoots((merged.file_manager.local_roots ?? []).map(r => ({ ...r })))
        setLoaded(true)
      })
      .catch(err => {
        if (!active) return
        const msg = getErrorMessage(err, "加载本地根目录失败")
        setLoadError(msg)
        toast({ text: msg, variant: "error" })
      })
      .finally(() => {
        if (active) setLoading(false)
      })
    return () => { active = false }
  }, [open, reloadTick, toast])

  const handleSave = async () => {
    if (!loaded) return
    setSaving(true)
    try {
      const cleaned = roots
        .map((r, i) => ({ name: r.name.trim() || `本地目录 ${i + 1}`, path: r.path.trim() }))
        .filter(r => r.path)
      const nextConfig: ConfigData = {
        ...config,
        file_manager: { ...config.file_manager, local_roots: cleaned },
      }
      const res = await apiFetch("/api/config", {
        method: "PUT",
        body: JSON.stringify({ data: nextConfig }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "保存本地根目录失败")
      toast({ text: "本地根目录已更新", variant: "success" })
      onSaved()
      onClose()
    } catch (err) {
      toast({ text: getErrorMessage(err, "保存本地根目录失败"), variant: "error" })
    } finally {
      setSaving(false)
    }
  }

  return (
    <SlidePanel
      open={open}
      onClose={onClose}
      title="本地根目录管理"
      description="配置文件管理器允许浏览的本机目录"
      width="500px"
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
        <div className="space-y-4">
          <div className="flex items-center justify-between gap-2">
            <span className="text-xs text-muted-foreground">共 {roots.length} 个根目录</span>
            <Button
              type="button"
              variant="outline"
              size="xs"
              onClick={() => setRoots(prev => [...prev, { name: `本地目录 ${prev.length + 1}`, path: "" }])}
            >
              <Plus className="h-3.5 w-3.5" />
              添加根目录
            </Button>
          </div>

          {roots.length === 0 ? (
            <div className="rounded-xl border border-dashed border-border p-8 text-center text-xs text-muted-foreground">
              暂无本地根目录，点击右上角添加（如 /media、/strm）
            </div>
          ) : (
            <div className="hg-inset-group divide-y divide-border">
              {roots.map((root, idx) => (
                <div key={idx} className="grid grid-cols-1 gap-2 p-3 sm:grid-cols-[130px_minmax(0,1fr)_auto] sm:items-center">
                  <Input
                    value={root.name}
                    onChange={e => setRoots(prev => prev.map((item, i) => (i === idx ? { ...item, name: e.target.value } : item)))}
                    placeholder="名称"
                  />
                  <Input
                    value={root.path}
                    onChange={e => setRoots(prev => prev.map((item, i) => (i === idx ? { ...item, path: e.target.value } : item)))}
                    placeholder="/media 或 /downloads"
                    className="font-mono"
                  />
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon-sm"
                    className="justify-self-end text-muted-foreground hover:text-destructive"
                    onClick={() => setRoots(prev => prev.filter((_, i) => i !== idx))}
                    aria-label="删除根目录"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </Button>
                </div>
              ))}
            </div>
          )}

          <div className="flex items-center justify-end gap-2 border-t border-border pt-4">
            <Button type="button" variant="outline" size="sm" onClick={onClose}>
              取消
            </Button>
            <Button type="button" size="sm" onClick={handleSave} disabled={saving || !loaded}>
              {saving && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
              保存
            </Button>
          </div>
        </div>
      )}
    </SlidePanel>
  )
}
