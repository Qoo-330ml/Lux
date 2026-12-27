import { Suspense, lazy, useEffect, useState } from "react"
import { BrowserRouter, Routes, Route, Navigate, useSearchParams } from "react-router-dom"
import { appBasePath, getToken, isEmbeddedBase, probeEmbeddedSession } from "@/lib/utils"
import { ToastProvider } from "@/components/ui/toast"

const CHUNK_RELOAD_KEY = "hexgate:chunk-reload"

function isChunkLoadError(error: unknown) {
  const message = error instanceof Error ? error.message : String(error)
  return /chunk|dynamically imported module|module script/i.test(message)
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
function lazyWithReload<T extends React.ComponentType<any>>(loader: () => Promise<{ default: T }>) {
  return lazy(() =>
    loader()
      .then(mod => {
        sessionStorage.removeItem(CHUNK_RELOAD_KEY)
        return mod
      })
      .catch(error => {
        if (isChunkLoadError(error) && sessionStorage.getItem(CHUNK_RELOAD_KEY) !== "1") {
          sessionStorage.setItem(CHUNK_RELOAD_KEY, "1")
          window.location.reload()
          return new Promise<{ default: T }>(() => undefined)
        }
        throw error
      })
  )
}

const Layout = lazyWithReload(() => import("@/components/Layout"))
const LoginPage = lazyWithReload(() => import("@/pages/Login"))
const EmbyInviteRegisterPage = lazyWithReload(() => import("@/pages/EmbyInviteRegister"))
const PayPage = lazyWithReload(() => import("@/pages/Pay"))
const MyPortalPage = lazyWithReload(() => import("@/pages/MyPortal"))
const DashboardPage = lazyWithReload(() => import("@/pages/Dashboard"))
const DiscoverHub = lazyWithReload(() => import("@/pages/DiscoverHub"))
const EmbyHub = lazyWithReload(() => import("@/pages/EmbyHub"))
const AccountPage = lazyWithReload(() => import("@/pages/Account"))
const PipelineHub = lazyWithReload(() => import("@/pages/PipelineHub"))
const DownloaderConsolePage = lazyWithReload(() => import("@/pages/DownloaderConsole"))
const PaymentAdminPage = lazyWithReload(() => import("@/pages/PaymentAdmin"))
const LogsPage = lazyWithReload(() => import("@/pages/Logs"))
const SettingsCenter = lazyWithReload(() => import("@/pages/SettingsCenter"))

function LegacySettingsStorageRedirect() {
  const [searchParams] = useSearchParams()
  const qs = searchParams.toString()
  return <Navigate to={qs ? `/storage?${qs}` : "/storage"} replace />
}

function LegacySettingsPipelineRedirect() {
  const [searchParams] = useSearchParams()
  const qs = searchParams.toString()
  return <Navigate to={qs ? `/pipeline?${qs}` : "/pipeline"} replace />
}

function LegacySettingsEmbyRoute() {
  const [searchParams] = useSearchParams()
  const tab = searchParams.get("tab")
  if (tab === "realtime" || tab === "cache" || tab === "segments" || tab === "users") {
    return <Navigate to={`/emby?tab=${encodeURIComponent(tab)}`} replace />
  }
  if (tab === "payments") {
    return <Navigate to="/payments" replace />
  }
  return <Navigate to="/emby?tab=settings" replace />
}

function ProtectedRoute({ children }: { children: React.ReactNode }) {
  const hasToken = Boolean(getToken())
  const embedded = isEmbeddedBase()
  const [status, setStatus] = useState<"checking" | "authed" | "unauthed">(() => {
    if (hasToken) return "authed"
    return embedded ? "checking" : "unauthed"
  })

  useEffect(() => {
    if (hasToken || !embedded) return
    let active = true
    void probeEmbeddedSession().then(info => {
      if (!active) return
      if (info.authenticated) {
        setStatus("authed")
      } else {
        setStatus("unauthed")
        if (info.embeddedInLux) {
          window.location.replace("/")
        }
      }
    })
    return () => {
      active = false
    }
  }, [hasToken, embedded])

  if (status === "checking") {
    return (
      <div className="mx-auto max-w-4xl p-6">
        <PageLoading />
      </div>
    )
  }
  if (status === "unauthed") {
    if (embedded) return null
    return <Navigate to="/login" replace />
  }
  return <>{children}</>
}

function PageLoading() {
  return (
    <div className="animate-pulse space-y-5">
      <div className="h-8 w-44 rounded-xl bg-muted" />
      <div className="h-4 w-72 rounded-lg bg-muted" />
      <div className="h-[280px] rounded-[18px] border border-border bg-card" />
    </div>
  )
}

export default function App() {
  const basename = appBasePath() || undefined
  return (
    <ToastProvider>
      <BrowserRouter basename={basename}>
        <Suspense fallback={<PageLoading />}>
          <Routes>
            <Route path="/login" element={<LoginPage />} />
            <Route path="/invite/:token" element={<EmbyInviteRegisterPage />} />
            <Route path="/pay" element={<PayPage />} />
            <Route path="/pay/order/:orderId" element={<PayPage />} />
            <Route path="/my" element={<MyPortalPage />} />
            <Route path="/" element={<ProtectedRoute><Layout /></ProtectedRoute>}>
              {/* Primary Workspaces (Apple Podcasts Clean Sidebar + Mobile Home Hub) */}
              <Route index element={<DashboardPage />} />
              <Route path="emby" element={<EmbyHub />} />
              <Route path="discover" element={<DiscoverHub />} />
              <Route path="storage" element={<AccountPage />} />
              <Route path="pipeline" element={<PipelineHub />} />
              <Route path="downloaders" element={<DownloaderConsolePage />} />
              <Route path="downloaders/:instanceId" element={<DownloaderConsolePage />} />
              <Route path="payments" element={<PaymentAdminPage />} />
              <Route path="logs" element={<LogsPage />} />

              {/* Unified Pure Configuration Center */}
              <Route path="settings" element={<SettingsCenter />} />
              <Route path="settings/storage" element={<LegacySettingsStorageRedirect />} />
              <Route path="settings/pipeline" element={<LegacySettingsPipelineRedirect />} />
              <Route path="settings/emby" element={<LegacySettingsEmbyRoute />} />
              <Route path="settings/payment" element={<Navigate to="/payments" replace />} />
              <Route path="settings/payments" element={<Navigate to="/payments" replace />} />
              <Route path="settings/logs" element={<Navigate to="/logs" replace />} />
              <Route path="settings/:section" element={<SettingsCenter />} />

              {/* Legacy Route Redirects (100% Backwards Compatible) */}
              <Route path="files" element={<Navigate to="/storage?tab=files" replace />} />
              <Route path="monitor" element={<Navigate to="/emby?tab=realtime" replace />} />
              <Route path="users" element={<Navigate to="/emby?tab=users" replace />} />
              <Route path="subscriptions" element={<Navigate to="/discover?tab=subs" replace />} />
              <Route path="hexpool" element={<Navigate to="/settings/hexpool" replace />} />
              <Route path="playback/strm" element={<Navigate to="/pipeline?tab=strm" replace />} />
              <Route path="files/organizer" element={<Navigate to="/pipeline?tab=organizer" replace />} />
              <Route path="upload" element={<Navigate to="/pipeline?tab=upload" replace />} />
              <Route path="account" element={<Navigate to="/storage" replace />} />
              <Route path="config" element={<Navigate to="/settings/general" replace />} />
              <Route path="about" element={<Navigate to="/settings/general" replace />} />
            </Route>
            <Route path="*" element={<Navigate to="/" replace />} />
          </Routes>
        </Suspense>
      </BrowserRouter>
    </ToastProvider>
  )
}
