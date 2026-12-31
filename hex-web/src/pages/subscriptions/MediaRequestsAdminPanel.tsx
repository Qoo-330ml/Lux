import {
  Check,
  Clock,
  Film,
  Flame,
  Heart,
  Loader2,
  RefreshCw,
  Settings2,
  ShieldCheck,
  Sparkles,
  Trash2,
  Tv,
  X,
} from "lucide-react"
import { useCallback, useEffect, useMemo, useState } from "react"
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
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { Table, TableCell, TableHead, TableHeaderCell, TableRow, TableWrap } from "@/components/ui/table"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { apiFetch, cn } from "@/lib/utils"
import type { RuleSetView } from "./types"

interface MediaRequestVote {
  id: number
  request_id: number
  lux_user_id: string
  lux_username: string
  client_name: string
  requested_seasons_json: string
  granules_charged: number
  granules_refunded: number
  created_at: string
}

interface MediaRequestItem {
  id: number
  kind: "movie" | "tv" | string
  tmdb_id: number
  douban_id: string
  title: string
  original_title: string
  year: number
  poster_path: string
  backdrop_path: string
  requested_seasons: number[]
  status: "pending" | "approved" | "subscribed" | "fulfilled" | "rejected" | "cancelled" | string
  subscription_id: number | null
  requester_count: number
  first_requester_user_id: string
  first_requester_name: string
  reviewed_by: string
  reviewed_at: string
  review_note: string
  fulfilled_lux_item_id: string
  fulfilled_at: string
  already_in_library: boolean
  owned_count: number
  votes: MediaRequestVote[]
  created_at: string
  updated_at: string
}

interface VirtualCatalogSettings {
  enabled: boolean
  search_timeout_ms: number
  max_virtual_results: number
  title_badge_mode: "prefix" | "suffix" | "none" | string
  title_badge_text: string
  movie_location_mode: "virtual" | "file_system" | string
  show_requests_in_favorites: boolean
  auto_migrate_favorite_on_fulfill: boolean
  rejected_cooldown_days: number
  include_specials: boolean
}

interface MediaRequestGroupPolicy {
  group_id: string
  mode: "disabled" | "view_only" | "request_review" | "auto_approve" | string
  max_pending_requests: number
  max_requests_per_day: number
  max_requests_per_week: number
  granules_cost_movie: number
  granules_cost_series: number
  default_rule_set_id: number | null
  updated_at?: string
}

interface UserGroupRef {
  id: string
  name: string
}

const DEFAULT_GROUP_ID = "__default__"

const STATUS_TABS: Array<{ id: string; label: string }> = [
  { id: "pending", label: "待审核" },
  { id: "subscribed", label: "追更中" },
  { id: "fulfilled", label: "已入库" },
  { id: "rejected", label: "已拒绝" },
  { id: "all", label: "全部" },
]

const POLICY_MODE_LABELS: Record<string, string> = {
  disabled: "关闭虚拟目录",
  view_only: "仅搜索浏览（不可求片）",
  request_review: "收藏提交求片（需审核）",
  auto_approve: "收藏直接订阅（自动批准）",
}

function statusBadge(status: string) {
  switch (status) {
    case "pending":
      return <Badge variant="warning">待审核</Badge>
    case "approved":
    case "subscribed":
      return <Badge variant="primary">追更中</Badge>
    case "fulfilled":
      return <Badge variant="success">已入库</Badge>
    case "rejected":
      return <Badge variant="destructive">已拒绝</Badge>
    case "cancelled":
      return <Badge variant="default">已撤回</Badge>
    default:
      return <Badge variant="default">{status}</Badge>
  }
}

export default function MediaRequestsAdminPanel({ rules = [] }: { rules?: RuleSetView[] }) {
  const { toast } = useToast()
  const [subView, setSubView] = useState<"queue" | "settings">("queue")

  // Queue state
  const [statusFilter, setStatusFilter] = useState("pending")
  const [sortBy, setSortBy] = useState("recent")
  const [items, setItems] = useState<MediaRequestItem[]>([])
  const [total, setTotal] = useState(0)
  const [loadingQueue, setLoadingQueue] = useState(false)

  // Settings & policies state
  const [settings, setSettings] = useState<VirtualCatalogSettings | null>(null)
  const [policies, setPolicies] = useState<MediaRequestGroupPolicy[]>([])
  const [userGroups, setUserGroups] = useState<UserGroupRef[]>([])
  const [loadingSettings, setLoadingSettings] = useState(false)
  const [savingSettings, setSavingSettings] = useState(false)

  // Approve dialog state
  const [approveTarget, setApproveTarget] = useState<MediaRequestItem | null>(null)
  const [approveRuleSetId, setApproveRuleSetId] = useState<string>("__auto__")
  const [approveSeasonsText, setApproveSeasonsText] = useState("")
  const [approveNote, setApproveNote] = useState("")
  const [approving, setApproving] = useState(false)

  // Reject dialog state
  const [rejectTarget, setRejectTarget] = useState<MediaRequestItem | null>(null)
  const [rejectNote, setRejectNote] = useState("")
  const [rejecting, setRejecting] = useState(false)

  // Policy edit dialog state
  const [policyModal, setPolicyModal] = useState<{
    groupId: string
    groupName: string
    policy: MediaRequestGroupPolicy
    isOverride: boolean
  } | null>(null)
  const [savingPolicy, setSavingPolicy] = useState(false)

  const loadQueue = useCallback(async () => {
    setLoadingQueue(true)
    try {
      const qs = new URLSearchParams({
        status: statusFilter,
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
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setLoadingQueue(false)
    }
  }, [statusFilter, sortBy, toast])

  const loadSettings = useCallback(async () => {
    setLoadingSettings(true)
    try {
      const res = await apiFetch("/api/media-requests/settings")
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "加载虚拟目录设置失败")
      if (data.settings) setSettings(data.settings)
      setPolicies(Array.isArray(data.policies) ? data.policies : [])
      setUserGroups(Array.isArray(data.user_groups) ? data.user_groups : [])
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setLoadingSettings(false)
    }
  }, [toast])

  useEffect(() => {
    void loadSettings()
  }, [loadSettings])

  useEffect(() => {
    void loadQueue()
  }, [loadQueue])

  const handleSaveSettings = async (next: VirtualCatalogSettings) => {
    setSavingSettings(true)
    try {
      const res = await apiFetch("/api/media-requests/settings", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(next),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "保存虚拟目录设置失败")
      if (data.settings) setSettings(data.settings)
      toast({ variant: "success", text: "虚拟目录与求片配置已保存" })
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setSavingSettings(false)
    }
  }

  const openApproveDialog = (item: MediaRequestItem) => {
    setApproveTarget(item)
    setApproveRuleSetId("__auto__")
    setApproveSeasonsText(item.requested_seasons.join(", "))
    setApproveNote("")
  }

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
        text: `已批准《${approveTarget.title}》并创建/合并订阅 #${data.subscription_id ?? ""}`,
      })
      setApproveTarget(null)
      void loadQueue()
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
      const refunded = typeof data.refunded_granules === "number" ? data.refunded_granules : 0
      toast({
        variant: "success",
        text:
          refunded > 0
            ? `已拒绝《${rejectTarget.title}》，已自动退还 ${refunded} 积分`
            : `已拒绝《${rejectTarget.title}》`,
      })
      setRejectTarget(null)
      setRejectNote("")
      void loadQueue()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setRejecting(false)
    }
  }

  const policyMap = useMemo(() => {
    const map = new Map<string, MediaRequestGroupPolicy>()
    for (const p of policies) {
      map.set(p.group_id, p)
    }
    return map
  }, [policies])

  const defaultPolicy: MediaRequestGroupPolicy = useMemo(
    () =>
      policyMap.get(DEFAULT_GROUP_ID) ?? {
        group_id: DEFAULT_GROUP_ID,
        mode: "request_review",
        max_pending_requests: 5,
        max_requests_per_day: 3,
        max_requests_per_week: 10,
        granules_cost_movie: 0,
        granules_cost_series: 0,
        default_rule_set_id: null,
      },
    [policyMap],
  )

  const handleSavePolicy = async () => {
    if (!policyModal) return
    setSavingPolicy(true)
    try {
      const res = await apiFetch(
        `/api/media-requests/policies/${encodeURIComponent(policyModal.groupId)}`,
        {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(policyModal.policy),
        },
      )
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "保存用户组策略失败")
      toast({ variant: "success", text: `已更新「${policyModal.groupName}」求片策略` })
      setPolicyModal(null)
      void loadSettings()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setSavingPolicy(false)
    }
  }

  const handleDeletePolicyOverride = async (groupId: string, groupName: string) => {
    try {
      const res = await apiFetch(
        `/api/media-requests/policies/${encodeURIComponent(groupId)}`,
        { method: "DELETE" },
      )
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "重置策略失败")
      toast({ variant: "success", text: `已恢复「${groupName}」继承默认策略` })
      void loadSettings()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    }
  }

  return (
    <div className="space-y-4">
      {/* Top master switch & subview selector */}
      <div className="flex flex-wrap items-center justify-between gap-3 rounded-2xl border border-border bg-card px-4 py-3">
        <div className="flex min-w-0 items-center gap-3">
          <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-xl bg-primary/10 text-primary">
            <Heart className="h-4 w-4" />
          </div>
          <div className="min-w-0">
            <div className="flex items-center gap-2 text-sm font-semibold text-foreground">
              <span>Emby 虚拟目录与收藏求片</span>
              <Badge variant={settings?.enabled ? "success" : "default"}>
                {settings?.enabled ? "已开启" : "已关闭（默认）"}
              </Badge>
            </div>
            <p className="text-xs text-muted-foreground">
              第三方播放器搜索未入库影视时展示 TMDB 虚拟条目；用户点「收藏 ❤️」自动触发订阅或提交审核队列。
            </p>
          </div>
        </div>

        <div className="flex items-center gap-3">
          <div className="inline-flex rounded-xl border border-border bg-muted/40 p-0.5 text-xs">
            <button
              type="button"
              onClick={() => setSubView("queue")}
              className={cn(
                "flex items-center gap-1.5 rounded-lg px-3 py-1.5 font-medium transition-colors",
                subView === "queue"
                  ? "bg-background text-foreground shadow-sm"
                  : "text-muted-foreground hover:text-foreground",
              )}
            >
              <Sparkles className="h-3.5 w-3.5" />
              求片审核队列
            </button>
            <button
              type="button"
              onClick={() => setSubView("settings")}
              className={cn(
                "flex items-center gap-1.5 rounded-lg px-3 py-1.5 font-medium transition-colors",
                subView === "settings"
                  ? "bg-background text-foreground shadow-sm"
                  : "text-muted-foreground hover:text-foreground",
              )}
            >
              <Settings2 className="h-3.5 w-3.5" />
              虚拟目录与用户组策略
            </button>
          </div>

          {settings && (
            <Switch
              checked={settings.enabled}
              disabled={savingSettings}
              onCheckedChange={checked => void handleSaveSettings({ ...settings, enabled: checked })}
              aria-label="启用 Emby 虚拟目录与收藏求片"
            />
          )}
        </div>
      </div>

      {subView === "queue" ? (
        <div className="space-y-3 rounded-2xl border border-border bg-card p-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-1.5">
              {STATUS_TABS.map(tab => (
                <button
                  key={tab.id}
                  type="button"
                  onClick={() => setStatusFilter(tab.id)}
                  className={cn(
                    "rounded-lg px-3 py-1.5 text-xs font-medium transition-colors",
                    statusFilter === tab.id
                      ? "bg-primary text-primary-foreground"
                      : "bg-muted/60 text-muted-foreground hover:text-foreground",
                  )}
                >
                  {tab.label}
                </button>
              ))}
              <span className="ml-2 text-xs text-muted-foreground">共 {total} 条</span>
            </div>

            <div className="flex items-center gap-2">
              <Select value={sortBy} onValueChange={setSortBy}>
                <SelectTrigger className="h-8 w-[140px] text-xs">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="recent">按最新动态</SelectItem>
                  <SelectItem value="votes">按求片热度</SelectItem>
                  <SelectItem value="oldest">按最早提交</SelectItem>
                </SelectContent>
              </Select>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => void loadQueue()}
                disabled={loadingQueue}
              >
                <RefreshCw className={cn("h-3.5 w-3.5", loadingQueue && "animate-spin")} />
                刷新
              </Button>
            </div>
          </div>

          {loadingQueue && items.length === 0 ? (
            <div className="flex items-center justify-center py-12 text-sm text-muted-foreground">
              <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              正在加载求片队列...
            </div>
          ) : items.length === 0 ? (
            <div className="rounded-xl border border-dashed border-border py-12 text-center text-sm text-muted-foreground">
              当前筛选条件下暂无求片记录。开启总开关后，用户在第三方播放器搜索未入库影视并点击收藏即可进入这里。
            </div>
          ) : (
            <TableWrap>
              <Table>
                <TableHead>
                  <TableRow>
                    <TableHeaderCell>影视条目</TableHeaderCell>
                    <TableHeaderCell>热度 / 申请人</TableHeaderCell>
                    <TableHeaderCell>状态</TableHeaderCell>
                    <TableHeaderCell>审核备注</TableHeaderCell>
                    <TableHeaderCell className="text-right">操作</TableHeaderCell>
                  </TableRow>
                </TableHead>
                <tbody>
                  {items.map(item => (
                    <TableRow key={item.id}>
                      <TableCell>
                        <div className="flex items-start gap-2.5">
                          <div className="mt-0.5 flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-muted text-muted-foreground">
                            {item.kind === "tv" ? <Tv className="h-4 w-4" /> : <Film className="h-4 w-4" />}
                          </div>
                          <div className="min-w-0">
                            <div className="flex flex-wrap items-center gap-1.5 font-medium text-foreground">
                              <span>{item.title}</span>
                              {item.year > 0 && (
                                <span className="text-xs text-muted-foreground">({item.year})</span>
                              )}
                              <Badge variant="default" className="text-[10px]">
                                {item.kind === "tv" ? "剧集" : "电影"}
                              </Badge>
                              {item.requested_seasons.length > 0 && (
                                <Badge variant="primary" className="text-[10px]">
                                  {item.requested_seasons.map(s => `S${s}`).join(", ")}
                                </Badge>
                              )}
                              {item.already_in_library && item.status !== "fulfilled" && (
                                <Badge variant="warning" className="text-[10px]">
                                  库内已有同 TMDB 资源
                                </Badge>
                              )}
                            </div>
                            <div className="mt-0.5 font-mono text-[11px] text-muted-foreground">
                              TMDB #{item.tmdb_id}
                              {item.subscription_id ? ` · 订阅 #${item.subscription_id}` : ""}
                            </div>
                          </div>
                        </div>
                      </TableCell>
                      <TableCell>
                        <div className="flex items-center gap-1 text-xs font-medium text-foreground">
                          <Flame className="h-3.5 w-3.5 text-amber-500" />
                          <span>{item.requester_count} 人求片</span>
                        </div>
                        <div className="mt-0.5 text-[11px] text-muted-foreground">
                          {item.votes.length > 0
                            ? item.votes
                                .slice(0, 3)
                                .map(v => {
                                  const name = v.lux_username || v.lux_user_id
                                  return v.granules_charged > 0
                                    ? `${name}(-${v.granules_charged}分)`
                                    : name
                                })
                                .join("、") + (item.votes.length > 3 ? ` 等 ${item.votes.length} 人` : "")
                            : item.first_requester_name || item.first_requester_user_id}
                        </div>
                      </TableCell>
                      <TableCell>
                        {statusBadge(item.status)}
                        <div className="mt-1 flex items-center gap-1 font-mono text-[10px] text-muted-foreground">
                          <Clock className="h-3 w-3" />
                          <span>{item.updated_at?.slice(0, 16).replace("T", " ")}</span>
                        </div>
                      </TableCell>
                      <TableCell className="max-w-[220px] text-xs text-muted-foreground">
                        {item.review_note || "—"}
                        {item.reviewed_by && (
                          <div className="mt-0.5 text-[10px]">审核人：{item.reviewed_by}</div>
                        )}
                      </TableCell>
                      <TableCell className="text-right">
                        <div className="inline-flex items-center gap-1.5">
                          {(item.status === "pending" || item.status === "rejected") && (
                            <Button
                              type="button"
                              size="sm"
                              onClick={() => openApproveDialog(item)}
                            >
                              <Check className="h-3.5 w-3.5" />
                              批准追更
                            </Button>
                          )}
                          {item.status === "pending" && (
                            <Button
                              type="button"
                              size="sm"
                              variant="outline"
                              onClick={() => {
                                setRejectTarget(item)
                                setRejectNote("")
                              }}
                            >
                              <X className="h-3.5 w-3.5" />
                              拒绝
                            </Button>
                          )}
                        </div>
                      </TableCell>
                    </TableRow>
                  ))}
                </tbody>
              </Table>
            </TableWrap>
          )}
        </div>
      ) : (
        <div className="space-y-4">
          {/* Global virtual catalog settings */}
          <div className="rounded-2xl border border-border bg-card p-4 space-y-4">
            <div className="flex items-center justify-between">
              <div>
                <h3 className="text-sm font-semibold text-foreground">虚拟目录展示与回退配置</h3>
                <p className="text-xs text-muted-foreground">
                  外部 TMDB 搜索始终受硬超时保护，超时或网络异常时自动静默退化为仅返回本地库结果。
                </p>
              </div>
              {settings && (
                <Button
                  type="button"
                  size="sm"
                  disabled={savingSettings}
                  onClick={() => void handleSaveSettings(settings)}
                >
                  {savingSettings && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
                  保存配置
                </Button>
              )}
            </div>

            {loadingSettings || !settings ? (
              <div className="flex items-center justify-center py-8 text-sm text-muted-foreground">
                <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                正在加载配置...
              </div>
            ) : (
              <div className="grid gap-4 md:grid-cols-2 lg:grid-cols-3">
                <div className="space-y-1.5">
                  <Label className="text-xs">TMDB 搜索硬超时 (ms)</Label>
                  <Input
                    type="number"
                    min={200}
                    max={5000}
                    value={settings.search_timeout_ms}
                    onChange={e =>
                      setSettings({
                        ...settings,
                        search_timeout_ms: Number.parseInt(e.target.value, 10) || 1200,
                      })
                    }
                  />
                </div>

                <div className="space-y-1.5">
                  <Label className="text-xs">单次搜索最多追加虚拟条目</Label>
                  <Input
                    type="number"
                    min={1}
                    max={20}
                    value={settings.max_virtual_results}
                    onChange={e =>
                      setSettings({
                        ...settings,
                        max_virtual_results: Number.parseInt(e.target.value, 10) || 10,
                      })
                    }
                  />
                </div>

                <div className="space-y-1.5">
                  <Label className="text-xs">被拒后冷却天数 (0=无冷却)</Label>
                  <Input
                    type="number"
                    min={0}
                    max={365}
                    value={settings.rejected_cooldown_days}
                    onChange={e =>
                      setSettings({
                        ...settings,
                        rejected_cooldown_days: Number.parseInt(e.target.value, 10) || 0,
                      })
                    }
                  />
                </div>

                <div className="space-y-1.5">
                  <Label className="text-xs">标题角标位置</Label>
                  <Select
                    value={settings.title_badge_mode}
                    onValueChange={val => setSettings({ ...settings, title_badge_mode: val })}
                  >
                    <SelectTrigger>
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="prefix">前缀（如 [未入库] 庆余年）</SelectItem>
                      <SelectItem value="suffix">后缀（如 庆余年 [未入库]）</SelectItem>
                      <SelectItem value="none">不加角标（仅简介顶部标注）</SelectItem>
                    </SelectContent>
                  </Select>
                </div>

                <div className="space-y-1.5">
                  <Label className="text-xs">标题角标文本</Label>
                  <Input
                    value={settings.title_badge_text}
                    onChange={e => setSettings({ ...settings, title_badge_text: e.target.value })}
                    placeholder="[未入库]"
                  />
                </div>

                <div className="space-y-1.5">
                  <Label className="text-xs">虚拟电影 LocationType 模式</Label>
                  <Select
                    value={settings.movie_location_mode}
                    onValueChange={val => setSettings({ ...settings, movie_location_mode: val })}
                  >
                    <SelectTrigger>
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="virtual">Virtual（推荐，避免出现不可用播放按钮）</SelectItem>
                      <SelectItem value="file_system">FileSystem（兼容隐藏 Virtual 的客户端）</SelectItem>
                    </SelectContent>
                  </Select>
                </div>

                <div className="flex items-center justify-between rounded-xl border border-border px-3 py-2.5 md:col-span-2 lg:col-span-3">
                  <div>
                    <div className="text-xs font-medium text-foreground">在 Emby「我的收藏」中显示未入库求片</div>
                    <div className="text-[11px] text-muted-foreground">
                      方便用户在播放器内随时点开查看求片进度（待审核 / 追更中）
                    </div>
                  </div>
                  <Switch
                    checked={settings.show_requests_in_favorites}
                    onCheckedChange={checked =>
                      setSettings({ ...settings, show_requests_in_favorites: checked })
                    }
                  />
                </div>

                <div className="flex items-center justify-between rounded-xl border border-border px-3 py-2.5 md:col-span-2 lg:col-span-3">
                  <div>
                    <div className="text-xs font-medium text-foreground">资源入库后自动迁移收藏到真实条目</div>
                    <div className="text-[11px] text-muted-foreground">
                      追更资源整理入库后，自动将求片用户的收藏迁移到 Lux 真实条目并发送通知
                    </div>
                  </div>
                  <Switch
                    checked={settings.auto_migrate_favorite_on_fulfill}
                    onCheckedChange={checked =>
                      setSettings({ ...settings, auto_migrate_favorite_on_fulfill: checked })
                    }
                  />
                </div>

                <div className="flex items-center justify-between rounded-xl border border-border px-3 py-2.5 md:col-span-2 lg:col-span-3">
                  <div>
                    <div className="text-xs font-medium text-foreground">虚拟剧集详情包含特别篇（Season 0）</div>
                    <div className="text-[11px] text-muted-foreground">
                      关闭时仅展示正片季（S1 起）
                    </div>
                  </div>
                  <Switch
                    checked={settings.include_specials}
                    onCheckedChange={checked =>
                      setSettings({ ...settings, include_specials: checked })
                    }
                  />
                </div>
              </div>
            )}
          </div>

          {/* Per-group permission & quota policies */}
          <div className="rounded-2xl border border-border bg-card p-4 space-y-3">
            <div className="flex items-center gap-2">
              <ShieldCheck className="h-4 w-4 text-primary" />
              <div>
                <h3 className="text-sm font-semibold text-foreground">用户组求片权限、配额与积分策略</h3>
                <p className="text-xs text-muted-foreground">
                  Lux 管理员始终拥有免审自动订阅权限；普通用户按所属用户组策略生效（多组取最宽松模式）。
                </p>
              </div>
            </div>

            <TableWrap>
              <Table>
                <TableHead>
                  <TableRow>
                    <TableHeaderCell>用户组</TableHeaderCell>
                    <TableHeaderCell>权限模式</TableHeaderCell>
                    <TableHeaderCell>配额（待审 / 日 / 周）</TableHeaderCell>
                    <TableHeaderCell>积分消耗（影 / 剧）</TableHeaderCell>
                    <TableHeaderCell className="text-right">操作</TableHeaderCell>
                  </TableRow>
                </TableHead>
                <tbody>
                  {[
                    { id: DEFAULT_GROUP_ID, name: "默认策略（未单独配置的用户组）", isDefault: true },
                    ...userGroups.map(g => ({ id: g.id, name: g.name, isDefault: false })),
                  ].map(group => {
                    const custom = policyMap.get(group.id)
                    const effective = custom ?? defaultPolicy
                    return (
                      <TableRow key={group.id}>
                        <TableCell className="font-medium text-foreground">
                          <div className="flex items-center gap-1.5">
                            <span>{group.name}</span>
                            {!group.isDefault && !custom && (
                              <Badge variant="default" className="text-[10px]">
                                继承默认
                              </Badge>
                            )}
                          </div>
                        </TableCell>
                        <TableCell className="text-xs">
                          {POLICY_MODE_LABELS[effective.mode] ?? effective.mode}
                        </TableCell>
                        <TableCell className="font-mono text-xs text-muted-foreground">
                          {effective.max_pending_requests} / {effective.max_requests_per_day} /{" "}
                          {effective.max_requests_per_week}
                        </TableCell>
                        <TableCell className="font-mono text-xs text-muted-foreground">
                          {effective.granules_cost_movie} / {effective.granules_cost_series}
                        </TableCell>
                        <TableCell className="text-right">
                          <div className="inline-flex items-center gap-1.5">
                            <Button
                              type="button"
                              size="sm"
                              variant="outline"
                              onClick={() =>
                                setPolicyModal({
                                  groupId: group.id,
                                  groupName: group.name,
                                  policy: { ...effective, group_id: group.id },
                                  isOverride: Boolean(custom) && !group.isDefault,
                                })
                              }
                            >
                              配置
                            </Button>
                            {!group.isDefault && custom && (
                              <Button
                                type="button"
                                size="sm"
                                variant="ghost"
                                onClick={() => void handleDeletePolicyOverride(group.id, group.name)}
                                title="恢复继承默认策略"
                              >
                                <Trash2 className="h-3.5 w-3.5" />
                              </Button>
                            )}
                          </div>
                        </TableCell>
                      </TableRow>
                    )
                  })}
                </tbody>
              </Table>
            </TableWrap>
          </div>
        </div>
      )}

      {/* Approve Dialog */}
      <Dialog open={Boolean(approveTarget)} onOpenChange={open => !open && setApproveTarget(null)}>
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>批准求片并加入追更</DialogTitle>
            <DialogDescription>
              批准《{approveTarget?.title}》后将自动创建或合并 Hexgate 追更订阅，并触发一次异步搜片。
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
              拒绝《{rejectTarget?.title}》后，若申请人预扣了积分，系统会自动全额退还并写入钱包流水。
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
              确认拒绝并退分
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* Group Policy Modal */}
      <Dialog open={Boolean(policyModal)} onOpenChange={open => !open && setPolicyModal(null)}>
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>配置用户组策略：{policyModal?.groupName}</DialogTitle>
            <DialogDescription>
              控制该组用户在第三方播放器中搜索未入库影视、点收藏求片、配额与可选积分扣费规则。
            </DialogDescription>
          </DialogHeader>
          {policyModal && (
            <div className="space-y-3 py-2">
              <div className="space-y-1.5">
                <Label className="text-xs">权限模式</Label>
                <Select
                  value={policyModal.policy.mode}
                  onValueChange={val =>
                    setPolicyModal({
                      ...policyModal,
                      policy: { ...policyModal.policy, mode: val },
                    })
                  }
                >
                  <SelectTrigger>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="disabled">{POLICY_MODE_LABELS.disabled}</SelectItem>
                    <SelectItem value="view_only">{POLICY_MODE_LABELS.view_only}</SelectItem>
                    <SelectItem value="request_review">{POLICY_MODE_LABELS.request_review}</SelectItem>
                    <SelectItem value="auto_approve">{POLICY_MODE_LABELS.auto_approve}</SelectItem>
                  </SelectContent>
                </Select>
              </div>
              <div className="grid grid-cols-3 gap-2">
                <div className="space-y-1">
                  <Label className="text-xs">待审上限</Label>
                  <Input
                    type="number"
                    min={0}
                    max={500}
                    value={policyModal.policy.max_pending_requests}
                    onChange={e =>
                      setPolicyModal({
                        ...policyModal,
                        policy: {
                          ...policyModal.policy,
                          max_pending_requests: Number.parseInt(e.target.value, 10) || 0,
                        },
                      })
                    }
                  />
                </div>
                <div className="space-y-1">
                  <Label className="text-xs">每日上限</Label>
                  <Input
                    type="number"
                    min={0}
                    max={500}
                    value={policyModal.policy.max_requests_per_day}
                    onChange={e =>
                      setPolicyModal({
                        ...policyModal,
                        policy: {
                          ...policyModal.policy,
                          max_requests_per_day: Number.parseInt(e.target.value, 10) || 0,
                        },
                      })
                    }
                  />
                </div>
                <div className="space-y-1">
                  <Label className="text-xs">每周上限</Label>
                  <Input
                    type="number"
                    min={0}
                    max={2000}
                    value={policyModal.policy.max_requests_per_week}
                    onChange={e =>
                      setPolicyModal({
                        ...policyModal,
                        policy: {
                          ...policyModal.policy,
                          max_requests_per_week: Number.parseInt(e.target.value, 10) || 0,
                        },
                      })
                    }
                  />
                </div>
              </div>
              <div className="grid grid-cols-2 gap-2">
                <div className="space-y-1">
                  <Label className="text-xs">电影消耗积分（0=免费）</Label>
                  <Input
                    type="number"
                    min={0}
                    value={policyModal.policy.granules_cost_movie}
                    onChange={e =>
                      setPolicyModal({
                        ...policyModal,
                        policy: {
                          ...policyModal.policy,
                          granules_cost_movie: Number.parseInt(e.target.value, 10) || 0,
                        },
                      })
                    }
                  />
                </div>
                <div className="space-y-1">
                  <Label className="text-xs">剧集消耗积分（0=免费）</Label>
                  <Input
                    type="number"
                    min={0}
                    value={policyModal.policy.granules_cost_series}
                    onChange={e =>
                      setPolicyModal({
                        ...policyModal,
                        policy: {
                          ...policyModal.policy,
                          granules_cost_series: Number.parseInt(e.target.value, 10) || 0,
                        },
                      })
                    }
                  />
                </div>
              </div>
            </div>
          )}
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => setPolicyModal(null)}
              disabled={savingPolicy}
            >
              取消
            </Button>
            <Button type="button" onClick={() => void handleSavePolicy()} disabled={savingPolicy}>
              {savingPolicy && <Loader2 className="h-4 w-4 animate-spin" />}
              保存策略
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  )
}
