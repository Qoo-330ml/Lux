import { useCallback, useEffect, useState } from "react"
import {
  Check,
  Coins,
  Copy,
  Gift,
  Loader2,
  Pencil,
  Play,
  Plus,
  RefreshCw,
  Save,
  Send,
  Sparkles,
  Trash2,
} from "lucide-react"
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
import { Pagination } from "@/components/ui/pagination"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { Table, TableCell, TableHead, TableHeaderCell, TableRow, TableWrap } from "@/components/ui/table"
import {
  createAdminPointsItem,
  createAdminRedPacket,
  deleteAdminPointsItem,
  fetchAdminPointsItems,
  fetchAdminPointsRedeems,
  fetchAdminPointsSettings,
  fetchAdminPointsStats,
  fetchAdminPointsTransactions,
  fetchAdminRedPackets,
  runAdminGracePass,
  saveAdminPointsSettings,
  seedAdminPointsItems,
  sendAdminPointsAirdrop,
  toggleAdminRedPacket,
  updateAdminPointsItem,
  type AdminPointsShopItem,
  type AdminPointsShopItemInput,
  type EconomySettings,
  type GraceWorkerStatus,
  type PointsCoupon,
  type PointsInflationStats,
  type PointsRedeemOrder,
  type PointsShopItemType,
  type WalletTransaction,
} from "@/lib/economy"
import { formatDateTime, type EmbyUserGroupItem } from "@/lib/payment"
import { useToast } from "@/lib/toast"
import { appPath, cn, copyText, isEmbeddedInLux } from "@/lib/utils"
import {
  SHOP_ITEM_TYPE_META,
  WALLET_TX_TYPE_LABELS,
  deriveCouponStatus,
  formatGranulesDelta,
  getWalletTxTypeLabel,
} from "@/pages/economyData"

type PointsSubTab = "stats" | "items" | "campaigns" | "redeems" | "transactions" | "settings"

interface PointsAdminTabProps {
  groups: EmbyUserGroupItem[]
}

const DEFAULT_ITEM_FORM: AdminPointsShopItemInput = {
  name: "",
  description: "",
  item_type: "renew_days",
  cost_granules: 100,
  duration_days: 7,
  ip_delta: 0,
  group_id: "",
  valid_days: 0,
  stock: 0,
  per_user_limit: 0,
  badge: "",
  features: [],
  enabled: true,
  sort_order: 10,
}

export function PointsAdminTab({ groups }: PointsAdminTabProps) {
  const { toast } = useToast()
  const [subTab, setSubTab] = useState<PointsSubTab>("stats")
  const [copiedKey, setCopiedKey] = useState("")

  // Stats & Grace Worker
  const [stats, setStats] = useState<PointsInflationStats | null>(null)
  const [graceWorker, setGraceWorker] = useState<GraceWorkerStatus | null>(null)
  const [loadingStats, setLoadingStats] = useState(false)
  const [runningGrace, setRunningGrace] = useState(false)

  // Shop Items
  const [items, setItems] = useState<AdminPointsShopItem[]>([])
  const [loadingItems, setLoadingItems] = useState(false)
  const [seedingItems, setSeedingItems] = useState(false)
  const [editorOpen, setEditorOpen] = useState(false)
  const [editingItem, setEditingItem] = useState<AdminPointsShopItem | null>(null)
  const [itemForm, setItemForm] = useState<AdminPointsShopItemInput>(DEFAULT_ITEM_FORM)
  const [itemFeaturesDraft, setItemFeaturesDraft] = useState("")
  const [savingItem, setSavingItem] = useState(false)
  const [deletingItem, setDeletingItem] = useState<AdminPointsShopItem | null>(null)
  const [deletingBusy, setDeletingBusy] = useState(false)

  // Campaigns (Airdrop + Red Packets)
  const [airdropScope, setAirdropScope] = useState<"single" | "group" | "all_active">("single")
  const [airdropUserName, setAirdropUserName] = useState("")
  const [airdropGroupId, setAirdropGroupId] = useState("")
  const [airdropAmount, setAirdropAmount] = useState("50")
  const [airdropNote, setAirdropNote] = useState("运营活动积分奖励")
  const [sendingAirdrop, setSendingAirdrop] = useState(false)

  const [redPackets, setRedPackets] = useState<PointsCoupon[]>([])
  const [loadingRedPackets, setLoadingRedPackets] = useState(false)
  const [rpTitle, setRpTitle] = useState("节日福利口令红包")
  const [rpCode, setRpCode] = useState("")
  const [rpSplitMode, setRpSplitMode] = useState<"fixed" | "random">("fixed")
  const [rpAmount, setRpAmount] = useState("20")
  const [rpMaxClaims, setRpMaxClaims] = useState("50")
  const [rpNote, setRpNote] = useState("")
  const [creatingRp, setCreatingRp] = useState(false)

  // Redeems
  const [redeems, setRedeems] = useState<PointsRedeemOrder[]>([])
  const [redeemsTotal, setRedeemsTotal] = useState(0)
  const [redeemsPage, setRedeemsPage] = useState(1)
  const [redeemsPageSize, setRedeemsPageSize] = useState(20)
  const [redeemsStatus, setRedeemsStatus] = useState("all")
  const [loadingRedeems, setLoadingRedeems] = useState(false)

  // Transactions
  const [transactions, setTransactions] = useState<WalletTransaction[]>([])
  const [txTotal, setTxTotal] = useState(0)
  const [txPage, setTxPage] = useState(1)
  const [txPageSize, setTxPageSize] = useState(20)
  const [txUserDraft, setTxUserDraft] = useState("")
  const [txUserFilter, setTxUserFilter] = useState("")
  const [txTypeFilter, setTxTypeFilter] = useState("all")
  const [loadingTx, setLoadingTx] = useState(false)

  // Settings
  const [settings, setSettings] = useState<EconomySettings | null>(null)
  const [loadingSettings, setLoadingSettings] = useState(false)
  const [savingSettings, setSavingSettings] = useState(false)

  const loadStats = useCallback(async () => {
    setLoadingStats(true)
    try {
      const res = await fetchAdminPointsStats()
      setStats(res?.data ?? null)
      setGraceWorker(res?.grace_worker ?? null)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载积分统计失败", variant: "error" })
    } finally {
      setLoadingStats(false)
    }
  }, [toast])

  const loadItems = useCallback(async () => {
    setLoadingItems(true)
    try {
      setItems(await fetchAdminPointsItems())
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载积分商城商品失败", variant: "error" })
    } finally {
      setLoadingItems(false)
    }
  }, [toast])

  const loadRedPackets = useCallback(async () => {
    setLoadingRedPackets(true)
    try {
      setRedPackets(await fetchAdminRedPackets())
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载口令红包失败", variant: "error" })
    } finally {
      setLoadingRedPackets(false)
    }
  }, [toast])

  const loadRedeems = useCallback(async () => {
    setLoadingRedeems(true)
    try {
      const res = await fetchAdminPointsRedeems({
        page: redeemsPage,
        page_size: redeemsPageSize,
        status: redeemsStatus,
      })
      setRedeems(res.data || [])
      setRedeemsTotal(res.total || 0)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载兑换记录失败", variant: "error" })
    } finally {
      setLoadingRedeems(false)
    }
  }, [redeemsPage, redeemsPageSize, redeemsStatus, toast])

  const loadTransactions = useCallback(async () => {
    setLoadingTx(true)
    try {
      const res = await fetchAdminPointsTransactions({
        page: txPage,
        page_size: txPageSize,
        emby_user_id: txUserFilter || undefined,
        type: txTypeFilter,
      })
      setTransactions(res.data || [])
      setTxTotal(res.total || 0)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载积分流水失败", variant: "error" })
    } finally {
      setLoadingTx(false)
    }
  }, [txPage, txPageSize, txUserFilter, txTypeFilter, toast])

  const loadSettings = useCallback(async () => {
    setLoadingSettings(true)
    try {
      setSettings(await fetchAdminPointsSettings())
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载积分规则配置失败", variant: "error" })
    } finally {
      setLoadingSettings(false)
    }
  }, [toast])

  useEffect(() => {
    if (subTab === "stats") void loadStats()
    else if (subTab === "items") void loadItems()
    else if (subTab === "campaigns") void loadRedPackets()
    else if (subTab === "redeems") void loadRedeems()
    else if (subTab === "transactions") void loadTransactions()
    else if (subTab === "settings") void loadSettings()
  }, [subTab, loadStats, loadItems, loadRedPackets, loadRedeems, loadTransactions, loadSettings])

  const handleCopy = async (key: string, value: string, label: string) => {
    try {
      await copyText(value)
      setCopiedKey(key)
      toast({ text: `${label}已复制`, variant: "success" })
      window.setTimeout(() => setCopiedKey(curr => (curr === key ? "" : curr)), 1800)
    } catch {
      toast({ text: "复制失败", variant: "error" })
    }
  }

  const handleRunGraceNow = async () => {
    setRunningGrace(true)
    try {
      const res = await runAdminGracePass()
      if (res.grace_worker) setGraceWorker(res.grace_worker)
      toast({
        text: `巡检完成：扫描 ${res.data.expired_scanned} 人，扣分 ${res.data.grace_deducted} 人，封禁 ${res.data.auto_banned} 人，回退特权 ${res.data.temp_perks_reverted} 项`,
        variant: "success",
      })
      void loadStats()
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "执行失败", variant: "error" })
    } finally {
      setRunningGrace(false)
    }
  }

  const openCreateItem = () => {
    setEditingItem(null)
    setItemForm(DEFAULT_ITEM_FORM)
    setItemFeaturesDraft("")
    setEditorOpen(true)
  }

  const openEditItem = (item: AdminPointsShopItem) => {
    setEditingItem(item)
    setItemForm({
      name: item.name,
      description: item.description,
      item_type: item.item_type,
      cost_granules: item.cost_granules,
      duration_days: item.duration_days,
      ip_delta: item.ip_delta,
      group_id: item.group_id,
      valid_days: item.valid_days,
      stock: item.stock,
      per_user_limit: item.per_user_limit,
      badge: item.badge,
      features: item.features || [],
      enabled: item.enabled,
      sort_order: item.sort_order,
    })
    setItemFeaturesDraft((item.features || []).join("\n"))
    setEditorOpen(true)
  }

  const handleSaveItem = async (e: React.FormEvent) => {
    e.preventDefault()
    if (!itemForm.name.trim()) {
      toast({ text: "请输入商品名称", variant: "error" })
      return
    }
    const payload: AdminPointsShopItemInput = {
      ...itemForm,
      name: itemForm.name.trim(),
      description: itemForm.description.trim(),
      badge: itemForm.badge.trim(),
      features: itemFeaturesDraft
        .split("\n")
        .map(s => s.trim())
        .filter(Boolean),
    }
    setSavingItem(true)
    try {
      if (editingItem) {
        const updated = await updateAdminPointsItem(editingItem.id, payload)
        setItems(prev => prev.map(it => (it.id === updated.id ? updated : it)))
        toast({ text: `已更新「${updated.name}」`, variant: "success" })
      } else {
        const created = await createAdminPointsItem(payload)
        setItems(prev => [...prev, created])
        toast({ text: `已创建「${created.name}」`, variant: "success" })
      }
      setEditorOpen(false)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "保存商品失败", variant: "error" })
    } finally {
      setSavingItem(false)
    }
  }

  const handleToggleItemEnabled = async (item: AdminPointsShopItem, enabled: boolean) => {
    try {
      const updated = await updateAdminPointsItem(item.id, {
        name: item.name,
        description: item.description,
        item_type: item.item_type,
        cost_granules: item.cost_granules,
        duration_days: item.duration_days,
        ip_delta: item.ip_delta,
        group_id: item.group_id,
        valid_days: item.valid_days,
        stock: item.stock,
        per_user_limit: item.per_user_limit,
        badge: item.badge,
        features: item.features || [],
        enabled,
        sort_order: item.sort_order,
      })
      setItems(prev => prev.map(it => (it.id === updated.id ? updated : it)))
      toast({ text: `${item.name} 已${enabled ? "上架" : "下架"}`, variant: "success" })
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "更新失败", variant: "error" })
    }
  }

  const handleSeedItems = async () => {
    setSeedingItems(true)
    try {
      const inserted = await seedAdminPointsItems()
      toast({
        text: inserted > 0 ? `已初始化 ${inserted} 个默认积分商品` : "默认积分商品已存在",
        variant: "success",
      })
      await loadItems()
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "初始化失败", variant: "error" })
    } finally {
      setSeedingItems(false)
    }
  }

  const handleConfirmDeleteItem = async () => {
    if (!deletingItem) return
    setDeletingBusy(true)
    try {
      await deleteAdminPointsItem(deletingItem.id)
      setItems(prev => prev.filter(it => it.id !== deletingItem.id))
      toast({ text: `已删除「${deletingItem.name}」`, variant: "success" })
      setDeletingItem(null)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "删除失败", variant: "error" })
    } finally {
      setDeletingBusy(false)
    }
  }

  const handleSendAirdrop = async (e: React.FormEvent) => {
    e.preventDefault()
    const amount = Math.floor(Number(airdropAmount))
    if (!Number.isFinite(amount) || amount <= 0) {
      toast({ text: "请输入大于 0 的空投积分数", variant: "error" })
      return
    }
    if (airdropScope === "single" && !airdropUserName.trim()) {
      toast({ text: `请输入目标 ${isEmbeddedInLux() ? "Lux" : "Emby"} 用户名`, variant: "error" })
      return
    }
    if (airdropScope === "group" && !airdropGroupId) {
      toast({ text: "请选择目标用户分组", variant: "error" })
      return
    }
    setSendingAirdrop(true)
    try {
      const res = await sendAdminPointsAirdrop({
        scope: airdropScope,
        emby_user_name: airdropScope === "single" ? airdropUserName.trim() : undefined,
        group_id: airdropScope === "group" ? airdropGroupId : undefined,
        amount,
        note: airdropNote.trim() || "运营活动空投",
      })
      toast({
        text: `空投完成：成功向 ${res.credited_count} 位用户发放共 ${res.total_granules} 积分`,
        variant: "success",
      })
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "空投发放失败", variant: "error" })
    } finally {
      setSendingAirdrop(false)
    }
  }

  const handleCreateAdminRedPacket = async (e: React.FormEvent) => {
    e.preventDefault()
    const amt = Math.floor(Number(rpAmount))
    const maxClaims = Math.floor(Number(rpMaxClaims))
    if (!Number.isFinite(amt) || amt <= 0 || !Number.isFinite(maxClaims) || maxClaims <= 0) {
      toast({ text: "请输入有效的积分与份数", variant: "error" })
      return
    }
    setCreatingRp(true)
    try {
      const created = await createAdminRedPacket({
        title: rpTitle.trim() || "活动口令红包",
        code: rpCode.trim() || undefined,
        split_mode: rpSplitMode,
        per_claim_granules: rpSplitMode === "fixed" ? amt : undefined,
        total_granules: rpSplitMode === "random" ? amt : undefined,
        max_claims: maxClaims,
        note: rpNote.trim(),
      })
      setRedPackets(prev => [created, ...prev])
      setRpCode("")
      setRpNote("")
      toast({ text: `口令红包已创建，口令：${created.code}`, variant: "success" })
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "创建红包失败", variant: "error" })
    } finally {
      setCreatingRp(false)
    }
  }

  const handleToggleRedPacket = async (cp: PointsCoupon, enabled: boolean) => {
    try {
      const updated = await toggleAdminRedPacket(cp.id, enabled)
      setRedPackets(prev => prev.map(x => (x.id === updated.id ? updated : x)))
      toast({ text: `口令 ${cp.code} 已${enabled ? "启用" : "停用"}`, variant: "success" })
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "更新红包状态失败", variant: "error" })
    }
  }

  const handleSaveSettings = async (e: React.FormEvent) => {
    e.preventDefault()
    if (!settings) return
    if (settings.max_points_discount_pct > 50) {
      toast({ text: "现金抵扣上限不得超过 50%", variant: "error" })
      return
    }
    setSavingSettings(true)
    try {
      const saved = await saveAdminPointsSettings(settings)
      setSettings(saved)
      toast({ text: "积分与签到规则已保存生效", variant: "success" })
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "保存配置失败", variant: "error" })
    } finally {
      setSavingSettings(false)
    }
  }

  const patchSetting = <K extends keyof EconomySettings>(key: K, value: EconomySettings[K]) => {
    setSettings(prev => (prev ? { ...prev, [key]: value } : prev))
  }

  const totalRedeemPages = Math.max(1, Math.ceil(redeemsTotal / redeemsPageSize))
  const totalTxPages = Math.max(1, Math.ceil(txTotal / txPageSize))
  const embedded = isEmbeddedInLux()
  const subTabs: Array<{ value: PointsSubTab; label: string }> = [
    { value: "stats", label: "积分概览" },
    { value: "items", label: "积分商城套餐" },
    { value: "campaigns", label: "空投与口令红包" },
    { value: "redeems", label: "兑换与特权记录" },
    { value: "transactions", label: "积分流水" },
    { value: "settings", label: "积分规则配置" },
  ]

  return (
    <div className="space-y-5">
      {/* Sub-tab Switcher (Apple underline tabs to avoid stacking two pill bars) */}
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border/80">
        <div className="flex items-center gap-5 overflow-x-auto no-scrollbar -mb-px" role="tablist" aria-label="积分运营分区">
          {subTabs.map(item => {
            const active = subTab === item.value
            return (
              <button
                key={item.value}
                type="button"
                role="tab"
                aria-selected={active}
                onClick={() => setSubTab(item.value)}
                className={cn(
                  "shrink-0 border-b-2 pb-2.5 text-[13px] transition-colors cursor-pointer",
                  active
                    ? "border-primary font-semibold text-foreground"
                    : "border-transparent font-medium text-muted-foreground hover:text-foreground"
                )}
              >
                {item.label}
              </button>
            )
          })}
        </div>
        {!embedded && (
          <a
            href={appPath("/my")}
            target="_blank"
            rel="noreferrer"
            className="pb-2 text-xs font-medium text-primary hover:underline"
          >
            打开会员与积分中心 →
          </a>
        )}
      </div>

      {/* SUBTAB 1: STATS & GRACE WORKER */}
      {subTab === "stats" && (
        <div className="space-y-5">
          <div className="grid gap-3.5 sm:grid-cols-2 lg:grid-cols-4">
            <div className="rounded-[16px] border border-border bg-card p-4">
              <div className="text-xs text-muted-foreground">当前流通总积分</div>
              <div className="mt-1.5 text-2xl font-bold tabular-nums tracking-[-0.025em]">{stats?.total_supply ?? "—"}</div>
              <div className="mt-1 text-[11.5px] text-muted-foreground">
                累计发放 {stats?.total_earned ?? 0} · 消耗 {stats?.total_burned ?? 0}
              </div>
            </div>
            <div className="rounded-[16px] border border-border bg-card p-4">
              <div className="text-xs text-muted-foreground">近 7 天净流动</div>
              <div className="mt-1.5 text-2xl font-bold tabular-nums tracking-[-0.025em]">
                {stats ? `${stats.earned_7d - stats.burned_7d >= 0 ? "+" : ""}${stats.earned_7d - stats.burned_7d}` : "—"}
              </div>
              <div className="mt-1 text-[11.5px] text-muted-foreground">
                发放 +{stats?.earned_7d ?? 0} · 回收 -{stats?.burned_7d ?? 0}
              </div>
            </div>
            <div className="rounded-[16px] border border-border bg-card p-4">
              <div className="text-xs text-muted-foreground">今日签到 / 生效中特权</div>
              <div className="mt-1.5 text-2xl font-bold tabular-nums tracking-[-0.025em]">
                {stats?.today_checkin_count ?? 0} / {stats?.active_temp_perks ?? 0}
              </div>
              <div className="mt-1 text-[11.5px] text-muted-foreground">活跃签到与临时扩容/分组</div>
            </div>
            <div className="rounded-[16px] border border-border bg-card p-4">
              <div className="text-xs text-muted-foreground">宽限扣分中 / 宽限封禁</div>
              <div className="mt-1.5 text-2xl font-bold tabular-nums tracking-[-0.025em]">
                {stats?.grace_deduct_users ?? 0} /{" "}
                <span className="text-destructive">{stats?.grace_banned_users ?? 0}</span>
              </div>
              <div className="mt-1 text-[11.5px] text-muted-foreground">到期满 30 天或扣尽自动封禁</div>
            </div>
          </div>

          {/* Grace Worker Card */}
          <section className="rounded-[18px] border border-border bg-card p-5">
            <div className="flex flex-wrap items-center justify-between gap-3">
              <div>
                <h2 className="text-sm font-semibold flex items-center gap-2">
                  到期宽限扣分与限时特权自动巡检
                  <Badge variant={graceWorker?.running ? "success" : "warning"}>
                    {graceWorker?.running ? "后台运行中" : "未启动"}
                  </Badge>
                </h2>
                <p className="mt-1 text-xs text-muted-foreground">
                  周期：{graceWorker ? `${Math.round(graceWorker.interval_seconds / 60)} 分钟` : "—"} · 已执行{" "}
                  {graceWorker?.run_count ?? 0} 次
                  {graceWorker?.last_run_at ? ` · 上次巡检：${formatDateTime(graceWorker.last_run_at)}` : ""}
                </p>
              </div>
              <div className="flex items-center gap-2">
                <Button type="button" variant="outline" size="sm" onClick={() => void loadStats()} disabled={loadingStats}>
                  <RefreshCw className={cn("h-3.5 w-3.5", loadingStats && "animate-spin")} />
                  刷新
                </Button>
                <Button type="button" size="sm" onClick={() => void handleRunGraceNow()} disabled={runningGrace}>
                  {runningGrace ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Play className="h-3.5 w-3.5" />}
                  立即执行一次巡检
                </Button>
              </div>
            </div>
            {graceWorker?.last_summary?.date && (
              <div className="mt-3 flex flex-wrap gap-4 border-t border-border/70 pt-3 text-xs text-muted-foreground">
                <span>巡检日期：{graceWorker.last_summary.date}</span>
                <span>扫描到期：{graceWorker.last_summary.expired_scanned}</span>
                <span>宽限扣分：{graceWorker.last_summary.grace_deducted}</span>
                <span>预警提醒：{graceWorker.last_summary.grace_warned}</span>
                <span>自动封禁：{graceWorker.last_summary.auto_banned}</span>
                <span>特权回退：{graceWorker.last_summary.temp_perks_reverted}</span>
              </div>
            )}
          </section>

          {/* Breakdown by tx type */}
          <section className="rounded-[18px] border border-border bg-card p-5">
            <h2 className="mb-3 text-sm font-semibold">积分渠道分布汇总</h2>
            {!stats || (stats.by_type ?? []).length === 0 ? (
              <p className="py-6 text-center text-xs text-muted-foreground">暂无流水统计</p>
            ) : (
              <TableWrap>
                <Table>
                  <TableHead>
                    <TableRow>
                      <TableHeaderCell>渠道类型</TableHeaderCell>
                      <TableHeaderCell>流水笔数</TableHeaderCell>
                      <TableHeaderCell>净变动积分</TableHeaderCell>
                    </TableRow>
                  </TableHead>
                  <tbody>
                    {(stats.by_type ?? []).map(row => (
                      <TableRow key={row.type}>
                        <TableCell className="text-xs font-medium">{getWalletTxTypeLabel(row.type)}</TableCell>
                        <TableCell className="font-mono text-xs">{row.count}</TableCell>
                        <TableCell
                          className={cn(
                            "font-mono text-xs font-semibold",
                            row.total_granules >= 0 ? "text-success" : "text-destructive"
                          )}
                        >
                          {row.total_granules > 0 ? `+${row.total_granules}` : row.total_granules}
                        </TableCell>
                      </TableRow>
                    ))}
                  </tbody>
                </Table>
              </TableWrap>
            )}
          </section>
        </div>
      )}

      {/* SUBTAB 2: SHOP ITEMS CRUD */}
      {subTab === "items" && (
        <div className="space-y-4">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div>
              <h2 className="text-sm font-semibold">积分商城商品配置</h2>
              <p className="text-xs text-muted-foreground">
                配置用户在 /my 积分商城可见并兑换的续费天数、并发扩容、分组体验、解封包与邀请码商品。
              </p>
            </div>
            <div className="flex items-center gap-2">
              <Button type="button" variant="outline" size="sm" onClick={() => void handleSeedItems()} disabled={seedingItems}>
                {seedingItems ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Sparkles className="h-3.5 w-3.5" />}
                初始化默认商品
              </Button>
              <Button type="button" size="sm" onClick={openCreateItem}>
                <Plus className="h-3.5 w-3.5" />
                新增积分商品
              </Button>
            </div>
          </div>

          <div className="rounded-[18px] border border-border bg-card overflow-hidden">
            {loadingItems ? (
              <div className="p-8 text-center text-xs text-muted-foreground">加载中…</div>
            ) : items.length === 0 ? (
              <div className="p-8 text-center text-xs text-muted-foreground">
                暂无积分商品，可点击右上角「初始化默认商品」或「新增积分商品」。
              </div>
            ) : (
              <TableWrap>
                <Table>
                  <TableHead>
                    <TableRow>
                      <TableHeaderCell>商品名称</TableHeaderCell>
                      <TableHeaderCell>类型</TableHeaderCell>
                      <TableHeaderCell>积分定价</TableHeaderCell>
                      <TableHeaderCell>权益参数</TableHeaderCell>
                      <TableHeaderCell>已兑 / 库存</TableHeaderCell>
                      <TableHeaderCell>上架</TableHeaderCell>
                      <TableHeaderCell className="text-right">操作</TableHeaderCell>
                    </TableRow>
                  </TableHead>
                  <tbody>
                    {items.map(it => (
                      <TableRow key={it.id}>
                        <TableCell>
                          <div className="flex items-center gap-1.5">
                            <span className="text-xs font-medium">{it.name}</span>
                            {it.badge && <Badge variant="primary" className="text-[10px]">{it.badge}</Badge>}
                          </div>
                          {it.description && (
                            <div className="text-[11px] text-muted-foreground truncate max-w-[220px]">
                              {it.description}
                            </div>
                          )}
                        </TableCell>
                        <TableCell className="text-xs">
                          {SHOP_ITEM_TYPE_META[it.item_type]?.shortLabel || it.item_type}
                        </TableCell>
                        <TableCell className="font-mono text-xs font-semibold">{it.cost_granules}</TableCell>
                        <TableCell className="text-xs text-muted-foreground">
                          {it.item_type === "renew_days" && `+${it.duration_days} 天`}
                          {it.item_type === "ip_boost_temp" && `+${it.ip_delta} IP / ${it.valid_days} 天`}
                          {it.item_type === "ip_boost_perm" && `永久 +${it.ip_delta} IP`}
                          {it.item_type === "group_trial" &&
                            `分组 ${groups.find(g => g.id === it.group_id)?.name || it.group_id || "—"} / ${it.valid_days} 天`}
                          {it.item_type === "unban_pack" && `解封 +${it.duration_days || 3} 天缓冲`}
                          {it.item_type === "invite_code" && `开号 ${it.duration_days || 7} 天`}
                        </TableCell>
                        <TableCell className="font-mono text-xs">
                          {it.sold} / {it.stock > 0 ? it.stock : "∞"}
                        </TableCell>
                        <TableCell>
                          <Switch
                            checked={it.enabled}
                            onCheckedChange={checked => void handleToggleItemEnabled(it, checked)}
                            aria-label={`切换 ${it.name} 上架状态`}
                          />
                        </TableCell>
                        <TableCell className="text-right">
                          <div className="flex items-center justify-end gap-1">
                            <Button type="button" variant="ghost" size="icon-sm" onClick={() => openEditItem(it)}>
                              <Pencil className="h-3.5 w-3.5" />
                            </Button>
                            <Button
                              type="button"
                              variant="ghost"
                              size="icon-sm"
                              className="text-destructive hover:text-destructive"
                              onClick={() => setDeletingItem(it)}
                            >
                              <Trash2 className="h-3.5 w-3.5" />
                            </Button>
                          </div>
                        </TableCell>
                      </TableRow>
                    ))}
                  </tbody>
                </Table>
              </TableWrap>
            )}
          </div>
        </div>
      )}

      {/* SUBTAB 3: AIRDROP & RED PACKETS */}
      {subTab === "campaigns" && (
        <div className="space-y-5">
          <div className="grid gap-4 lg:grid-cols-2">
            {/* Direct Airdrop */}
            <section className="rounded-[18px] border border-border bg-card p-5">
              <h2 className="text-sm font-semibold flex items-center gap-2">
                <Send className="h-4 w-4 text-primary" />
                运营定向空投积分
              </h2>
              <p className="mt-1 text-xs text-muted-foreground">
                支持按单人、指定用户分组或全体有效用户批量直接发放积分并记录流水。
              </p>
              <form onSubmit={handleSendAirdrop} className="mt-4 space-y-3">
                <div className="grid gap-3 sm:grid-cols-2">
                  <div className="space-y-1">
                    <Label htmlFor="ad-scope">发放对象</Label>
                    <Select
                      value={airdropScope}
                      onValueChange={v => setAirdropScope(v as "single" | "group" | "all_active")}
                    >
                      <SelectTrigger id="ad-scope">
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value="single">指定单个用户</SelectItem>
                        <SelectItem value="group">指定用户分组</SelectItem>
                        <SelectItem value="all_active">全体有效账号</SelectItem>
                      </SelectContent>
                    </Select>
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="ad-amount">每人发放积分</Label>
                    <Input
                      id="ad-amount"
                      type="number"
                      min={1}
                      value={airdropAmount}
                      onChange={e => setAirdropAmount(e.target.value)}
                      required
                    />
                  </div>
                </div>

                {airdropScope === "single" && (
                  <div className="space-y-1">
                    <Label htmlFor="ad-user">{embedded ? "Lux 用户名" : "Emby 用户名"}</Label>
                    <Input
                      id="ad-user"
                      value={airdropUserName}
                      onChange={e => setAirdropUserName(e.target.value)}
                      placeholder={`请输入准确 ${embedded ? "Lux" : "Emby"} 用户名`}
                      required
                    />
                  </div>
                )}

                {airdropScope === "group" && (
                  <div className="space-y-1">
                    <Label htmlFor="ad-group">选择用户分组</Label>
                    <Select value={airdropGroupId} onValueChange={setAirdropGroupId}>
                      <SelectTrigger id="ad-group">
                        <SelectValue placeholder="请选择分组" />
                      </SelectTrigger>
                      <SelectContent>
                        {groups.map(g => (
                          <SelectItem key={g.id} value={g.id}>
                            {g.name}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  </div>
                )}

                <div className="space-y-1">
                  <Label htmlFor="ad-note">流水备注</Label>
                  <Input id="ad-note" value={airdropNote} onChange={e => setAirdropNote(e.target.value)} />
                </div>

                <Button type="submit" disabled={sendingAirdrop}>
                  {sendingAirdrop && <Loader2 className="h-4 w-4 animate-spin" />}
                  立即空投发放
                </Button>
              </form>
            </section>

            {/* Create Activity Red Packet */}
            <section className="rounded-[18px] border border-border bg-card p-5">
              <h2 className="text-sm font-semibold flex items-center gap-2">
                <Gift className="h-4 w-4 text-warning" />
                创建活动口令红包
              </h2>
              <p className="mt-1 text-xs text-muted-foreground">
                生成活动口令码发至群组，用户在 /my 输入口令即可领取（每人限领 1 次）。
              </p>
              <form onSubmit={handleCreateAdminRedPacket} className="mt-4 space-y-3">
                <div className="grid gap-3 sm:grid-cols-2">
                  <div className="space-y-1">
                    <Label htmlFor="adm-rp-title">活动标题</Label>
                    <Input id="adm-rp-title" value={rpTitle} onChange={e => setRpTitle(e.target.value)} required />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="adm-rp-code">自定义口令（留空随机）</Label>
                    <Input
                      id="adm-rp-code"
                      value={rpCode}
                      onChange={e => setRpCode(e.target.value)}
                      placeholder="例如 SPRING2026"
                      autoCorrect="off"
                      autoCapitalize="characters"
                    />
                  </div>
                </div>
                <div className="grid gap-3 grid-cols-3">
                  <div className="space-y-1">
                    <Label htmlFor="adm-rp-mode">分配方式</Label>
                    <Select value={rpSplitMode} onValueChange={v => setRpSplitMode(v as "fixed" | "random")}>
                      <SelectTrigger id="adm-rp-mode">
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value="fixed">每人固定</SelectItem>
                        <SelectItem value="random">拼手气总额</SelectItem>
                      </SelectContent>
                    </Select>
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="adm-rp-amt">{rpSplitMode === "fixed" ? "单人积分" : "总积分池"}</Label>
                    <Input
                      id="adm-rp-amt"
                      type="number"
                      min={1}
                      value={rpAmount}
                      onChange={e => setRpAmount(e.target.value)}
                      required
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="adm-rp-claims">总份数</Label>
                    <Input
                      id="adm-rp-claims"
                      type="number"
                      min={1}
                      value={rpMaxClaims}
                      onChange={e => setRpMaxClaims(e.target.value)}
                      required
                    />
                  </div>
                </div>
                <Button type="submit" disabled={creatingRp}>
                  {creatingRp && <Loader2 className="h-4 w-4 animate-spin" />}
                  创建口令红包
                </Button>
              </form>
            </section>
          </div>

          {/* Red Packets List */}
          <section className="rounded-[18px] border border-border bg-card p-5">
            <div className="mb-3 flex items-center justify-between">
              <h2 className="text-sm font-semibold">全部口令红包（含用户自发）</h2>
              <Button type="button" variant="outline" size="xs" onClick={() => void loadRedPackets()}>
                <RefreshCw className={cn("h-3 w-3", loadingRedPackets && "animate-spin")} />
                刷新
              </Button>
            </div>
            {loadingRedPackets ? (
              <div className="h-24 animate-pulse rounded-xl bg-secondary/50" />
            ) : redPackets.length === 0 ? (
              <p className="py-6 text-center text-xs text-muted-foreground">暂无口令红包</p>
            ) : (
              <TableWrap>
                <Table>
                  <TableHead>
                    <TableRow>
                      <TableHeaderCell>口令码</TableHeaderCell>
                      <TableHeaderCell>标题 / 发起人</TableHeaderCell>
                      <TableHeaderCell>领取进度</TableHeaderCell>
                      <TableHeaderCell>剩余积分</TableHeaderCell>
                      <TableHeaderCell>状态</TableHeaderCell>
                      <TableHeaderCell>启用</TableHeaderCell>
                    </TableRow>
                  </TableHead>
                  <tbody>
                    {redPackets.map(cp => {
                      const st = deriveCouponStatus(cp)
                      return (
                        <TableRow key={cp.id}>
                          <TableCell className="font-mono text-xs">
                            <div className="flex items-center gap-1.5">
                              <span>{cp.code}</span>
                              <button
                                type="button"
                                onClick={() => void handleCopy(`adm_cp_${cp.id}`, cp.code, "红包口令")}
                                className="text-muted-foreground hover:text-foreground cursor-pointer"
                                aria-label="复制口令"
                              >
                                {copiedKey === `adm_cp_${cp.id}` ? (
                                  <Check className="h-3.5 w-3.5 text-success" />
                                ) : (
                                  <Copy className="h-3.5 w-3.5" />
                                )}
                              </button>
                            </div>
                          </TableCell>
                          <TableCell>
                            <div className="text-xs font-medium">{cp.title}</div>
                            <div className="text-[11px] text-muted-foreground">
                              {cp.creator_type === "admin" ? "管理员活动" : `用户 @${cp.creator_name}`}
                            </div>
                          </TableCell>
                          <TableCell className="font-mono text-xs">
                            {cp.claimed_count} / {cp.max_claims}
                          </TableCell>
                          <TableCell className="font-mono text-xs">
                            {cp.remaining_granules} / {cp.total_granules}
                          </TableCell>
                          <TableCell>
                            <Badge variant={st.code === "active" ? "success" : "default"}>{st.label}</Badge>
                          </TableCell>
                          <TableCell>
                            <Switch
                              checked={cp.enabled}
                              onCheckedChange={checked => void handleToggleRedPacket(cp, checked)}
                              aria-label={`切换 ${cp.code} 启用状态`}
                            />
                          </TableCell>
                        </TableRow>
                      )
                    })}
                  </tbody>
                </Table>
              </TableWrap>
            )}
          </section>
        </div>
      )}

      {/* SUBTAB 4: REDEEMS */}
      {subTab === "redeems" && (
        <section className="rounded-[18px] border border-border bg-card p-5 space-y-4">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <SegmentedControl<string>
              value={redeemsStatus}
              onChange={v => {
                setRedeemsStatus(v)
                setRedeemsPage(1)
              }}
              options={[
                { value: "all", label: "全部" },
                { value: "active", label: "生效中特权" },
                { value: "done", label: "已完成" },
                { value: "reverted", label: "已到期回退" },
              ]}
            />
            <Button type="button" variant="outline" size="xs" onClick={() => void loadRedeems()}>
              <RefreshCw className={cn("h-3 w-3", loadingRedeems && "animate-spin")} />
              刷新
            </Button>
          </div>

          {loadingRedeems ? (
            <div className="h-32 animate-pulse rounded-xl bg-secondary/50" />
          ) : redeems.length === 0 ? (
            <p className="py-8 text-center text-xs text-muted-foreground">暂无兑换记录</p>
          ) : (
            <TableWrap>
              <Table>
                <TableHead>
                  <TableRow>
                    <TableHeaderCell>用户</TableHeaderCell>
                    <TableHeaderCell>兑换商品</TableHeaderCell>
                    <TableHeaderCell>消耗积分</TableHeaderCell>
                    <TableHeaderCell>发放结果</TableHeaderCell>
                    <TableHeaderCell>状态</TableHeaderCell>
                    <TableHeaderCell>兑换时间</TableHeaderCell>
                  </TableRow>
                </TableHead>
                <tbody>
                  {redeems.map(ord => (
                    <TableRow key={ord.id}>
                      <TableCell className="font-mono text-xs">{ord.emby_user_name}</TableCell>
                      <TableCell>
                        <div className="text-xs font-medium">{ord.item_name}</div>
                        <div className="text-[11px] text-muted-foreground">
                          {SHOP_ITEM_TYPE_META[ord.item_type]?.shortLabel || ord.item_type}
                        </div>
                      </TableCell>
                      <TableCell className="font-mono text-xs font-semibold">-{ord.cost_granules}</TableCell>
                      <TableCell className="text-xs text-muted-foreground max-w-[260px]">
                        <div>{ord.result_summary || "—"}</div>
                        {ord.expires_at && (
                          <div className="font-mono text-[11px]">到期：{formatDateTime(ord.expires_at)}</div>
                        )}
                      </TableCell>
                      <TableCell>
                        <Badge
                          variant={
                            ord.status === "active"
                              ? "primary"
                              : ord.status === "done"
                                ? "success"
                                : "default"
                          }
                        >
                          {ord.status === "active"
                            ? "生效中"
                            : ord.status === "done"
                              ? "已完成"
                              : "已回退"}
                        </Badge>
                      </TableCell>
                      <TableCell className="font-mono text-[11px] text-muted-foreground">
                        {formatDateTime(ord.created_at)}
                      </TableCell>
                    </TableRow>
                  ))}
                </tbody>
              </Table>
            </TableWrap>
          )}

          {redeemsTotal > 0 && (
            <Pagination
              page={redeemsPage}
              totalPages={totalRedeemPages}
              totalItems={redeemsTotal}
              pageSize={redeemsPageSize}
              pageSizeOptions={[10, 20, 50]}
              onPageChange={setRedeemsPage}
              onPageSizeChange={sz => {
                setRedeemsPageSize(sz)
                setRedeemsPage(1)
              }}
            />
          )}
        </section>
      )}

      {/* SUBTAB 5: TRANSACTIONS */}
      {subTab === "transactions" && (
        <section className="rounded-[18px] border border-border bg-card p-5 space-y-4">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <form
              className="flex flex-wrap items-center gap-2"
              onSubmit={e => {
                e.preventDefault()
                setTxPage(1)
                setTxUserFilter(txUserDraft.trim())
              }}
            >
              <Input
                value={txUserDraft}
                onChange={e => setTxUserDraft(e.target.value)}
                placeholder={embedded ? "按用户 ID 筛选…" : "按 Emby 用户 ID 筛选…"}
                className="w-52"
                aria-label="按用户 ID 筛选积分流水"
              />
              <Select
                value={txTypeFilter}
                onValueChange={v => {
                  setTxTypeFilter(v)
                  setTxPage(1)
                }}
              >
                <SelectTrigger className="w-40" aria-label="按变动类型筛选积分流水">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="all">全部变动类型</SelectItem>
                  {Object.entries(WALLET_TX_TYPE_LABELS).map(([key, label]) => (
                    <SelectItem key={key} value={key}>
                      {label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              <Button type="submit" size="xs" variant="outline">
                查询
              </Button>
              {(txUserFilter || txTypeFilter !== "all") && (
                <Button
                  type="button"
                  size="xs"
                  variant="ghost"
                  onClick={() => {
                    setTxUserDraft("")
                    setTxUserFilter("")
                    setTxTypeFilter("all")
                    setTxPage(1)
                  }}
                >
                  重置
                </Button>
              )}
            </form>
            <Button type="button" variant="outline" size="xs" onClick={() => void loadTransactions()}>
              <RefreshCw className={cn("h-3 w-3", loadingTx && "animate-spin")} />
              刷新
            </Button>
          </div>

          {loadingTx ? (
            <div className="h-32 animate-pulse rounded-xl bg-secondary/50" />
          ) : transactions.length === 0 ? (
            <p className="py-8 text-center text-xs text-muted-foreground">暂无积分流水记录</p>
          ) : (
            <TableWrap>
              <Table>
                <TableHead>
                  <TableRow>
                    <TableHeaderCell>用户</TableHeaderCell>
                    <TableHeaderCell>变动类型</TableHeaderCell>
                    <TableHeaderCell>积分变动</TableHeaderCell>
                    <TableHeaderCell>变动后余额</TableHeaderCell>
                    <TableHeaderCell>备注与操作人</TableHeaderCell>
                    <TableHeaderCell>时间</TableHeaderCell>
                  </TableRow>
                </TableHead>
                <tbody>
                  {transactions.map(tx => (
                    <TableRow key={tx.id}>
                      <TableCell>
                        <div className="text-xs font-medium">{tx.emby_user_name || "—"}</div>
                        <div className="font-mono text-[10.5px] text-muted-foreground">{tx.emby_user_id}</div>
                      </TableCell>
                      <TableCell className="text-xs">{getWalletTxTypeLabel(tx.type)}</TableCell>
                      <TableCell
                        className={cn(
                          "font-mono text-xs font-semibold tabular-nums",
                          tx.amount_granules >= 0 ? "text-success" : "text-destructive"
                        )}
                      >
                        {formatGranulesDelta(tx.amount_granules)}
                      </TableCell>
                      <TableCell className="font-mono text-xs tabular-nums">
                        {tx.balance_after.toLocaleString("zh-CN")}
                      </TableCell>
                      <TableCell className="text-xs text-muted-foreground max-w-[280px]">
                        <div>{tx.note || "—"}</div>
                        {tx.operator && <div className="text-[11px] opacity-80">操作人：{tx.operator}</div>}
                      </TableCell>
                      <TableCell className="font-mono text-[11px] text-muted-foreground">
                        {formatDateTime(tx.created_at)}
                      </TableCell>
                    </TableRow>
                  ))}
                </tbody>
              </Table>
            </TableWrap>
          )}

          {txTotal > 0 && (
            <Pagination
              page={txPage}
              totalPages={totalTxPages}
              totalItems={txTotal}
              pageSize={txPageSize}
              pageSizeOptions={[10, 20, 50]}
              onPageChange={setTxPage}
              onPageSizeChange={sz => {
                setTxPageSize(sz)
                setTxPage(1)
              }}
            />
          )}
        </section>
      )}

      {/* SUBTAB 6: ECONOMY SETTINGS */}
      {subTab === "settings" && (
        <section className="rounded-[18px] border border-border bg-card p-5">
          {loadingSettings || !settings ? (
            <div className="py-10 text-center text-xs text-muted-foreground">加载积分规则配置中…</div>
          ) : (
            <form onSubmit={handleSaveSettings} className="space-y-6">
              <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border pb-4">
                <div>
                  <h2 className="text-sm font-semibold flex items-center gap-2">
                    <Coins className="h-4 w-4 text-warning" />
                    积分经济与签到规则配置
                  </h2>
                  <p className="mt-0.5 text-xs text-muted-foreground">
                    所有变动即时生效；严格无看剧刷分通道，仅支持签到、消费返利、邀请首单返利与空投红包。
                  </p>
                </div>
                <div className="flex items-center gap-2.5">
                  <Label htmlFor="econ-enabled" className="text-xs">
                    启用积分系统
                  </Label>
                  <Switch
                    id="econ-enabled"
                    checked={settings.enabled}
                    onCheckedChange={checked => patchSetting("enabled", checked)}
                  />
                </div>
              </div>

              {/* Section 1: Rate & Discount */}
              <div className="space-y-3">
                <h3 className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">
                  汇率、消费返积分与现金抵扣
                </h3>
                <div className="grid gap-3.5 sm:grid-cols-2 lg:grid-cols-4">
                  <div className="space-y-1">
                    <Label htmlFor="set-ppy">积分汇率（积分 / ¥1）</Label>
                    <Input
                      id="set-ppy"
                      type="number"
                      min={1}
                      value={settings.points_per_yuan}
                      onChange={e => patchSetting("points_per_yuan", Math.max(1, Number(e.target.value) || 1))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-max-disc">现金抵扣上限（% ≤ 50）</Label>
                    <Input
                      id="set-max-disc"
                      type="number"
                      min={0}
                      max={50}
                      value={settings.max_points_discount_pct}
                      onChange={e =>
                        patchSetting("max_points_discount_pct", Math.min(50, Math.max(0, Number(e.target.value) || 0)))
                      }
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-cashback">消费返积分比例（%）</Label>
                    <Input
                      id="set-cashback"
                      type="number"
                      min={0}
                      max={100}
                      value={settings.cashback_rate_pct}
                      onChange={e => patchSetting("cashback_rate_pct", Math.max(0, Number(e.target.value) || 0))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-invite-pct">邀请首单返利比例（%）</Label>
                    <Input
                      id="set-invite-pct"
                      type="number"
                      min={0}
                      max={100}
                      value={settings.invite_first_pay_pct}
                      onChange={e => patchSetting("invite_first_pay_pct", Math.max(0, Number(e.target.value) || 0))}
                    />
                  </div>
                </div>
              </div>

              {/* Section 2: Checkin */}
              <div className="space-y-3 border-t border-border/70 pt-4">
                <h3 className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">
                  每日签到与连签里程碑
                </h3>
                <div className="grid gap-3.5 sm:grid-cols-2 lg:grid-cols-3">
                  <div className="space-y-1">
                    <Label htmlFor="set-ck-min">单次签到最低积分</Label>
                    <Input
                      id="set-ck-min"
                      type="number"
                      min={1}
                      value={settings.checkin_base_min}
                      onChange={e => patchSetting("checkin_base_min", Math.max(1, Number(e.target.value) || 1))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-ck-max">单次签到最高积分</Label>
                    <Input
                      id="set-ck-max"
                      type="number"
                      min={1}
                      value={settings.checkin_base_max}
                      onChange={e => patchSetting("checkin_base_max", Math.max(1, Number(e.target.value) || 1))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-ck-vip">有效会员倍率（如 1.5）</Label>
                    <Input
                      id="set-ck-vip"
                      type="number"
                      step="0.1"
                      min={1}
                      max={5}
                      value={settings.checkin_vip_multiplier}
                      onChange={e => patchSetting("checkin_vip_multiplier", Math.max(1, Number(e.target.value) || 1))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-ck-7">连签 7 天额外奖</Label>
                    <Input
                      id="set-ck-7"
                      type="number"
                      min={0}
                      value={settings.checkin_streak_7_bonus}
                      onChange={e => patchSetting("checkin_streak_7_bonus", Math.max(0, Number(e.target.value) || 0))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-ck-14">连签 14 天额外奖</Label>
                    <Input
                      id="set-ck-14"
                      type="number"
                      min={0}
                      value={settings.checkin_streak_14_bonus}
                      onChange={e => patchSetting("checkin_streak_14_bonus", Math.max(0, Number(e.target.value) || 0))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-ck-30">连签 30 天额外奖</Label>
                    <Input
                      id="set-ck-30"
                      type="number"
                      min={0}
                      value={settings.checkin_streak_30_bonus}
                      onChange={e => patchSetting("checkin_streak_30_bonus", Math.max(0, Number(e.target.value) || 0))}
                    />
                  </div>
                </div>
              </div>

              {/* Section 3: Grace & Unban */}
              <div className="space-y-3 border-t border-border/70 pt-4">
                <h3 className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">
                  到期宽限扣分与自助解封
                </h3>
                <div className="grid gap-3.5 sm:grid-cols-2 lg:grid-cols-5">
                  <div className="space-y-1">
                    <Label htmlFor="set-grace-cost">每日宽限扣分</Label>
                    <Input
                      id="set-grace-cost"
                      type="number"
                      min={0}
                      value={settings.daily_grace_cost}
                      onChange={e => patchSetting("daily_grace_cost", Math.max(0, Number(e.target.value) || 0))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-grace-max">最大宽限天数</Label>
                    <Input
                      id="set-grace-max"
                      type="number"
                      min={1}
                      max={90}
                      value={settings.max_grace_days}
                      onChange={e => patchSetting("max_grace_days", Math.max(1, Number(e.target.value) || 1))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-grace-warn">封禁预警起始天</Label>
                    <Input
                      id="set-grace-warn"
                      type="number"
                      min={1}
                      value={settings.grace_warn_day}
                      onChange={e => patchSetting("grace_warn_day", Math.max(1, Number(e.target.value) || 1))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-unban-cost">自助解封积分</Label>
                    <Input
                      id="set-unban-cost"
                      type="number"
                      min={1}
                      value={settings.unban_cost}
                      onChange={e => patchSetting("unban_cost", Math.max(1, Number(e.target.value) || 1))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-unban-buf">解封赠送缓冲天数</Label>
                    <Input
                      id="set-unban-buf"
                      type="number"
                      min={0}
                      value={settings.unban_buffer_days}
                      onChange={e => patchSetting("unban_buffer_days", Math.max(0, Number(e.target.value) || 0))}
                    />
                  </div>
                </div>
              </div>

              {/* Section 4: User Red Packet & Personal Invite */}
              <div className="space-y-3 border-t border-border/70 pt-4">
                <h3 className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">
                  用户红包与个人邀请码
                </h3>
                <div className="grid gap-3.5 sm:grid-cols-2 lg:grid-cols-5 items-end">
                  <div className="flex items-center justify-between rounded-xl border border-border px-3 py-2">
                    <Label htmlFor="set-user-rp" className="text-xs">
                      允许用户发红包
                    </Label>
                    <Switch
                      id="set-user-rp"
                      checked={settings.user_redpacket_enabled}
                      onCheckedChange={checked => patchSetting("user_redpacket_enabled", checked)}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-rp-fee">用户发红包手续费 (%)</Label>
                    <Input
                      id="set-rp-fee"
                      type="number"
                      min={0}
                      max={30}
                      value={settings.user_redpacket_fee_pct}
                      onChange={e => patchSetting("user_redpacket_fee_pct", Math.max(0, Number(e.target.value) || 0))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-inv-cost">个人邀请码积分价</Label>
                    <Input
                      id="set-inv-cost"
                      type="number"
                      min={0}
                      value={settings.invite_code_cost}
                      onChange={e => patchSetting("invite_code_cost", Math.max(0, Number(e.target.value) || 0))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-inv-days">受邀开号赠送天数</Label>
                    <Input
                      id="set-inv-days"
                      type="number"
                      min={1}
                      value={settings.invite_code_account_days}
                      onChange={e => patchSetting("invite_code_account_days", Math.max(1, Number(e.target.value) || 1))}
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="set-inv-exp">邀请码有效小时</Label>
                    <Input
                      id="set-inv-exp"
                      type="number"
                      min={1}
                      value={settings.invite_code_expire_hours}
                      onChange={e => patchSetting("invite_code_expire_hours", Math.max(1, Number(e.target.value) || 1))}
                    />
                  </div>
                </div>
              </div>

              <div className="flex justify-end border-t border-border pt-4">
                <Button type="submit" disabled={savingSettings}>
                  {savingSettings ? <Loader2 className="h-4 w-4 animate-spin" /> : <Save className="h-4 w-4" />}
                  保存积分规则配置
                </Button>
              </div>
            </form>
          )}
        </section>
      )}

      {/* Shop Item Editor Dialog */}
      <Dialog open={editorOpen} onOpenChange={setEditorOpen}>
        <DialogContent className="max-w-lg max-h-[88dvh] overflow-y-auto">
          <DialogHeader>
            <DialogTitle>{editingItem ? "编辑积分商品" : "新增积分商品"}</DialogTitle>
            <DialogDescription>
              配置积分兑换商品类型与发放参数，保存后立即同步至 /my 积分商城。
            </DialogDescription>
          </DialogHeader>
          <form onSubmit={handleSaveItem} className="space-y-3.5">
            <div className="grid gap-3 sm:grid-cols-2">
              <div className="space-y-1">
                <Label htmlFor="pi-name">商品名称</Label>
                <Input
                  id="pi-name"
                  value={itemForm.name}
                  onChange={e => setItemForm(f => ({ ...f, name: e.target.value }))}
                  required
                />
              </div>
              <div className="space-y-1">
                <Label htmlFor="pi-type">商品类型</Label>
                <Select
                  value={itemForm.item_type}
                  onValueChange={v => setItemForm(f => ({ ...f, item_type: v as PointsShopItemType }))}
                >
                  <SelectTrigger id="pi-type">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    {(Object.keys(SHOP_ITEM_TYPE_META) as PointsShopItemType[]).map(t => (
                      <SelectItem key={t} value={t}>
                        {SHOP_ITEM_TYPE_META[t].label}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
            </div>

            <div className="grid gap-3 grid-cols-3">
              <div className="space-y-1">
                <Label htmlFor="pi-cost">积分定价</Label>
                <Input
                  id="pi-cost"
                  type="number"
                  min={1}
                  value={itemForm.cost_granules}
                  onChange={e => setItemForm(f => ({ ...f, cost_granules: Math.max(1, Number(e.target.value) || 1) }))}
                  required
                />
              </div>
              <div className="space-y-1">
                <Label htmlFor="pi-stock">库存（0 无限）</Label>
                <Input
                  id="pi-stock"
                  type="number"
                  min={0}
                  value={itemForm.stock}
                  onChange={e => setItemForm(f => ({ ...f, stock: Math.max(0, Number(e.target.value) || 0) }))}
                />
              </div>
              <div className="space-y-1">
                <Label htmlFor="pi-limit">每人限兑（0 不限）</Label>
                <Input
                  id="pi-limit"
                  type="number"
                  min={0}
                  value={itemForm.per_user_limit}
                  onChange={e => setItemForm(f => ({ ...f, per_user_limit: Math.max(0, Number(e.target.value) || 0) }))}
                />
              </div>
            </div>

            {/* Type-specific fields */}
            {(itemForm.item_type === "renew_days" ||
              itemForm.item_type === "unban_pack" ||
              itemForm.item_type === "invite_code") && (
              <div className="space-y-1">
                <Label htmlFor="pi-dur">
                  {itemForm.item_type === "renew_days"
                    ? "续费天数"
                    : itemForm.item_type === "unban_pack"
                      ? "解封赠送缓冲天数"
                      : "邀请开号初始天数"}
                </Label>
                <Input
                  id="pi-dur"
                  type="number"
                  min={1}
                  value={itemForm.duration_days}
                  onChange={e => setItemForm(f => ({ ...f, duration_days: Math.max(1, Number(e.target.value) || 1) }))}
                />
              </div>
            )}

            {(itemForm.item_type === "ip_boost_temp" || itemForm.item_type === "ip_boost_perm") && (
              <div className="grid gap-3 sm:grid-cols-2">
                <div className="space-y-1">
                  <Label htmlFor="pi-ip">并发 IP 增量（+N）</Label>
                  <Input
                    id="pi-ip"
                    type="number"
                    min={1}
                    value={itemForm.ip_delta}
                    onChange={e => setItemForm(f => ({ ...f, ip_delta: Math.max(1, Number(e.target.value) || 1) }))}
                  />
                </div>
                {itemForm.item_type === "ip_boost_temp" && (
                  <div className="space-y-1">
                    <Label htmlFor="pi-valid">临时有效天数</Label>
                    <Input
                      id="pi-valid"
                      type="number"
                      min={1}
                      value={itemForm.valid_days}
                      onChange={e => setItemForm(f => ({ ...f, valid_days: Math.max(1, Number(e.target.value) || 1) }))}
                    />
                  </div>
                )}
              </div>
            )}

            {itemForm.item_type === "group_trial" && (
              <div className="grid gap-3 sm:grid-cols-2">
                <div className="space-y-1">
                  <Label htmlFor="pi-group">体验目标用户组</Label>
                  <Select
                    value={itemForm.group_id}
                    onValueChange={v => setItemForm(f => ({ ...f, group_id: v }))}
                  >
                    <SelectTrigger id="pi-group">
                      <SelectValue placeholder="请选择分组" />
                    </SelectTrigger>
                    <SelectContent>
                      {groups.map(g => (
                        <SelectItem key={g.id} value={g.id}>
                          {g.name}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>
                <div className="space-y-1">
                  <Label htmlFor="pi-gvalid">体验天数</Label>
                  <Input
                    id="pi-gvalid"
                    type="number"
                    min={1}
                    value={itemForm.valid_days}
                    onChange={e => setItemForm(f => ({ ...f, valid_days: Math.max(1, Number(e.target.value) || 1) }))}
                  />
                </div>
              </div>
            )}

            <div className="grid gap-3 sm:grid-cols-2">
              <div className="space-y-1">
                <Label htmlFor="pi-badge">角标标签（选填）</Label>
                <Input
                  id="pi-badge"
                  value={itemForm.badge}
                  onChange={e => setItemForm(f => ({ ...f, badge: e.target.value }))}
                  placeholder="例如 热门 / 限时"
                />
              </div>
              <div className="space-y-1">
                <Label htmlFor="pi-sort">排序权重（小靠前）</Label>
                <Input
                  id="pi-sort"
                  type="number"
                  value={itemForm.sort_order}
                  onChange={e => setItemForm(f => ({ ...f, sort_order: Number(e.target.value) || 0 }))}
                />
              </div>
            </div>

            <div className="space-y-1">
              <Label htmlFor="pi-desc">商品简介</Label>
              <Input
                id="pi-desc"
                value={itemForm.description}
                onChange={e => setItemForm(f => ({ ...f, description: e.target.value }))}
              />
            </div>

            <div className="space-y-1">
              <Label htmlFor="pi-feats">卖点说明（每行一条）</Label>
              <textarea
                id="pi-feats"
                rows={3}
                value={itemFeaturesDraft}
                onChange={e => setItemFeaturesDraft(e.target.value)}
                className="w-full rounded-xl border border-input bg-background px-3 py-2 text-xs text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring"
              />
            </div>

            <div className="flex items-center justify-between pt-1">
              <Label htmlFor="pi-enabled" className="text-xs">
                立即上架到 /my 积分商城
              </Label>
              <Switch
                id="pi-enabled"
                checked={itemForm.enabled}
                onCheckedChange={checked => setItemForm(f => ({ ...f, enabled: checked }))}
              />
            </div>

            <DialogFooter>
              <Button type="button" variant="outline" onClick={() => setEditorOpen(false)} disabled={savingItem}>
                取消
              </Button>
              <Button type="submit" disabled={savingItem}>
                {savingItem && <Loader2 className="h-4 w-4 animate-spin" />}
                保存商品
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>

      {/* Delete Confirm Dialog */}
      <Dialog open={Boolean(deletingItem)} onOpenChange={open => !open && setDeletingItem(null)}>
        <DialogContent className="max-w-sm">
          <DialogHeader>
            <DialogTitle>确认删除积分商品？</DialogTitle>
            <DialogDescription>
              商品「{deletingItem?.name}」将被删除，不影响历史兑换记录与生效中的特权。
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => setDeletingItem(null)} disabled={deletingBusy}>
              取消
            </Button>
            <Button
              type="button"
              variant="destructive"
              onClick={() => void handleConfirmDeleteItem()}
              disabled={deletingBusy}
            >
              {deletingBusy && <Loader2 className="h-4 w-4 animate-spin" />}
              确认删除
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  )
}
