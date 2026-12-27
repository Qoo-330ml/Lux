import { Suspense, lazy } from "react"
import { useSearchParams } from "react-router-dom"
import { SegmentedControl } from "@/components/ui/segmented-control"

const ConfigPage = lazy(() => import("@/pages/Config"))
const PlaybackMonitorPage = lazy(() => import("@/pages/PlaybackMonitor"))
const DirectCachePanel = lazy(() => import("@/pages/playback-monitor/DirectCachePanel"))
const MediaSegmentsPanel = lazy(() => import("@/pages/emby/MediaSegmentsPanel"))
const UserListPage = lazy(() => import("@/pages/UserList"))

function EmbyTabFallback() {
  return (
    <div className="animate-pulse space-y-4">
      <div className="h-24 rounded-[14px] bg-[var(--hg-settings-group)]" />
      <div className="h-56 rounded-[14px] bg-[var(--hg-settings-group)]" />
    </div>
  )
}

function EmbyConfigAndRules() {
  return (
    <ConfigPage
      section="emby"
      renderAfter={({ config, updateConfig, savedTick }) => (
        <Suspense fallback={<EmbyTabFallback />}>
          <PlaybackMonitorPage
            mode="rules"
            externalConfig={config}
            onExternalUpdateConfig={updateConfig}
            externalSavedTick={savedTick}
          />
        </Suspense>
      )}
    />
  )
}

type EmbyTab = "realtime" | "users" | "cache" | "segments" | "settings"

const EMBY_TAB_OPTIONS: { value: EmbyTab; label: string }[] = [
  { value: "realtime", label: "活跃与审计" },
  { value: "cache", label: "直链缓存" },
  { value: "segments", label: "片头片尾" },
  { value: "users", label: "用户管理" },
  { value: "settings", label: "接入与风控" },
]

const LUX_UNIFIED_TAB_OPTIONS: { value: EmbyTab; label: string }[] = [
  { value: "cache", label: "直链缓存" },
  { value: "segments", label: "片头片尾" },
  { value: "realtime", label: "播放审计" },
  { value: "settings", label: "302 与风控" },
]

export default function EmbyHub({ unifiedLux = false }: { unifiedLux?: boolean } = {}) {
  const [searchParams, setSearchParams] = useSearchParams()
  const rawTab = searchParams.get("tab")
  const tab: EmbyTab =
    rawTab === "users" && !unifiedLux
      ? "users"
      : rawTab === "cache"
        ? "cache"
        : rawTab === "segments"
          ? "segments"
          : rawTab === "settings" || rawTab === "rules" || rawTab === "config"
            ? "settings"
            : rawTab === "realtime" || rawTab === "audit"
              ? "realtime"
              : unifiedLux
                ? "cache"
                : "realtime"

  const tabOptions = unifiedLux ? LUX_UNIFIED_TAB_OPTIONS : EMBY_TAB_OPTIONS

  const setTab = (next: EmbyTab) => {
    setSearchParams(
      prev => {
        const nextParams = new URLSearchParams(prev)
        nextParams.set("tab", next)
        return nextParams
      },
      { replace: true },
    )
  }

  return (
    <div className="space-y-5">
      <header className="space-y-3.5">
        {!unifiedLux && (
          <div className="flex items-center justify-between gap-3">
            <h1 className="hg-page-title shrink-0">Emby</h1>
          </div>
        )}
        <div className="min-w-0 max-w-full overflow-x-auto no-scrollbar">
          <SegmentedControl<EmbyTab>
            value={tab}
            onChange={setTab}
            className="w-max min-w-full sm:w-fit sm:min-w-0"
            options={tabOptions}
          />
        </div>
      </header>

      <Suspense fallback={<EmbyTabFallback />}>
        {tab === "realtime" ? (
          <PlaybackMonitorPage mode="activity" />
        ) : tab === "cache" ? (
          <DirectCachePanel />
        ) : tab === "segments" ? (
          <MediaSegmentsPanel />
        ) : tab === "users" ? (
          <UserListPage embedded />
        ) : (
          <EmbyConfigAndRules />
        )}
      </Suspense>
    </div>
  )
}
