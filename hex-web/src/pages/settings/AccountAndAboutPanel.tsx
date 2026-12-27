import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { Monitor, Moon, Sun, Upload } from "lucide-react"
import { AlertBanner } from "@/components/ui/alert-banner"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle, DialogTrigger } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { HexgateLogo } from "@/components/HexgateLogo"
import { AutoSaveStatus } from "@/components/AutoSaveStatus"
import { apiFetch, applyTheme, cn } from "@/lib/utils"
import { CURRENT_VERSION, visibleVersionHistory } from "@/lib/version"
import { getErrorMessage, normalizeTheme, type ProfileData, type ThemeMode } from "@/lib/config"
import { notifyUiThemeChanged } from "@/lib/theme"
import { useAutoSave } from "@/lib/autoSave"

type AdminData = {
  user: string
  password: string
}

const defaultProfile: ProfileData = {
  display_name: "admin",
  email: "",
  avatar_url: "/avater.jpg",
  theme: "system",
  ui_theme: "default",
}

const defaultAdmin: AdminData = {
  user: "admin",
  password: "",
}

const maxAvatarFileSize = 5 * 1024 * 1024

const themeOptions: Array<{ value: ThemeMode; label: string; desc: string; icon: typeof Sun }> = [
  { value: "light", label: "浅色", desc: "纯白无框画布与原生分组设置", icon: Sun },
  { value: "dark", label: "深色", desc: "纯黑无框画布与深灰分组层级", icon: Moon },
  { value: "system", label: "跟随系统", desc: "自动同步操作系统外观", icon: Monitor },
]

function mergeProfile(data?: Partial<ProfileData>): ProfileData {
  return {
    display_name: data?.display_name || defaultProfile.display_name,
    email: data?.email ?? defaultProfile.email,
    avatar_url: data?.avatar_url || defaultProfile.avatar_url,
    theme: normalizeTheme(data?.theme),
    ui_theme: "default",
  }
}

export default function AccountAndAboutPanel() {
  const [profile, setProfile] = useState<ProfileData>(defaultProfile)
  const [admin, setAdmin] = useState<AdminData>(defaultAdmin)
  const [loading, setLoading] = useState(true)
  const [loaded, setLoaded] = useState(false)
  const [seedTick, setSeedTick] = useState(0)
  const [message, setMessage] = useState<{ type: "success" | "error"; text: string } | null>(null)
  const fileInputRef = useRef<HTMLInputElement>(null)

  const savePayload = useMemo(() => ({ profile, admin }), [admin, profile])

  const persistProfile = useCallback(async (payload: { profile: ProfileData; admin: AdminData }) => {
    const res = await apiFetch("/api/profile", {
      method: "PUT",
      body: JSON.stringify({
        data: {
          display_name: payload.profile.display_name.trim() || "admin",
          email: payload.profile.email.trim(),
          avatar_url: payload.profile.avatar_url,
          theme: payload.profile.theme,
          ui_theme: "default",
        },
        admin: {
          user: payload.admin.user.trim() || "admin",
          password: payload.admin.password,
        },
      }),
    })
    const data = await res.json().catch(() => ({}))
    if (!res.ok) throw new Error(data.error || "保存失败")
    applyTheme(payload.profile.theme)
    notifyUiThemeChanged()
    window.dispatchEvent(new Event("hexgate:profile-updated"))
  }, [])

  const autoSaveStatus = useAutoSave(savePayload, persistProfile, {
    enabled: loaded && !loading,
    delay: 500,
    resetKey: seedTick,
    onError: err => setMessage({ type: "error", text: getErrorMessage(err, "保存失败") }),
  })

  useEffect(() => {
    let active = true
    setLoading(true)
    apiFetch("/api/profile")
      .then(async r => {
        const data = await r.json().catch(() => ({}))
        if (!r.ok || !data?.data) throw new Error(data?.error || "加载资料失败")
        return data
      })
      .then(data => {
        if (!active) return
        setProfile(mergeProfile(data.data))
        setAdmin({
          user: data?.admin?.user || defaultAdmin.user,
          password: data?.admin?.password || "",
        })
        setSeedTick(t => t + 1)
        setLoaded(true)
      })
      .catch(err => {
        if (active) setMessage({ type: "error", text: getErrorMessage(err, "加载资料失败") })
      })
      .finally(() => {
        if (active) setLoading(false)
      })
    return () => { active = false }
  }, [])

  const handleAvatarUpload = (e: React.ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0]
    e.target.value = ""
    if (!file) return
    if (file.size > maxAvatarFileSize) {
      setMessage({ type: "error", text: "头像图片大小不能超过 5MB" })
      return
    }
    const reader = new FileReader()
    reader.onload = () => {
      if (typeof reader.result === "string") {
        setProfile(prev => ({ ...prev, avatar_url: reader.result as string }))
      }
    }
    reader.readAsDataURL(file)
  }

  return (
    <div className="space-y-6">
      <div className="flex items-center justify-end">
        <AutoSaveStatus status={autoSaveStatus} />
      </div>

      {message && (
        <AlertBanner variant={message.type === "error" ? "destructive" : "success"}>
          {message.text}
        </AlertBanner>
      )}

      {/* Appearance Section */}
      <section className="space-y-2.5">
        <div className="px-2 text-xs font-semibold text-muted-foreground">界面外观</div>
        <div className="hg-inset-group p-4">
          <div className="grid gap-3 sm:grid-cols-3">
            {themeOptions.map(opt => {
              const Icon = opt.icon
              const active = profile.theme === opt.value
              return (
                <button
                  key={opt.value}
                  type="button"
                  onClick={() => {
                    setProfile(prev => ({ ...prev, theme: opt.value }))
                    applyTheme(opt.value)
                    notifyUiThemeChanged()
                  }}
                  className={cn(
                    "flex flex-col items-start rounded-xl border p-3.5 text-left transition-all cursor-pointer",
                    active
                      ? "border-primary bg-[var(--color-surface-active)] ring-2 ring-ring"
                      : "border-border bg-secondary/35 hover:bg-secondary/70"
                  )}
                >
                  <div className="flex w-full items-center justify-between">
                    <Icon className={cn("h-4 w-4", active ? "text-primary" : "text-muted-foreground")} />
                    {active && <span className="h-2 w-2 rounded-full bg-primary" />}
                  </div>
                  <div className="mt-2.5 text-[13.5px] font-semibold text-foreground">{opt.label}</div>
                  <div className="mt-0.5 text-xs text-muted-foreground">{opt.desc}</div>
                </button>
              )
            })}
          </div>
        </div>
      </section>

      {/* Admin Profile & Credentials */}
      <section className="space-y-2.5">
        <div className="px-2 text-xs font-semibold text-muted-foreground">管理员资料与凭据</div>
        <div className="hg-inset-group divide-y divide-border">
          <div className="flex flex-wrap items-center justify-between gap-3 sm:gap-4 p-4">
            <div className="flex min-w-0 flex-1 items-center gap-3.5">
              <img
                src={profile.avatar_url || "/avater.jpg"}
                alt={profile.display_name || "admin"}
                className="h-12 w-12 shrink-0 rounded-full border border-border object-cover"
                onError={e => {
                  e.currentTarget.onerror = null
                  e.currentTarget.src = "/avater.jpg"
                }}
              />
              <div className="min-w-0">
                <div className="truncate text-[14px] font-semibold text-foreground">{profile.display_name || "admin"}</div>
                <div className="text-xs text-muted-foreground">支持 JPG / PNG / WebP，最大 5MB</div>
              </div>
            </div>
            <div>
              <input
                ref={fileInputRef}
                type="file"
                accept="image/*"
                className="hidden"
                onChange={handleAvatarUpload}
              />
              <Button variant="outline" size="sm" onClick={() => fileInputRef.current?.click()}>
                <Upload className="h-3.5 w-3.5" />
                更换头像
              </Button>
            </div>
          </div>

          <div className="divide-y divide-border/75">
            <div className="grid gap-1.5 px-4 py-3 sm:grid-cols-[140px_minmax(0,1fr)] sm:items-center sm:gap-4">
              <Label className="text-[13px] font-medium text-foreground">显示名称</Label>
              <Input
                value={profile.display_name}
                onChange={e => setProfile(prev => ({ ...prev, display_name: e.target.value }))}
                placeholder="admin"
              />
            </div>
            <div className="grid gap-1.5 px-4 py-3 sm:grid-cols-[140px_minmax(0,1fr)] sm:items-center sm:gap-4">
              <Label className="text-[13px] font-medium text-foreground">联系邮箱</Label>
              <Input
                type="email"
                value={profile.email}
                onChange={e => setProfile(prev => ({ ...prev, email: e.target.value }))}
                placeholder="admin@example.com"
              />
            </div>
            <div className="grid gap-1.5 px-4 py-3 sm:grid-cols-[140px_minmax(0,1fr)] sm:items-center sm:gap-4">
              <Label className="text-[13px] font-medium text-foreground">管理员登录名</Label>
              <Input
                value={admin.user}
                onChange={e => setAdmin(prev => ({ ...prev, user: e.target.value }))}
                placeholder="admin"
              />
            </div>
            <div className="grid gap-1.5 px-4 py-3 sm:grid-cols-[140px_minmax(0,1fr)] sm:items-center sm:gap-4">
              <Label className="text-[13px] font-medium text-foreground">管理员密码</Label>
              <Input
                type="password"
                value={admin.password}
                onChange={e => setAdmin(prev => ({ ...prev, password: e.target.value }))}
                placeholder="留空则保持当前密码不变"
              />
            </div>
          </div>
        </div>
      </section>

      {/* About Hexgate */}
      <section className="space-y-2.5">
        <div className="px-2 text-xs font-semibold text-muted-foreground">关于</div>
        <div className="hg-inset-group">
          <div className="flex flex-wrap items-center justify-between gap-3 sm:gap-4 p-4">
            <div className="flex min-w-0 items-center gap-3.5">
              <span className="flex h-10 w-10 shrink-0 items-center justify-center rounded-[11px] bg-primary text-primary-foreground">
                <HexgateLogo className="h-5 w-5 text-primary-foreground" />
              </span>
              <div className="min-w-0">
                <div className="flex items-center gap-2">
                  <span className="text-[14.5px] font-semibold tracking-[-0.015em] text-foreground">Hexgate</span>
                  <Badge variant="primary" className="font-mono">v{CURRENT_VERSION}</Badge>
                </div>
                <div className="text-xs text-muted-foreground">多网盘存储 · Emby 302 直连与自动化媒体控制中心</div>
              </div>
            </div>
            <Dialog>
              <DialogTrigger asChild>
                <Button variant="outline" size="xs" className="w-full sm:w-auto shrink-0">更新日志</Button>
              </DialogTrigger>
              <DialogContent className="max-w-xl">
                <DialogHeader>
                  <DialogTitle>Hexgate 更新日志</DialogTitle>
                  <DialogDescription>当前运行版本 v{CURRENT_VERSION}</DialogDescription>
                </DialogHeader>
                {visibleVersionHistory.length > 0 ? (
                  <div className="max-h-[60vh] divide-y divide-border overflow-y-auto rounded-xl border border-border bg-secondary/20">
                    {visibleVersionHistory.map((item, index) => (
                      <div key={item.version} className="grid grid-cols-1 gap-2 px-4 py-3 sm:grid-cols-[120px_minmax(0,1fr)]">
                        <div className="flex items-center gap-2 sm:flex-col sm:items-start sm:gap-1">
                          <div className="flex items-center gap-2">
                            <span className="font-mono text-xs font-semibold text-foreground">v{item.version}</span>
                            {index === 0 && <Badge variant="success">当前</Badge>}
                          </div>
                          <span className="font-mono text-[11px] text-muted-foreground">{item.date}</span>
                        </div>
                        <p className="text-[13px] leading-relaxed text-muted-foreground">{item.log}</p>
                      </div>
                    ))}
                  </div>
                ) : (
                  <div className="py-6 text-center text-xs text-muted-foreground">暂无更新日志</div>
                )}
              </DialogContent>
            </Dialog>
          </div>
        </div>
      </section>
    </div>
  )
}
