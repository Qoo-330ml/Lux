import { ArrowUpRight, Compass, Loader2, ShieldCheck } from "lucide-react"
import { useCallback, useEffect, useState } from "react"
import { useNavigate } from "react-router-dom"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { apiFetch, isEmbeddedInLux } from "@/lib/utils"
import type { VirtualCatalogSettings } from "./mediaRequestsTypes"

export default function VirtualCatalogSettingsPanel() {
  const { toast } = useToast()
  const navigate = useNavigate()
  const embedded = isEmbeddedInLux()

  const [settings, setSettings] = useState<VirtualCatalogSettings | null>(null)
  const [loading, setLoading] = useState(true)
  const [saving, setSaving] = useState(false)

  const loadSettings = useCallback(async () => {
    setLoading(true)
    try {
      const res = await apiFetch("/api/media-requests/settings")
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "加载虚拟目录设置失败")
      if (data.settings) setSettings(data.settings)
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setLoading(false)
    }
  }, [toast])

  useEffect(() => {
    void loadSettings()
  }, [loadSettings])

  const handleSaveSettings = async (next: VirtualCatalogSettings) => {
    setSaving(true)
    try {
      const res = await apiFetch("/api/media-requests/settings", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(next),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "保存虚拟目录设置失败")
      if (data.settings) setSettings(data.settings)
      toast({ variant: "success", text: "虚拟目录设置已保存" })
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setSaving(false)
    }
  }

  return (
    <div className="space-y-4">
      {/* Master Switch Card */}
      <div className="flex flex-wrap items-center justify-between gap-3 rounded-2xl border border-border bg-card px-4 py-3.5">
        <div className="flex min-w-0 items-center gap-3">
          <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-xl bg-primary/10 text-primary">
            <Compass className="h-4 w-4" />
          </div>
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-2 text-sm font-semibold text-foreground">
              <span>Emby 虚拟目录</span>
              <Badge variant={settings?.enabled ? "success" : "default"}>
                {settings?.enabled ? "已开启" : "已关闭（默认）"}
              </Badge>
            </div>
            <p className="text-xs text-muted-foreground">
              第三方 Emby 播放器搜索未入库影视时展示 TMDB 虚拟条目；用户点「收藏 ❤️」自动触发订阅或提交求片审核。
            </p>
          </div>
        </div>

        <div className="flex items-center gap-3">
          {settings && (
            <Switch
              checked={settings.enabled}
              disabled={saving}
              onCheckedChange={checked => void handleSaveSettings({ ...settings, enabled: checked })}
              aria-label="启用 Emby 虚拟目录"
            />
          )}
        </div>
      </div>

      {/* Quick Cross-Navigation Hints in Embedded Lux Mode */}
      {embedded && (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-2xl border border-border/80 bg-muted/30 px-4 py-2.5 text-xs text-muted-foreground">
          <span>求片海报墙与用户/用户组求片权限已分别移至「订阅」与「用户与权限」管理。</span>
          <div className="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              size="xs"
              variant="outline"
              onClick={() => navigate("/admin/discover?filter=requests")}
            >
              查看求片海报墙
              <ArrowUpRight className="h-3 w-3" />
            </Button>
            <Button
              type="button"
              size="xs"
              variant="outline"
              onClick={() => navigate("/admin/users?view=groups")}
            >
              <ShieldCheck className="h-3 w-3" />
              用户组求片权限
            </Button>
          </div>
        </div>
      )}

      {/* Virtual Catalog Display & Fallback Settings */}
      <div className="space-y-4 rounded-2xl border border-border bg-card p-4">
        <div className="flex items-center justify-between gap-3">
          <div>
            <h3 className="text-sm font-semibold text-foreground">虚拟目录展示与回退配置</h3>
            <p className="text-xs text-muted-foreground">
              外部 TMDB 搜索始终受硬超时保护，超时或网络异常时自动静默退化为仅返回本地库结果。
            </p>
          </div>
          {settings && (
            <Button
              type="button"
              size="sm"
              disabled={saving}
              onClick={() => void handleSaveSettings(settings)}
            >
              {saving && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
              保存配置
            </Button>
          )}
        </div>

        {loading || !settings ? (
          <div className="flex items-center justify-center py-8 text-sm text-muted-foreground">
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
            正在加载配置...
          </div>
        ) : (
          <div className="grid gap-4 md:grid-cols-2 lg:grid-cols-3">
            <div className="space-y-1.5">
              <Label className="text-xs">TMDB 搜索硬超时 (ms)</Label>
              <Input
                type="number"
                min={200}
                max={5000}
                value={settings.search_timeout_ms}
                onChange={e =>
                  setSettings({
                    ...settings,
                    search_timeout_ms: Number.parseInt(e.target.value, 10) || 1200,
                  })
                }
              />
            </div>

            <div className="space-y-1.5">
              <Label className="text-xs">单次搜索最多追加虚拟条目</Label>
              <Input
                type="number"
                min={1}
                max={20}
                value={settings.max_virtual_results}
                onChange={e =>
                  setSettings({
                    ...settings,
                    max_virtual_results: Number.parseInt(e.target.value, 10) || 10,
                  })
                }
              />
            </div>

            <div className="space-y-1.5">
              <Label className="text-xs">被拒后冷却天数 (0=无冷却)</Label>
              <Input
                type="number"
                min={0}
                max={365}
                value={settings.rejected_cooldown_days}
                onChange={e =>
                  setSettings({
                    ...settings,
                    rejected_cooldown_days: Number.parseInt(e.target.value, 10) || 0,
                  })
                }
              />
            </div>

            <div className="space-y-1.5">
              <Label className="text-xs">标题角标位置</Label>
              <Select
                value={settings.title_badge_mode}
                onValueChange={val => setSettings({ ...settings, title_badge_mode: val })}
              >
                <SelectTrigger>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="prefix">前缀（如 [未入库] 庆余年）</SelectItem>
                  <SelectItem value="suffix">后缀（如 庆余年 [未入库]）</SelectItem>
                  <SelectItem value="none">不加角标（仅简介顶部标注）</SelectItem>
                </SelectContent>
              </Select>
            </div>

            <div className="space-y-1.5">
              <Label className="text-xs">标题角标文本</Label>
              <Input
                value={settings.title_badge_text}
                onChange={e => setSettings({ ...settings, title_badge_text: e.target.value })}
                placeholder="[未入库]"
              />
            </div>

            <div className="space-y-1.5">
              <Label className="text-xs">虚拟电影 LocationType 模式</Label>
              <Select
                value={settings.movie_location_mode}
                onValueChange={val => setSettings({ ...settings, movie_location_mode: val })}
              >
                <SelectTrigger>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="virtual">Virtual（推荐，避免出现不可用播放按钮）</SelectItem>
                  <SelectItem value="file_system">FileSystem（兼容隐藏 Virtual 的客户端）</SelectItem>
                </SelectContent>
              </Select>
            </div>

            <div className="flex items-center justify-between rounded-xl border border-border px-3 py-2.5 md:col-span-2 lg:col-span-3">
              <div>
                <div className="text-xs font-medium text-foreground">在 Emby「我的收藏」中显示未入库求片</div>
                <div className="text-[11px] text-muted-foreground">
                  方便用户在播放器内随时点开查看求片进度（待审核 / 追更中）
                </div>
              </div>
              <Switch
                checked={settings.show_requests_in_favorites}
                onCheckedChange={checked =>
                  setSettings({ ...settings, show_requests_in_favorites: checked })
                }
              />
            </div>

            <div className="flex items-center justify-between rounded-xl border border-border px-3 py-2.5 md:col-span-2 lg:col-span-3">
              <div>
                <div className="text-xs font-medium text-foreground">资源入库后自动迁移收藏到真实条目</div>
                <div className="text-[11px] text-muted-foreground">
                  追更资源整理入库后，自动将求片用户的收藏迁移到 Lux 真实条目并发送通知
                </div>
              </div>
              <Switch
                checked={settings.auto_migrate_favorite_on_fulfill}
                onCheckedChange={checked =>
                  setSettings({ ...settings, auto_migrate_favorite_on_fulfill: checked })
                }
              />
            </div>

            <div className="flex items-center justify-between rounded-xl border border-border px-3 py-2.5 md:col-span-2 lg:col-span-3">
              <div>
                <div className="text-xs font-medium text-foreground">虚拟剧集详情包含特别篇（Season 0）</div>
                <div className="text-[11px] text-muted-foreground">关闭时仅展示正片季（S1 起）</div>
              </div>
              <Switch
                checked={settings.include_specials}
                onCheckedChange={checked =>
                  setSettings({ ...settings, include_specials: checked })
                }
              />
            </div>
          </div>
        )}
      </div>
    </div>
  )
}
