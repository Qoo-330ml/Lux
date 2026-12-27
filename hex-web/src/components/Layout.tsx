import { Suspense, lazy, useCallback, useEffect, useMemo, useRef, useState } from "react"
import { NavLink, Outlet, useLocation, useNavigate } from "react-router-dom"
import {
  ArrowLeft,
  ChevronLeft,
  LayoutDashboard,
  Pin,
  Search,
  Settings,
  Sparkles,
  X,
  type LucideIcon,
} from "lucide-react"
import { apiFetch, applyTheme, applyUiTheme, cn, isEmbeddedInLux } from "@/lib/utils"
import { normalizeTheme, type ProfileData } from "@/lib/config"
import { useUiModulePrefs } from "@/lib/uiModules"
import { findPinnableSidebarPage, useSidebarPins } from "@/lib/sidebarPins"
import { startServerEvents, stopServerEvents } from "@/lib/sse"
import type { LayoutOutletContext } from "@/lib/layoutContext"
import { HexgateLogo } from "@/components/HexgateLogo"
import AccountMenu from "@/components/AccountMenu"
import MobileBottomDock, { type DockNavItem } from "@/components/MobileBottomDock"

const CommandPalette = lazy(() => import("@/components/CommandPalette"))
const SmartLinkSubmitDialog = lazy(() => import("@/components/SmartLinkSubmitDialog"))

const defaultProfile: ProfileData = {
  display_name: "admin",
  email: "",
  avatar_url: "/avater.jpg",
  theme: "system",
  ui_theme: "default",
}

type SidebarItem = {
  to: string
  label: string
  icon: LucideIcon
  end?: boolean
}

const OPS_SUB_PREFIXES = ["/emby", "/storage", "/pipeline", "/downloaders", "/payments", "/logs"]

const ROUTE_LABELS: Array<{ prefix: string; label: string; exact?: boolean }> = [
  { prefix: "/", label: "主页", exact: true },
  { prefix: "/emby", label: "Emby" },
  { prefix: "/discover", label: "资源订阅" },
  { prefix: "/storage", label: "存储与文件" },
  { prefix: "/pipeline", label: "媒体管线" },
  { prefix: "/downloaders", label: "下载器" },
  { prefix: "/payments", label: "支付与积分" },
  { prefix: "/logs", label: "系统日志" },
  { prefix: "/settings/general", label: "基础与偏好" },
  { prefix: "/settings/notify", label: "通知通道" },
  { prefix: "/settings/extensions", label: "订阅源与插件" },
  { prefix: "/settings", label: "系统设置" },
]

function isPathActive(pathname: string, to: string, end?: boolean) {
  if (end) return pathname === to
  return pathname === to || pathname.startsWith(`${to}/`)
}

function getRouteLabel(pathname: string) {
  for (const item of ROUTE_LABELS) {
    if (item.exact ? pathname === item.prefix : pathname === item.prefix || pathname.startsWith(`${item.prefix}/`)) {
      return item.label
    }
  }
  return "Hexgate"
}

export default function Layout() {
  const location = useLocation()
  const navigate = useNavigate()
  const [modulePrefs] = useUiModulePrefs()
  const { pinnedItems, isPinned, togglePin, unpin } = useSidebarPins()
  const [cmdkOpen, setCmdkOpen] = useState(false)
  const [cmdkMounted, setCmdkMounted] = useState(false)
  const [linkSubmitOpen, setLinkSubmitOpen] = useState(false)
  const [linkSubmitMounted, setLinkSubmitMounted] = useState(false)
  const [profile, setProfile] = useState<ProfileData>(defaultProfile)
  const [scrolled, setScrolled] = useState(false)
  const mainRef = useRef<HTMLElement>(null)

  const openCmdk = useCallback((next: boolean | ((prev: boolean) => boolean)) => {
    setCmdkOpen(prev => {
      const resolved = typeof next === "function" ? next(prev) : next
      if (resolved) setCmdkMounted(true)
      return resolved
    })
  }, [])

  const openLinkSubmit = useCallback((next: boolean) => {
    if (next) setLinkSubmitMounted(true)
    setLinkSubmitOpen(next)
  }, [])

  useEffect(() => {
    const handleGlobalKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault()
        openCmdk(prev => !prev)
      } else if ((e.metaKey || e.ctrlKey) && e.key === ",") {
        e.preventDefault()
        navigate("/settings")
      }
    }
    const handleOpenLinkSubmit = () => openLinkSubmit(true)
    window.addEventListener("keydown", handleGlobalKey)
    window.addEventListener("hexgate:open-link-submit", handleOpenLinkSubmit)
    return () => {
      window.removeEventListener("keydown", handleGlobalKey)
      window.removeEventListener("hexgate:open-link-submit", handleOpenLinkSubmit)
    }
  }, [navigate, openCmdk, openLinkSubmit])

  // Reset scroll position & floating bar state on top-level route change
  useEffect(() => {
    if (mainRef.current) {
      mainRef.current.scrollTop = 0
    }
    setScrolled(false)
  }, [location.pathname])

  // 桌面端侧边栏与移动端底部完全统一：仅保留「主页」「订阅发现」，其余 6 个运维工作台统一收纳在「系统设置」
  const desktopNavItems = useMemo<SidebarItem[]>(() => {
    return [
      { to: "/", label: "主页", icon: LayoutDashboard, end: true },
      ...(modulePrefs.subscriptions
        ? [{ to: "/discover", label: "订阅发现", icon: Sparkles }]
        : []),
    ]
  }, [modulePrefs.subscriptions])

  const fromHome = (location.state as { from?: string } | null)?.from === "/"

  // 移动端底部胶囊严格保持「主页 / 订阅 / 设置」三项；运维路由归属「设置」（从主页「正在播放 ›」点入时归属「主页」）
  const mobileDockItems = useMemo<DockNavItem[]>(() => {
    return [
      {
        to: "/",
        label: "主页",
        shortLabel: "主页",
        icon: LayoutDashboard,
        end: true,
        mobilePrimary: true,
        matchPrefixes: fromHome ? OPS_SUB_PREFIXES : undefined,
      },
      ...(modulePrefs.subscriptions
        ? [{ to: "/discover", label: "订阅", shortLabel: "订阅", icon: Sparkles, mobilePrimary: true }]
        : []),
      {
        to: "/settings",
        label: "设置",
        shortLabel: "设置",
        icon: Settings,
        mobilePrimary: true,
        matchPrefixes: fromHome ? undefined : OPS_SUB_PREFIXES,
      },
    ]
  }, [fromHome, modulePrefs.subscriptions])

  const loadProfile = useCallback(() => {
    apiFetch("/api/profile")
      .then(r => r.json())
      .then(data => {
        const nextProfile: ProfileData = {
          display_name: data?.data?.display_name || defaultProfile.display_name,
          email: data?.data?.email ?? "",
          avatar_url: data?.data?.avatar_url || defaultProfile.avatar_url,
          theme: normalizeTheme(data?.data?.theme),
          ui_theme: "default",
        }
        setProfile(nextProfile)
        if (!isEmbeddedInLux()) {
          applyTheme(nextProfile.theme)
        }
        applyUiTheme("default")
      })
      .catch(() => {
        setProfile(defaultProfile)
      })
  }, [])

  useEffect(() => {
    startServerEvents()
    return () => stopServerEvents()
  }, [])

  useEffect(() => {
    loadProfile()
    window.addEventListener("hexgate:profile-updated", loadProfile)
    return () => window.removeEventListener("hexgate:profile-updated", loadProfile)
  }, [loadProfile])

  const outletContext = useMemo<LayoutOutletContext>(
    () => ({
      profile,
      openCmdk: () => openCmdk(true),
      openLinkSubmit: () => openLinkSubmit(true),
    }),
    [openCmdk, openLinkSubmit, profile]
  )

  const isSettingsRoute = location.pathname === "/settings" || location.pathname.startsWith("/settings/")
  const isSettingsSubRoute = location.pathname.startsWith("/settings/")
  const isOpsSubRoute = OPS_SUB_PREFIXES.some(
    prefix => location.pathname === prefix || location.pathname.startsWith(`${prefix}/`)
  )
  const currentPinnable = findPinnableSidebarPage(location.pathname)
  const isCurrentPinned = currentPinnable ? isPinned(currentPinnable.to) : false
  const isSecondaryStage = isSettingsRoute || isOpsSubRoute
  const isDesktopSettingsActive =
    (isSettingsRoute && !isCurrentPinned) || (isOpsSubRoute && !fromHome && !isCurrentPinned)
  const showDesktopBackToSettings = isOpsSubRoute || isSettingsSubRoute
  const currentTitle = getRouteLabel(location.pathname)

  return (
    <div className="relative flex h-dvh w-full overflow-hidden bg-background text-foreground">
      {/* Desktop: Apple Podcasts Style Translucent Left Sidebar (lg and up) */}
      <aside
        aria-label="主导航"
        className="hg-sidebar-shell hidden w-[228px] shrink-0 flex-col border-r border-border lg:flex select-none"
      >
        {/* Brand */}
        <div className="flex h-13 shrink-0 items-center justify-between px-4">
          <NavLink to="/" className="group flex items-center gap-2.5 text-foreground">
            <span className="flex h-7 w-7 shrink-0 items-center justify-center rounded-[8px] bg-primary text-primary-foreground shadow-xs transition-transform duration-150 group-hover:scale-[1.04]">
              <HexgateLogo className="h-[15px] w-[15px] text-primary-foreground" />
            </span>
            <span className="text-[15px] font-bold tracking-[-0.025em]">Hexgate</span>
          </NavLink>
          {isEmbeddedInLux() && (
            <a
              href="/"
              className="inline-flex h-7 items-center gap-1 rounded-full bg-black/[0.055] px-2.5 text-[11.5px] font-medium text-muted-foreground transition-colors hover:bg-black/[0.09] hover:text-foreground dark:bg-white/[0.08] dark:hover:bg-white/[0.14]"
              title="返回 Lux 媒体库"
            >
              <ArrowLeft className="h-3 w-3 shrink-0" />
              <span>Lux</span>
            </a>
          )}
        </div>

        {/* Compact Apple Search Trigger */}
        <div className="px-3 pb-2">
          <button
            type="button"
            onClick={() => openCmdk(true)}
            className="flex h-8 w-full items-center justify-between gap-2 rounded-[9px] bg-black/[0.055] px-2.5 text-[12.5px] text-muted-foreground transition-colors hover:bg-black/[0.08] hover:text-foreground dark:bg-white/[0.08] dark:hover:bg-white/[0.12] cursor-pointer"
            aria-label="搜索页面或设置 (⌘K)"
          >
            <span className="flex items-center gap-2">
              <Search className="h-3.5 w-3.5" />
              <span>搜索</span>
            </span>
            <kbd className="rounded bg-background/70 px-1.5 py-0.2 font-mono text-[10px] text-muted-foreground">
              ⌘K
            </kbd>
          </button>
        </div>

        {/* Minimal Apple Podcasts Navigation — Unified with Mobile 3-Pillar IA + Optional User Pins */}
        <nav className="flex-1 overflow-y-auto px-2.5 py-2">
          <div className="space-y-0.5">
            {desktopNavItems.map(item => {
              const Icon = item.icon
              const active =
                isPathActive(location.pathname, item.to, item.end) ||
                (item.to === "/" && isOpsSubRoute && fromHome && !isCurrentPinned)
              return (
                <NavLink
                  key={item.to}
                  to={item.to}
                  end={item.end}
                  aria-current={active ? "page" : undefined}
                  className={cn(
                    "flex h-9 items-center gap-2.5 rounded-[8px] px-2.5 text-[13.5px] transition-colors",
                    active
                      ? "bg-[var(--color-surface-active)] font-semibold text-foreground"
                      : "font-medium text-foreground/82 hover:bg-[var(--color-surface-hover)] hover:text-foreground"
                  )}
                >
                  <Icon
                    className={cn("h-[16px] w-[16px] shrink-0 text-primary", !active && "opacity-90")}
                    strokeWidth={active ? 2.2 : 1.9}
                  />
                  <span className="min-w-0 flex-1 truncate">{item.label}</span>
                </NavLink>
              )
            })}
          </div>

          {pinnedItems.length > 0 && (
            <div className="mt-4 space-y-0.5">
              <div className="px-2.5 pb-1 text-[11px] font-semibold tracking-[0.02em] text-muted-foreground/75">
                已固定
              </div>
              {pinnedItems.map(item => {
                const Icon = item.icon
                const active = isPathActive(location.pathname, item.to)
                return (
                  <div key={item.to} className="group/pin relative flex items-center">
                    <NavLink
                      to={item.to}
                      aria-current={active ? "page" : undefined}
                      className={cn(
                        "flex h-9 w-full items-center gap-2.5 rounded-[8px] pl-2.5 pr-8 text-[13.5px] transition-colors",
                        active
                          ? "bg-[var(--color-surface-active)] font-semibold text-foreground"
                          : "font-medium text-foreground/82 hover:bg-[var(--color-surface-hover)] hover:text-foreground"
                      )}
                    >
                      <Icon
                        className={cn("h-[16px] w-[16px] shrink-0 text-primary", !active && "opacity-90")}
                        strokeWidth={active ? 2.2 : 1.9}
                      />
                      <span className="min-w-0 flex-1 truncate">{item.label}</span>
                    </NavLink>
                    <button
                      type="button"
                      onClick={() => unpin(item.to)}
                      title={`从侧边栏移除「${item.label}」`}
                      aria-label={`取消固定 ${item.label}`}
                      className="absolute right-1.5 flex h-6 w-6 items-center justify-center rounded-[6px] text-muted-foreground/70 opacity-0 transition-opacity hover:bg-black/[0.06] hover:text-foreground focus-visible:opacity-100 group-hover/pin:opacity-100 dark:hover:bg-white/[0.1] cursor-pointer"
                    >
                      <X className="h-3.5 w-3.5" />
                    </button>
                  </div>
                )
              })}
            </div>
          )}
        </nav>

        {/* Pinned Footer: Unified Settings (incl. Ops & Library) + Admin Account */}
        <div className="shrink-0 space-y-1 border-t border-border p-2.5">
          {isEmbeddedInLux() && (
            <a
              href="/"
              className="flex h-9 items-center gap-2.5 rounded-[8px] px-2.5 text-[13.5px] font-medium text-foreground/82 transition-colors hover:bg-[var(--color-surface-hover)] hover:text-foreground"
            >
              <ArrowLeft className="h-[16px] w-[16px] shrink-0 text-primary opacity-90" strokeWidth={1.9} />
              <span className="min-w-0 flex-1 truncate">返回 Lux 媒体库</span>
            </a>
          )}
          <NavLink
            to="/settings"
            aria-current={isDesktopSettingsActive ? "page" : undefined}
            className={cn(
              "flex h-9 items-center gap-2.5 rounded-[8px] px-2.5 text-[13.5px] transition-colors",
              isDesktopSettingsActive
                ? "bg-[var(--color-surface-active)] font-semibold text-foreground"
                : "font-medium text-foreground/82 hover:bg-[var(--color-surface-hover)] hover:text-foreground"
            )}
          >
            <Settings
              className={cn("h-[16px] w-[16px] shrink-0 text-primary", !isDesktopSettingsActive && "opacity-90")}
              strokeWidth={isDesktopSettingsActive ? 2.2 : 1.9}
            />
            <span className="min-w-0 flex-1 truncate">系统设置</span>
            <kbd className="rounded bg-background/70 px-1.5 py-0.2 font-mono text-[10px] text-muted-foreground">
              ⌘,
            </kbd>
          </NavLink>

          <div className="pt-0.5">
            <AccountMenu
              profile={profile}
              fullWidth
              placement="top"
              onOpenAccountSettings={() => navigate("/settings/general")}
            />
          </div>
        </div>
      </aside>

      {/* Right Main Column — True Dual Canvas (Pure White/Black Primary vs Apple Inset Grouped Secondary) */}
      <div
        className={cn(
          "flex min-w-0 flex-1 flex-col overflow-hidden",
          isSecondaryStage ? "hg-settings-stage bg-[var(--hg-settings-canvas)]" : "bg-background"
        )}
      >
        {/* Mobile Pushed-In Ops Navigation Bar ONLY (Root tabs have ZERO top bar — Apple Podcasts iOS style) */}
        {isOpsSubRoute && (
          <header className="hg-glass pt-safe sticky top-0 z-30 shrink-0 border-b border-border/80 lg:hidden">
            <div className="mx-auto flex h-11 w-full items-center justify-between gap-2 px-3">
              <button
                type="button"
                onClick={() => navigate(fromHome ? "/" : "/settings")}
                className="inline-flex shrink-0 items-center gap-0.5 text-[15px] font-medium text-primary cursor-pointer"
              >
                <ChevronLeft className="h-5 w-5 -ml-1" />
                <span>{fromHome ? "主页" : "设置"}</span>
              </button>

              <span className="min-w-0 truncate text-[15px] font-semibold text-foreground">
                {currentTitle}
              </span>

              <button
                type="button"
                onClick={() => openCmdk(true)}
                className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full text-primary transition-colors hover:bg-[var(--color-surface-hover)] cursor-pointer"
                aria-label="搜索页面或设置 (⌘K)"
              >
                <Search className="h-4 w-4" />
              </button>
            </div>
          </header>
        )}

        {/* Main Scrollable Viewport */}
        <main
          ref={mainRef}
          onScroll={e => {
            const next = e.currentTarget.scrollTop > 24
            if (next !== scrolled) setScrolled(next)
          }}
          className="min-w-0 flex-1 overflow-y-auto overflow-x-hidden [-webkit-overflow-scrolling:touch]"
        >
          {/* Desktop Floating Translucent Bar — Completely invisible at rest, fades in on scroll */}
          <div
            data-scrolled={scrolled ? "true" : "false"}
            className="hg-floating-bar sticky top-0 z-30 hidden h-11 items-center justify-between px-6 lg:flex"
          >
            <div className="flex min-w-0 items-center gap-1.5">
              {showDesktopBackToSettings && (
                <button
                  type="button"
                  onClick={() => navigate(isOpsSubRoute && fromHome ? "/" : "/settings")}
                  className="-ml-1.5 inline-flex h-7 shrink-0 items-center gap-0.5 rounded-full px-2.5 text-[13px] font-medium text-primary transition-colors hover:bg-[var(--color-surface-hover)] cursor-pointer"
                >
                  <ChevronLeft className="h-4 w-4 -ml-1" />
                  <span>{isOpsSubRoute && fromHome ? "主页" : "系统设置"}</span>
                </button>
              )}
              <span
                className={cn(
                  "truncate text-[13.5px] font-semibold text-foreground transition-opacity duration-150",
                  scrolled ? "opacity-100" : "pointer-events-none opacity-0"
                )}
              >
                {currentTitle}
              </span>
            </div>

            {currentPinnable && (
              <button
                type="button"
                onClick={() => togglePin(currentPinnable.to)}
                aria-pressed={isCurrentPinned}
                title={isCurrentPinned ? "点击从左侧边栏移除" : "钉到左侧边栏快速访问"}
                className={cn(
                  "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-full px-2.5 text-[12.5px] font-medium transition-colors cursor-pointer",
                  isCurrentPinned
                    ? "bg-primary/10 text-primary hover:bg-primary/15"
                    : "text-muted-foreground hover:bg-[var(--color-surface-hover)] hover:text-foreground"
                )}
              >
                <Pin
                  className={cn(
                    "h-3.5 w-3.5 shrink-0 transition-transform duration-150",
                    isCurrentPinned ? "fill-current rotate-0" : "rotate-45"
                  )}
                />
                <span>{isCurrentPinned ? "已固定" : "钉到左侧"}</span>
              </button>
            )}
          </div>

          <div
            key={location.pathname.split("/")[1] || "home"}
            className={cn(
              "mdy-page-enter mx-auto w-full px-4 pb-[calc(var(--mobile-dock-clearance)+env(safe-area-inset-bottom,0px)+16px)] sm:px-6 lg:px-10 lg:pt-2 lg:pb-14",
              !isOpsSubRoute ? "pt-[calc(env(safe-area-inset-top,0px)+16px)]" : "pt-4",
              isSettingsRoute ? "max-w-[920px]" : "max-w-[1320px]"
            )}
          >
            <Outlet context={outletContext} />
          </div>
        </main>
      </div>

      {/* Mobile Bottom Dock Only (3 items: 主页 / 订阅 / 设置) */}
      <MobileBottomDock items={mobileDockItems} />

      {cmdkMounted && (
        <Suspense fallback={null}>
          <CommandPalette
            open={cmdkOpen}
            onOpenChange={openCmdk}
            onOpenLinkSubmit={() => openLinkSubmit(true)}
          />
        </Suspense>
      )}

      {linkSubmitMounted && (
        <Suspense fallback={null}>
          <SmartLinkSubmitDialog
            open={linkSubmitOpen}
            onOpenChange={openLinkSubmit}
            onSubmitted={res => {
              window.dispatchEvent(new CustomEvent("hexgate:link-submitted", { detail: res }))
            }}
          />
        </Suspense>
      )}
    </div>
  )
}
