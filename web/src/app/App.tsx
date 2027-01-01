import { useQuery, useQueryClient, type UseQueryResult } from "@tanstack/react-query";
import { Route, Routes, Navigate, useLocation, useNavigationType, useParams } from "react-router-dom";
import { Component, lazy, Suspense, useEffect, useMemo, useRef } from "react";
import type { ReactNode } from "react";
import { api, ApiError } from "../lib/api/client";
import { clearLocalAuthTokens, clearSessionCaches, clearUserCaches, subscribeCrossTabLogout } from "../lib/api/session";
import { queryKeys } from "../lib/api/query-keys";
import type { LuxUser } from "../lib/api/types";
import { LuxShell } from "../components/layout/LuxShell";
import { attachTouchCardHoverTracking } from "./touch-card-hover";
import { HomePage } from "../features/home/HomePage";
import { ImageVariantsContext } from "../lib/media/image-variants";
import {
  adminEntryPath,
  prefetchAdminPage,
  loadAdminChangelogPage,
  loadAdminCloudHubPage,
  loadAdminRulesPage,
  loadAdminDashboardPage,
  loadAdminDiscoverPage,
  loadAdminLibrariesPage,
  loadAdminNotificationsPage,
  loadAdminOperationsPage,
  loadAdminPlaybackPage,
  loadAdminPluginsPage,
  loadAdminSettingsPage,
  loadAdminSubscriptionEnginePage,
  loadAdminUsersPage,
} from "../features/admin/admin-navigation";
import { LuxButton } from "../components/ui";
import { HexBridgeProvider } from "../features/hex/HexBridgeProvider";

const LoginPage = lazy(() => import("../features/auth/LoginPage").then(({ LoginPage }) => ({ default: LoginPage })));
const AcceptInvitationPage = lazy(() => import("../features/auth/AcceptInvitationPage").then(({ AcceptInvitationPage }) => ({ default: AcceptInvitationPage })));
const RegisterPage = lazy(() => import("../features/auth/RegisterPage").then(({ RegisterPage }) => ({ default: RegisterPage })));
const SetupPage = lazy(() => import("../features/auth/SetupPage").then(({ SetupPage }) => ({ default: SetupPage })));
const DiscoverPage = lazy(() => import("../features/discover/DiscoverPage").then(({ DiscoverPage }) => ({ default: DiscoverPage })));
const LibrariesPage = lazy(() => import("../features/library/LibrariesPage").then(({ LibrariesPage }) => ({ default: LibrariesPage })));
const LibraryPage = lazy(() => import("../features/library/LibraryPage").then(({ LibraryPage }) => ({ default: LibraryPage })));
const SearchPage = lazy(() => import("../features/search/SearchPage").then(({ SearchPage }) => ({ default: SearchPage })));
const FavoritesPage = lazy(() => import("../features/favorites/FavoritesPage").then(({ FavoritesPage }) => ({ default: FavoritesPage })));
const WatchHistoryPage = lazy(() => import("../features/history/WatchHistoryPage").then(({ WatchHistoryPage }) => ({ default: WatchHistoryPage })));
const MediaDetailPage = lazy(() => import("../features/detail/MediaDetailPage").then(({ MediaDetailPage }) => ({ default: MediaDetailPage })));
const CollectionDetailPage = lazy(() => import("../features/detail/CollectionDetailPage").then(({ CollectionDetailPage }) => ({ default: CollectionDetailPage })));
const PersonDetailPage = lazy(() => import("../features/detail/PersonDetailPage").then(({ PersonDetailPage }) => ({ default: PersonDetailPage })));
const AccountPage = lazy(() => import("../features/account/AccountPage").then(({ AccountPage }) => ({ default: AccountPage })));
const PublicInvitePage = lazy(() => import("../features/hex/PublicHexPages").then(({ PublicInvitePage }) => ({ default: PublicInvitePage })));
const HexLegacyRedirect = lazy(() => import("../features/hex/PublicHexPages").then(({ HexLegacyRedirect }) => ({ default: HexLegacyRedirect })));
const AdminPluginMountPage = lazy(() => import("../features/plugins/PluginMountPages").then(({ AdminPluginMountPage }) => ({ default: AdminPluginMountPage })));
const UserPluginMountPage = lazy(() => import("../features/plugins/PluginMountPages").then(({ UserPluginMountPage }) => ({ default: UserPluginMountPage })));
const PublicPluginMountPage = lazy(() => import("../features/plugins/PluginMountPages").then(({ PublicPluginMountPage }) => ({ default: PublicPluginMountPage })));
const AdminLayout = lazy(() => import("../features/admin/AdminLayout").then(({ AdminLayout }) => ({ default: AdminLayout })));
const AdminDashboardPage = lazy(loadAdminDashboardPage);
const AdminLibrariesPage = lazy(loadAdminLibrariesPage);
const AdminDiscoverPage = lazy(loadAdminDiscoverPage);
const AdminCloudHubPage = lazy(loadAdminCloudHubPage);
const AdminRulesPage = lazy(loadAdminRulesPage);
const AdminSubscriptionEnginePage = lazy(loadAdminSubscriptionEnginePage);
const AdminPlaybackPage = lazy(loadAdminPlaybackPage);
const AdminPluginsPage = lazy(loadAdminPluginsPage);
const AdminNotificationsPage = lazy(loadAdminNotificationsPage);
const AdminUsersPage = lazy(loadAdminUsersPage);
const AdminOperationsPage = lazy(loadAdminOperationsPage);
const AdminSettingsPage = lazy(loadAdminSettingsPage);
const AdminChangelogPage = lazy(loadAdminChangelogPage);
const AdminUserDetailPage = lazy(() => import("../features/admin/user-management/detail/AdminUserDetailPage").then(({ AdminUserDetailPage }) => ({ default: AdminUserDetailPage })));
const AdminUserSettingsPage = lazy(() => import("../features/admin/user-management/settings/AdminUserSettingsPage").then(({ AdminUserSettingsPage }) => ({ default: AdminUserSettingsPage })));

export function App() {
  const location = useLocation();
  const pathname = location.pathname.replace(/\/+$/, "");
  const resetKey = `${location.key}:${location.pathname}:${location.search}`;
  let content: ReactNode;
  if (pathname.endsWith("/register/invitation")) {
    content = (
      <Suspense fallback={<LoadingScreen label="正在打开页面" />}>
        <AcceptInvitationPage />
      </Suspense>
    );
  } else if (pathname.endsWith("/register") || pathname.endsWith("/register/verify-email")) {
    content = (
      <Suspense fallback={<LoadingScreen label="正在打开页面" />}>
        <RegisterPage />
      </Suspense>
    );
  } else if (pathname.startsWith("/p/")) {
    content = (
      <Suspense fallback={<LoadingScreen label="正在打开页面" />}>
        <Routes>
          <Route path="/p/:pluginId/:slug/*" element={<PublicPluginMountPage />} />
          <Route path="/p/:pluginId/:slug" element={<PublicPluginMountPage />} />
          <Route path="*" element={<Navigate to="/" replace />} />
        </Routes>
      </Suspense>
    );
  } else if (
    pathname.startsWith("/invite/")
    || pathname.startsWith("/hex/invite/")
  ) {
    content = (
      <Suspense fallback={<LoadingScreen label="正在打开页面" />}>
        <Routes>
          <Route path="/invite/:token" element={<PublicInvitePage />} />
          <Route path="/hex/*" element={<HexLegacyRedirect />} />
          <Route path="*" element={<Navigate to="/" replace />} />
        </Routes>
      </Suspense>
    );
  } else {
    content = <ServerApp />;
  }
  return (
    <RouteErrorBoundary resetKey={resetKey}>
      <ScrollToTop />
      {content}
    </RouteErrorBoundary>
  );
}

function ScrollToTop() {
  const location = useLocation();
  const navigationType = useNavigationType();
  const previousPathRef = useRef(location.pathname);

  useEffect(() => {
    if (previousPathRef.current === location.pathname) return;
    previousPathRef.current = location.pathname;
    if (navigationType === "POP" || location.hash) return;
    if (typeof window !== "undefined" && typeof window.scrollTo === "function") {
      window.scrollTo(0, 0);
    }
  }, [location.hash, location.pathname, navigationType]);

  return null;
}

function ServerApp() {
  const queryClient = useQueryClient();
  const setup = useQuery({
    queryKey: queryKeys.setup,
    queryFn: () => api.setupStatus(),
    retry: false,
  });
  // Start the session probe in parallel with setup. On an uninitialized
  // server it fails immediately; once setup finishes the effect retries it.
  const me = useQuery({
    queryKey: queryKeys.me,
    queryFn: () => api.me(),
    retry: false,
  });

  useEffect(() => subscribeCrossTabLogout(() => {
    clearLocalAuthTokens();
    clearSessionCaches(queryClient, { broadcast: false });
  }), [queryClient]);

  const prevSetupInitializedRef = useRef<boolean | undefined>(undefined);
  const retriedAfterSetupInitRef = useRef(false);

  useEffect(() => {
    const initialized = setup.data?.initialized;
    const becameInitialized = initialized === true && prevSetupInitializedRef.current !== true;
    prevSetupInitializedRef.current = initialized;
    if (initialized !== true) {
      retriedAfterSetupInitRef.current = false;
      return;
    }
    if (
      becameInitialized
      && !retriedAfterSetupInitRef.current
      && me.isError
      && !(me.error instanceof ApiError && me.error.status === 401)
    ) {
      retriedAfterSetupInitRef.current = true;
      void me.refetch();
    }
  }, [me.error, me.isError, me.refetch, setup.data?.initialized]);

  if (setup.isPending) return <LoadingScreen label="正在启动 Lux" />;
  if (setup.error && !setup.data) return <ErrorScreen error={setup.error} />;
  if (!setup.data?.initialized) {
    return (
      <Suspense fallback={<LoadingScreen label="正在启动 Lux" />}>
        <SetupPage />
      </Suspense>
    );
  }

  return <SessionRoutes me={me} />;
}

function SessionRoutes({ me }: { me: UseQueryResult<Awaited<ReturnType<typeof api.me>>, Error> }) {
  const location = useLocation();
  const queryClient = useQueryClient();
  const unauthorized = me.error instanceof ApiError && me.error.status === 401;
  const clearedForRevocation = useRef(false);
  const imageVariantsEnabled = me.data?.imageVariantsEnabled === true;
  const imageVariantsValue = useMemo(
    () => ({ enabled: imageVariantsEnabled }),
    [imageVariantsEnabled],
  );
  // A 401 does not only arrive from the realtime channel: `refetchOnReconnect` (the tab was
  // offline while the session was revoked) and the explicit `me` invalidations in the admin pages
  // reach the same state. Whichever path got here, the previous account's cached pages must go, or
  // the next login on this tab would read them within `staleTime`. One run per revocation, and
  // nothing touches `me`: it already answers 401, so refetching it would only repeat the request.
  useEffect(() => {
    if (!unauthorized) {
      clearedForRevocation.current = false;
      return;
    }
    if (clearedForRevocation.current) return;
    clearedForRevocation.current = true;
    clearUserCaches(queryClient);
  }, [queryClient, unauthorized]);

  if (me.isPending) return <LoadingScreen label="正在恢复会话" />;
  if (me.error && !unauthorized && !me.data) {
    return <ErrorScreen error={me.error} />;
  }
  // A revoked session can surface while the shell is already mounted: the realtime client
  // invalidates queryKeys.me on a 1008 close (ADR-054 D11) and the refetch answers 401, but the
  // cached session stays in `data`. That 401 means "no session", so it lands on the login page.
  if (!me.data || unauthorized) {
    return (
      <Suspense fallback={<LoadingScreen label="正在恢复会话" />}>
        <Routes location={location}>
          <Route path="*" element={<LoginPage />} />
        </Routes>
      </Suspense>
    );
  }

  return (
    <ImageVariantsContext.Provider value={imageVariantsValue}>
      <AuthenticatedRoutes user={me.data.user} serverName={me.data.serverName} />
    </ImageVariantsContext.Provider>
  );
}

function AuthenticatedRoutes({ user, serverName }: { user: LuxUser; serverName?: string | null }) {
  const queryClient = useQueryClient();
  const location = useLocation();
  // Snapshot on purpose: a cold entry into the console should start the page chunk and its data
  // once, in parallel with the AdminLayout chunk. In-app navigation is covered by the hover
  // prefetch in LuxShell, so this must not re-run when the location changes later.
  const entryPath = useRef(adminEntryPath(location.pathname));
  useEffect(() => attachTouchCardHoverTracking(document, window), []);
  useEffect(() => {
    if (user.canManageServer && entryPath.current) {
      prefetchAdminPage(queryClient, entryPath.current);
    }
  }, [queryClient, user.canManageServer]);

  return (
    <HexBridgeProvider>
      <RouteErrorBoundary resetKey={`${location.key}:${location.pathname}:${location.search}`}>
        <Suspense fallback={<LoadingScreen label="正在打开页面" />}>
          <Routes>
            <Route element={<LuxShell user={user} serverName={serverName} />}>
              <Route index element={<HomePage user={user} />} />
              <Route path="discover" element={<SuspensePage><DiscoverPage user={user} /></SuspensePage>} />
              <Route path="libraries" element={<SuspensePage><LibrariesPage /></SuspensePage>} />
              <Route path="libraries/:libraryId" element={<SuspensePage><LibraryPage serverName={serverName} /></SuspensePage>} />
              <Route path="favorites" element={<SuspensePage><FavoritesPage /></SuspensePage>} />
              <Route path="history" element={<SuspensePage><WatchHistoryPage /></SuspensePage>} />
              <Route path="portal/p/:pluginId/:mountId" element={<SuspensePage><UserPluginMountPage /></SuspensePage>} />
              <Route path="items/:itemId" element={<SuspensePage><MediaDetailPage /></SuspensePage>} />
              <Route path="collections/:collectionId" element={<SuspensePage><CollectionDetailPage /></SuspensePage>} />
              <Route path="people/:personId" element={<SuspensePage><PersonDetailPage user={user} /></SuspensePage>} />
              <Route path="search" element={<SuspensePage><SearchPage /></SuspensePage>} />
              <Route path="account" element={<Navigate to={`/account/${encodeURIComponent(user.id)}`} replace />} />
              <Route path="account/:userId" element={<SuspensePage><AccountRoute user={user} /></SuspensePage>} />
              <Route path="admin" element={user.canManageServer
                ? <SuspensePage><AdminLayout /></SuspensePage>
                : <Navigate to="/" replace />
              }>
                <Route index element={<AdminDashboardPage />} />
                <Route path="libraries" element={<AdminLibrariesPage />} />
                <Route path="discover" element={<AdminDiscoverPage />} />
                <Route path="cloud" element={<AdminCloudHubPage />} />
                <Route path="cloud/downloaders/:instanceId" element={<AdminCloudHubPage />} />
                <Route path="rules" element={<AdminRulesPage />} />
                <Route path="sources" element={<AdminSubscriptionEnginePage />} />
                <Route path="playback" element={<AdminPlaybackPage />} />
                <Route path="plugins" element={<AdminPluginsPage />} />
                <Route path="notifications" element={<AdminNotificationsPage />} />
                <Route path="users" element={<AdminUsersPage />} />
                <Route path="users/settings" element={<AdminUserSettingsPage />} />
                <Route path="users/:userId" element={<AdminUserDetailPage />} />
                <Route path="jobs" element={<AdminOperationsPage />} />
                <Route path="settings" element={<AdminSettingsPage />} />
                <Route path="changelog" element={<AdminChangelogPage />} />
                <Route path="p/:pluginId/:mountId" element={<AdminPluginMountPage />} />
              </Route>
              <Route path="hex/*" element={<SuspensePage><HexLegacyRedirect /></SuspensePage>} />
            </Route>
            <Route path="*" element={<Navigate to="/" replace />} />
          </Routes>
        </Suspense>
      </RouteErrorBoundary>
    </HexBridgeProvider>
  );
}

function SuspensePage({ children }: { children: ReactNode }) {
  return (
    <Suspense fallback={<PageSkeleton />}>
      {children}
    </Suspense>
  );
}

function PageSkeleton() {
  return (
    <div className="lux-route-skeleton" role="status" aria-busy="true" aria-label="正在加载页面">
      <span className="lux-skeleton-line lux-route-skeleton-title" aria-hidden="true" />
      <span className="lux-skeleton-line lux-route-skeleton-description" aria-hidden="true" />
      <div className="lux-skeleton-row lux-route-skeleton-content" aria-hidden="true" />
    </div>
  );
}

type RouteErrorBoundaryProps = {
  children: ReactNode;
  resetKey?: string;
};

export class RouteErrorBoundary extends Component<RouteErrorBoundaryProps, { hasError: boolean }> {
  state = { hasError: false };

  static getDerivedStateFromError() {
    return { hasError: true };
  }

  componentDidUpdate(prevProps: RouteErrorBoundaryProps) {
    if (this.state.hasError && prevProps.resetKey !== this.props.resetKey) {
      this.setState({ hasError: false });
    }
  }

  render() {
    if (this.state.hasError) {
      return (
        <main className="lux-state-screen" role="alert">
          <h1>页面加载失败</h1>
          <p>页面资源可能已更新，请重新加载后继续。</p>
          <LuxButton tone="secondary"
            type="button"
            onClick={() => window.location.reload()}
          >
            重新加载
          </LuxButton>
        </main>
      );
    }
    return this.props.children;
  }
}

function AccountRoute({ user }: { user: LuxUser }) {
  const { userId } = useParams();
  if (userId !== user.id) {
    return <Navigate to={`/account/${encodeURIComponent(user.id)}`} replace />;
  }
  return <AccountPage user={user} />;
}

function LoadingScreen({ label }: { label: string }) {
  return (
    <main className="lux-state-screen" aria-busy="true">
      <div className="lux-spinner" aria-hidden="true" />
      <p>{label}</p>
    </main>
  );
}

function ErrorScreen({ error }: { error: Error }) {
  const queryClient = useQueryClient();
  return (
    <main className="lux-state-screen" role="alert">
      <h1>暂时无法连接服务器</h1>
      <p>{error.message}</p>
      <LuxButton tone="secondary"
        type="button"
        onClick={() => {
          void queryClient.invalidateQueries({ queryKey: queryKeys.setup });
          void queryClient.invalidateQueries({ queryKey: queryKeys.me });
        }}
      >
        重试
      </LuxButton>
    </main>
  );
}
