import { memo, useCallback, useEffect, useMemo, useState } from "react"
import {
  ArrowUpRight,
  Check,
  Clock,
  Film,
  Flame,
  Heart,
  Loader2,
  Settings2,
  Tv,
  Users,
  X,
} from "lucide-react"
import { useNavigate } from "react-router-dom"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { EmptyState } from "@/components/ui/empty-state"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { getErrorMessage } from "@/lib/config"
import { useServerEvent } from "@/lib/sse"
import { TMDB_THUMB_BASE } from "@/lib/tmdbImage"
import { useToast } from "@/lib/toast"
import { apiFetch, cn, isEmbeddedInLux } from "@/lib/utils"
import { TMDB_IMAGE_BASE } from "./constants"
import {
  type MediaRequestItem,
  mediaRequestStatusMeta,
} from "./mediaRequestsTypes"
import type { RuleSetView } from "./types"

type Props = {
  rules: RuleSetView[]
  viewMode: "poster" | "card"
  localQuery: string
  refreshSignal: number
  onOpenSubscription: (subscriptionId: number) => void
  onChanged: () => void
}

const REQUEST_STATUS_FILTERS: Array<{ id: string; label: string }> = [
  { id: "all", label: "全部" },
  { id: "pending", label: "待审核" },
  { id: "subscribed", label: "追更中" },
  { id: "fulfilled", label: "已入库" },
  { id: "rejected", label: "已拒绝" },
]

function formatRequestersBrief(item: MediaRequestItem): string {
  const first = item.first_requester_name || item.first_requester_user_id || "未知用户"
  if (item.requester_count > 1) {
    return `${first} 等 ${item.requester_count} 人`
  }
  return first
}

function formatSeasonsBrief(seasons: number[]): string {
  if (!seasons || seasons.length === 0) return ""
  if (seasons.length <= 3) return seasons.map(s => `S${s}`).join(" ")
  return `S${seasons[0]}–S${seasons[seasons.length - 1]}`
}

const MediaRequestPosterCard = memo(function MediaRequestPosterCard({
  item,
  deferred,
  onOpenDetail,
  onApprove,
  onReject,
  onOpenSubscription,
}: {
  item: MediaRequestItem
  deferred: boolean
  onOpenDetail: (item: MediaRequestItem) => void
  onApprove: (item: MediaRequestItem) => void
  onReject: (item: MediaRequestItem) => void
  onOpenSubscription: (subscriptionId: number) => void
}) {
  const meta = mediaRequestStatusMeta(item.status)
  const seasonsText = formatSeasonsBrief(item.requested_seasons)
  const subtitleParts: string[] = []
  if (item.year > 0) subtitleParts.push(String(item.year))
  subtitleParts.push(formatRequestersBrief(item))
  if (seasonsText) subtitleParts.push(seasonsText)
  const subtitle = subtitleParts.join(" · ")
  const canApprove = item.status === "pending" || item.status === "rejected"
  const canReject = item.status === "pending"

  return (
    <article
      onClick={() => onOpenDetail(item)}
      className={cn("group flex min-w-0 flex-col cursor-pointer", deferred && "hg-cv-card")}
    >
      <div className="hg-poster-frame relative aspect-[2/3] w-full overflow-hidden !rounded-[12px] sm:!rounded-[14px] bg-secondary transition-transform duration-200 group-hover:-translate-y-0.5">
        {item.poster_path ? (
          <img
            src={`${TMDB_IMAGE_BASE}${item.poster_path}`}
            alt={item.title}
            loading="lazy"
            decoding="async"
            className="h-full w-full object-cover transition-transform duration-300 group-hover:scale-[1.03]"
          />
        ) : (
          <div className="flex h-full w-full flex-col items-center justify-center gap-1.5 sm:gap-2 bg-secondary p-2.5 sm:p-4 text-center text-muted-foreground">
            {item.kind === "movie" ? (
              <Film className="h-6 w-6 sm:h-7 sm:w-7 opacity-60" />
            ) : (
              <Tv className="h-6 w-6 sm:h-7 sm:w-7 opacity-60" />
            )}
            <span className="line-clamp-3 break-words text-[11px] sm:text-xs font-semibold text-foreground/80">
              {item.title}
            </span>
          </div>
        )}

        {/* Top-Left Status Glass Pill */}
        <span
          className={cn(
            "pointer-events-none absolute left-1.5 top-1.5 sm:left-2 sm:top-2 inline-flex items-center rounded-full px-1.5 py-[2px] text-[10px] font-semibold leading-tight backdrop-blur-md shadow-sm",
            meta.pillClass,
          )}
        >
          {meta.label}
        </span>

        {/* Top-Right Heat / Requester Pill */}
        <span className="pointer-events-none absolute right-1.5 top-1.5 sm:right-2 sm:top-2 inline-flex items-center gap-0.5 rounded-full bg-black/58 px-1.5 py-[2px] text-[10px] font-semibold leading-tight text-white/95 backdrop-blur-md tabular-nums">
          {item.requester_count > 1 && <Flame className="h-2.5 w-2.5 text-amber-400" />}
          <span>{item.requester_count}人</span>
        </span>

        {/* Desktop Hover Quick Actions */}
        <div
          className="absolute inset-0 hidden sm:flex items-center justify-center bg-black/28 opacity-0 transition-opacity duration-150 group-hover:opacity-100"
          onClick={e => e.stopPropagation()}
        >
          <div className="flex items-center gap-1 rounded-full border border-white/18 bg-black/65 p-1 backdrop-blur-md shadow-lg">
            {canApprove && (
              <button
                type="button"
                title="批准追更"
                onClick={() => onApprove(item)}
                className="flex h-7 w-7 items-center justify-center rounded-full text-emerald-300 transition-colors hover:bg-emerald-500 hover:text-white cursor-pointer"
              >
                <Check className="h-3.5 w-3.5" />
              </button>
            )}
            {canReject && (
              <button
                type="button"
                title="拒绝求片"
                onClick={() => onReject(item)}
                className="flex h-7 w-7 items-center justify-center rounded-full text-rose-300 transition-colors hover:bg-rose-500 hover:text-white cursor-pointer"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            )}
            {item.subscription_id && (
              <button
                type="button"
                title="查看关联订阅"
                onClick={() => onOpenSubscription(item.subscription_id!)}
                className="flex h-7 w-7 items-center justify-center rounded-full text-white transition-colors hover:bg-white/20 cursor-pointer"
              >
                <ArrowUpRight className="h-3.5 w-3.5" />
              </button>
            )}
            {!canApprove && !canReject && !item.subscription_id && (
              <button
                type="button"
                title="查看详情"
                onClick={() => onOpenDetail(item)}
                className="flex h-7 w-7 items-center justify-center rounded-full text-white transition-colors hover:bg-white/20 cursor-pointer"
              >
                <Heart className="h-3.5 w-3.5" />
              </button>
            )}
          </div>
        </div>
      </div>

      {/* Clean 2-Line Caption Underneath Poster */}
      <div className="mt-2 min-w-0 space-y-0.5 px-0.5">
        <h3
          className="line-clamp-1 break-words text-[12.5px] sm:text-[13.5px] font-semibold leading-snug tracking-[-0.012em] text-foreground"
          title={item.title}
        >
          {item.title}
        </h3>
        <p className="truncate text-[11px] sm:text-[11.5px] leading-tight text-muted-foreground tabular-nums">
          {subtitle}
        </p>
      </div>
    </article>
  )
})

const MediaRequestRowCard = memo(function MediaRequestRowCard({
  item,
  deferred,
  onOpenDetail,
  onApprove,
  onReject,
  onOpenSubscription,
}: {
  item: MediaRequestItem
  deferred: boolean
  onOpenDetail: (item: MediaRequestItem) => void
  onApprove: (item: MediaRequestItem) => void
  onReject: (item: MediaRequestItem) => void
  onOpenSubscription: (subscriptionId: number) => void
}) {
  const meta = mediaRequestStatusMeta(item.status)
  const seasonsText = formatSeasonsBrief(item.requested_seasons)
  const canApprove = item.status === "pending" || item.status === "rejected"
  const canReject = item.status === "pending"

  return (
    <article
      onClick={() => onOpenDetail(item)}
      className={cn(
        "group relative flex gap-3.5 py-3.5 md:border-b md:border-border transition-colors duration-150 cursor-pointer hover:bg-[var(--color-surface-hover)] md:px-2 md:rounded-[10px]",
        deferred && "hg-cv-card",
      )}
    >
      <div className="hg-poster-frame relative aspect-[2/3] w-[62px] sm:w-[70px] shrink-0 self-start overflow-hidden rounded-[8px] bg-secondary">
        {item.poster_path ? (
          <img
            src={`${TMDB_THUMB_BASE}${item.poster_path}`}
            alt={item.title}
            loading="lazy"
            decoding="async"
            className="h-full w-full object-cover transition-transform duration-300 group-hover:scale-[1.03]"
          />
        ) : (
          <div className="flex h-full w-full items-center justify-center text-muted-foreground">
            {item.kind === "movie" ? (
              <Film className="h-5 w-5 opacity-60" />
            ) : (
              <Tv className="h-5 w-5 opacity-60" />
            )}
          </div>
        )}
      </div>

      <div className="flex min-w-0 flex-1 flex-col justify-between gap-2">
        <div>
          <div className="flex items-center justify-between gap-2 text-[11px] text-muted-foreground">
            <div className="flex min-w-0 items-center gap-1.5">
              <Badge variant={meta.badgeVariant} className="text-[10px]">
                {meta.label}
              </Badge>
              <span>{item.kind === "tv" ? "剧集" : "电影"}</span>
              {seasonsText && <span>· {seasonsText}</span>}
              {item.already_in_library && item.status !== "fulfilled" && (
                <Badge variant="warning" className="text-[10px]">
                  库内已有同 TMDB
                </Badge>
              )}
            </div>
            {item.year > 0 && <span className="shrink-0 tabular-nums">{item.year}</span>}
          </div>

          <h3 className="mt-1 line-clamp-1 text-[14px] font-semibold text-foreground">{item.title}</h3>

          <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-[11.5px] text-muted-foreground">
            <span className="inline-flex items-center gap-1">
              <Flame className="h-3 w-3 text-amber-500" />
              {formatRequestersBrief(item)}
            </span>
            <span className="inline-flex items-center gap-1 font-mono text-[11px]">
              <Clock className="h-3 w-3" />
              {item.updated_at?.slice(0, 16).replace("T", " ")}
            </span>
          </div>
          {item.review_note && (
            <p className="mt-1 line-clamp-1 text-[11.5px] text-muted-foreground">
              备注：{item.review_note}
            </p>
          )}
        </div>

        <div
          className="flex items-center justify-between gap-2"
          onClick={e => e.stopPropagation()}
        >
          <span className="font-mono text-[11px] text-muted-foreground">
            TMDB #{item.tmdb_id}
            {item.subscription_id ? ` · 订阅 #${item.subscription_id}` : ""}
          </span>
          <div className="flex items-center gap-1.5">
            {canApprove && (
              <Button size="xs" onClick={() => onApprove(item)}>
                <Check className="h-3 w-3" />
                批准
              </Button>
            )}
            {canReject && (
              <Button size="xs" variant="outline" onClick={() => onReject(item)}>
                <X className="h-3 w-3" />
                拒绝
              </Button>
            )}
            {item.subscription_id && (
              <Button
                size="xs"
                variant="outline"
                onClick={() => onOpenSubscription(item.subscription_id!)}
              >
                <ArrowUpRight className="h-3 w-3" />
                查看订阅
              </Button>
            )}
          </div>
        </div>
      </div>
    </article>
  )
})

export default function MediaRequestsPosterGrid({
  rules,
  viewMode,
  localQuery,
  refreshSignal,
  onOpenSubscription,
  onChanged,
}: Props) {
  const { toast } = useToast()
  const navigate = useNavigate()
  const embedded = isEmbeddedInLux()

  const [requestStatus, setRequestStatus] = useState("all")
  const [sortBy, setSortBy] = useState("recent")
  const [items, setItems] = useState<MediaRequestItem[]>([])
  const [total, setTotal] = useState(0)
  const [loading, setLoading] = useState(true)

  // Detail modal
  const [detailItem, setDetailItem] = useState<MediaRequestItem | null>(null)

  // Approve dialog
  const [approveTarget, setApproveTarget] = useState<MediaRequestItem | null>(null)
  const [approveRuleSetId, setApproveRuleSetId] = useState("__auto__")
  const [approveSeasonsText, setApproveSeasonsText] = useState("")
  const [approveNote, setApproveNote] = useState("")
  const [approving, setApproving] = useState(false)

  // Reject dialog
  const [rejectTarget, setRejectTarget] = useState<MediaRequestItem | null>(null)
  const [rejectNote, setRejectNote] = useState("")
  const [rejecting, setRejecting] = useState(false)

  const loadRequests = useCallback(async (silent = false) => {
    if (!silent) setLoading(true)
    try {
      const qs = new URLSearchParams({
        status: requestStatus,
        sort: sortBy,
        offset: "0",
        limit: "100",
      })
      const res = await apiFetch(`/api/media-requests?${qs.toString()}`)
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "加载求片列表失败")
      setItems(Array.isArray(data.items) ? data.items : [])
      setTotal(typeof data.total === "number" ? data.total : 0)
    } catch (err: unknown) {
      if (!silent) toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      if (!silent) setLoading(false)
    }
  }, [requestStatus, sortBy, toast])

  useEffect(() => {
    void loadRequests(false)
  }, [loadRequests, refreshSignal])

  useServerEvent(
    ["media_requests"],
    () => {
      void loadRequests(true)
    },
    true,
  )

  const filteredItems = useMemo(() => {
    const q = localQuery.trim().toLowerCase()
    if (!q) return items
    return items.filter(item => {
      if (item.title.toLowerCase().includes(q)) return true
      if (item.original_title?.toLowerCase().includes(q)) return true
      if (String(item.tmdb_id).includes(q)) return true
      if (item.first_requester_name?.toLowerCase().includes(q)) return true
      return item.votes.some(v => v.lux_username?.toLowerCase().includes(q))
    })
  }, [items, localQuery])

  const openApproveDialog = useCallback((item: MediaRequestItem) => {
    setDetailItem(null)
    setApproveTarget(item)
    setApproveRuleSetId("__auto__")
    setApproveSeasonsText(item.requested_seasons.join(", "))
    setApproveNote("")
  }, [])

  const openRejectDialog = useCallback((item: MediaRequestItem) => {
    setDetailItem(null)
    setRejectTarget(item)
    setRejectNote("")
  }, [])

  const handleConfirmApprove = async () => {
    if (!approveTarget) return
    setApproving(true)
    try {
      let seasons: number[] | undefined
      if (approveTarget.kind === "tv" && approveSeasonsText.trim()) {
        const parsed = approveSeasonsText
          .split(/[,，\s]+/)
          .map(s => Number.parseInt(s.trim(), 10))
          .filter(n => Number.isFinite(n) && n >= 0)
        if (parsed.length > 0) seasons = parsed
      }
      const ruleSetId =
        approveRuleSetId !== "__auto__" ? Number.parseInt(approveRuleSetId, 10) : undefined
      const res = await apiFetch(`/api/media-requests/${approveTarget.id}/approve`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          seasons,
          rule_set_id: Number.isFinite(ruleSetId) ? ruleSetId : undefined,
          review_note: approveNote.trim(),
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "批准求片失败")
      toast({
        variant: "success",
        text: `已批准《${approveTarget.title}》并加入追更${data.subscription_id ? ` #${data.subscription_id}` : ""}`,
      })
      setApproveTarget(null)
      void loadRequests(true)
      onChanged()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setApproving(false)
    }
  }

  const handleConfirmReject = async () => {
    if (!rejectTarget) return
    setRejecting(true)
    try {
      const res = await apiFetch(`/api/media-requests/${rejectTarget.id}/reject`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ review_note: rejectNote.trim() }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "拒绝求片失败")
      const refundedCount = typeof data.refunded_charges === "number" ? data.refunded_charges : 0
      toast({
        variant: "success",
        text:
          refundedCount > 0
            ? `已拒绝《${rejectTarget.title}》，已通知计费插件退还 ${refundedCount} 笔预扣`
            : `已拒绝《${rejectTarget.title}》`,
      })
      setRejectTarget(null)
      setRejectNote("")
      void loadRequests(true)
      onChanged()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setRejecting(false)
    }
  }

  return (
    <div className="space-y-4">
      {/* Compact Request Sub-Filter & Sort Bar */}
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5">
          {REQUEST_STATUS_FILTERS.map(tab => (
            <button
              key={tab.id}
              type="button"
              onClick={() => setRequestStatus(tab.id)}
              className={cn(
                "rounded-full px-2.5 py-1 text-[12px] font-medium transition-colors cursor-pointer",
                requestStatus === tab.id
                  ? "bg-primary/14 text-primary font-semibold"
                  : "bg-secondary/60 text-muted-foreground hover:bg-secondary hover:text-foreground",
              )}
            >
              {tab.label}
            </button>
          ))}
          <span className="ml-1 text-[11.5px] text-muted-foreground tabular-nums">
            共 {filteredItems.length}
            {localQuery.trim() ? ` / ${total}` : ""} 条
          </span>
        </div>

        <div className="flex items-center gap-2">
          <Select value={sortBy} onValueChange={setSortBy}>
            <SelectTrigger className="h-8 w-[124px] rounded-full text-xs">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="recent">按最新动态</SelectItem>
              <SelectItem value="votes">按求片热度</SelectItem>
              <SelectItem value="oldest">按最早提交</SelectItem>
            </SelectContent>
          </Select>
          {embedded && (
            <Button
              type="button"
              variant="ghost"
              size="xs"
              className="h-8 rounded-full text-xs text-muted-foreground"
              onClick={() => navigate("/admin/sources?tab=virtual")}
            >
              <Settings2 className="h-3.5 w-3.5" />
              虚拟目录设置
            </Button>
          )}
        </div>
      </div>

      {/* Poster Wall / Card List */}
      {loading && items.length === 0 ? (
        <div className="flex items-center justify-center py-16 text-sm text-muted-foreground">
          <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          正在加载求片海报墙...
        </div>
      ) : filteredItems.length === 0 ? (
        <EmptyState
          icon={<Heart className="h-6 w-6" />}
          title={localQuery.trim() ? "没有匹配的求片记录" : "暂无求片记录"}
          description={
            localQuery.trim()
              ? "尝试更换关键词或切换到「全部」状态查看。"
              : "开启虚拟目录后，用户在第三方播放器搜索未入库影视并点击收藏 ❤️，就会以海报形式出现在这里。"
          }
        >
          {embedded && !localQuery.trim() && (
            <Button
              size="sm"
              variant="outline"
              className="rounded-full"
              onClick={() => navigate("/admin/sources?tab=virtual")}
            >
              <Settings2 className="h-3.5 w-3.5" />
              前往配置虚拟目录
            </Button>
          )}
        </EmptyState>
      ) : viewMode === "poster" ? (
        <div className="grid grid-cols-3 gap-x-3 gap-y-4 sm:grid-cols-4 sm:gap-x-4 sm:gap-y-6 md:grid-cols-5 lg:grid-cols-6 xl:grid-cols-7 2xl:grid-cols-8">
          {filteredItems.map((item, index) => (
            <MediaRequestPosterCard
              key={item.id}
              item={item}
              deferred={index >= 16}
              onOpenDetail={setDetailItem}
              onApprove={openApproveDialog}
              onReject={openRejectDialog}
              onOpenSubscription={onOpenSubscription}
            />
          ))}
        </div>
      ) : (
        <div className="grid gap-x-6 divide-y divide-border md:grid-cols-2 md:divide-y-0 md:gap-y-4">
          {filteredItems.map((item, index) => (
            <MediaRequestRowCard
              key={item.id}
              item={item}
              deferred={index >= 16}
              onOpenDetail={setDetailItem}
              onApprove={openApproveDialog}
              onReject={openRejectDialog}
              onOpenSubscription={onOpenSubscription}
            />
          ))}
        </div>
      )}

      {/* Request Detail Dialog */}
      <Dialog open={Boolean(detailItem)} onOpenChange={open => !open && setDetailItem(null)}>
        <DialogContent className="max-w-lg">
          {detailItem && (() => {
            const meta = mediaRequestStatusMeta(detailItem.status)
            const canApprove = detailItem.status === "pending" || detailItem.status === "rejected"
            const canReject = detailItem.status === "pending"
            return (
              <>
                <DialogHeader>
                  <DialogTitle className="flex flex-wrap items-center gap-2">
                    <span>{detailItem.title}</span>
                    {detailItem.year > 0 && (
                      <span className="text-sm font-normal text-muted-foreground">({detailItem.year})</span>
                    )}
                    <Badge variant={meta.badgeVariant}>{meta.label}</Badge>
                  </DialogTitle>
                  <DialogDescription>
                    {detailItem.kind === "tv" ? "剧集" : "电影"} · TMDB #{detailItem.tmdb_id}
                    {detailItem.requested_seasons.length > 0
                      ? ` · 请求季：${detailItem.requested_seasons.map(s => `S${s}`).join(", ")}`
                      : ""}
                    {detailItem.subscription_id ? ` · 关联订阅 #${detailItem.subscription_id}` : ""}
                  </DialogDescription>
                </DialogHeader>

                <div className="flex gap-4 py-2">
                  <div className="hg-poster-frame relative aspect-[2/3] w-24 shrink-0 overflow-hidden rounded-xl bg-secondary">
                    {detailItem.poster_path ? (
                      <img
                        src={`${TMDB_IMAGE_BASE}${detailItem.poster_path}`}
                        alt={detailItem.title}
                        className="h-full w-full object-cover"
                      />
                    ) : (
                      <div className="flex h-full w-full items-center justify-center text-muted-foreground">
                        {detailItem.kind === "movie" ? <Film className="h-6 w-6" /> : <Tv className="h-6 w-6" />}
                      </div>
                    )}
                  </div>

                  <div className="min-w-0 flex-1 space-y-2.5 text-xs">
                    {detailItem.already_in_library && detailItem.status !== "fulfilled" && (
                      <div className="rounded-lg border border-amber-500/30 bg-amber-500/10 px-2.5 py-1.5 text-amber-700 dark:text-amber-300">
                        媒体库内已存在相同 TMDB ID 的资源，请确认是否需要补季或洗版。
                      </div>
                    )}

                    <div className="space-y-1">
                      <div className="flex items-center gap-1.5 font-medium text-foreground">
                        <Users className="h-3.5 w-3.5 text-primary" />
                        <span>求片人（共 {detailItem.requester_count} 人）</span>
                      </div>
                      {detailItem.votes.length > 0 ? (
                        <div className="max-h-36 space-y-1 overflow-y-auto rounded-lg border border-border/70 bg-muted/30 p-2">
                          {detailItem.votes.map(v => (
                            <div
                              key={v.id}
                              className="flex items-center justify-between gap-2 text-[11.5px]"
                            >
                              <span className="truncate font-medium text-foreground">
                                {v.lux_username || v.lux_user_id}
                                {v.client_name ? (
                                  <span className="ml-1 font-normal text-muted-foreground">
                                    ({v.client_name})
                                  </span>
                                ) : null}
                              </span>
                              <span className="shrink-0 font-mono text-[10.5px] text-muted-foreground">
                                {v.charge_status === "reserved"
                                  ? "已预扣 · "
                                  : v.charge_status === "committed"
                                    ? "已结算 · "
                                    : v.charge_status === "refunded"
                                      ? "已退还 · "
                                      : ""}
                                {v.created_at?.slice(0, 16).replace("T", " ")}
                              </span>
                            </div>
                          ))}
                        </div>
                      ) : (
                        <div className="text-muted-foreground">
                          {detailItem.first_requester_name || detailItem.first_requester_user_id}
                        </div>
                      )}
                    </div>

                    {(detailItem.review_note || detailItem.reviewed_by) && (
                      <div className="rounded-lg border border-border/70 bg-muted/30 px-2.5 py-1.5 text-muted-foreground">
                        <div>审核备注：{detailItem.review_note || "—"}</div>
                        {detailItem.reviewed_by && (
                          <div className="mt-0.5 text-[10.5px]">
                            审核人：{detailItem.reviewed_by}
                            {detailItem.reviewed_at
                              ? ` · ${detailItem.reviewed_at.slice(0, 16).replace("T", " ")}`
                              : ""}
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                </div>

                <DialogFooter className="flex-wrap gap-2">
                  {detailItem.subscription_id && (
                    <Button
                      type="button"
                      variant="outline"
                      onClick={() => {
                        const subId = detailItem.subscription_id!
                        setDetailItem(null)
                        onOpenSubscription(subId)
                      }}
                    >
                      <ArrowUpRight className="h-3.5 w-3.5" />
                      查看关联订阅
                    </Button>
                  )}
                  {canReject && (
                    <Button
                      type="button"
                      variant="outline"
                      onClick={() => openRejectDialog(detailItem)}
                    >
                      <X className="h-3.5 w-3.5" />
                      拒绝求片
                    </Button>
                  )}
                  {canApprove && (
                    <Button type="button" onClick={() => openApproveDialog(detailItem)}>
                      <Check className="h-3.5 w-3.5" />
                      批准追更
                    </Button>
                  )}
                </DialogFooter>
              </>
            )
          })()}
        </DialogContent>
      </Dialog>

      {/* Approve Dialog */}
      <Dialog open={Boolean(approveTarget)} onOpenChange={open => !open && setApproveTarget(null)}>
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>批准求片并加入追更</DialogTitle>
            <DialogDescription>
              批准《{approveTarget?.title}》后将自动创建或合并追更订阅，并触发一次异步搜片。
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-3 py-2">
            {approveTarget?.kind === "tv" && (
              <div className="space-y-1.5">
                <Label className="text-xs">订阅季号（留空则按请求默认，逗号分隔如 1, 2）</Label>
                <Input
                  value={approveSeasonsText}
                  onChange={e => setApproveSeasonsText(e.target.value)}
                  placeholder="例如：1, 2"
                />
              </div>
            )}
            <div className="space-y-1.5">
              <Label className="text-xs">追更规则集</Label>
              <Select value={approveRuleSetId} onValueChange={setApproveRuleSetId}>
                <SelectTrigger>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="__auto__">使用全局默认规则</SelectItem>
                  {rules.map(r => (
                    <SelectItem key={r.id} value={String(r.id)}>
                      {r.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            <div className="space-y-1.5">
              <Label className="text-xs">审核备注（可选，会展示在简介状态栏）</Label>
              <Input
                value={approveNote}
                onChange={e => setApproveNote(e.target.value)}
                placeholder="例如：已安排 4K 资源追更"
              />
            </div>
          </div>
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => setApproveTarget(null)}
              disabled={approving}
            >
              取消
            </Button>
            <Button type="button" onClick={() => void handleConfirmApprove()} disabled={approving}>
              {approving && <Loader2 className="h-4 w-4 animate-spin" />}
              确认批准
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* Reject Dialog */}
      <Dialog open={Boolean(rejectTarget)} onOpenChange={open => !open && setRejectTarget(null)}>
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>拒绝求片申请</DialogTitle>
            <DialogDescription>
              拒绝《{rejectTarget?.title}》后，若关联计费插件预扣了配额，系统会自动发起退还。
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-1.5 py-2">
            <Label className="text-xs">拒绝原因（可选）</Label>
            <Input
              value={rejectNote}
              onChange={e => setRejectNote(e.target.value)}
              placeholder="例如：暂无清晰片源 / 暂不收录该类型"
            />
          </div>
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => setRejectTarget(null)}
              disabled={rejecting}
            >
              取消
            </Button>
            <Button
              type="button"
              variant="destructive"
              onClick={() => void handleConfirmReject()}
              disabled={rejecting}
            >
              {rejecting && <Loader2 className="h-4 w-4 animate-spin" />}
              确认拒绝
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  )
}
