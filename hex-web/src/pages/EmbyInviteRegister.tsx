import { useEffect, useState } from "react"
import { useParams } from "react-router-dom"
import {
  AlertTriangle,
  CalendarClock,
  Check,
  CheckCircle2,
  Copy,
  FolderOpen,
  Loader2,
  Lock,
  Moon,
  Server,
  Sun,
  User,
} from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { HexgateLogo } from "@/components/HexgateLogo"
import { getErrorMessage } from "@/lib/config"
import { useTheme } from "@/lib/theme"
import { apiUrl, isEmbeddedInLux, withCsrfHeader } from "@/lib/utils"

interface InviteInspectInfo {
  valid: boolean
  status: string
  expires_at?: string
  remaining_uses?: number
  max_uses?: number
  library_scope?: "all" | "selected"
  allowed_library_names?: string[]
  account_valid_days?: number
  account_expiry_date?: string
  note?: string
  emby_url?: string
  error?: string
}

interface RegisterSuccess {
  message: string
  user_id: string
  username: string
  emby_url?: string
  library_scope?: string
  allowed_library_names?: string[]
  account_expiry_date?: string
}

function formatDateTime(raw?: string) {
  if (!raw) return "—"
  const d = new Date(raw)
  if (Number.isNaN(d.getTime())) return raw
  return d.toLocaleString("zh-CN", { hour12: false })
}

function statusText(status?: string) {
  switch (status) {
    case "used":
      return "该邀请链接已被使用完毕"
    case "expired":
      return "该邀请链接已过期"
    case "revoked":
      return "该邀请链接已被管理员撤销"
    default:
      return "邀请链接无效或不存在"
  }
}

export default function EmbyInviteRegisterPage() {
  const embedded = isEmbeddedInLux()
  const brand = embedded ? "Lux" : "Emby"
  const { token = "" } = useParams<{ token: string }>()
  const { colorMode, setColorMode } = useTheme()
  const isDark =
    colorMode === "dark" ||
    (colorMode === "system" &&
      typeof window !== "undefined" &&
      window.matchMedia("(prefers-color-scheme: dark)").matches)

  const [inspecting, setInspecting] = useState(true)
  const [invite, setInvite] = useState<InviteInspectInfo | null>(null)
  const [inspectError, setInspectError] = useState("")

  const [username, setUsername] = useState("")
  const [password, setPassword] = useState("")
  const [confirmPassword, setConfirmPassword] = useState("")
  const [submitting, setSubmitting] = useState(false)
  const [submitError, setSubmitError] = useState("")
  const [created, setCreated] = useState<RegisterSuccess | null>(null)
  const [copiedField, setCopiedField] = useState("")

  useEffect(() => {
    let active = true
    const run = async () => {
      setInspecting(true)
      setInspectError("")
      try {
        const res = await fetch(apiUrl(`/api/public/emby-invites/${encodeURIComponent(token)}`), {
          credentials: "same-origin",
        })
        const data = (await res.json()) as InviteInspectInfo
        if (!active) return
        if (!res.ok) {
          setInvite({ valid: false, status: data.status || "invalid", error: data.error })
        } else {
          setInvite(data)
        }
      } catch (err) {
        if (!active) return
        setInspectError(getErrorMessage(err, "无法连接服务器，请稍后重试"))
      } finally {
        if (active) setInspecting(false)
      }
    }
    if (token) {
      void run()
    } else {
      setInspecting(false)
      setInvite({ valid: false, status: "invalid", error: "缺少邀请令牌" })
    }
    return () => {
      active = false
    }
  }, [token])

  const copyValue = async (key: string, text: string) => {
    try {
      await navigator.clipboard.writeText(text)
      setCopiedField(key)
      window.setTimeout(() => setCopiedField(""), 1800)
    } catch {
      // ignore clipboard fallback errors
    }
  }

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault()
    setSubmitError("")
    const cleanUser = username.trim()
    if (cleanUser.length < 2) {
      setSubmitError("用户名至少需要 2 个字符")
      return
    }
    if (password.length < 6) {
      setSubmitError("密码至少需要 6 位字符")
      return
    }
    if (password !== confirmPassword) {
      setSubmitError("两次输入的密码不一致")
      return
    }
    setSubmitting(true)
    try {
      const res = await fetch(apiUrl(`/api/public/emby-invites/${encodeURIComponent(token)}/register`), {
        method: "POST",
        credentials: "same-origin",
        headers: withCsrfHeader("POST", { "Content-Type": "application/json" }),
        body: JSON.stringify({ username: cleanUser, password }),
      })
      const data = await res.json()
      if (!res.ok) {
        throw new Error(data.error || "注册失败")
      }
      setCreated(data as RegisterSuccess)
    } catch (err) {
      setSubmitError(getErrorMessage(err, "注册失败，请检查输入或稍后重试"))
    } finally {
      setSubmitting(false)
    }
  }

  return (
    <div className="hg-apple-ambient relative flex min-h-dvh items-center justify-center px-4 py-10">
      <button
        type="button"
        onClick={() => setColorMode(isDark ? "light" : "dark")}
        className="hg-glass fixed right-5 top-5 flex h-10 w-10 items-center justify-center rounded-full border border-[var(--hg-hairline-strong)] text-muted-foreground shadow-md transition-all hover:scale-105 hover:text-foreground cursor-pointer"
        title={isDark ? "切换为浅色模式" : "切换为深色模式"}
        aria-label={isDark ? "切换为浅色模式" : "切换为深色模式"}
      >
        {isDark ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />}
      </button>

      <div className="hg-glass mdy-page-enter w-full max-w-[440px] overflow-hidden rounded-[26px] border border-[var(--hg-hairline-strong)] p-7 sm:p-8 shadow-[var(--hg-shadow-elevated)]">
        <div className="text-center">
          <span className="mx-auto flex h-14 w-14 items-center justify-center rounded-[16px] bg-primary text-primary-foreground shadow-sm">
            <HexgateLogo className="h-7 w-7 text-primary-foreground" />
          </span>
          <h1 className="mt-5 text-[22px] font-bold tracking-[-0.03em] text-foreground">
            {brand} 邀请注册
          </h1>
          <p className="mt-1.5 text-[13px] text-muted-foreground">
            使用管理员签发的专属邀请链接自助开通 {brand} 媒体账号
          </p>
        </div>

        {inspecting ? (
          <div className="mt-8 flex flex-col items-center justify-center gap-3 py-8 text-muted-foreground">
            <Loader2 className="h-6 w-6 animate-spin text-primary" />
            <span className="text-xs">正在核验邀请链接有效性...</span>
          </div>
        ) : inspectError ? (
          <div className="mt-6 rounded-2xl border border-destructive/25 bg-destructive/10 p-4 text-center text-xs text-destructive">
            <AlertTriangle className="mx-auto mb-2 h-5 w-5" />
            {inspectError}
          </div>
        ) : created ? (
          <div className="mt-6 space-y-4">
            <div className="rounded-2xl border border-success/30 bg-success/10 p-4 text-center">
              <CheckCircle2 className="mx-auto h-8 w-8 text-success" />
              <div className="mt-2 text-sm font-semibold text-foreground">账号开通成功</div>
              <p className="mt-1 text-xs text-muted-foreground">
                你现在可以使用刚才设置的用户名和密码登录 {brand} {embedded ? "网页或客户端" : "客户端"}
              </p>
            </div>

            <div className="space-y-2.5 rounded-2xl border border-border/70 bg-muted/35 p-4 text-xs">
              <div className="flex items-center justify-between gap-2">
                <span className="text-muted-foreground">用户名</span>
                <span className="font-mono font-semibold text-foreground">{created.username}</span>
              </div>
              {created.emby_url && (
                <div className="flex items-center justify-between gap-2">
                  <span className="text-muted-foreground flex items-center gap-1">
                    <Server className="h-3.5 w-3.5" />
                    服务器地址
                  </span>
                  <div className="flex items-center gap-1.5">
                    <span className="max-w-[180px] truncate font-mono text-foreground">{created.emby_url}</span>
                    <Button
                      size="xs"
                      variant="outline"
                      type="button"
                      onClick={() => void copyValue("emby", created.emby_url || "")}
                    >
                      {copiedField === "emby" ? <Check className="h-3 w-3 text-success" /> : <Copy className="h-3 w-3" />}
                    </Button>
                  </div>
                </div>
              )}
              {created.account_expiry_date && (
                <div className="flex items-center justify-between gap-2">
                  <span className="text-muted-foreground">账号有效期至</span>
                  <span className="font-mono text-foreground">{created.account_expiry_date.slice(0, 10)}</span>
                </div>
              )}
              <div className="flex items-start justify-between gap-2 pt-1 border-t border-border/50">
                <span className="text-muted-foreground shrink-0">可见媒体库</span>
                <div className="flex flex-wrap justify-end gap-1">
                  {created.library_scope === "selected" && created.allowed_library_names?.length ? (
                    created.allowed_library_names.map(name => (
                      <Badge key={name} variant="blue" className="text-[11px]">
                        {name}
                      </Badge>
                    ))
                  ) : (
                    <Badge variant="success" className="text-[11px]">
                      全部媒体库
                    </Badge>
                  )}
                </div>
              </div>
            </div>
          </div>
        ) : !invite?.valid ? (
          <div className="mt-6 rounded-2xl border border-warning/30 bg-warning/10 p-5 text-center space-y-2">
            <AlertTriangle className="mx-auto h-6 w-6 text-warning" />
            <div className="text-sm font-semibold text-foreground">邀请链接不可用</div>
            <p className="text-xs text-muted-foreground">
              {invite?.error || statusText(invite?.status)}
            </p>
          </div>
        ) : (
          <>
            <div className="mt-5 space-y-2.5 rounded-2xl border border-border/70 bg-muted/35 p-3.5 text-xs">
              <div className="flex items-start justify-between gap-2">
                <span className="flex items-center gap-1.5 text-muted-foreground shrink-0">
                  <FolderOpen className="h-3.5 w-3.5" />
                  授权媒体库
                </span>
                <div className="flex flex-wrap justify-end gap-1">
                  {invite.library_scope === "selected" && invite.allowed_library_names?.length ? (
                    invite.allowed_library_names.map(name => (
                      <Badge key={name} variant="blue" className="text-[11px]">
                        {name}
                      </Badge>
                    ))
                  ) : (
                    <Badge variant="teal" className="text-[11px]">
                      全部媒体库
                    </Badge>
                  )}
                </div>
              </div>

              <div className="flex items-center justify-between gap-2">
                <span className="flex items-center gap-1.5 text-muted-foreground">
                  <CalendarClock className="h-3.5 w-3.5" />
                  链接有效至
                </span>
                <span className="font-mono text-foreground">{formatDateTime(invite.expires_at)}</span>
              </div>

              {(invite.account_valid_days || invite.account_expiry_date) ? (
                <div className="flex items-center justify-between gap-2">
                  <span className="text-muted-foreground">账号有效期</span>
                  <span className="font-medium text-foreground">
                    {invite.account_expiry_date
                      ? `固定至 ${invite.account_expiry_date.slice(0, 10)}`
                      : `注册后 ${invite.account_valid_days} 天`}
                  </span>
                </div>
              ) : null}

              {invite.note && (
                <div className="border-t border-border/50 pt-2 text-[11.5px] text-muted-foreground">
                  备注：{invite.note}
                </div>
              )}
            </div>

            <form onSubmit={handleSubmit} className="mt-5 space-y-3.5">
              <div className="space-y-1.5">
                <Label htmlFor="invite-username" className="text-xs font-medium text-muted-foreground">
                  {brand} 用户名
                </Label>
                <div className="relative">
                  <User className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-muted-foreground/75" />
                  <Input
                    id="invite-username"
                    autoComplete="username"
                    value={username}
                    onChange={e => setUsername(e.target.value)}
                    placeholder="2–40 位字母、数字或中文"
                    className="h-10.5 rounded-xl pl-9.5"
                    required
                  />
                </div>
              </div>

              <div className="space-y-1.5">
                <Label htmlFor="invite-password" className="text-xs font-medium text-muted-foreground">
                  设置密码
                </Label>
                <div className="relative">
                  <Lock className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-muted-foreground/75" />
                  <Input
                    id="invite-password"
                    type="password"
                    autoComplete="new-password"
                    value={password}
                    onChange={e => setPassword(e.target.value)}
                    placeholder="至少 6 位字符"
                    className="h-10.5 rounded-xl pl-9.5"
                    required
                  />
                </div>
              </div>

              <div className="space-y-1.5">
                <Label htmlFor="invite-password-confirm" className="text-xs font-medium text-muted-foreground">
                  确认密码
                </Label>
                <div className="relative">
                  <Lock className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-muted-foreground/75" />
                  <Input
                    id="invite-password-confirm"
                    type="password"
                    autoComplete="new-password"
                    value={confirmPassword}
                    onChange={e => setConfirmPassword(e.target.value)}
                    placeholder="再次输入密码"
                    className="h-10.5 rounded-xl pl-9.5"
                    required
                  />
                </div>
              </div>

              {submitError && (
                <div className="rounded-xl border border-destructive/25 bg-destructive/12 px-3.5 py-2.5 text-[12.5px] text-destructive">
                  {submitError}
                </div>
              )}

              <Button type="submit" size="lg" className="mt-2 h-11 w-full rounded-xl text-[14px] font-semibold" disabled={submitting}>
                {submitting ? "正在创建账号..." : "完成注册"}
              </Button>
            </form>
          </>
        )}
      </div>
    </div>
  )
}
