import {
  ArrowLeft,
  Blocks,
  ChevronDown,
  ChevronLeft,
  Compass,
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
  Rss,
  Search,
  Settings2,
  Sun,
  Tv,
  X,
} from "lucide-react";
import { useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useEffect, useMemo, useRef, useState } from "react";
import { Link, NavLink, Outlet, useLocation, useNavigate } from "react-router-dom";
import { adminNav } from "../../features/admin/admin-nav-items";
import { adminEntryPath, prefetchAdminPage } from "../../features/admin/admin-navigation";
import { resolvePluginMountIcon } from "../../features/plugins/plugin-mount-icons";
import { userPluginMountRoute } from "../../features/plugins/plugin-mount-url";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID, type AccountPreferences, type AccountPreferencesUpdate, type Library as LuxLibrary, type LuxUser, type PluginUiMountView } from "../../lib/api/types";
import {
  applyAccountAccent,
  applyAccountTheme,
  readAccountSettings,
  saveAccountSettings,
  syncDocumentThemeChrome,
  type DocumentThemeChromeMode,
  type LuxTheme,
} from "../../features/account/account-settings";
import {
  advanceKnownAccountPreferencesVersion,
  enqueueAccountPreferencesWrite,
  getKnownAccountPreferencesVersion,
} from "../../features/account/preferences-coordinator";
import { ScanActivityPopover } from "../../features/activity/ScanActivityPopover";
import { useUserEvents } from "../../features/activity/useUserEvents";
import { prefetchLibraryPage } from "../../features/library/prefetchLibrary";
import { recordRecentSearch } from "../../features/search/recent-searches";
import { AvatarContext } from "../../lib/auth/avatar-context";
import { RealtimeConnectionContext } from "../../lib/realtime/connection-context";
import { LuxLogo } from "../LuxLogo";
import { LuxIconButton } from "../ui";
import { ShellContext } from "./shell-context";

const DEFAULT_BROWSER_TITLE = "Lux Server - Lux";
const SIDEBAR_LIBRARIES_EXPANDED_KEY_PREFIX = "lux.sidebar.libraries-expanded.v1";

const shellRouteLoaders: Record<string, () => Promise<unknown>> = {
  "/discover": () => import("../../features/discover/DiscoverPage"),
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
  const pendingSearchFocusRef = useRef(false);
  const themeToggleSeqRef = useRef(0);

  const preload = (to: string) => {
    preloadShellRoute(to);
    if (to.startsWith("/admin")) prefetchAdminPage(queryClient, to);
  };

  const [avatarUrl, setAvatarUrl] = useState<string | null>(() => api.avatarUrl());
  const [avatarImageFailed, setAvatarImageFailed] = useState(false);
  const [isScrolled, setIsScrolled] = useState(false);
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const [librariesExpanded, setLibrariesExpanded] = useState(() => readSidebarLibrariesExpanded(user.id));
  const [sidebarQuery, setSidebarQuery] = useState(() => readSearchQuery(location.pathname, location.search));
  const [theme, setTheme] = useState<LuxTheme>(() => readAccountSettings(user.id).theme);

  const isAdminRoute = adminEntryPath(location.pathname) !== null;
  const isMobileDiscoverRoute =
    location.pathname === "/admin/discover" || location.pathname.startsWith("/admin/discover/");
  const isMobileAdminShellRoute = isAdminRoute && !isMobileDiscoverRoute;
  const isAccountRoute = location.pathname === "/account" || location.pathname.startsWith("/account/");
  const isMediaDetail = location.pathname.startsWith("/items/")
    || location.pathname.startsWith("/collections/")
    || location.pathname.startsWith("/people/");
  const isDetail = location.pathname.startsWith("/libraries/") || isMediaDetail;
  const isHome = location.pathname === "/";
  const isDiscover = location.pathname === "/discover" || location.pathname.startsWith("/discover/");
  const isImmersiveRoute = isHome || isDiscover || isMediaDetail;
  const themeChromeMode: DocumentThemeChromeMode = isImmersiveRoute && !isScrolled
    ? "immersive"
    : ((isAdminRoute || isAccountRoute) && !isScrolled ? "grouped" : "default");

  const [libraries, setLibraries] = useState<LuxLibrary[]>(
    () => queryClient.getQueryData<{ libraries: LuxLibrary[] }>(queryKeys.libraries)?.libraries ?? [],
  );

  const [userPluginMounts, setUserPluginMounts] = useState<PluginUiMountView[]>(
    () => queryClient.getQueryData<{ mounts?: PluginUiMountView[] }>(queryKeys.userPluginUiMounts)?.mounts ?? [],
  );

  useEffect(() => {
    let active = true;
    const refreshUserMounts = () => {
      if (typeof api.userPluginUiMounts !== "function") return;
      void api.userPluginUiMounts()
        .then((data) => {
          if (active && Array.isArray(data?.mounts)) {
            setUserPluginMounts(data.mounts);
          }
        })
        .catch(() => {});
    };

    refreshUserMounts();
    const unsubscribe = queryClient.getQueryCache().subscribe((event) => {
      if (!event.query) return;
      const key = event.query.queryKey;
      const isUserMountsKey = key[0] === "user" && key[1] === "plugins" && key[2] === "ui-mounts";
      const isAdminPluginsKey = key[0] === "admin" && key[1] === "plugins";
      if (isUserMountsKey && event.type === "removed") {
        setUserPluginMounts([]);
        return;
      }
      if (
        (isUserMountsKey || isAdminPluginsKey)
        && event.type === "updated"
        && (event.action.type === "invalidate" || event.action.type === "success")
      ) {
        refreshUserMounts();
      }
    });

    return () => {
      active = false;
      unsubscribe();
    };
  }, [queryClient, user.id]);

  const userPortalMounts = useMemo(
    () => userPluginMounts.filter((mount) => mount.placement === "user_portal_nav"),
    [userPluginMounts],
  );

  useEffect(() => {
    let active = true;
    let activeController: AbortController | null = null;

    const refreshSidebarLibraries = () => {
      if (typeof api.homeLibraries !== "function") return;
      const existing = queryClient.getQueryCache().find({ queryKey: queryKeys.libraries });
      if (existing && (existing.isActive() || existing.state.fetchStatus === "fetching")) return;
      activeController?.abort();
      const controller = new AbortController();
      activeController = controller;
      void api.homeLibraries(controller.signal)
        .then((data) => {
          if (active && Array.isArray(data?.libraries)) {
            setLibraries(data.libraries);
          }
        })
        .catch(() => {});
    };

    const syncFromCache = () => {
      const cached = queryClient.getQueryData<{ libraries: LuxLibrary[] }>(queryKeys.libraries);
      if (cached && Array.isArray(cached.libraries)) {
        setLibraries(cached.libraries);
      }
    };

    const initialCached = queryClient.getQueryData<{ libraries: LuxLibrary[] }>(queryKeys.libraries);
    if (initialCached && Array.isArray(initialCached.libraries)) {
      setLibraries(initialCached.libraries);
    } else {
      setLibraries([]);
    }

    const unsubscribe = queryClient.getQueryCache().subscribe((event) => {
      if (!event.query) return;
      const key0 = event.query.queryKey[0];
      const key1 = event.query.queryKey[1];
      if (key0 === queryKeys.libraries[0]) {
        if (event.type === "removed") {
          setLibraries([]);
          return;
        }
        syncFromCache();
        if (
          event.type === "updated"
          && event.action.type === "invalidate"
          && !event.query.isActive()
        ) {
          refreshSidebarLibraries();
        }
      } else if (
        key0 === "admin"
        && key1 === "libraries"
        && event.type === "updated"
        && event.action.type === "success"
      ) {
        refreshSidebarLibraries();
      }
    });

    const initialFetch = Promise.resolve().then(() => {
      if (!active) return;
      if (!queryClient.getQueryData(queryKeys.libraries)) {
        refreshSidebarLibraries();
      }
    });
    void initialFetch;

    return () => {
      active = false;
      activeController?.abort();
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
    setLibrariesExpanded(readSidebarLibrariesExpanded(user.id));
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
    syncDocumentThemeChrome(themeChromeMode, theme);
  }, [theme, themeChromeMode]);

  useEffect(() => () => {
    syncDocumentThemeChrome("default");
  }, []);

  useEffect(() => {
    if (typeof window === "undefined") return;
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        if (event.defaultPrevented || event.isComposing || hasOpenModalDialog()) return;
        event.preventDefault();
        preloadShellRoute("/search");
        const isNarrow = typeof window.matchMedia === "function" && window.matchMedia("(max-width: 900px)").matches;
        if (isNarrow) {
          navigate("/search");
          return;
        }
        if (sidebarCollapsed) {
          pendingSearchFocusRef.current = true;
          setSidebarCollapsed(false);
          return;
        }
        searchInputRef.current?.focus();
        searchInputRef.current?.select();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [navigate, sidebarCollapsed]);

  useEffect(() => {
    if (!sidebarCollapsed && pendingSearchFocusRef.current) {
      pendingSearchFocusRef.current = false;
      searchInputRef.current?.focus();
      searchInputRef.current?.select();
    }
  }, [sidebarCollapsed]);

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
    if (trimmed) {
      recordRecentSearch(trimmed, user.id);
    }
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
    const seq = ++themeToggleSeqRef.current;
    const nextTheme: LuxTheme = theme === "light" ? "dark" : "light";
    const current = readAccountSettings(user.id);
    const updated = { ...current, theme: nextTheme };
    setTheme(nextTheme);
    applyAccountTheme(nextTheme);
    saveAccountSettings(updated, user.id);

    if (typeof api.accountPreferences !== "function" || typeof api.updateAccountPreferences !== "function") {
      return;
    }

    void enqueueAccountPreferencesWrite(queryClient, user.id, async () => {
      const prefKey = queryKeys.accountPreferences(user.id);
      const cached = queryClient.getQueryData<AccountPreferences>(prefKey);
      const base = cached ?? await api.accountPreferences();
      const knownVersion = getKnownAccountPreferencesVersion(queryClient, user.id);
      const expectedVersion = knownVersion !== null ? Math.max(knownVersion, base.version) : base.version;
      const update: Omit<AccountPreferencesUpdate, "libraryOrder"> = {
        expectedVersion,
        theme: nextTheme,
        accentColor: base.accentColor,
        showMediaLibraries: base.showMediaLibraries,
        showContinueWatching: base.showContinueWatching,
        audioLanguage: base.audioLanguage,
        subtitleLanguage: base.subtitleLanguage,
        autoPlayNextEpisode: base.autoPlayNextEpisode,
        playedPercent: base.playedPercent,
      };
      const saved = await api.updateAccountPreferences(update as AccountPreferencesUpdate);
      advanceKnownAccountPreferencesVersion(queryClient, user.id, saved.version);
      queryClient.setQueryData(prefKey, saved);
      if (themeToggleSeqRef.current === seq) {
        saveAccountSettings(
          {
            ...readAccountSettings(user.id),
            theme: saved.theme,
            accentColor: saved.accentColor,
          },
          user.id,
        );
      }
    }).catch(() => {
      // Keep the local theme applied if offline or version-conflicted.
    });
  };

  const collapsedTitle = useMemo(
    () => resolveRouteCollapsedTitle(location.pathname, libraries),
    [location.pathname, libraries],
  );

  const isAdminConsoleActive = isAdminConsoleRoute(location.pathname);

  const handleBackNavigation = () => {
    if (hasInAppBackHistory(location.key)) {
      navigate(-1);
      return;
    }
    navigate("/");
  };

  const displayName = user.displayName || user.usernameNormalized || "Lux";
  const initialLetter = displayName.slice(0, 1).toUpperCase();
  const isRealtimeConnected = realtimeConnectionState === "connected";

  const appClasses = [
    "lux-app",
    isHome ? "is-home-route" : "",
    isDiscover ? "is-discover-route" : "",
    isImmersiveRoute ? "is-immersive-route" : "",
    isAdminRoute ? "is-admin-route" : "",
    isMobileDiscoverRoute ? "is-mobile-discover-route" : "",
    isAccountRoute ? "is-account-route" : "",
    sidebarCollapsed ? "is-sidebar-collapsed" : "",
  ].filter(Boolean).join(" ");

  return (
    <RealtimeConnectionContext.Provider value={realtimeConnectionState}>
    <ShellContext.Provider value={shellContextValue}>
    <AvatarContext.Provider value={avatarContextValue}>
      <div className={appClasses}>
        <aside
          className="lux-sidebar"
          aria-label="侧边栏导航"
          aria-hidden={sidebarCollapsed || undefined}
          inert={sidebarCollapsed || undefined}
        >
          <div className="lux-sidebar-brand">
            <NavLink className="lux-brand" to="/" aria-label="Lux 首页">
              <LuxLogo className="lux-brand-logo" />
              <span className="lux-brand-name">Lux</span>
            </NavLink>
            {serverName?.trim() ? (
              <span className="lux-brand-badge" title={serverName.trim()}>{serverName.trim()}</span>
            ) : null}
          </div>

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

          <div className="lux-sidebar-scroll">
            <nav className="lux-desktop-nav" aria-label="主导航">
              <div className="lux-sidebar-group-label">浏览</div>
              <NavLink className={navClass} to="/" end>
                <Home size={16} strokeWidth={1.9} aria-hidden="true" />
                <span>首页</span>
              </NavLink>
              <NavLink className={navClass} to="/discover" onPointerEnter={() => preload("/discover")} onFocus={() => preload("/discover")}>
                <Compass size={16} strokeWidth={1.9} aria-hidden="true" />
                <span>发现</span>
              </NavLink>
              <NavLink className={navClass} to="/favorites" onPointerEnter={() => preload("/favorites")} onFocus={() => preload("/favorites")}>
                <Heart size={16} strokeWidth={1.9} aria-hidden="true" />
                <span>收藏</span>
              </NavLink>
              <NavLink className={navClass} to="/history" onPointerEnter={() => preload("/history")} onFocus={() => preload("/history")}>
                <History size={16} strokeWidth={1.9} aria-hidden="true" />
                <span>历史</span>
              </NavLink>

              <details
                className="lux-sidebar-collapsible lux-sidebar-group-spaced"
                open={librariesExpanded}
                onToggle={(event) => {
                  const next = event.currentTarget.open;
                  if (next === librariesExpanded) return;
                  setLibrariesExpanded(next);
                  writeSidebarLibrariesExpanded(user.id, next);
                }}
              >
                <summary className="lux-sidebar-group-label lux-sidebar-group-toggle">
                  <ChevronDown size={13} strokeWidth={2.2} className="lux-sidebar-group-chevron" aria-hidden="true" />
                  <span>媒体库</span>
                  {!librariesExpanded && libraries.length > 0 ? (
                    <span className="lux-sidebar-group-count">{libraries.length}</span>
                  ) : null}
                </summary>
                <div className="lux-sidebar-collapsible-list">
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
                        {library.itemCount != null ? (
                          <span className="lux-nav-count">{library.itemCount.toLocaleString("zh-CN")}</span>
                        ) : null}
                      </NavLink>
                    );
                  })}
                </div>
              </details>

              {user.canManageServer ? (
                <>
                  <div className="lux-sidebar-group-label lux-sidebar-group-spaced">服务端</div>
                  <Link
                    className={isAdminConsoleActive ? "lux-nav-link is-active" : "lux-nav-link"}
                    aria-current={isAdminConsoleActive ? "page" : undefined}
                    to="/admin"
                    onPointerEnter={() => preload("/admin")}
                    onFocus={() => preload("/admin")}
                  >
                    <LayoutDashboard size={16} strokeWidth={1.85} aria-hidden="true" />
                    <span>控制台</span>
                  </Link>
                  <NavLink className={navClass} to="/admin/libraries" onPointerEnter={() => preload("/admin/libraries")} onFocus={() => preload("/admin/libraries")}>
                    <FolderCog size={16} strokeWidth={1.85} aria-hidden="true" />
                    <span>媒体库管理</span>
                  </NavLink>
                  <NavLink className={navClass} to="/admin/plugins" onPointerEnter={() => preload("/admin/plugins")} onFocus={() => preload("/admin/plugins")}>
                    <Blocks size={16} strokeWidth={1.85} aria-hidden="true" />
                    <span>插件</span>
                  </NavLink>
                  <NavLink className={navClass} to="/admin/discover" onPointerEnter={() => preload("/admin/discover")} onFocus={() => preload("/admin/discover")}>
                    <Rss size={16} strokeWidth={1.85} aria-hidden="true" />
                    <span>资源订阅</span>
                  </NavLink>
                </>
              ) : null}

              {userPortalMounts.length > 0 ? (
                <>
                  <div className="lux-sidebar-group-label lux-sidebar-group-spaced">扩展服务</div>
                  {userPortalMounts.map((mount) => {
                    const Icon = resolvePluginMountIcon(mount.icon);
                    return (
                      <NavLink
                        key={`${mount.pluginId}:${mount.mountId}`}
                        className={navClass}
                        to={userPluginMountRoute(mount.pluginId, mount.mountId)}
                      >
                        <Icon size={16} strokeWidth={1.9} aria-hidden="true" />
                        <span>{mount.label}</span>
                      </NavLink>
                    );
                  })}
                </>
              ) : null}
            </nav>
          </div>

          <div className="lux-sidebar-footer">
            <div className="lux-sidebar-status-pill" aria-live="polite">
              <span className={isRealtimeConnected ? "lux-pulse-dot" : "lux-pulse-dot is-warn"} aria-hidden="true" />
              <span>{isRealtimeConnected ? "实时同步 · 在线" : "服务端在线"}</span>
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

            {isMediaDetail ? (
              <LuxIconButton
                className="lux-back-button"
                type="button"
                aria-label="返回上一页"
                onClick={handleBackNavigation}
              >
                <ChevronLeft size={19} strokeWidth={2.1} />
              </LuxIconButton>
            ) : null}

            <div className="lux-header-mobile-brand">
              {isMobileAdminShellRoute ? (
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

        {!isMobileAdminShellRoute ? (
          <nav className="lux-mobile-tabbar-wrap" aria-label="移动端导航">
            <div className="lux-mobile-tabbar-pill is-four-tabs">
              <NavLink className={mobileTabClass} to="/" end>
                <Home size={19} strokeWidth={1.9} aria-hidden="true" />
                <span>首页</span>
              </NavLink>
              {user.canManageServer ? (
                <>
                  <NavLink
                    className={mobileTabClass}
                    to="/discover"
                    onPointerEnter={() => preload("/discover")}
                    onFocus={() => preload("/discover")}
                  >
                    <Compass size={19} strokeWidth={1.9} aria-hidden="true" />
                    <span>发现</span>
                  </NavLink>
                  <NavLink
                    className={mobileTabClass}
                    to="/admin/discover"
                    onPointerEnter={() => preload("/admin/discover")}
                    onFocus={() => preload("/admin/discover")}
                  >
                    <Rss size={19} strokeWidth={1.9} aria-hidden="true" />
                    <span>订阅</span>
                  </NavLink>
                  <NavLink
                    className={() => (isMobileAdminShellRoute ? "lux-mobile-tab is-active" : "lux-mobile-tab")}
                    to="/admin"
                    onPointerEnter={() => preload("/admin")}
                    onFocus={() => preload("/admin")}
                  >
                    <Settings2 size={19} strokeWidth={1.9} aria-hidden="true" />
                    <span>设置</span>
                  </NavLink>
                </>
              ) : (
                <>
                  <NavLink
                    className={mobileTabClass}
                    to="/libraries"
                    onPointerEnter={() => preload("/libraries")}
                    onFocus={() => preload("/libraries")}
                  >
                    <Library size={19} strokeWidth={1.9} aria-hidden="true" />
                    <span>媒体库</span>
                  </NavLink>
                  <NavLink
                    className={mobileTabClass}
                    to="/favorites"
                    onPointerEnter={() => preload("/favorites")}
                    onFocus={() => preload("/favorites")}
                  >
                    <Heart size={19} strokeWidth={1.9} aria-hidden="true" />
                    <span>收藏</span>
                  </NavLink>
                  <NavLink
                    className={() => (isAccountRoute ? "lux-mobile-tab is-active" : "lux-mobile-tab")}
                    to={`/account/${encodeURIComponent(user.id)}`}
                    onPointerEnter={() => preload("/account")}
                    onFocus={() => preload("/account")}
                  >
                    <Settings2 size={19} strokeWidth={1.9} aria-hidden="true" />
                    <span>设置</span>
                  </NavLink>
                </>
              )}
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

function hasInAppBackHistory(locationKey: string): boolean {
  if (typeof window !== "undefined") {
    const state = window.history.state as { idx?: unknown } | null;
    if (typeof state?.idx === "number") {
      return state.idx > 0;
    }
  }
  return locationKey !== "default";
}

function isAdminConsoleRoute(pathname: string): boolean {
  const normalized = pathname.toLowerCase();
  if (normalized === "/admin" || normalized === "/admin/") return true;
  if (!normalized.startsWith("/admin/")) return false;
  return !(
    normalized === "/admin/libraries" || normalized.startsWith("/admin/libraries/")
    || normalized === "/admin/discover" || normalized.startsWith("/admin/discover/")
    || normalized === "/admin/plugins" || normalized.startsWith("/admin/plugins/")
  );
}

function resolveRouteCollapsedTitle(pathname: string, libraries: LuxLibrary[]): string {
  if (pathname === "/") return "首页";
  if (pathname === "/discover" || pathname.startsWith("/discover/")) return "发现";
  if (pathname === "/libraries") return "媒体库";
  if (pathname === "/favorites") return "收藏";
  if (pathname === "/history") return "观看历史";
  if (pathname === "/portal" || pathname.startsWith("/portal/")) return "扩展服务";
  if (pathname === "/search") return "搜索";
  if (pathname.startsWith("/account")) return "账户与偏好";
  if (pathname.startsWith("/libraries/")) {
    const rawSegment = pathname.slice("/libraries/".length).split("/")[0] ?? "";
    const id = safeDecodeURIComponent(rawSegment);
    const match = libraries.find((entry) => entry.id === id);
    return match ? match.name : "媒体库";
  }
  if (pathname.startsWith("/admin")) {
    const match = adminNav.find((entry) => (entry.end ? pathname === entry.to : pathname === entry.to || pathname.startsWith(`${entry.to}/`)));
    return match ? match.label : "控制台";
  }
  return "";
}

function safeDecodeURIComponent(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

function hasOpenModalDialog(): boolean {
  if (typeof document === "undefined") return false;
  return Boolean(
    document.querySelector('[role="dialog"][aria-modal="true"], [role="alertdialog"][aria-modal="true"], dialog[open]'),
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

function sidebarLibrariesStorageKey(userId: string): string {
  return `${SIDEBAR_LIBRARIES_EXPANDED_KEY_PREFIX}:${userId}`;
}

function readSidebarLibrariesExpanded(userId: string): boolean {
  if (typeof window === "undefined") return true;
  try {
    const raw = window.localStorage.getItem(sidebarLibrariesStorageKey(userId));
    if (raw === "0") return false;
    if (raw === "1") return true;
  } catch {
    // Ignore storage access errors in restricted browsing contexts.
  }
  return true;
}

function writeSidebarLibrariesExpanded(userId: string, expanded: boolean): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(sidebarLibrariesStorageKey(userId), expanded ? "1" : "0");
  } catch {
    // Ignore storage write errors in restricted browsing contexts.
  }
}
