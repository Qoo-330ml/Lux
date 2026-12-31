import { useEffect, useState } from "react"
import { useNavigate } from "react-router-dom"
import {
  Eye,
  EyeOff,
  Lock,
  Moon,
  Sun,
  User,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { HexgateLogo } from "@/components/HexgateLogo"
import { getErrorMessage } from "@/lib/primitives"
import { apiUrl, isEmbeddedBase, probeEmbeddedSession, setToken, withCsrfHeader } from "@/lib/utils"
import { clearApiQueryCache } from "@/lib/query"
import { useTheme } from "@/lib/theme"
import { CURRENT_VERSION } from "@/lib/version"

export default function LoginPage() {
  const [username, setUsername] = useState("")
  const [password, setPassword] = useState("")
  const [showPassword, setShowPassword] = useState(false)
  const [error, setError] = useState("")
  const [loading, setLoading] = useState(false)
  const navigate = useNavigate()
  const { colorMode, setColorMode } = useTheme()
  const embedded = isEmbeddedBase()

  useEffect(() => {
    if (!embedded) return
    let active = true
    void probeEmbeddedSession().then(info => {
      if (!active) return
      if (info.authenticated) {
        navigate("/", { replace: true })
      } else if (info.embeddedInLux) {
        window.location.replace("/")
      }
    })
    return () => {
      active = false
    }
  }, [embedded, navigate])

  if (embedded) {
    return null
  }
  const isDark =
    colorMode === "dark" ||
    (colorMode === "system" &&
      typeof window !== "undefined" &&
      window.matchMedia("(prefers-color-scheme: dark)").matches)

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault()
    setError("")
    const cleanUser = username.trim()
    if (!cleanUser || !password) {
      setError("请输入管理员账号和密码")
      return
    }
    setLoading(true)
    try {
      const res = await fetch(apiUrl("/api/login"), {
        method: "POST",
        credentials: "same-origin",
        headers: withCsrfHeader("POST", { "Content-Type": "application/json" }),
        body: JSON.stringify({ username: cleanUser, password }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "登录失败")
      clearApiQueryCache()
      setToken(data.token)
      navigate("/", { replace: true })
    } catch (err: unknown) {
      setError(getErrorMessage(err, "登录失败"))
    } finally {
      setLoading(false)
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

      <div className="mdy-page-enter w-full max-w-[404px] overflow-hidden rounded-[22px] border border-border bg-[var(--hg-settings-group)] p-7 sm:p-8 shadow-[var(--hg-shadow-elevated)]">
        <div className="text-center">
          <span className="mx-auto flex h-13 w-13 items-center justify-center rounded-[15px] bg-primary text-primary-foreground">
            <HexgateLogo className="h-6.5 w-6.5 text-primary-foreground" />
          </span>
          <h1 className="mt-5 text-[24px] font-bold tracking-[-0.035em] text-foreground">
            登录 Lux
          </h1>
          <p className="mt-1.5 text-[13px] text-muted-foreground">
            {`多网盘直连与 Emby 媒体控制中心 · v${CURRENT_VERSION}`}
          </p>
        </div>

        <form onSubmit={handleSubmit} className="mt-5 space-y-4">
          <div className="space-y-1.5">
            <Label htmlFor="username" className="text-xs font-medium text-muted-foreground">
              管理员账号
            </Label>
            <div className="relative">
              <User className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-muted-foreground/75" />
              <Input
                id="username"
                autoComplete="username"
                value={username}
                onChange={(e) => setUsername(e.target.value)}
                placeholder="admin"
                className="h-10.5 rounded-xl pl-9.5"
                required
              />
            </div>
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="password" className="text-xs font-medium text-muted-foreground">
              密码
            </Label>
            <div className="relative">
              <Lock className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-muted-foreground/75" />
              <Input
                id="password"
                type={showPassword ? "text" : "password"}
                autoComplete="current-password"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                placeholder="输入管理员密码"
                className="h-10.5 rounded-xl pl-9.5 pr-9.5"
                required
              />
              <button
                type="button"
                onClick={() => setShowPassword((prev) => !prev)}
                className="absolute right-2.5 top-1/2 flex h-7 w-7 -translate-y-1/2 items-center justify-center rounded-lg text-muted-foreground transition-colors hover:text-foreground cursor-pointer"
                aria-label={showPassword ? "隐藏密码" : "显示密码"}
                tabIndex={-1}
              >
                {showPassword ? <EyeOff className="h-3.5 w-3.5" /> : <Eye className="h-3.5 w-3.5" />}
              </button>
            </div>
          </div>

          {error && (
            <div className="rounded-xl border border-destructive/25 bg-destructive/12 px-3.5 py-2.5 text-[12.5px] text-destructive">
              {error}
            </div>
          )}

          <Button
            type="submit"
            size="lg"
            className="mt-2 h-11 w-full rounded-xl text-[14px] font-semibold"
            disabled={loading}
          >
            {loading ? "正在验证..." : "进入控制台"}
          </Button>
        </form>

        <div className="mt-4 flex items-center justify-center gap-2 text-[11.5px] text-muted-foreground">
          <span className="h-1.5 w-1.5 rounded-full bg-success" />
          <span>管理员控制台 · 安全会话</span>
        </div>
      </div>
    </div>
  )
}
