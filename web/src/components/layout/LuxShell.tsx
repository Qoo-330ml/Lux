import {
  ArrowLeft,
  Heart,
  History,
  Home,
  Library,
  Search,
  Settings2,
  ShieldCheck,
  X,
} from "lucide-react";
import { useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useEffect, useMemo, useRef, useState } from "react";
import { NavLink, Outlet, useLocation, useNavigate } from "react-router-dom";
import { adminNav } from "../../features/admin/admin-nav-items";
import { adminEntryPath, prefetchAdminPage } from "../../features/admin/admin-navigation";
import { api } from "../../lib/api/client";
import type { LuxUser } from "../../lib/api/types";
import { applyAccountAccent, applyAccountTheme, readAccountSettings } from "../../features/account/account-settings";
import { ScanActivityPopover } from "../../features/activity/ScanActivityPopover";
import { useUserEvents } from "../../features/activity/useUserEvents";
import { AvatarContext } from "../../lib/auth/avatar-context";
import { RealtimeConnectionContext } from "../../lib/realtime/connection-context";
import { LuxLogo } from "../LuxLogo";
import { LuxIconButton } from "../ui";
import { ShellContext } from "./shell-context";

const DEFAULT_BROWSER_TITLE = "Lux Server - Lux";

const shellRouteLoaders: Record<string, () => Promise<unknown>> = {
  "/libraries": () => import("../../features/library/LibrariesPage"),
  "/favorites": () => import("../../features/favorites/FavoritesPage"),
  "/history": () => import("../../features/history/WatchHistoryPage"),
  "/search": () => import("../../features/search/SearchPage"),
  "/account": () => import("../../features/account/AccountPage"),
  "/admin": () => import("../../features/admin/AdminLayout"),
};

type LuxShellProps = { user: LuxUser; serverName?: string | null };

export function LuxShell({ user, serverName }: LuxShellProps) {
  const realtimeConnectionState = useUserEvents();
  const navigate = useNavigate();
  const location = useLocation();
  const queryClient = useQueryClient();
  const searchInputRef = useRef<HTMLInputElement>(null);

  // Hovering the admin entry also warms the dashboard page chunk and its data, so opening the
  // console does not wait for layout chunk -> page chunk -> data one after another.
  const preload = (to: string) => {
    preloadShellRoute(to);
    if (to === "/admin") prefetchAdminPage(queryClient, to);
  };

  const [avatarUrl, setAvatarUrl] = useState<string | null>(() => api.avatarUrl());
  const [avatarImageFailed, setAvatarImageFailed] = useState(false);
  const [isScrolled, setIsScrolled] = useState(false);
  const [sidebarQuery, setSidebarQuery] = useState(() => readSearchQuery(location.pathname, location.search));

  const isAdminRoute = adminEntryPath(location.pathname) !== null;
  const isAccountRoute = location.pathname === "/account" || location.pathname.startsWith("/account/");
  const isDetail = location.pathname.startsWith("/libraries/")
    || location.pathname.startsWith("/items/")
    || location.pathname.startsWith("/people/");
  const isHome = location.pathname === "/";

  useEffect(() => {
    const settings = readAccountSettings(user.id);
    applyAccountTheme(settings.theme);
    applyAccountAccent(settings.accentColor);
  }, [user.id]);

  useEffect(() => {
    setAvatarUrl(api.avatarUrl());
    setAvatarImageFailed(false);
  }, [user.id]);

  useEffect(() => {
    setAvatarImageFailed(false);
  }, [avatarUrl]);

  useEffect(() => {
    if (location.pathname === "/search") {
      setSidebarQuery(readSearchQuery(location.pathname, location.search));
    }
  }, [location.pathname, location.search]);

  useEffect(() => {
    if (typeof window === "undefined") return;
    const onScroll = () => setIsScrolled(window.scrollY > 12);
    onScroll();
    window.addEventListener("scroll", onScroll, { passive: true });
    return () => window.removeEventListener("scroll", onScroll);
  }, []);

  useEffect(() => {
    if (typeof window === "undefined") return;
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        if (!searchInputRef.current) return;
        event.preventDefault();
        preloadShellRoute("/search");
        searchInputRef.current.focus();
        searchInputRef.current.select();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  useEffect(() => {
    if (typeof document === "undefined") return;
    if (isDetail) return;

    const name = serverName?.trim();
    const serverTitle = name ? `${name} - Lux` : DEFAULT_BROWSER_TITLE;
    document.title = serverTitle;
    return () => {
      document.title = serverTitle;
    };
  }, [isDetail, serverName]);

  const avatarContextValue = useMemo(
    () => ({ avatarUrl, setAvatarUrl }),
    [avatarUrl],
  );
  const shellContextValue = useMemo(
    () => ({ hasUnifiedSidebar: true }),
    [],
  );

  const handleSidebarSearchSubmit = (event: FormEvent) => {
    event.preventDefault();
    const trimmed = sidebarQuery.trim();
    navigate(trimmed ? `/search?q=${encodeURIComponent(trimmed)}` : "/search");
  };

  const handleSidebarSearchClear = () => {
    setSidebarQuery("");
    if (location.pathname === "/search") {
      navigate("/search");
    }
    searchInputRef.current?.focus();
  };

  const appClasses = [
    "lux-app",
    isHome ? "is-home-route" : "",
    isAdminRoute ? "is-admin-route" : "",
    isAccountRoute ? "is-account-route" : "",
  ].filter(Boolean).join(" ");

  return (
    <RealtimeConnectionContext.Provider value={realtimeConnectionState}>
    <ShellContext.Provider value={shellContextValue}>
    <AvatarContext.Provider value={avatarContextValue}>
      <div className={appClasses}>
        <aside className="lux-sidebar" aria-label={isAdminRoute ? "管理员导航" : "侧边栏导航"}>
          <div className="lux-sidebar-brand">
            <NavLink className="lux-brand" to="/" aria-label="Lux 首页">
              <LuxLogo className="lux-brand-logo" />
              <span className="lux-brand-name">Lux</span>
            </NavLink>
          </div>

          {isAdminRoute ? (
            <>
              <NavLink className="lux-sidebar-back" to="/">
                <ArrowLeft size={16} strokeWidth={2} aria-hidden="true" />
                <span>返回媒体库</span>
              </NavLink>
              <div className="lux-sidebar-admin-heading">
                <span className="lux-admin-badge"><ShieldCheck size={16} /></span>
                <div>
                  <strong>Lux 控制台</strong>
                  <small>服务器管理</small>
                </div>
              </div>
              <nav className="lux-desktop-nav lux-sidebar-admin-nav" aria-label="管理员导航">
                {adminNav.map(({ to, label, icon: Icon, end }) => (
                  <NavLink
                    key={to}
                    to={to}
                    end={end}
                    className={navClass}
                    onPointerEnter={() => prefetchAdminPage(queryClient, to)}
                    onFocus={() => prefetchAdminPage(queryClient, to)}
                    onPointerDown={() => prefetchAdminPage(queryClient, to)}
                  >
                    <Icon size={17} strokeWidth={1.8} aria-hidden="true" />
                    <span>{label}</span>
                  </NavLink>
                ))}
              </nav>
            </>
          ) : (
            <>
              <form className="lux-sidebar-search" role="search" onSubmit={handleSidebarSearchSubmit}>
                <Search size={15} className="lux-sidebar-search-icon" aria-hidden="true" />
                <input
                  ref={searchInputRef}
                  type="search"
                  value={sidebarQuery}
                  onChange={(event) => setSidebarQuery(event.target.value)}
                  placeholder="搜索影片、剧集、演职员"
                  aria-label="全局搜索"
                  onPointerEnter={() => preload("/search")}
                  onFocus={() => preload("/search")}
                />
                {sidebarQuery ? (
                  <button
                    type="button"
                    className="lux-sidebar-search-clear"
                    aria-label="清除搜索"
                    onClick={handleSidebarSearchClear}
                  >
                    <X size={13} aria-hidden="true" />
                  </button>
                ) : (
                  <kbd className="lux-sidebar-search-kbd" aria-hidden="true">⌘K</kbd>
                )}
              </form>

              <nav className="lux-desktop-nav" aria-label="主导航">
                <div className="lux-sidebar-group-label">浏览</div>
                <NavLink className={navClass} to="/" end>
                  <Home size={17} strokeWidth={1.9} aria-hidden="true" />
                  <span>首页</span>
                </NavLink>
                <NavLink className={navClass} to="/libraries" onPointerEnter={() => preload("/libraries")} onFocus={() => preload("/libraries")}>
                  <Library size={17} strokeWidth={1.9} aria-hidden="true" />
                  <span>媒体库</span>
                </NavLink>
                <NavLink className={navClass} to="/favorites" onPointerEnter={() => preload("/favorites")} onFocus={() => preload("/favorites")}>
                  <Heart size={17} strokeWidth={1.9} aria-hidden="true" />
                  <span>收藏</span>
                </NavLink>
                <NavLink className={navClass} to="/history" onPointerEnter={() => preload("/history")} onFocus={() => preload("/history")}>
                  <History size={17} strokeWidth={1.9} aria-hidden="true" />
                  <span>历史</span>
                </NavLink>

                {user.canManageServer ? (
                  <>
                    <div className="lux-sidebar-group-label lux-sidebar-group-spaced">管理</div>
                    <NavLink className={navClass} to="/admin" onPointerEnter={() => preload("/admin")} onFocus={() => preload("/admin")}>
                      <Settings2 size={17} strokeWidth={1.9} aria-hidden="true" />
                      <span>管理控制台</span>
                    </NavLink>
                  </>
                ) : null}
              </nav>
            </>
          )}
        </aside>

        <header className={isScrolled ? "lux-header is-scrolled" : "lux-header"}>
          <div className="lux-header-left">
            <div className="lux-header-mobile-brand">
              {isAdminRoute ? (
                <NavLink className="lux-mobile-back-link" to="/">
                  <ArrowLeft size={17} strokeWidth={2} aria-hidden="true" />
                  <span>返回媒体库</span>
                </NavLink>
              ) : (
                <NavLink className="lux-brand" to="/" aria-label="Lux 首页">
                  <LuxLogo className="lux-brand-logo" />
                  <span className="lux-brand-name">Lux</span>
                </NavLink>
              )}
            </div>
          </div>

          <div className="lux-header-actions">
            {user.canManageServer ? <ScanActivityPopover /> : null}
            {user.canManageServer && !isAdminRoute ? (
              <LuxIconButton
                className="lux-mobile-admin-button"
                type="button"
                aria-label="打开管理控制台"
                onPointerEnter={() => preload("/admin")}
                onFocus={() => preload("/admin")}
                onClick={() => navigate("/admin")}
              >
                <Settings2 size={19} />
              </LuxIconButton>
            ) : null}
            <button
              className="lux-user-button"
              type="button"
              aria-label="打开账户"
              onPointerEnter={() => preload("/account")}
              onFocus={() => preload("/account")}
              onClick={() => navigate(`/account/${encodeURIComponent(user.id)}`)}
            >
              <span className="lux-avatar">
                {avatarUrl && !avatarImageFailed ? (
                  <img src={avatarUrl} alt="" onError={() => setAvatarImageFailed(true)} />
                ) : (
                  (user.displayName || user.usernameNormalized || "L").slice(0, 1).toUpperCase()
                )}
              </span>
            </button>
          </div>
        </header>

        {!isAdminRoute ? (
          <nav className="lux-mobile-tabbar-wrap" aria-label="移动端导航">
            <div className="lux-mobile-tabbar-pill">
              <NavLink className={mobileTabClass} to="/" end>
                <Home size={20} strokeWidth={1.9} aria-hidden="true" />
                <span>首页</span>
              </NavLink>
              <NavLink className={mobileTabClass} to="/libraries" onPointerEnter={() => preload("/libraries")} onFocus={() => preload("/libraries")}>
                <Library size={20} strokeWidth={1.9} aria-hidden="true" />
                <span>媒体库</span>
              </NavLink>
              <NavLink className={mobileTabClass} to="/favorites" onPointerEnter={() => preload("/favorites")} onFocus={() => preload("/favorites")}>
                <Heart size={20} strokeWidth={1.9} aria-hidden="true" />
                <span>收藏</span>
              </NavLink>
              <NavLink className={mobileTabClass} to="/history" onPointerEnter={() => preload("/history")} onFocus={() => preload("/history")}>
                <History size={20} strokeWidth={1.9} aria-hidden="true" />
                <span>历史</span>
              </NavLink>
            </div>
            <NavLink
              className={mobileSearchOrbClass}
              to="/search"
              aria-label="打开搜索"
              onPointerEnter={() => preload("/search")}
              onFocus={() => preload("/search")}
            >
              <Search size={20} strokeWidth={2} aria-hidden="true" />
            </NavLink>
          </nav>
        ) : null}

        <main className={isDetail ? "lux-main lux-main-detail" : "lux-main"}>
          <Outlet />
        </main>
      </div>
    </AvatarContext.Provider>
    </ShellContext.Provider>
    </RealtimeConnectionContext.Provider>
  );
}

function readSearchQuery(pathname: string, search: string): string {
  if (pathname !== "/search") return "";
  return new URLSearchParams(search).get("q") ?? "";
}

function navClass({ isActive }: { isActive: boolean }) {
  return isActive ? "lux-nav-link is-active" : "lux-nav-link";
}

function mobileTabClass({ isActive }: { isActive: boolean }) {
  return isActive ? "lux-mobile-tab is-active" : "lux-mobile-tab";
}

function mobileSearchOrbClass({ isActive }: { isActive: boolean }) {
  return isActive ? "lux-mobile-search-orb is-active" : "lux-mobile-search-orb";
}

function preloadShellRoute(to: string) {
  const load = shellRouteLoaders[to];
  if (load) void load().catch(() => undefined);
}
