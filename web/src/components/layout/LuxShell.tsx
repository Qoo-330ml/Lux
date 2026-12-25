import {
  ArrowLeft,
  Blocks,
  ChevronLeft,
  Film,
  FolderCog,
  FolderOpen,
  Heart,
  History,
  Home,
  Layers,
  LayoutDashboard,
  Library,
  Moon,
  PanelLeft,
  Search,
  Settings2,
  ShieldCheck,
  Sun,
  Tv,
  X,
} from "lucide-react";
import { useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useEffect, useMemo, useRef, useState } from "react";
import { NavLink, Outlet, useLocation, useNavigate } from "react-router-dom";
import { adminNav } from "../../features/admin/admin-nav-items";
import { adminEntryPath, prefetchAdminPage } from "../../features/admin/admin-navigation";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID, type Library as LuxLibrary, type LuxUser } from "../../lib/api/types";
import {
  applyAccountAccent,
  applyAccountTheme,
  readAccountSettings,
  saveAccountSettings,
  type LuxTheme,
} from "../../features/account/account-settings";
import { ScanActivityPopover } from "../../features/activity/ScanActivityPopover";
import { useUserEvents } from "../../features/activity/useUserEvents";
import { prefetchLibraryPage } from "../../features/library/prefetchLibrary";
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

  const preload = (to: string) => {
    preloadShellRoute(to);
    if (to.startsWith("/admin")) prefetchAdminPage(queryClient, to);
  };

  const [avatarUrl, setAvatarUrl] = useState<string | null>(() => api.avatarUrl());
  const [avatarImageFailed, setAvatarImageFailed] = useState(false);
  const [isScrolled, setIsScrolled] = useState(false);
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const [sidebarQuery, setSidebarQuery] = useState(() => readSearchQuery(location.pathname, location.search));
  const [theme, setTheme] = useState<LuxTheme>(() => readAccountSettings(user.id).theme);

  const isAdminRoute = adminEntryPath(location.pathname) !== null;
  const isAccountRoute = location.pathname === "/account" || location.pathname.startsWith("/account/");
  const isMediaDetail = location.pathname.startsWith("/items/")
    || location.pathname.startsWith("/collections/")
    || location.pathname.startsWith("/people/");
  const isDetail = location.pathname.startsWith("/libraries/") || isMediaDetail;
  const isHome = location.pathname === "/";
  const isImmersiveRoute = isHome || isMediaDetail;

  const [libraries, setLibraries] = useState<LuxLibrary[]>(
    () => queryClient.getQueryData<{ libraries: LuxLibrary[] }>(queryKeys.libraries)?.libraries ?? [],
  );

  useEffect(() => {
    const syncFromCache = () => {
      const cached = queryClient.getQueryData<{ libraries: LuxLibrary[] }>(queryKeys.libraries);
      if (cached && Array.isArray(cached.libraries)) {
        setLibraries(cached.libraries);
      } else if (cached === undefined) {
        setLibraries((current) => (current.length ? [] : current));
      }
    };
    syncFromCache();
    const unsubscribe = queryClient.getQueryCache().subscribe((event) => {
      if (!event.query || event.query.queryKey[0] === queryKeys.libraries[0]) {
        syncFromCache();
      }
    });
    let active = true;
    const controller = new AbortController();
    if (!queryClient.getQueryData(queryKeys.libraries) && typeof api.homeLibraries === "function") {
      void api.homeLibraries(controller.signal)
        .then((data) => {
          if (active && Array.isArray(data?.libraries)) {
            setLibraries(data.libraries);
          }
        })
        .catch(() => {});
    }
    return () => {
      active = false;
      controller.abort();
      unsubscribe();
    };
  }, [queryClient, user.id]);

  useEffect(() => {
    const settings = readAccountSettings(user.id);
    setTheme(settings.theme);
    applyAccountTheme(settings.theme);
    applyAccountAccent(settings.accentColor);
  }, [user.id]);

  useEffect(() => {
    if (typeof document === "undefined") return;
    const observer = new MutationObserver(() => {
      const next = document.documentElement.dataset.luxTheme === "light" ? "light" : "dark";
      setTheme(next);
    });
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ["data-lux-theme"] });
    return () => observer.disconnect();
  }, []);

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
    const threshold = isImmersiveRoute ? 160 : 24;
    const onScroll = () => setIsScrolled(window.scrollY > threshold);
    onScroll();
    window.addEventListener("scroll", onScroll, { passive: true });
    return () => window.removeEventListener("scroll", onScroll);
  }, [isImmersiveRoute, location.pathname]);

  useEffect(() => {
    if (typeof window === "undefined") return;
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        if (!searchInputRef.current) return;
        event.preventDefault();
        setSidebarCollapsed(false);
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

  const handleToggleTheme = () => {
    const nextTheme: LuxTheme = theme === "light" ? "dark" : "light";
    const current = readAccountSettings(user.id);
    const updated = { ...current, theme: nextTheme };
    setTheme(nextTheme);
    applyAccountTheme(nextTheme);
    saveAccountSettings(updated, user.id);
  };

  const collapsedTitle = useMemo(
    () => resolveRouteCollapsedTitle(location.pathname, libraries),
    [location.pathname, libraries],
  );

  const displayName = user.displayName || user.usernameNormalized || "Lux";
  const initialLetter = displayName.slice(0, 1).toUpperCase();
  const isRealtimeConnected = realtimeConnectionState === "connected";

  const appClasses = [
    "lux-app",
    isHome ? "is-home-route" : "",
    isImmersiveRoute ? "is-immersive-route" : "",
    isAdminRoute ? "is-admin-route" : "",
    isAccountRoute ? "is-account-route" : "",
    sidebarCollapsed ? "is-sidebar-collapsed" : "",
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
            {serverName?.trim() ? (
              <span className="lux-brand-badge" title={serverName.trim()}>{serverName.trim()}</span>
            ) : null}
          </div>

          {!isAdminRoute ? (
            <form className="lux-sidebar-search" role="search" onSubmit={handleSidebarSearchSubmit}>
              <Search size={14} className="lux-sidebar-search-icon" aria-hidden="true" />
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
                  <X size={12} aria-hidden="true" />
                </button>
              ) : (
                <kbd className="lux-sidebar-search-kbd" aria-hidden="true">⌘K</kbd>
              )}
            </form>
          ) : null}

          <div className="lux-sidebar-scroll">
            {isAdminRoute ? (
              <>
                <NavLink className="lux-sidebar-back" to="/">
                  <ArrowLeft size={15} strokeWidth={2} aria-hidden="true" />
                  <span>返回媒体库</span>
                </NavLink>
                <div className="lux-sidebar-admin-heading">
                  <span className="lux-admin-badge"><ShieldCheck size={15} /></span>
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
                      <Icon size={16} strokeWidth={1.85} aria-hidden="true" />
                      <span>{label}</span>
                    </NavLink>
                  ))}
                </nav>
              </>
            ) : (
              <nav className="lux-desktop-nav" aria-label="主导航">
                <div className="lux-sidebar-group-label">浏览</div>
                <NavLink className={navClass} to="/" end>
                  <Home size={16} strokeWidth={1.9} aria-hidden="true" />
                  <span>首页</span>
                </NavLink>
                <NavLink className={navClass} to="/favorites" onPointerEnter={() => preload("/favorites")} onFocus={() => preload("/favorites")}>
                  <Heart size={16} strokeWidth={1.9} aria-hidden="true" />
                  <span>收藏</span>
                </NavLink>
                <NavLink className={navClass} to="/history" onPointerEnter={() => preload("/history")} onFocus={() => preload("/history")}>
                  <History size={16} strokeWidth={1.9} aria-hidden="true" />
                  <span>历史</span>
                </NavLink>

                <div className="lux-sidebar-group-label lux-sidebar-group-spaced">媒体库</div>
                <NavLink className={navClass} to="/libraries" end onPointerEnter={() => preload("/libraries")} onFocus={() => preload("/libraries")}>
                  <Library size={16} strokeWidth={1.9} aria-hidden="true" />
                  <span>全部媒体库</span>
                  {libraries.length > 0 ? <span className="lux-nav-count">{libraries.length}</span> : null}
                </NavLink>
                {libraries.map((library) => {
                  const Icon = librarySidebarIcon(library);
                  return (
                    <NavLink
                      key={library.id}
                      className={navClass}
                      to={`/libraries/${encodeURIComponent(library.id)}`}
                      onPointerEnter={() => void prefetchLibraryPage(queryClient, library)}
                      onFocus={() => void prefetchLibraryPage(queryClient, library)}
                    >
                      <Icon size={16} strokeWidth={1.85} aria-hidden="true" />
                      <span className="lux-nav-label">{library.name}</span>
                    </NavLink>
                  );
                })}

                {user.canManageServer ? (
                  <>
                    <div className="lux-sidebar-group-label lux-sidebar-group-spaced">服务端</div>
                    <NavLink className={navClass} to="/admin" end onPointerEnter={() => preload("/admin")} onFocus={() => preload("/admin")}>
                      <LayoutDashboard size={16} strokeWidth={1.85} aria-hidden="true" />
                      <span>控制台</span>
                    </NavLink>
                    <NavLink className={navClass} to="/admin/libraries" onPointerEnter={() => preload("/admin/libraries")} onFocus={() => preload("/admin/libraries")}>
                      <FolderCog size={16} strokeWidth={1.85} aria-hidden="true" />
                      <span>媒体库管理</span>
                    </NavLink>
                    <NavLink className={navClass} to="/admin/plugins" onPointerEnter={() => preload("/admin/plugins")} onFocus={() => preload("/admin/plugins")}>
                      <Blocks size={16} strokeWidth={1.85} aria-hidden="true" />
                      <span>插件</span>
                    </NavLink>
                    <NavLink className={navClass} to="/admin/settings" onPointerEnter={() => preload("/admin/settings")} onFocus={() => preload("/admin/settings")}>
                      <Settings2 size={16} strokeWidth={1.85} aria-hidden="true" />
                      <span>设置</span>
                    </NavLink>
                  </>
                ) : null}
              </nav>
            )}
          </div>

          <div className="lux-sidebar-footer">
            <div className="lux-sidebar-status-pill" aria-live="polite">
              <span className={isRealtimeConnected ? "lux-pulse-dot" : "lux-pulse-dot is-warn"} aria-hidden="true" />
              <span>{isRealtimeConnected ? "实时同步 · 在线" : "服务端已连接"}</span>
            </div>
            <NavLink
              className={({ isActive }) => (isActive ? "lux-sidebar-user-mini is-active" : "lux-sidebar-user-mini")}
              to={`/account/${encodeURIComponent(user.id)}`}
              onPointerEnter={() => preload("/account")}
              onFocus={() => preload("/account")}
            >
              <span className="lux-sidebar-user-avatar">
                {avatarUrl && !avatarImageFailed ? (
                  <img src={avatarUrl} alt="" onError={() => setAvatarImageFailed(true)} />
                ) : (
                  initialLetter
                )}
              </span>
              <span className="lux-sidebar-user-meta">
                <strong>{displayName}</strong>
                <small>{user.canManageServer ? "管理员" : "成员"}</small>
              </span>
            </NavLink>
          </div>
        </aside>

        <header className={isScrolled ? "lux-header is-scrolled" : "lux-header"}>
          <div className="lux-header-left">
            <LuxIconButton
              className="lux-sidebar-toggle-button"
              type="button"
              aria-label={sidebarCollapsed ? "展开侧边栏" : "收起侧边栏"}
              aria-pressed={sidebarCollapsed}
              onClick={() => setSidebarCollapsed((current) => !current)}
            >
              <PanelLeft size={17} strokeWidth={1.9} />
            </LuxIconButton>

            {isDetail ? (
              <LuxIconButton
                className="lux-back-button"
                type="button"
                aria-label="返回上一页"
                onClick={() => navigate(-1)}
              >
                <ChevronLeft size={19} strokeWidth={2.1} />
              </LuxIconButton>
            ) : null}

            <div className="lux-header-mobile-brand">
              {isAdminRoute ? (
                <NavLink className="lux-mobile-back-link" to="/">
                  <ArrowLeft size={16} strokeWidth={2} aria-hidden="true" />
                  <span>返回媒体库</span>
                </NavLink>
              ) : (
                <NavLink className="lux-brand" to="/" aria-label="Lux 首页">
                  <LuxLogo className="lux-brand-logo" />
                  <span className="lux-brand-name">Lux</span>
                </NavLink>
              )}
            </div>

            {collapsedTitle ? (
              <span className="lux-topbar-collapsed-title" aria-hidden={!isScrolled}>{collapsedTitle}</span>
            ) : null}
          </div>

          <div className="lux-header-actions">
            {user.canManageServer ? <ScanActivityPopover /> : null}
            <LuxIconButton
              type="button"
              aria-label={theme === "light" ? "切换到深色外观" : "切换到浅色外观"}
              onClick={handleToggleTheme}
            >
              {theme === "light" ? <Moon size={16} strokeWidth={1.9} /> : <Sun size={16} strokeWidth={1.9} />}
            </LuxIconButton>
            {user.canManageServer && !isAdminRoute ? (
              <LuxIconButton
                className="lux-mobile-admin-button"
                type="button"
                aria-label="打开管理控制台"
                onPointerEnter={() => preload("/admin")}
                onFocus={() => preload("/admin")}
                onClick={() => navigate("/admin")}
              >
                <Settings2 size={17} />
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
                  initialLetter
                )}
              </span>
            </button>
          </div>
        </header>

        {!isAdminRoute ? (
          <nav className="lux-mobile-tabbar-wrap" aria-label="移动端导航">
            <div className="lux-mobile-tabbar-pill">
              <NavLink className={mobileTabClass} to="/" end>
                <Home size={19} strokeWidth={1.9} aria-hidden="true" />
                <span>首页</span>
              </NavLink>
              <NavLink className={mobileTabClass} to="/libraries" onPointerEnter={() => preload("/libraries")} onFocus={() => preload("/libraries")}>
                <Library size={19} strokeWidth={1.9} aria-hidden="true" />
                <span>媒体库</span>
              </NavLink>
              <NavLink className={mobileTabClass} to="/favorites" onPointerEnter={() => preload("/favorites")} onFocus={() => preload("/favorites")}>
                <Heart size={19} strokeWidth={1.9} aria-hidden="true" />
                <span>收藏</span>
              </NavLink>
              <NavLink className={mobileTabClass} to="/history" onPointerEnter={() => preload("/history")} onFocus={() => preload("/history")}>
                <History size={19} strokeWidth={1.9} aria-hidden="true" />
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
              <Search size={19} strokeWidth={2} aria-hidden="true" />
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

function librarySidebarIcon(library: LuxLibrary) {
  if (library.id === GLOBAL_COLLECTION_LIBRARY_ID) return Layers;
  if (library.kind === "MOVIE") return Film;
  if (library.kind === "SERIES") return Tv;
  return FolderOpen;
}

function resolveRouteCollapsedTitle(pathname: string, libraries: LuxLibrary[]): string {
  if (pathname === "/") return "首页";
  if (pathname === "/libraries") return "媒体库";
  if (pathname === "/favorites") return "收藏";
  if (pathname === "/history") return "观看历史";
  if (pathname === "/search") return "搜索";
  if (pathname.startsWith("/account")) return "账户与偏好";
  if (pathname.startsWith("/libraries/")) {
    const id = decodeURIComponent(pathname.slice("/libraries/".length).split("/")[0] ?? "");
    const match = libraries.find((entry) => entry.id === id);
    return match ? match.name : "媒体库";
  }
  if (pathname.startsWith("/admin")) {
    const match = adminNav.find((entry) => (entry.end ? pathname === entry.to : pathname === entry.to || pathname.startsWith(`${entry.to}/`)));
    return match ? match.label : "控制台";
  }
  return "";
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
