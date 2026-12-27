import { useEffect, useRef, useState } from "react"
import { useNavigate } from "react-router-dom"
import {
  ArrowLeft,
  ChevronsUpDown,
  Info,
  LogOut,
  Monitor,
  Moon,
  Sun,
  UserRound,
  type LucideIcon,
} from "lucide-react"
import { clearToken, cn, isEmbeddedInLux, logoutEmbeddedLux } from "@/lib/utils"
import { clearApiQueryCache } from "@/lib/query"
import { stopServerEvents } from "@/lib/sse"
import { useTheme } from "@/lib/theme"
import type { ProfileData, ThemeMode } from "@/lib/config"

const themeChoices: Array<{ value: ThemeMode; label: string; icon: LucideIcon }> = [
  { value: "light", label: "浅色", icon: Sun },
  { value: "dark", label: "深色", icon: Moon },
  { value: "system", label: "系统", icon: Monitor },
]

type AccountMenuProps = {
  profile: ProfileData
  collapsed?: boolean
  fullWidth?: boolean
  avatarOnly?: boolean
  placement?: "top" | "bottom"
  onOpenAccountSettings: () => void
}

function MenuItem({
  icon: Icon,
  label,
  onClick,
  destructive,
}: {
  icon: LucideIcon
  label: string
  onClick: () => void
  destructive?: boolean
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={cn(
        "flex h-9 w-full items-center gap-2.5 rounded-xl px-2.5 text-left text-[13px] font-medium transition-colors cursor-pointer",
        destructive
          ? "text-destructive hover:bg-destructive/12"
          : "text-foreground/85 hover:bg-[var(--color-surface-hover)] hover:text-foreground"
      )}
    >
      <Icon className="h-3.5 w-3.5 shrink-0 opacity-80" />
      <span className="min-w-0 flex-1 truncate">{label}</span>
    </button>
  )
}

export default function AccountMenu({
  profile,
  collapsed = false,
  fullWidth = false,
  avatarOnly = false,
  placement = "bottom",
  onOpenAccountSettings,
}: AccountMenuProps) {
  const navigate = useNavigate()
  const { colorMode, setColorMode } = useTheme()
  const [open, setOpen] = useState(false)
  const containerRef = useRef<HTMLDivElement>(null)
  const displayName = profile.display_name || "admin"
  const initials = displayName.slice(0, 2).toUpperCase()

  useEffect(() => {
    if (!open) return
    const handlePointerDown = (event: PointerEvent) => {
      if (!containerRef.current?.contains(event.target as Node)) setOpen(false)
    }
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpen(false)
    }
    document.addEventListener("pointerdown", handlePointerDown)
    document.addEventListener("keydown", handleKeyDown)
    return () => {
      document.removeEventListener("pointerdown", handlePointerDown)
      document.removeEventListener("keydown", handleKeyDown)
    }
  }, [open])

  const openUnifiedAccount = () => {
    setOpen(false)
    onOpenAccountSettings()
  }

  const handleLogout = () => {
    stopServerEvents()
    clearApiQueryCache()
    setOpen(false)
    if (isEmbeddedInLux()) {
      void logoutEmbeddedLux()
      return
    }
    clearToken()
    navigate("/login", { replace: true })
  }

  return (
    <div ref={containerRef} className={cn("relative", fullWidth && "w-full")}>
      <button
        type="button"
        onClick={() => setOpen(v => !v)}
        className={cn(
          "flex items-center text-left transition-all cursor-pointer",
          avatarOnly
            ? "rounded-full p-0 hover:opacity-90 active:scale-95"
            : fullWidth
              ? "w-full gap-2.5 rounded-[10px] px-2 py-1.5 hover:bg-[var(--color-surface-hover)]"
              : "rounded-full border border-border bg-card p-1 hover:border-[var(--hg-hairline-strong)] hover:bg-[hsl(var(--bg-card-hover))]",
          !avatarOnly && open && (fullWidth ? "bg-[var(--color-surface-active)]" : "border-primary/50 bg-[var(--color-surface-active)]"),
          !fullWidth && !avatarOnly && (collapsed ? "justify-center" : "sm:gap-2 sm:pr-2.5")
        )}
        aria-haspopup="menu"
        aria-expanded={open}
        title={displayName}
      >
        {profile.avatar_url && profile.avatar_url !== "/avater.jpg" ? (
          <img
            src={profile.avatar_url}
            alt={displayName}
            className={cn(
              "shrink-0 rounded-full object-cover",
              avatarOnly ? "h-8 w-8 ring-1 ring-black/10 dark:ring-white/15" : "h-7 w-7 border border-border"
            )}
            onError={event => {
              event.currentTarget.onerror = null
              event.currentTarget.src = "/avater.jpg"
            }}
          />
        ) : (
          <span
            className={cn(
              "flex shrink-0 items-center justify-center rounded-full bg-primary font-semibold text-primary-foreground",
              avatarOnly ? "h-8 w-8 text-[12px]" : "h-7 w-7 text-[11px]"
            )}
          >
            {initials}
          </span>
        )}
        {fullWidth ? (
          <>
            <div className="min-w-0 flex-1 leading-tight">
              <div className="truncate text-[13px] font-semibold text-foreground">{displayName}</div>
              <div className="truncate text-[11px] text-muted-foreground">管理员</div>
            </div>
            <ChevronsUpDown className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
          </>
        ) : (
          !collapsed && !avatarOnly && (
            <span className="hidden max-w-[96px] truncate text-[12.5px] font-medium text-foreground sm:inline">
              {displayName}
            </span>
          )
        )}
      </button>

      <div
        className={cn(
          "hg-glass absolute z-50 w-56 overflow-hidden rounded-2xl border border-[var(--hg-hairline-strong)] p-1.5 text-popover-foreground shadow-[var(--hg-shadow-elevated)] transition-all duration-150",
          placement === "top" ? "bottom-full left-0 mb-2 origin-bottom-left" : "right-0 top-full mt-2 origin-top-right",
          open ? "scale-100 opacity-100" : "pointer-events-none scale-95 opacity-0"
        )}
        role="menu"
      >
        <div className="border-b border-border px-2.5 py-2">
          <div className="flex items-center justify-between gap-2">
            <span className="truncate text-[13px] font-semibold text-foreground">{displayName}</span>
            <span className="inline-flex items-center gap-1 rounded-full bg-success/15 px-2 py-0.5 text-[10.5px] font-medium text-success">
              <span className="h-1.5 w-1.5 rounded-full bg-success" />
              管理员
            </span>
          </div>
          <div className="mt-0.5 text-[11.5px] text-muted-foreground">偏好与凭据统一收拢在设置中心</div>
        </div>
        <div className="border-b border-border px-2 py-2">
          <div className="mb-1.5 px-0.5 text-[11px] font-medium text-muted-foreground">外观主题</div>
          <div className="grid grid-cols-3 gap-1 rounded-xl bg-secondary/80 p-1">
            {themeChoices.map(opt => {
              const Icon = opt.icon
              const active = colorMode === opt.value
              return (
                <button
                  key={opt.value}
                  type="button"
                  onClick={() => setColorMode(opt.value)}
                  className={cn(
                    "flex h-7 items-center justify-center gap-1 rounded-lg text-[11.5px] font-medium transition-all cursor-pointer",
                    active
                      ? "bg-card text-foreground shadow-xs"
                      : "text-muted-foreground hover:text-foreground"
                  )}
                  aria-pressed={active}
                >
                  <Icon className="h-3.5 w-3.5 shrink-0" />
                  <span>{opt.label}</span>
                </button>
              )
            })}
          </div>
        </div>
        <div className="py-1">
          {isEmbeddedInLux() && (
            <MenuItem
              icon={ArrowLeft}
              label="返回 Lux 媒体库"
              onClick={() => {
                setOpen(false)
                window.location.href = "/"
              }}
            />
          )}
          <MenuItem icon={UserRound} label="管理员资料与密码" onClick={openUnifiedAccount} />
          <MenuItem icon={Info} label="关于 Hexgate" onClick={openUnifiedAccount} />
        </div>
        <div className="border-t border-border pt-1">
          <MenuItem icon={LogOut} label="退出登录" destructive onClick={handleLogout} />
        </div>
      </div>
    </div>
  )
}
