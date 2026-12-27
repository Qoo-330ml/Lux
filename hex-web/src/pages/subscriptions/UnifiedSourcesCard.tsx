import { type DragEvent, useMemo, useState } from "react"
import {
  Activity,
  AppWindow,
  ArrowRight,
  CalendarCheck,
  Check,
  ChevronDown,
  ChevronUp,
  Copy,
  Database,
  FileText,
  GripVertical,
  Info,
  Layers,
  Plus,
  RefreshCw,
  Search,
  Settings2,
} from "lucide-react"
import { cn } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Badge } from "@/components/ui/badge"
import { Switch } from "@/components/ui/switch"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import type { HexPoolConfig, HexPoolStatus, HexPoolTab } from "@/pages/hexpool/hexPoolTypes"
import SourceIcon from "./SourceIcon"
import {
  animeSiteLabel,
  getExtraBool,
  getExtraString,
  maskRSSURL,
  sourceTypeMeta,
  type SourceSandboxTarget,
} from "./sourcePluginUtils"
import type {
  PluginDescriptor,
  PluginInstance,
  PTKeepaliveSiteStatus,
  PTSiteCatalogItem,
  SourceFeedDemand,
} from "./types"

export type UnifiedSourceItem =
  | { kind: "plugin"; id: string; instance: PluginInstance }
  | { kind: "hexpool"; id: "hexpool"; status: HexPoolStatus | null; config: HexPoolConfig | null }

type FilterKind = "all" | "cloud_collab" | "bt_pt"

type Props = {
  items: UnifiedSourceItem[]
  catalogById: Map<string, PTSiteCatalogItem>
  pluginById: Map<string, PluginDescriptor>
  feedDemandById: Map<string, SourceFeedDemand>
  keepaliveById: Map<string, PTKeepaliveSiteStatus>
  loading: boolean
  reordering: boolean
  togglingId: string
  diagTarget: string
  checkinTarget: string
  copiedRSSKey: string
  discoveringInstanceId: string
  pluginSupportsHistory: (pluginType: string) => boolean
  pluginSupportsCheckin: (pluginType: string) => boolean
  onRefresh: () => void
  onOpenAddPicker: () => void
  onOpenPTKeepalive: () => void
  onReorder: (nextIds: string[]) => void
  onEditPlugin: (inst: PluginInstance) => void
  onTogglePluginEnabled: (inst: PluginInstance, enabled: boolean) => void
  onToggleHexPoolEnabled: (enabled: boolean) => void
  onOpenHexPool: (tab?: HexPoolTab) => void
  onCopyRSSLink: (key: string, url: string) => void
  onDiscoverRSS: (inst: PluginInstance) => void
  onDiagnose: (inst: PluginInstance) => void
  onCheckin: (inst: PluginInstance) => void
  onOpenHistory: (inst: PluginInstance) => void
  onOpenSandbox: (target: SourceSandboxTarget) => void
}

function getUnifiedItemName(item: UnifiedSourceItem): string {
  if (item.kind === "hexpool") return "HexPool 协作池"
  return item.instance.name || item.instance.id
}

function isUnifiedItemEnabled(item: UnifiedSourceItem): boolean {
  if (item.kind === "hexpool") {
    return Boolean(item.status?.enabled ?? item.config?.enabled)
  }
  return Boolean(item.instance.enabled)
}

function matchesFilter(item: UnifiedSourceItem, filter: FilterKind): boolean {
  if (filter === "all") return true
  if (item.kind === "hexpool") return filter === "cloud_collab"
  const isBtPt = item.instance.type === "pt" || item.instance.type === "anime"
  return filter === "bt_pt" ? isBtPt : !isBtPt
}

function matchesSearch(
  item: UnifiedSourceItem,
  query: string,
  catalogById: Map<string, PTSiteCatalogItem>,
): boolean {
  if (!query) return true
  if (item.kind === "hexpool") {
    return [
      "hexpool",
      "协作",
      "秒传",
      "互助",
      item.config?.pool_url || "",
      item.config?.node_name || "",
    ]
      .join(" ")
      .toLowerCase()
      .includes(query)
  }
  const inst = item.instance
  const siteId = getExtraString(inst, "site_id").toLowerCase()
  const cat = catalogById.get(siteId)
  return [
    inst.name,
    inst.id,
    inst.type,
    inst.base_url || "",
    siteId,
    cat?.name || "",
    cat?.base_url || "",
    getExtraString(inst, "site"),
    getExtraString(inst, "subgroups"),
  ]
    .join(" ")
    .toLowerCase()
    .includes(query)
}

export default function UnifiedSourcesCard({
  items,
  catalogById,
  pluginById,
  feedDemandById,
  keepaliveById,
  loading,
  reordering,
  togglingId,
  diagTarget,
  checkinTarget,
  copiedRSSKey,
  discoveringInstanceId,
  pluginSupportsHistory,
  pluginSupportsCheckin,
  onRefresh,
  onOpenAddPicker,
  onOpenPTKeepalive,
  onReorder,
  onEditPlugin,
  onTogglePluginEnabled,
  onToggleHexPoolEnabled,
  onOpenHexPool,
  onCopyRSSLink,
  onDiscoverRSS,
  onDiagnose,
  onCheckin,
  onOpenHistory,
  onOpenSandbox,
}: Props) {
  const [filter, setFilter] = useState<FilterKind>("all")
  const [search, setSearch] = useState("")
  const [draggingId, setDraggingId] = useState<string | null>(null)
  const [dragOver, setDragOver] = useState<{ id: string; position: "before" | "after" } | null>(null)

  const isFiltered = filter !== "all" || search.trim() !== ""
  const canReorder = !isFiltered && !reordering && items.length > 1

  const filteredItems = useMemo(() => {
    const q = search.trim().toLowerCase()
    return items.filter(item => matchesFilter(item, filter) && matchesSearch(item, q, catalogById))
  }, [items, filter, search, catalogById])

  // Global active rank (#1, #2, ...) computed over ALL items (independent of filter).
  const activeRankMap = useMemo(() => {
    const map = new Map<string, number>()
    let rank = 0
    for (const item of items) {
      if (isUnifiedItemEnabled(item)) {
        rank += 1
        map.set(item.id, rank)
      }
    }
    return map
  }, [items])

  const enabledPreviewItems = useMemo(
    () =>
      items
        .filter(isUnifiedItemEnabled)
        .map((item, idx) => ({
          id: item.id,
          rank: idx + 1,
          name: getUnifiedItemName(item),
          isHexPool: item.kind === "hexpool",
        })),
    [items],
  )

  const hexpoolPreviewRank = useMemo(() => {
    const found = enabledPreviewItems.find(x => x.isHexPool)
    return found ? found.rank : null
  }, [enabledPreviewItems])

  const moveItemByDelta = (id: string, delta: -1 | 1) => {
    if (!canReorder) return
    const idx = items.findIndex(item => item.id === id)
    if (idx < 0) return
    const nextIdx = idx + delta
    if (nextIdx < 0 || nextIdx >= items.length) return
    const nextIds = items.map(item => item.id)
    const [moved] = nextIds.splice(idx, 1)
    nextIds.splice(nextIdx, 0, moved)
    onReorder(nextIds)
  }

  const handleDragStart = (e: DragEvent<HTMLDivElement>, id: string) => {
    if (!canReorder) {
      e.preventDefault()
      return
    }
    setDraggingId(id)
    e.dataTransfer.effectAllowed = "move"
    e.dataTransfer.setData("text/plain", id)
  }

  const handleDragOver = (e: DragEvent<HTMLDivElement>, targetId: string) => {
    if (!canReorder || !draggingId || draggingId === targetId) return
    e.preventDefault()
    e.dataTransfer.dropEffect = "move"
    const rect = e.currentTarget.getBoundingClientRect()
    const position: "before" | "after" = e.clientY < rect.top + rect.height / 2 ? "before" : "after"
    setDragOver(prev => (prev?.id === targetId && prev.position === position ? prev : { id: targetId, position }))
  }

  const handleDrop = (e: DragEvent<HTMLDivElement>, targetId: string) => {
    e.preventDefault()
    const sourceId = draggingId || e.dataTransfer.getData("text/plain")
    const dropPos = dragOver?.id === targetId ? dragOver.position : "after"
    setDraggingId(null)
    setDragOver(null)
    if (!canReorder || !sourceId || sourceId === targetId) return

    const currentIds = items.map(item => item.id)
    const fromIdx = currentIds.indexOf(sourceId)
    if (fromIdx < 0) return
    const nextIds = currentIds.filter(id => id !== sourceId)
    const targetIdx = nextIds.indexOf(targetId)
    if (targetIdx < 0) return
    const insertIdx = dropPos === "before" ? targetIdx : targetIdx + 1
    nextIds.splice(insertIdx, 0, sourceId)

    const unchanged = nextIds.every((id, i) => id === currentIds[i])
    if (!unchanged) {
      onReorder(nextIds)
    }
  }

  const handleDragEnd = () => {
    setDraggingId(null)
    setDragOver(null)
  }

  return (
    <Card className="overflow-hidden">
      <CardHeader className="border-b border-border py-4">
        <div className="flex flex-col gap-2.5 lg:flex-row lg:items-center lg:justify-between">
          <div className="flex items-start justify-between gap-2.5">
            <div className="min-w-0 flex-1">
              <div className="flex items-center gap-2">
                <CardTitle className="text-sm font-semibold">已接入资源源</CardTitle>
                {items.length > 0 && (
                  <Badge variant="outline" className="text-[10px]">
                    {enabledPreviewItems.length}/{items.length} 已启用
                  </Badge>
                )}
              </div>
              <CardDescription className="text-xs">
                {items.length === 0
                  ? "添加网盘、动漫 BT、PT 站点或 HexPool 协作源，统一按此顺序执行订阅与主动搜索"
                  : "列表顺序即自动订阅与主动搜索的默认优先级；拖拽左侧把手或点上下箭头即时保存"}
              </CardDescription>
            </div>
            <Button
              type="button"
              variant="ghost"
              size="icon-sm"
              className="h-7 w-7 shrink-0 lg:hidden"
              disabled={loading}
              onClick={onRefresh}
              title="刷新资源源"
              aria-label="刷新资源源"
            >
              <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
            </Button>
          </div>

          <div className={cn("flex flex-wrap items-center gap-2", items.length === 0 && "hidden lg:flex")}>
            {items.length > 0 && (
              <>
                <div className="flex items-center gap-1">
                  {(
                    [
                      { id: "all", label: "全部" },
                      { id: "cloud_collab", label: "网盘与协作" },
                      { id: "bt_pt", label: "动漫与 PT" },
                    ] as const
                  ).map(opt => (
                    <button
                      key={opt.id}
                      type="button"
                      onClick={() => setFilter(opt.id)}
                      className={cn(
                        "h-7 rounded-lg border px-2.5 text-xs font-medium transition-colors cursor-pointer",
                        filter === opt.id
                          ? "border-transparent bg-primary/12 text-primary"
                          : "border-border bg-transparent text-muted-foreground hover:text-foreground",
                      )}
                    >
                      {opt.label}
                    </button>
                  ))}
                </div>
                <div className="relative w-full sm:w-auto">
                  <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
                  <Input
                    className="h-8 w-full pl-7.5 text-xs sm:h-7 sm:w-40"
                    placeholder="搜索资源源..."
                    value={search}
                    onChange={e => setSearch(e.target.value)}
                  />
                </div>
              </>
            )}
            <Button
              type="button"
              variant="ghost"
              size="icon-sm"
              className="hidden h-7 w-7 lg:inline-flex"
              disabled={loading}
              onClick={onRefresh}
              title="刷新资源源"
              aria-label="刷新资源源"
            >
              <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
            </Button>
          </div>
        </div>
      </CardHeader>

      <CardContent className="p-0">
        {loading && items.length === 0 ? (
          <div className="space-y-2.5 p-4">
            <div className="h-14 animate-pulse rounded-xl bg-muted/40" />
            <div className="h-14 animate-pulse rounded-xl bg-muted/40" />
          </div>
        ) : items.length === 0 ? (
          <div className="flex flex-col items-center justify-center px-6 py-14 text-center">
            <div className="flex h-11 w-11 items-center justify-center rounded-2xl bg-primary/10 text-primary">
              <Layers className="h-5 w-5" />
            </div>
            <p className="mt-3.5 text-sm font-semibold text-foreground">还没有添加任何资源源</p>
            <p className="mt-1 max-w-md text-xs leading-relaxed text-muted-foreground">
              网盘源、动漫 BT、PT 站点与 HexPool 协作池都将统一收口到这里；添加后可直接拖拽或点按钮排序，决定订阅与主动搜源的优先级。
            </p>
            <Button size="sm" className="mt-4 h-8.5 px-4 text-xs" onClick={onOpenAddPicker}>
              <Plus className="mr-1.5 h-3.5 w-3.5" />
              添加第一个资源源
            </Button>
          </div>
        ) : (
          <>
            {isFiltered && (
              <div className="flex flex-wrap items-center justify-between gap-2 border-b border-amber-500/20 bg-amber-500/8 px-4 py-2 text-[11.5px] text-amber-700 dark:text-amber-300">
                <span className="inline-flex items-center gap-1.5">
                  <Info className="h-3.5 w-3.5 shrink-0" />
                  筛选视图下已锁定拖拽与调序，避免误改隐藏项的全局顺位。
                </span>
                <button
                  type="button"
                  onClick={() => {
                    setFilter("all")
                    setSearch("")
                  }}
                  className="font-medium underline underline-offset-2 hover:opacity-80 cursor-pointer"
                >
                  切回全部并调整排序
                </button>
              </div>
            )}

            {filteredItems.length === 0 ? (
              <p className="py-10 text-center text-xs text-muted-foreground">没有符合筛选条件的资源源</p>
            ) : (
              <div className="divide-y divide-border">
                {filteredItems.map(item => {
                  const fullIndex = items.findIndex(x => x.id === item.id)
                  const rank = activeRankMap.get(item.id)
                  const enabled = isUnifiedItemEnabled(item)
                  const isDragging = draggingId === item.id
                  const dropIndicator =
                    dragOver?.id === item.id
                      ? dragOver.position === "before"
                        ? "border-t-2 border-t-primary"
                        : "border-b-2 border-b-primary"
                      : ""

                  const rankPill = (
                    <span
                      className={cn(
                        "inline-flex h-5.5 min-w-7 shrink-0 items-center justify-center rounded-md border px-1.5 font-mono text-[11px] font-semibold tabular-nums",
                        rank === 1
                          ? "border-primary/25 bg-primary/10 text-primary"
                          : rank !== undefined
                            ? "border-border bg-muted/40 text-muted-foreground"
                            : "border-transparent bg-muted/30 text-muted-foreground/60",
                      )}
                      title={rank !== undefined ? `当前全局优先级 #${rank}` : "已停用，不参与订阅与搜源"}
                    >
                      {rank !== undefined ? `#${rank}` : "—"}
                    </span>
                  )

                  const reorderControls = (
                    <div className="inline-flex items-center overflow-hidden rounded-lg border border-border bg-background/60">
                      <button
                        type="button"
                        disabled={!canReorder || fullIndex <= 0}
                        onClick={() => moveItemByDelta(item.id, -1)}
                        className="flex h-7 w-6.5 items-center justify-center text-muted-foreground transition-colors hover:bg-muted hover:text-foreground disabled:cursor-not-allowed disabled:opacity-35 cursor-pointer"
                        title="上移优先级"
                        aria-label={`上移 ${getUnifiedItemName(item)}`}
                      >
                        <ChevronUp className="h-3.5 w-3.5" />
                      </button>
                      <span className="h-3.5 w-px bg-border" />
                      <button
                        type="button"
                        disabled={!canReorder || fullIndex >= items.length - 1}
                        onClick={() => moveItemByDelta(item.id, 1)}
                        className="flex h-7 w-6.5 items-center justify-center text-muted-foreground transition-colors hover:bg-muted hover:text-foreground disabled:cursor-not-allowed disabled:opacity-35 cursor-pointer"
                        title="下移优先级"
                        aria-label={`下移 ${getUnifiedItemName(item)}`}
                      >
                        <ChevronDown className="h-3.5 w-3.5" />
                      </button>
                    </div>
                  )

                  if (item.kind === "hexpool") {
                    const st = item.status
                    const cfg = item.config
                    const connected = Boolean(st?.ws_connected)
                    const pending = st?.approval_status === "pending"
                    const hpMeta = sourceTypeMeta("hexpool")
                    const statusLabel = connected ? "已连接" : pending ? "待审批" : enabled ? "未连接" : "已停用"
                    const statusVariant = connected ? "success" : pending ? "warning" : "outline"
                    const subtitleParts = [
                      typeof st?.pool_online_resources === "number" && enabled
                        ? `在线可秒传 ${st.pool_online_resources.toLocaleString("zh-CN")}`
                        : "",
                      enabled ? `本机已共享 ${(st?.published_count ?? 0).toLocaleString("zh-CN")}` : "",
                      enabled
                        ? `今日协助 ${st?.today_assists ?? 0}/${st?.assist_quota?.daily_limit ?? cfg?.assist_max_per_day ?? 50}`
                        : "",
                      !enabled && cfg?.pool_url ? cfg.pool_url : "",
                      pending ? "接入申请等待管理员审批" : "",
                      st?.ws_last_error ? `异常：${st.ws_last_error}` : "",
                    ].filter(Boolean)

                    return (
                      <div
                        key={item.id}
                        draggable={canReorder}
                        onDragStart={e => handleDragStart(e, item.id)}
                        onDragOver={e => handleDragOver(e, item.id)}
                        onDrop={e => handleDrop(e, item.id)}
                        onDragEnd={handleDragEnd}
                        className={cn(
                          "flex flex-wrap items-center justify-between gap-3 px-4 py-3 text-xs transition-colors hover:bg-muted/25",
                          !enabled && "opacity-65",
                          isDragging && "opacity-40 bg-primary/5",
                          dropIndicator,
                        )}
                      >
                        <div className="flex min-w-0 flex-1 items-center gap-2.5">
                          <span
                            className={cn(
                              "flex h-6 w-4 shrink-0 items-center justify-center text-muted-foreground/60",
                              canReorder ? "cursor-grab hover:text-foreground active:cursor-grabbing" : "opacity-30",
                            )}
                            title={canReorder ? "拖拽调整顺位" : "切回全部视图可拖拽排序"}
                          >
                            <GripVertical className="h-4 w-4" />
                          </span>
                          {rankPill}
                          <SourceIcon type="hexpool" />
                          <div className="min-w-0 flex-1">
                            <div className="flex flex-wrap items-center gap-1.5">
                              <span className="truncate text-[13px] font-semibold text-foreground">HexPool 协作池</span>
                              <Badge variant="outline" className="px-1.5 py-0 text-[10px]">
                                协作秒传
                              </Badge>
                              <Badge variant={statusVariant} className="px-1.5 py-0 text-[10px]">
                                {statusLabel}
                              </Badge>
                            </div>
                            <p
                              className="mt-0.5 truncate text-[11px] text-muted-foreground"
                              title={subtitleParts.join(" · ") || hpMeta.desc}
                            >
                              {subtitleParts.join(" · ") || hpMeta.desc}
                            </p>
                          </div>
                        </div>

                        <div className="flex w-full flex-wrap items-center justify-end gap-1.5 sm:w-auto">
                          {reorderControls}
                          <Button
                            size="sm"
                            variant="ghost"
                            className="h-7 px-2 text-xs"
                            onClick={() => onOpenHexPool("search")}
                          >
                            <Search className="mr-1 h-3.5 w-3.5" />
                            搜索
                          </Button>
                          <Button
                            size="sm"
                            variant="ghost"
                            className="h-7 px-2 text-xs"
                            onClick={() => onOpenHexPool("logs")}
                          >
                            <FileText className="mr-1 h-3.5 w-3.5" />
                            记录
                          </Button>
                          <Button
                            size="sm"
                            variant="outline"
                            className="h-7 px-2.5 text-xs"
                            onClick={() => onOpenHexPool("config")}
                          >
                            <Settings2 className="mr-1 h-3.5 w-3.5" />
                            管理
                          </Button>
                          <Switch
                            checked={enabled}
                            disabled={togglingId === "hexpool"}
                            onCheckedChange={checked => onToggleHexPoolEnabled(checked)}
                            aria-label="切换 HexPool 启用状态"
                          />
                        </div>
                      </div>
                    )
                  }

                  // Plugin instance row (general / anime / PT)
                  const inst = item.instance
                  const isPT = inst.type === "pt"
                  const isAnime = inst.type === "anime"
                  const desc = pluginById.get(inst.type.toLowerCase())
                  const demand = feedDemandById.get(inst.id)

                  const siteId = isPT ? getExtraString(inst, "site_id").toLowerCase() : ""
                  const cat = isPT ? catalogById.get(siteId) : undefined
                  const keepalive = isPT ? keepaliveById.get(inst.id) : undefined
                  const ptDriver = isPT ? getExtraString(inst, "driver") || (siteId === "mteam" ? "mteam_api" : "nexusphp") : ""
                  const isApiKey = isPT && (ptDriver === "mteam_api" || cat?.auth_type === "apikey")
                  const customRSS = isPT ? getExtraString(inst, "rss_url") : ""
                  const autoRSS = isPT ? getExtraString(inst, "auto_rss_url") : ""
                  const hasPasskey = isPT && Boolean(getExtraString(inst, "passkey"))
                  const effectiveRSS = customRSS || autoRSS
                  const canDiscoverRSS = isPT && !isApiKey && (Boolean(inst.token) || hasPasskey)
                  const ptAbbr = isPT
                    ? (siteId || inst.name).replace(/[^a-zA-Z0-9]/g, "").slice(0, 2).toUpperCase() || "PT"
                    : ""

                  const meta = sourceTypeMeta(inst.type, desc?.manifest)
                  const scheduledSpec = desc?.manifest.scheduled_actions?.find(sa => sa.enable_extra_key)
                  const autoScheduled = Boolean(
                    scheduledSpec?.enable_extra_key && getExtraBool(inst, scheduledSpec.enable_extra_key),
                  )
                  const scheduledMode = scheduledSpec?.mode_extra_key
                    ? getExtraString(inst, scheduledSpec.mode_extra_key)
                    : ""
                  const animeSite = isAnime ? getExtraString(inst, "site") || "mikan" : ""
                  const subgroups = isAnime ? getExtraString(inst, "subgroups") : ""

                  const displayURL = isPT
                    ? inst.base_url || cat?.base_url || siteId || inst.id
                    : inst.base_url || (isAnime ? animeSiteLabel(animeSite) : "")

                  const subtitleParts = [
                    displayURL,
                    subgroups ? `字幕组：${subgroups}` : "",
                    autoScheduled
                      ? `定时${scheduledSpec?.title || "任务"}已开启${scheduledMode ? `（${scheduledMode}）` : ""}`
                      : "",
                    inst.enabled && demand
                      ? demand.should_poll
                        ? "巡检中"
                        : isPT
                          ? "休眠中"
                          : "自动休眠"
                      : "",
                  ].filter(Boolean)

                  return (
                    <div
                      key={item.id}
                      draggable={canReorder}
                      onDragStart={e => handleDragStart(e, item.id)}
                      onDragOver={e => handleDragOver(e, item.id)}
                      onDrop={e => handleDrop(e, item.id)}
                      onDragEnd={handleDragEnd}
                      className={cn(
                        "flex flex-wrap items-center justify-between gap-3 px-4 py-3 text-xs transition-colors hover:bg-muted/25",
                        !inst.enabled && "opacity-65",
                        isDragging && "opacity-40 bg-primary/5",
                        dropIndicator,
                      )}
                    >
                      <div className="flex min-w-0 flex-1 items-center gap-2.5">
                        <span
                          className={cn(
                            "flex h-6 w-4 shrink-0 items-center justify-center text-muted-foreground/60",
                            canReorder ? "cursor-grab hover:text-foreground active:cursor-grabbing" : "opacity-30",
                          )}
                          title={canReorder ? "拖拽调整顺位" : "切回全部视图可拖拽排序"}
                        >
                          <GripVertical className="h-4 w-4" />
                        </span>
                        {rankPill}
                        <SourceIcon
                          type={inst.type}
                          siteId={siteId}
                          animeSite={animeSite}
                          baseUrl={displayURL}
                          manifest={desc?.manifest}
                          fallbackText={isPT ? ptAbbr : undefined}
                        />
                        <div className="min-w-0 flex-1">
                          <div className="flex flex-wrap items-center gap-1.5">
                            <span className="truncate text-[13px] font-semibold text-foreground">{inst.name}</span>
                            {isPT ? (
                              <>
                                <Badge variant={isApiKey ? "warning" : "outline"} className="px-1.5 py-0 text-[10px]">
                                  {isApiKey ? "PT · API" : "PT · Cookie"}
                                </Badge>
                                {cat?.hr_seed_hours ? (
                                  <Badge variant="outline" className="px-1.5 py-0 text-[10px]">
                                    H&amp;R {cat.hr_seed_hours}h
                                  </Badge>
                                ) : null}
                                {keepalive && inst.enabled && (
                                  <button
                                    type="button"
                                    onClick={onOpenPTKeepalive}
                                    title={keepalive.health_reason || "点击管理 PT 保活与签到"}
                                    className={cn(
                                      "inline-flex items-center gap-1 rounded-full border px-1.5 py-0 text-[10px] font-medium transition-colors cursor-pointer",
                                      keepalive.health === "cookie_expired" ||
                                        keepalive.health === "challenge" ||
                                        keepalive.health === "overdue"
                                        ? "border-rose-500/35 bg-rose-500/10 text-rose-600 hover:bg-rose-500/15 dark:text-rose-300"
                                        : keepalive.health === "manual_due" ||
                                            keepalive.health === "warning" ||
                                            keepalive.health === "no_cookie" ||
                                            keepalive.health === "unrecorded"
                                          ? "border-amber-500/35 bg-amber-500/10 text-amber-700 hover:bg-amber-500/15 dark:text-amber-300"
                                          : "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 hover:bg-emerald-500/15 dark:text-emerald-300",
                                    )}
                                  >
                                    <span>
                                      {keepalive.health === "cookie_expired"
                                        ? "Cookie 失效"
                                        : keepalive.health === "challenge"
                                          ? "需验证码"
                                          : keepalive.health === "overdue"
                                            ? "临近封号"
                                            : keepalive.health === "manual_due"
                                              ? "建议登录"
                                              : keepalive.health === "unrecorded"
                                                ? "待登录打卡"
                                                : keepalive.health === "no_cookie"
                                                  ? "缺 Cookie"
                                                  : keepalive.keepalive_mode === "manual_only" &&
                                                      typeof keepalive.days_until_inactivity === "number"
                                                    ? `剩 ${keepalive.days_until_inactivity} 天`
                                                    : "保活正常"}
                                    </span>
                                  </button>
                                )}
                              </>
                            ) : (
                              <>
                                <Badge variant={isAnime ? "blue" : "outline"} className="px-1.5 py-0 text-[10px]">
                                  {isAnime ? animeSiteLabel(animeSite) : meta.label}
                                </Badge>
                                {autoScheduled && (
                                  <Badge variant="success" className="px-1.5 py-0 text-[10px]">
                                    {scheduledSpec?.title || "定时任务"}
                                  </Badge>
                                )}
                              </>
                            )}
                          </div>
                          <p
                            className="mt-0.5 truncate text-[11px] text-muted-foreground"
                            title={demand?.reason_text ? `${displayURL} · ${demand.reason_text}` : subtitleParts.join(" · ")}
                          >
                            {subtitleParts.join(" · ")}
                          </p>
                        </div>
                      </div>

                      <div className="flex w-full flex-wrap items-center justify-end gap-1.5 sm:w-auto">
                        {reorderControls}

                        {isPT && (
                          isApiKey ? (
                            <span className="inline-flex h-7 items-center gap-1.5 rounded-lg border border-border bg-muted/30 px-2 text-[11px] text-muted-foreground">
                              <span className="h-1.5 w-1.5 rounded-full bg-emerald-500" />
                              API
                            </span>
                          ) : effectiveRSS ? (
                            <button
                              type="button"
                              onClick={() => onCopyRSSLink(inst.id, effectiveRSS)}
                              title={`点击复制：${maskRSSURL(effectiveRSS)}`}
                              className="inline-flex h-7 items-center gap-1.5 rounded-lg border border-border bg-muted/30 px-2 text-[11px] text-foreground transition-colors hover:border-primary/40 hover:bg-muted/60 cursor-pointer"
                            >
                              <span className="h-1.5 w-1.5 rounded-full bg-emerald-500" />
                              <span>RSS</span>
                              {copiedRSSKey === inst.id ? (
                                <Check className="h-3 w-3 text-emerald-500" />
                              ) : (
                                <Copy className="h-3 w-3 text-muted-foreground" />
                              )}
                            </button>
                          ) : canDiscoverRSS ? (
                            <button
                              type="button"
                              disabled={discoveringInstanceId === inst.id}
                              onClick={() => onDiscoverRSS(inst)}
                              className="inline-flex h-7 items-center gap-1.5 rounded-lg border border-amber-500/40 bg-amber-500/10 px-2 text-[11px] text-amber-700 transition-colors hover:bg-amber-500/15 dark:text-amber-300 cursor-pointer"
                            >
                              <span className="h-1.5 w-1.5 rounded-full bg-amber-500" />
                              <span>{discoveringInstanceId === inst.id ? "提取中..." : "提取 RSS"}</span>
                            </button>
                          ) : null
                        )}

                        {desc?.manifest.ui_entry?.enabled !== false && desc?.manifest.ui_entry?.entry_path && (
                          <Button
                            size="sm"
                            variant="ghost"
                            className="h-7 px-2 text-xs"
                            onClick={() =>
                              onOpenSandbox({
                                pluginId: desc.id,
                                instanceId: inst.id,
                                manifest: desc.manifest,
                                title: `${inst.name} · ${desc.manifest.ui_entry?.title || "插件界面"}`,
                              })
                            }
                          >
                            <AppWindow className="mr-1 h-3.5 w-3.5" />
                            {desc.manifest.ui_entry?.title || "插件界面"}
                          </Button>
                        )}
                        {!isPT && pluginSupportsHistory(inst.type) && (
                          <Button
                            size="sm"
                            variant="ghost"
                            className="h-7 px-2 text-xs"
                            onClick={() => onOpenHistory(inst)}
                          >
                            <Database className="mr-1 h-3.5 w-3.5" />
                            索引
                          </Button>
                        )}
                        {!isPT && pluginSupportsCheckin(inst.type) && (
                          <Button
                            size="sm"
                            variant="ghost"
                            className="h-7 px-2 text-xs"
                            disabled={checkinTarget === inst.id}
                            onClick={() => onCheckin(inst)}
                          >
                            <CalendarCheck className="mr-1 h-3.5 w-3.5" />
                            {checkinTarget === inst.id ? "签到中..." : "签到"}
                          </Button>
                        )}
                        <Button
                          size="sm"
                          variant="ghost"
                          className="h-7 px-2 text-xs"
                          disabled={diagTarget === inst.id}
                          onClick={() => onDiagnose(inst)}
                        >
                          <Activity className="mr-1 h-3.5 w-3.5" />
                          {diagTarget === inst.id ? "体检中..." : "体检"}
                        </Button>
                        <Button
                          size="sm"
                          variant="outline"
                          className="h-7 px-2.5 text-xs"
                          onClick={() => onEditPlugin(inst)}
                        >
                          编辑
                        </Button>
                        <Switch
                          checked={inst.enabled}
                          disabled={togglingId === inst.id}
                          onCheckedChange={checked => onTogglePluginEnabled(inst, checked)}
                          aria-label={`切换 ${inst.name} 启用状态`}
                        />
                      </div>
                    </div>
                  )
                })}
              </div>
            )}

            {/* Live Effective Priority Strip */}
            <div className="border-t border-border bg-muted/25 px-4 py-3 text-[11.5px]">
              {enabledPreviewItems.length === 0 ? (
                <p className="text-muted-foreground">
                  当前暂无已启用的资源源；开启右侧开关后，自动订阅与主动搜索将按此列表顺位生效。
                </p>
              ) : (
                <div className="space-y-1.5">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="font-medium text-muted-foreground">生效顺位：</span>
                    {enabledPreviewItems.map((entry, idx) => (
                      <span key={entry.id} className="inline-flex items-center gap-1.5">
                        <span
                          className={cn(
                            "inline-flex items-center gap-1 rounded-md border px-2 py-0.5 text-[11px] font-medium",
                            entry.isHexPool
                              ? "border-teal-500/30 bg-teal-500/10 text-teal-700 dark:text-teal-300"
                              : idx === 0
                                ? "border-primary/25 bg-primary/10 text-primary"
                                : "border-border bg-background/80 text-foreground",
                          )}
                        >
                          <span className="font-mono text-[10px] opacity-75">#{entry.rank}</span>
                          <span>{entry.name}</span>
                        </span>
                        {idx < enabledPreviewItems.length - 1 && (
                          <ArrowRight className="h-3 w-3 text-muted-foreground/60" />
                        )}
                      </span>
                    ))}
                  </div>
                  {hexpoolPreviewRank !== null && (
                    <p className="text-[11px] text-muted-foreground">
                      {hexpoolPreviewRank === 1
                        ? "HexPool 位于 #1：自动订阅与主动搜索将最先尝试协作秒传。"
                        : `HexPool 位于 #${hexpoolPreviewRank}：前 ${hexpoolPreviewRank - 1} 个高优源未满足目标时才触发协作秒传懒查。`}
                    </p>
                  )}
                </div>
              )}
            </div>
          </>
        )}
      </CardContent>
    </Card>
  )
}
