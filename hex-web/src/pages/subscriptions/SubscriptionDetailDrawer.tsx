import { useEffect, useMemo, useState } from "react"
import { Pause, Play, Trash2, Zap } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { SegmentedControl } from "@/components/ui/segmented-control"
import SlidePanel from "@/components/SlidePanel"
import { formatStorageCompactLabel, getWantedPartSummary } from "./constants"
import { SubscriptionStatusBadge } from "./SharedControls"
import { SubscriptionEpisodesTab } from "./SubscriptionEpisodesTab"
import { SubscriptionTimelineTab } from "./SubscriptionTimelineTab"
import { SubscriptionPolicyTab } from "./SubscriptionPolicyTab"
import type {
  PrepareSourceOption,
  RuleSetView,
  SmartMemoryView,
  StorageOption,
  SubscriptionActivity,
  SubscriptionAttempt,
  SubscriptionDetail,
} from "./types"

type DrawerTab = "episodes" | "timeline" | "policy"

type Props = {
  open: boolean
  onClose: () => void
  loading: boolean
  detail: SubscriptionDetail | null
  activities: SubscriptionActivity[]
  attempts: SubscriptionAttempt[]
  rules: RuleSetView[]
  storages: StorageOption[]
  defaultStorageId?: string
  availableSources?: PrepareSourceOption[]
  globalSourceOrder?: string[]
  memory: SmartMemoryView | null
  searchingSub: boolean
  grabbingWantedId: number
  reselectingWantedId: number
  restoringDeletionId: number
  savingPolicy: boolean
  onSearchNow: (subId: number) => Promise<void>
  onTogglePause: (sub: SubscriptionDetail) => Promise<void>
  onRequestDelete: (sub: SubscriptionDetail) => void
  onEpisodeFloor: (subId: number, seasonNumber: number, floor: number, dismiss: boolean) => Promise<void>
  onGrabWanted: (subId: number, wantedId: number) => Promise<void>
  onReselectWanted: (subId: number, wantedId: number) => Promise<void>
  onRestoreDeletion: (deletionId: number) => Promise<void>
  onSavePolicy: (subId: number, payload: Record<string, unknown>) => Promise<void>
}

export default function SubscriptionDetailDrawer({
  open,
  onClose,
  loading,
  detail,
  activities,
  attempts,
  rules,
  storages,
  defaultStorageId,
  availableSources = [],
  globalSourceOrder = [],
  memory,
  searchingSub,
  grabbingWantedId,
  reselectingWantedId,
  restoringDeletionId,
  savingPolicy,
  onSearchNow,
  onTogglePause,
  onRequestDelete,
  onEpisodeFloor,
  onGrabWanted,
  onReselectWanted,
  onRestoreDeletion,
  onSavePolicy,
}: Props) {
  const [tab, setTab] = useState<DrawerTab>("episodes")
  const [selectedWantedId, setSelectedWantedId] = useState<number>(0)

  // Keep existing selected wanted if still present; otherwise pick first actionable item
  useEffect(() => {
    if (!detail) return
    const stillExists = detail.wanted_items.some(w => w.id === selectedWantedId)
    if (!stillExists) {
      const firstActionable =
        detail.wanted_items.find(
          w =>
            w.in_scope &&
            (w.status === "failed" ||
              w.status === "waiting" ||
              w.status === "awaiting_subtitles" ||
              w.status === "downloading" ||
              w.status === "wanted")
        ) || detail.wanted_items[0]
      setSelectedWantedId(firstActionable ? firstActionable.id : 0)
    }
  }, [detail, selectedWantedId])

  useEffect(() => {
    if (!open) {
      setTab("episodes")
      setSelectedWantedId(0)
    }
  }, [open])

  const activePartFollowupCount = useMemo(() => {
    if (!detail) return 0
    return detail.wanted_items.filter(w => {
      if (!w.in_scope) return false
      const ps = getWantedPartSummary(w.selection_state)
      return ps.isFollowupPending || ps.isWindowActive
    }).length
  }, [detail])

  const timelineTotalCount = attempts.length + activities.length

  return (
    <SlidePanel
      open={open}
      onClose={onClose}
      width="680px"
      title={detail ? `${detail.title} (${detail.year || "-"})` : "订阅详情"}
      description={
        detail
          ? `TMDB #${detail.tmdb_id} · ${detail.selection_mode === "smart" ? "智能模式" : detail.rule_set_name || "规则组"} · ${formatStorageCompactLabel(storages, detail.target_storage_id, defaultStorageId)}`
          : undefined
      }
    >
      {loading || !detail ? (
        <div className="py-12 text-center text-xs text-muted-foreground">加载中...</div>
      ) : (
        <div className="space-y-4 text-xs">
          {/* Header Action Bar + Drawer View Segmented Tabs */}
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border/70 pb-3">
            <div className="flex flex-wrap items-center gap-1.5">
              <SubscriptionStatusBadge status={detail.status} />
              {searchingSub && (
                <Badge variant="blue" className="gap-1">
                  <Zap className="h-3 w-3 animate-pulse" />
                  后台搜源中
                </Badge>
              )}
              {detail.follow_future && <Badge variant="teal">追新开启</Badge>}
              {detail.upgrade_enabled && <Badge variant="outline">无痛洗版</Badge>}
              {activePartFollowupCount > 0 && (
                <Badge variant="blue">多 Part 追更 ({activePartFollowupCount} 集)</Badge>
              )}
            </div>
            <div className="flex flex-wrap items-center gap-1.5">
              <Button size="xs" onClick={() => void onSearchNow(detail.id)} disabled={searchingSub}>
                <Zap className="h-3.5 w-3.5" />
                {searchingSub ? "搜源中..." : "立即搜源"}
              </Button>
              <Button size="xs" variant="outline" onClick={() => void onTogglePause(detail)}>
                {detail.status === "paused" ? <Play className="h-3 w-3" /> : <Pause className="h-3 w-3" />}
                {detail.status === "paused" ? "恢复" : "暂停"}
              </Button>
              <Button size="xs" variant="destructive" onClick={() => onRequestDelete(detail)}>
                <Trash2 className="h-3 w-3" />
                删除
              </Button>
            </div>
          </div>

          <SegmentedControl<DrawerTab>
            value={tab}
            onChange={setTab}
            options={[
              {
                value: "episodes",
                label: (
                  <>
                    <span className="sm:hidden">分集排障</span>
                    <span className="hidden sm:inline">分集与单集排障</span>
                  </>
                ),
              },
              {
                value: "timeline",
                label: (
                  <span className="inline-flex items-center gap-1">
                    <span className="sm:hidden">流水分享</span>
                    <span className="hidden sm:inline">投放流水 &amp; 分享</span>
                    {timelineTotalCount > 0 && (
                      <span className="rounded-full bg-primary/12 px-1.5 text-[10px] font-semibold text-primary tabular-nums">
                        {timelineTotalCount}
                      </span>
                    )}
                  </span>
                ),
              },
              {
                value: "policy",
                label: (
                  <>
                    <span className="sm:hidden">策略配置</span>
                    <span className="hidden sm:inline">策略与订阅源</span>
                  </>
                ),
              },
            ]}
            className="w-full justify-start overflow-x-auto"
          />

          {tab === "episodes" && (
            <SubscriptionEpisodesTab
              detail={detail}
              selectedWantedId={selectedWantedId}
              onSelectWantedId={setSelectedWantedId}
              grabbingWantedId={grabbingWantedId}
              reselectingWantedId={reselectingWantedId}
              restoringDeletionId={restoringDeletionId}
              onEpisodeFloor={onEpisodeFloor}
              onGrabWanted={onGrabWanted}
              onReselectWanted={onReselectWanted}
              onRestoreDeletion={onRestoreDeletion}
            />
          )}

          {tab === "timeline" && (
            <SubscriptionTimelineTab
              attempts={attempts}
              activities={activities}
              wantedItems={detail.wanted_items}
            />
          )}

          <div className={tab === "policy" ? undefined : "hidden"}>
            <SubscriptionPolicyTab
              detail={detail}
              rules={rules}
              storages={storages}
              defaultStorageId={defaultStorageId}
              availableSources={availableSources}
              globalSourceOrder={globalSourceOrder}
              memory={memory}
              savingPolicy={savingPolicy}
              onSavePolicy={onSavePolicy}
            />
          </div>
        </div>
      )}
    </SlidePanel>
  )
}
