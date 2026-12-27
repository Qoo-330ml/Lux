import { useEffect, useRef, useState } from "react"
import { ChevronDown, FolderOpen, Loader2, LogIn, Play, PlugZap, Plus, RefreshCw } from "lucide-react"
import { Button } from "@/components/ui/button"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { AutoSaveStatus } from "@/components/AutoSaveStatus"
import type { AutoSaveStatus as AutoSaveStatusValue } from "@/lib/autoSave"
import type { StoragePoolMeta } from "./StoragePoolSection"

export type StoragePoolTab = "115" | "storages" | "files"

type AccountPoolToolbarProps = {
  embedded: boolean
  hideTabs?: boolean
  autoSaveStatus: AutoSaveStatusValue
  activePoolTab: StoragePoolTab
  onTabChange: (tab: StoragePoolTab) => void
  active115AccountCount: number
  pluginCount: number
  mainOnlineCount: number
  mainTotalCount: number
  guestGroupCount: number
  playableVipGuestCount: number
  ineligibleGuestCount: number
  onlineSlotCount: number
  totalSlotCount: number
  refreshingAll: boolean
  signingInAll: boolean
  storageMeta: StoragePoolMeta
  storageInstanceCount: number
  onOpenSimulator: () => void
  onRefreshAll115: () => void
  onSignInAll: () => void
  onAddGuestCookie: () => void
  onTestAllStorages: () => void
  onAddStorageInstance: (pluginId: string) => void
}

export function AccountPoolToolbar({
  embedded,
  hideTabs = false,
  autoSaveStatus,
  activePoolTab,
  onTabChange,
  active115AccountCount,
  pluginCount,
  mainOnlineCount,
  mainTotalCount,
  guestGroupCount,
  playableVipGuestCount,
  ineligibleGuestCount,
  onlineSlotCount,
  totalSlotCount,
  refreshingAll,
  signingInAll,
  storageMeta,
  storageInstanceCount,
  onOpenSimulator,
  onRefreshAll115,
  onSignInAll,
  onAddGuestCookie,
  onTestAllStorages,
  onAddStorageInstance,
}: AccountPoolToolbarProps) {
  const [addPluginMenuOpen, setAddPluginMenuOpen] = useState(false)
  const addPluginMenuRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!addPluginMenuOpen) return
    const handleOutside = (e: MouseEvent) => {
      if (addPluginMenuRef.current && !addPluginMenuRef.current.contains(e.target as Node)) {
        setAddPluginMenuOpen(false)
      }
    }
    document.addEventListener("mousedown", handleOutside)
    return () => document.removeEventListener("mousedown", handleOutside)
  }, [addPluginMenuOpen])

  return (
    <section className="flex flex-wrap items-center justify-between gap-2.5">
      <div className="flex min-w-0 max-w-full flex-wrap items-center gap-2.5">
        {!hideTabs && (
          <div className="max-w-full overflow-x-auto no-scrollbar">
            <SegmentedControl
              value={activePoolTab}
              options={[
                { value: "115", label: `115 网盘号池 (${active115AccountCount})` },
                { value: "storages", label: `网盘插件中心 (${pluginCount})` },
                {
                  value: "files",
                  label: (
                    <span className="inline-flex items-center gap-1.5">
                      <FolderOpen className="h-3.5 w-3.5" />
                      文件管理
                    </span>
                  ),
                },
              ]}
              onChange={v => {
                onTabChange(v as StoragePoolTab)
                setAddPluginMenuOpen(false)
              }}
            />
          </div>
        )}

        <div className={hideTabs ? "flex flex-wrap items-center gap-1.5 text-[12.5px] text-muted-foreground tabular-nums" : "hidden items-center gap-1.5 pl-1 text-xs text-muted-foreground tabular-nums sm:flex"}>
          {activePoolTab === "115" ? (
            <>
              <span>主号 <strong className="font-semibold text-foreground">{mainOnlineCount}/{mainTotalCount}</strong></span>
              <span>·</span>
              <span>可播 VIP <strong className="font-semibold text-success">{playableVipGuestCount}</strong>/{guestGroupCount}</span>
              {ineligibleGuestCount > 0 && (
                <>
                  <span>·</span>
                  <span className="text-destructive">不可播 <strong className="font-semibold">{ineligibleGuestCount}</strong></span>
                </>
              )}
              <span className="hidden md:inline">·</span>
              <span className="hidden md:inline">槽位 <strong className="font-semibold text-foreground">{onlineSlotCount}/{totalSlotCount}</strong></span>
            </>
          ) : activePoolTab === "storages" ? (
            <>
              <span>在线驱动 <strong className="font-semibold text-foreground">{storageMeta.runningDrivers}/{storageMeta.totalDrivers}</strong></span>
              <span>·</span>
              <span>启用实例 <strong className="font-semibold text-foreground">{pluginCount}</strong></span>
              <span>·</span>
              <span>已测通 <strong className="font-semibold text-foreground">{storageMeta.connectedCount}</strong></span>
            </>
          ) : (
            <span>本地目录与各网盘账号文件浏览、整理与跨账号复制</span>
          )}
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-1.5">
        {embedded && <AutoSaveStatus status={autoSaveStatus} />}
        {activePoolTab === "115" ? (
          <>
            <Button
              variant="secondary"
              size="xs"
              onClick={onOpenSimulator}
              className="h-8 rounded-full px-3 text-[12px] font-medium"
            >
              <Play className="h-3 w-3 text-primary" />
              路由模拟
            </Button>
            <Button
              variant="secondary"
              size="xs"
              disabled={refreshingAll}
              onClick={onRefreshAll115}
              className="h-8 rounded-full px-3 text-[12px]"
            >
              {refreshingAll ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="h-3.5 w-3.5" />}
              刷新容量
            </Button>
            <Button
              variant="secondary"
              size="xs"
              disabled={signingInAll}
              onClick={onSignInAll}
              className="h-8 rounded-full px-3 text-[12px]"
            >
              {signingInAll ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <LogIn className="h-3.5 w-3.5" />}
              一键全签到
            </Button>
            <Button
              size="xs"
              onClick={onAddGuestCookie}
              className="h-8 rounded-full px-3 text-[12px]"
            >
              <Plus className="h-3.5 w-3.5" />
              添加小号
            </Button>
          </>
        ) : activePoolTab === "storages" ? (
          <>
            <Button
              variant="secondary"
              size="xs"
              disabled={storageMeta.testingAll || storageInstanceCount === 0}
              onClick={onTestAllStorages}
              className="h-8 rounded-full px-3 text-[12px]"
            >
              {storageMeta.testingAll ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <PlugZap className="h-3.5 w-3.5" />}
              全部测试连接
            </Button>
            <div ref={addPluginMenuRef} className="relative">
              <Button
                size="xs"
                disabled={storageMeta.availablePlugins.length === 0}
                onClick={() => setAddPluginMenuOpen(prev => !prev)}
                className="h-8 rounded-full px-3 text-[12px]"
              >
                <Plus className="h-3.5 w-3.5" />
                添加存储实例
                <ChevronDown className="h-3 w-3 opacity-80" />
              </Button>
              {addPluginMenuOpen && (
                <div className="absolute left-0 sm:left-auto sm:right-0 top-8 z-30 w-56 max-w-[calc(100vw-2rem)] rounded-xl border border-border bg-card p-1.5 shadow-xl">
                  <div className="px-2 py-1 text-[10.5px] font-semibold text-muted-foreground">选择已加载网盘驱动</div>
                  {storageMeta.availablePlugins.map(plug => (
                    <button
                      key={plug.id}
                      type="button"
                      onClick={() => {
                        onAddStorageInstance(plug.id)
                        setAddPluginMenuOpen(false)
                      }}
                      className="flex w-full items-center justify-between gap-2 rounded-lg px-2 py-1.5 text-left transition-colors hover:bg-primary/10"
                    >
                      <div className="min-w-0">
                        <div className="truncate text-xs font-semibold text-foreground">{plug.display_name || plug.id}</div>
                        <div className="text-[10px] text-muted-foreground">v{plug.version}</div>
                      </div>
                      <span className="shrink-0 text-[11px] font-semibold text-primary">＋ 添加</span>
                    </button>
                  ))}
                </div>
              )}
            </div>
          </>
        ) : null}
      </div>
    </section>
  )
}
