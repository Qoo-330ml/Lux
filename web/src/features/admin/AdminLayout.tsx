import "./admin.css";
import "./users-workspace.css";
import { MoreHorizontal, ShieldCheck } from "lucide-react";
import { useQueryClient } from "@tanstack/react-query";
import { Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { NavLink, Outlet, useLocation } from "react-router-dom";
import { useShellContext } from "../../components/layout/shell-context";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { PluginUiMountView } from "../../lib/api/types";
import { resolvePluginMountIcon } from "../plugins/plugin-mount-icons";
import { adminPluginMountRoute } from "../plugins/plugin-mount-url";
import { adminNav } from "./admin-nav-items";
import { prefetchAdminPage } from "./admin-navigation";
import { useAdminEvents } from "./useAdminEvents";
import { HexAdminEventsBridge } from "../hex/HexAdminEventsBridge";

export { adminNav };

/** Phone bottom bar shows the first entries; the rest live in the "more" sheet.
 * `/admin/discover` lives in the outer mobile tabbar and is excluded from the console bar/sheet. */
const mobileConsoleNav = adminNav.filter(({ to }) => to !== "/admin/discover");
const primaryNavCount = 4;
const primaryNav = mobileConsoleNav.slice(0, primaryNavCount);
const secondaryNav = mobileConsoleNav.slice(primaryNavCount);

/** Routes already pinned directly under "服务端" in LuxShell's left sidebar. */
const sidebarPinnedAdminRoutes = new Set([
  "/admin/libraries",
  "/admin/discover",
  "/admin/plugins",
]);
const consoleSubnav = adminNav.filter(({ to }) => !sidebarPinnedAdminRoutes.has(to));

function isSidebarPinnedAdminRoute(pathname: string): boolean {
  const normalized = pathname.toLowerCase();
  for (const route of sidebarPinnedAdminRoutes) {
    if (normalized === route || normalized.startsWith(`${route}/`)) return true;
  }
  return false;
}

export function AdminLayout() {
  const queryClient = useQueryClient();
  const { pathname } = useLocation();
  const { hasUnifiedSidebar } = useShellContext();
  const [moreOpen, setMoreOpen] = useState(false);
  const moreButtonRef = useRef<HTMLButtonElement>(null);
  const moreSheetRef = useRef<HTMLDivElement>(null);
  useAdminEvents();

  const [pluginMounts, setPluginMounts] = useState<PluginUiMountView[]>(
    () => queryClient.getQueryData<{ mounts?: PluginUiMountView[] }>(queryKeys.adminPluginUiMounts)?.mounts ?? [],
  );

  useEffect(() => {
    let active = true;
    const refreshMounts = () => {
      if (typeof api.adminPluginUiMounts !== "function") return;
      void api.adminPluginUiMounts()
        .then((data) => {
          if (active && Array.isArray(data?.mounts)) {
            setPluginMounts(data.mounts);
          }
        })
        .catch(() => {});
    };

    refreshMounts();
    const unsubscribe = queryClient.getQueryCache().subscribe((event) => {
      if (!event.query) return;
      const key = event.query.queryKey;
      const isPluginMountKey = key[0] === "admin" && key[1] === "plugins" && key[2] === "ui-mounts";
      const isPluginsKey = key[0] === "admin" && key[1] === "plugins" && key.length <= 3;
      if (isPluginMountKey && event.type === "removed") {
        setPluginMounts([]);
        return;
      }
      if (
        isPluginsKey
        && event.type === "updated"
        && (event.action.type === "invalidate" || event.action.type === "success")
      ) {
        refreshMounts();
      }
    });

    return () => {
      active = false;
      unsubscribe();
    };
  }, [queryClient]);

  const dynamicAdminNav = useMemo(
    () =>
      pluginMounts
        .filter((mount) => mount.placement === "admin_nav")
        .map((mount) => ({
          to: adminPluginMountRoute(mount.pluginId, mount.mountId),
          label: mount.label,
          icon: resolvePluginMountIcon(mount.icon),
          end: false as const,
        })),
    [pluginMounts],
  );
  const resolvedAdminNav = useMemo(
    () => (dynamicAdminNav.length > 0 ? [...adminNav, ...dynamicAdminNav] : adminNav),
    [dynamicAdminNav],
  );
  const resolvedConsoleSubnav = useMemo(
    () => (dynamicAdminNav.length > 0 ? [...consoleSubnav, ...dynamicAdminNav] : consoleSubnav),
    [dynamicAdminNav],
  );
  const resolvedSecondaryNav = useMemo(
    () => (dynamicAdminNav.length > 0 ? [...secondaryNav, ...dynamicAdminNav] : secondaryNav),
    [dynamicAdminNav],
  );

  const closeMoreSheet = useCallback((restoreFocus = false) => {
    setMoreOpen(false);
    if (restoreFocus) {
      moreButtonRef.current?.focus();
    }
  }, []);

  useEffect(() => {
    setMoreOpen(false);
  }, [pathname]);

  useEffect(() => {
    if (!moreOpen) return undefined;
    const sheet = moreSheetRef.current;
    const focusables = sheet
      ? Array.from(sheet.querySelectorAll<HTMLElement>('a[href], button:not(:disabled), [tabindex]:not([tabindex="-1"])'))
      : [];
    (focusables[0] ?? sheet)?.focus();

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        closeMoreSheet(true);
        return;
      }
      if (event.key !== "Tab" || !sheet) return;
      const items = Array.from(sheet.querySelectorAll<HTMLElement>('a[href], button:not(:disabled), [tabindex]:not([tabindex="-1"])'));
      if (items.length === 0) {
        event.preventDefault();
        sheet.focus();
        return;
      }
      const first = items[0];
      const last = items[items.length - 1];
      if (event.shiftKey && (document.activeElement === first || document.activeElement === sheet)) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && document.activeElement === last) {
        event.preventDefault();
        first.focus();
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [closeMoreSheet, moreOpen]);

  const isDiscoverRoute = pathname === "/admin/discover" || pathname.startsWith("/admin/discover/");
  const showConsoleSubnav = hasUnifiedSidebar && !isSidebarPinnedAdminRoute(pathname);
  const secondaryActive = resolvedSecondaryNav.some(({ to }) => pathname === to || pathname.startsWith(`${to}/`));

  const preload = (to: string) => {
    prefetchAdminPage(queryClient, to);
  };

  const layoutClassName = [
    "lux-admin-layout",
    hasUnifiedSidebar ? "is-shell-managed" : "",
    isDiscoverRoute ? "is-mobile-discover-route" : "",
  ].filter(Boolean).join(" ");

  return (
    <section className={layoutClassName}>
      <HexAdminEventsBridge />
      {!hasUnifiedSidebar ? (
        <aside className="lux-admin-sidebar" aria-label="管理员导航">
          <div className="lux-admin-sidebar-heading">
            <span className="lux-admin-badge"><ShieldCheck size={16} /></span>
            <div><strong>Lux 控制台</strong><small>服务器管理</small></div>
          </div>
          <nav className="lux-admin-nav">
            {resolvedAdminNav.map(({ to, label, icon: Icon, end }) => (
              <NavLink
                key={to}
                to={to}
                end={end}
                className={adminNavClass}
                onPointerEnter={() => preload(to)}
                onFocus={() => preload(to)}
                onPointerDown={() => preload(to)}
              >
                <Icon size={17} strokeWidth={1.8} /><span>{label}</span>
              </NavLink>
            ))}
          </nav>
        </aside>
      ) : null}
      <div className="lux-admin-content">
        {showConsoleSubnav ? (
          <nav className="lux-admin-subnav" aria-label="控制台导航">
            {resolvedConsoleSubnav.map(({ to, label, icon: Icon, end }) => (
              <NavLink
                key={to}
                to={to}
                end={end}
                className={adminSubnavClass}
                onPointerEnter={() => preload(to)}
                onFocus={() => preload(to)}
                onPointerDown={() => preload(to)}
              >
                <Icon size={15} strokeWidth={1.85} aria-hidden="true" />
                <span>{label}</span>
              </NavLink>
            ))}
          </nav>
        ) : null}
        <Suspense fallback={<AdminPageSkeleton />}>
          <Outlet />
        </Suspense>
      </div>
      {!isDiscoverRoute ? (
        <>
          <div className="lux-admin-tabbar-veil" aria-hidden="true" />
          <nav className="lux-admin-tabbar" aria-label="管理员导航（手机）">
            {primaryNav.map(({ to, label, icon: Icon, end }) => (
              <NavLink
                key={to}
                to={to}
                end={end}
                className={tabClass}
                onPointerDown={() => preload(to)}
              >
                <Icon size={19} strokeWidth={1.85} /><span>{label}</span>
              </NavLink>
            ))}
            <button
              ref={moreButtonRef}
              type="button"
              className={`lux-admin-tab lux-admin-tab-more${moreOpen || secondaryActive ? " is-active" : ""}`}
              aria-expanded={moreOpen}
              aria-controls="lux-admin-more-sheet"
              aria-haspopup="dialog"
              onClick={() => setMoreOpen((open) => !open)}
            >
              <MoreHorizontal size={19} strokeWidth={1.85} /><span>更多</span>
            </button>
          </nav>
          {moreOpen ? (
            <>
              <div className="lux-admin-more-scrim" role="presentation" onClick={() => closeMoreSheet(true)} />
              <div
                ref={moreSheetRef}
                id="lux-admin-more-sheet"
                className="lux-admin-more-sheet"
                role="dialog"
                aria-modal="true"
                aria-labelledby="lux-admin-more-sheet-title"
                tabIndex={-1}
              >
                <span className="lux-admin-more-grab" aria-hidden="true" />
                <div className="lux-admin-more-header">
                  <h2 id="lux-admin-more-sheet-title">更多管理</h2>
                  <span className="lux-admin-more-count">{resolvedSecondaryNav.length} 项</span>
                </div>
                <div className="lux-admin-more-grid">
                  {secondaryNav.map(({ to, label, icon: Icon }) => (
                    <NavLink
                      key={to}
                      to={to}
                      className={({ isActive }) => (isActive ? "lux-admin-more-item is-active" : "lux-admin-more-item")}
                      onPointerDown={() => preload(to)}
                    >
                      <span className="lux-admin-more-item-icon" aria-hidden="true">
                        <Icon size={17} strokeWidth={1.85} />
                      </span>
                      <span className="lux-admin-more-item-label">{label}</span>
                      <span className="lux-admin-more-item-dot" aria-hidden="true" />
                    </NavLink>
                  ))}
                </div>
                {dynamicAdminNav.length > 0 ? (
                  <section className="lux-admin-more-plugins" aria-label="插件扩展">
                    <h3 className="lux-admin-more-subhead">插件扩展</h3>
                    <div className="lux-admin-more-grid">
                      {dynamicAdminNav.map(({ to, label, icon: Icon }) => (
                        <NavLink
                          key={to}
                          to={to}
                          className={({ isActive }) => (isActive ? "lux-admin-more-item is-active" : "lux-admin-more-item")}
                          onPointerDown={() => preload(to)}
                        >
                          <span className="lux-admin-more-item-icon" aria-hidden="true">
                            <Icon size={17} strokeWidth={1.85} />
                          </span>
                          <span className="lux-admin-more-item-label">{label}</span>
                          <span className="lux-admin-more-item-dot" aria-hidden="true" />
                        </NavLink>
                      ))}
                    </div>
                  </section>
                ) : null}
              </div>
            </>
          ) : null}
        </>
      ) : null}
    </section>
  );
}

function AdminPageSkeleton() {
  return (
    <div className="lux-admin-page-skeleton" role="status" aria-busy="true" aria-label="正在加载管理页面">
      <span className="lux-skeleton-line lux-admin-page-skeleton-title" aria-hidden="true" />
      <span className="lux-skeleton-line lux-admin-page-skeleton-description" aria-hidden="true" />
      <div className="lux-skeleton-row lux-admin-page-skeleton-content" aria-hidden="true" />
    </div>
  );
}

function tabClass({ isActive }: { isActive: boolean }) {
  return isActive ? "lux-admin-tab is-active" : "lux-admin-tab";
}

function adminNavClass({ isActive }: { isActive: boolean }) {
  return isActive ? "lux-admin-nav-link is-active" : "lux-admin-nav-link";
}

function adminSubnavClass({ isActive }: { isActive: boolean }) {
  return isActive ? "lux-admin-subnav-link is-active" : "lux-admin-subnav-link";
}
