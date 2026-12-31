import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { Link } from "react-router-dom"
import {
  AlertCircle,
  AlertTriangle,
  ArrowLeft,
  CalendarCheck,
  Check,
  Coins,
  Copy,
  CreditCard,
  Eye,
  EyeOff,
  Flame,
  Gift,
  Heart,
  History,
  Loader2,
  LogOut,
  Moon,
  Receipt,
  RefreshCw,
  ShieldAlert,
  ShieldCheck,
  ShoppingBag,
  Sparkles,
  Sun,
  Ticket,
  UserPlus,
  Users,
} from "lucide-react"
import { HexgateLogo } from "@/components/HexgateLogo"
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
import { Table, TableCell, TableHead, TableHeaderCell, TableRow, TableWrap } from "@/components/ui/table"
import {
  claimMyCoupon,
  clearUserToken,
  createMyInvite,
  createMyRedPacket,
  doMyCheckin,
  doMySelfUnban,
  fetchMyCoupons,
  fetchMyInvites,
  fetchMyOrders,
  fetchMyProfile,
  fetchMyShop,
  fetchMyTransactions,
  getUserToken,
  loginMyPortal,
  redeemMyShopItem,
  type CheckinResult,
  type MyCashOrder,
  type MyPortalProfile,
  type MyShopItem,
  type PointsCoupon,
  type PointsRedeemOrder,
  type PointsShopItemType,
  type UserInviteSummary,
  type WalletTransaction,
} from "@/lib/economy"
import { DISPLAY_STATUS_LABELS, formatDateOnly, formatDateTime, formatYuan, type DisplayStatus } from "@/lib/payment"
import { useTheme } from "@/lib/theme"
import { useToast } from "@/lib/toast"
import { cn, copyText, isEmbeddedBase, isEmbeddedInLux, logoutEmbeddedLux } from "@/lib/utils"
import {
  WALLET_TX_TYPE_LABELS,
  computeGraceProgress,
  computeUserRedPacketCost,
  deriveCouponStatus,
  formatGranulesDelta,
  getShopItemTypeMeta,
  getWalletTxTypeLabel,
} from "@/pages/economyData"

import MyMediaRequestsSection from "@/pages/MyMediaRequestsSection"

type PortalTab = "overview" | "requests" | "shop" | "invites" | "coupons" | "transactions" | "orders"

const NAV_ITEMS: { id: PortalTab; label: string; icon: typeof CalendarCheck }[] = [
  { id: "overview", label: "概览与签到", icon: CalendarCheck },
  { id: "requests", label: "我的求片", icon: Heart },
  { id: "shop", label: "积分商城", icon: ShoppingBag },
  { id: "invites", label: "我的邀请", icon: UserPlus },
  { id: "coupons", label: "口令红包", icon: Gift },
  { id: "transactions", label: "积分明细", icon: History },
  { id: "orders", label: "我的订单", icon: Receipt },
]

export default function MyPortalPage({ embeddedInLuxShell = false }: { embeddedInLuxShell?: boolean } = {}) {
  const { toast } = useToast()
  const { colorMode, setColorMode } = useTheme()
  const isDark =
    colorMode === "dark" ||
    (colorMode === "system" &&
      typeof window !== "undefined" &&
      window.matchMedia("(prefers-color-scheme: dark)").matches)

  // Auth & Profile state
  const embedded = isEmbeddedBase()
  const brand = embedded || embeddedInLuxShell || isEmbeddedInLux() ? "Lux" : "Emby"
  const [hasToken, setHasToken] = useState<boolean>(() => embedded || Boolean(getUserToken()))
  const [profile, setProfile] = useState<MyPortalProfile | null>(null)
  const [loadingProfile, setLoadingProfile] = useState<boolean>(() => embedded || Boolean(getUserToken()))
  const [profileError, setProfileError] = useState("")

  // Login form state
  const [loginUsername, setLoginUsername] = useState("")
  const [loginPassword, setLoginPassword] = useState("")
  const [showPassword, setShowPassword] = useState(false)
  const [loginTouched, setLoginTouched] = useState<{ username?: boolean; password?: boolean }>({})
  const [loginError, setLoginError] = useState("")
  const [loggingIn, setLoggingIn] = useState(false)
  const loginUsernameRef = useRef<HTMLInputElement>(null)
  const loginPasswordRef = useRef<HTMLInputElement>(null)

  // Active section tab
  const [activeTab, setActiveTab] = useState<PortalTab>("overview")
  const portalNavRef = useRef<HTMLElement>(null)
  const [copiedKey, setCopiedKey] = useState("")

  useEffect(() => {
    const raf = window.requestAnimationFrame(() => {
      const nav = portalNavRef.current
      if (!nav || nav.scrollWidth <= nav.clientWidth + 2) return
      const activeEl = nav.querySelector<HTMLElement>('[aria-current="page"]')
      if (!activeEl) return
      const nRect = nav.getBoundingClientRect()
      const aRect = activeEl.getBoundingClientRect()
      const targetLeft = nav.scrollLeft + (aRect.left - nRect.left) - (nav.clientWidth - aRect.width) / 2
      const clamped = Math.max(0, Math.min(nav.scrollWidth - nav.clientWidth, targetLeft))
      if (typeof nav.scrollTo === "function") {
        nav.scrollTo({ left: clamped, behavior: "auto" })
      } else {
        nav.scrollLeft = clamped
      }
    })
    return () => window.cancelAnimationFrame(raf)
  }, [activeTab])

  // Overview actions
  const [checkingIn, setCheckingIn] = useState(false)
  const [lastCheckin, setLastCheckin] = useState<CheckinResult | null>(null)
  const [unbanConfirmOpen, setUnbanConfirmOpen] = useState(false)
  const [unbanBusy, setUnbanBusy] = useState(false)

  // Shop tab state
  const [shopItems, setShopItems] = useState<MyShopItem[]>([])
  const [loadingShop, setLoadingShop] = useState(false)
  const [shopFilter, setShopFilter] = useState<string>("all")
  const [confirmItem, setConfirmItem] = useState<MyShopItem | null>(null)
  const [redeeming, setRedeeming] = useState(false)
  const [redeemedInviteUrl, setRedeemedInviteUrl] = useState("")

  // Invites tab state
  const [invites, setInvites] = useState<UserInviteSummary[]>([])
  const [totalRebate, setTotalRebate] = useState(0)
  const [inviteCost, setInviteCost] = useState(0)
  const [inviteAccountDays, setInviteAccountDays] = useState(0)
  const [inviteRebatePct, setInviteRebatePct] = useState(10)
  const [loadingInvites, setLoadingInvites] = useState(false)
  const [creatingInvite, setCreatingInvite] = useState(false)
  const [latestInviteUrl, setLatestInviteUrl] = useState("")

  // Coupons tab state
  const [claimCode, setClaimCode] = useState("")
  const [claimingCoupon, setClaimingCoupon] = useState(false)
  const [myCoupons, setMyCoupons] = useState<PointsCoupon[]>([])
  const [loadingCoupons, setLoadingCoupons] = useState(false)
  const [rpTitle, setRpTitle] = useState("分享一点积分")
  const [rpSplitMode, setRpSplitMode] = useState<"random" | "fixed">("random")
  const [rpTotal, setRpTotal] = useState("50")
  const [rpMaxClaims, setRpMaxClaims] = useState("5")
  const [rpExpireHours, setRpExpireHours] = useState("48")
  const [rpNote, setRpNote] = useState("")
  const [creatingRp, setCreatingRp] = useState(false)

  // Transactions tab state
  const [txRows, setTxRows] = useState<WalletTransaction[]>([])
  const [txTotal, setTxTotal] = useState(0)
  const [txPage, setTxPage] = useState(1)
  const [txPageSize, setTxPageSize] = useState(20)
  const [txType, setTxType] = useState("all")
  const [loadingTx, setLoadingTx] = useState(false)

  // Orders tab state
  const [orderSubTab, setOrderSubTab] = useState<"cash" | "redeem">("cash")
  const [cashOrders, setCashOrders] = useState<MyCashOrder[]>([])
  const [redeemOrders, setRedeemOrders] = useState<PointsRedeemOrder[]>([])
  const [loadingOrders, setLoadingOrders] = useState(false)

  const handleCopy = async (key: string, text: string, label: string) => {
    try {
      await copyText(text)
      setCopiedKey(key)
      toast({ text: `${label}已复制`, variant: "success" })
      window.setTimeout(() => setCopiedKey(curr => (curr === key ? "" : curr)), 1800)
    } catch {
      toast({ text: "复制失败，请手动选中复制", variant: "error" })
    }
  }

  const handleLogout = useCallback(() => {
    clearUserToken()
    setHasToken(false)
    setProfile(null)
    setLastCheckin(null)
    setShopItems([])
    setInvites([])
    setMyCoupons([])
    setTxRows([])
    setCashOrders([])
    setRedeemOrders([])
    setLoginPassword("")
    setLoginError("")
    if (embedded) {
      void logoutEmbeddedLux()
    }
  }, [embedded])

  const loadProfile = useCallback(async () => {
    setLoadingProfile(true)
    setProfileError("")
    try {
      const data = await fetchMyProfile()
      setProfile(data)
    } catch (err) {
      if (embedded) {
        const msg = err instanceof Error ? err.message : ""
        if (msg.includes("401") || msg.includes("未授权") || msg.includes("未登录")) {
          window.location.replace("/")
          return
        }
        setProfileError(msg || "加载个人资料失败")
      } else if (!getUserToken()) {
        setHasToken(false)
        setProfile(null)
      } else {
        setProfileError(err instanceof Error ? err.message : "加载个人资料失败")
      }
    } finally {
      setLoadingProfile(false)
    }
  }, [embedded])

  const loadShop = useCallback(async () => {
    setLoadingShop(true)
    try {
      const items = await fetchMyShop()
      setShopItems(items)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载积分商城失败", variant: "error" })
    } finally {
      setLoadingShop(false)
    }
  }, [toast])

  const loadInvites = useCallback(async () => {
    setLoadingInvites(true)
    try {
      const res = await fetchMyInvites()
      setInvites(res.data || [])
      setTotalRebate(res.total_rebate_granules || 0)
      setInviteCost(res.invite_code_cost || 0)
      setInviteAccountDays(res.invite_code_account_days || 0)
      setInviteRebatePct(res.invite_first_pay_pct || 10)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载邀请记录失败", variant: "error" })
    } finally {
      setLoadingInvites(false)
    }
  }, [toast])

  const loadCoupons = useCallback(async () => {
    setLoadingCoupons(true)
    try {
      const rows = await fetchMyCoupons()
      setMyCoupons(rows)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载红包记录失败", variant: "error" })
    } finally {
      setLoadingCoupons(false)
    }
  }, [toast])

  const loadTransactions = useCallback(async () => {
    setLoadingTx(true)
    try {
      const res = await fetchMyTransactions({
        page: txPage,
        page_size: txPageSize,
        type: txType === "all" ? undefined : txType,
      })
      setTxRows(res.data || [])
      setTxTotal(res.total || 0)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载积分明细失败", variant: "error" })
    } finally {
      setLoadingTx(false)
    }
  }, [txPage, txPageSize, txType, toast])

  const loadOrders = useCallback(async () => {
    setLoadingOrders(true)
    try {
      const res = await fetchMyOrders()
      setCashOrders(res.cash_orders || [])
      setRedeemOrders(res.redeem_orders || [])
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载订单记录失败", variant: "error" })
    } finally {
      setLoadingOrders(false)
    }
  }, [toast])

  useEffect(() => {
    if (hasToken) {
      void loadProfile()
    }
  }, [hasToken, loadProfile])

  useEffect(() => {
    if (!hasToken || !profile) return
    if (activeTab === "shop") void loadShop()
    else if (activeTab === "invites") void loadInvites()
    else if (activeTab === "coupons") void loadCoupons()
    else if (activeTab === "transactions") void loadTransactions()
    else if (activeTab === "orders") void loadOrders()
  }, [hasToken, profile, activeTab, loadShop, loadInvites, loadCoupons, loadTransactions, loadOrders])

  // Login form validation
  const loginFieldErrors = useMemo(() => {
    const errs: { username?: string; password?: string } = {}
    if (!loginUsername.trim()) errs.username = `请输入您的 ${brand} 用户名`
    if (!loginPassword) errs.password = `请输入 ${brand} 账号密码`
    return errs
  }, [loginUsername, loginPassword, brand])

  const handleLogin = async (e: React.FormEvent) => {
    e.preventDefault()
    setLoginError("")
    setLoginTouched({ username: true, password: true })
    if (loginFieldErrors.username) {
      loginUsernameRef.current?.focus()
      return
    }
    if (loginFieldErrors.password) {
      loginPasswordRef.current?.focus()
      return
    }
    setLoggingIn(true)
    try {
      await loginMyPortal(loginUsername.trim(), loginPassword)
      setLoginPassword("")
      setHasToken(true)
      toast({ text: "登录成功，欢迎回来", variant: "success" })
    } catch (err) {
      setLoginError(err instanceof Error ? err.message : "用户名或密码错误")
    } finally {
      setLoggingIn(false)
    }
  }

  const handleCheckin = async () => {
    setCheckingIn(true)
    try {
      const res = await doMyCheckin()
      setLastCheckin(res)
      toast({
        text: `签到成功！获得 +${res.total_reward} 积分（连续 ${res.streak} 天）`,
        variant: "success",
      })
      await loadProfile()
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "签到失败", variant: "error" })
    } finally {
      setCheckingIn(false)
    }
  }

  const handleSelfUnban = async () => {
    setUnbanBusy(true)
    try {
      const res = await doMySelfUnban()
      setUnbanConfirmOpen(false)
      toast({
        text: `解封成功！消耗 ${res.cost_granules} 积分，已赠送 ${res.buffer_days} 天缓冲期`,
        variant: "success",
      })
      await loadProfile()
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "解封失败", variant: "error" })
    } finally {
      setUnbanBusy(false)
    }
  }

  const handleConfirmRedeem = async () => {
    if (!confirmItem) return
    setRedeeming(true)
    try {
      const res = await redeemMyShopItem(confirmItem.id)
      const invitePath =
        res.result && typeof res.result.invite_path === "string" ? res.result.invite_path : ""
      if (invitePath) {
        const fullUrl = `${window.location.origin}${invitePath}`
        setRedeemedInviteUrl(fullUrl)
      }
      toast({
        text: `兑换成功：${confirmItem.name}（剩余 ${res.balance_after} 积分）`,
        variant: "success",
      })
      setConfirmItem(null)
      await Promise.all([loadProfile(), loadShop()])
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "兑换失败", variant: "error" })
    } finally {
      setRedeeming(false)
    }
  }

  const handleCreateInvite = async () => {
    setCreatingInvite(true)
    try {
      const res = await createMyInvite()
      const url = res.invite_url || `${window.location.origin}${res.data.invite_path}`
      setLatestInviteUrl(url)
      toast({
        text: `邀请码已生成，消耗 ${res.data.cost_granules} 积分`,
        variant: "success",
      })
      await Promise.all([loadProfile(), loadInvites()])
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "生成邀请码失败", variant: "error" })
    } finally {
      setCreatingInvite(false)
    }
  }

  const handleClaimCoupon = async (e: React.FormEvent) => {
    e.preventDefault()
    const code = claimCode.trim()
    if (!code) {
      toast({ text: "请输入口令码", variant: "error" })
      return
    }
    setClaimingCoupon(true)
    try {
      const res = await claimMyCoupon(code)
      setClaimCode("")
      toast({
        text: `领取成功！获得 +${res.amount_granules} 积分（${res.title}）`,
        variant: "success",
      })
      await loadProfile()
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "领取口令红包失败", variant: "error" })
    } finally {
      setClaimingCoupon(false)
    }
  }

  const rpCostPreview = useMemo(() => {
    const total = Number(rpTotal) || 0
    const feePct = profile?.settings.user_redpacket_fee_pct ?? 5
    return computeUserRedPacketCost(total, feePct)
  }, [rpTotal, profile?.settings.user_redpacket_fee_pct])

  const handleCreateRedPacket = async (e: React.FormEvent) => {
    e.preventDefault()
    const total = Math.floor(Number(rpTotal))
    const maxClaims = Math.floor(Number(rpMaxClaims))
    const expireHours = Math.floor(Number(rpExpireHours)) || 48
    if (!Number.isFinite(total) || total <= 0 || !Number.isFinite(maxClaims) || maxClaims <= 0) {
      toast({ text: "请输入有效的总积分与领取份数", variant: "error" })
      return
    }
    if (total < maxClaims) {
      toast({ text: "总积分不能小于领取份数", variant: "error" })
      return
    }
    setCreatingRp(true)
    try {
      const res = await createMyRedPacket({
        title: rpTitle.trim() || "好友分享红包",
        split_mode: rpSplitMode,
        total_granules: total,
        max_claims: maxClaims,
        expire_hours: expireHours,
        note: rpNote.trim(),
      })
      toast({
        text: `口令红包已创建！口令：${res.data.code}`,
        variant: "success",
      })
      setRpNote("")
      await Promise.all([loadProfile(), loadCoupons()])
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "创建红包失败", variant: "error" })
    } finally {
      setCreatingRp(false)
    }
  }

  const shopCategories = useMemo(() => {
    const counts = new Map<PointsShopItemType, number>()
    for (const item of shopItems) {
      counts.set(item.item_type, (counts.get(item.item_type) || 0) + 1)
    }
    return Array.from(counts.entries()).map(([type, count]) => ({
      type,
      label: getShopItemTypeMeta(type)?.shortLabel || type,
      count,
    }))
  }, [shopItems])

  const filteredShopItems = useMemo(() => {
    if (shopFilter === "all") return shopItems
    return shopItems.filter(it => it.item_type === shopFilter)
  }, [shopItems, shopFilter])

  const graceProgress = useMemo(() => {
    if (!profile) return null
    return computeGraceProgress(
      profile.grace_deducted_days,
      profile.settings.max_grace_days || 30,
      profile.settings.grace_warn_day || 25
    )
  }, [profile])

  const totalTxPages = Math.max(1, Math.ceil(txTotal / txPageSize))

  return (
    <div className={embeddedInLuxShell ? "text-foreground flex flex-col" : "min-h-dvh bg-background text-foreground flex flex-col"}>
      {embeddedInLuxShell ? (
        <header className="mb-6 flex flex-wrap items-end justify-between gap-4 pb-4 border-b border-border">
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-2.5">
              <h1 className="hg-page-title">会员与积分</h1>
              {profile && (
                profile.ban.active ? (
                  <Badge variant="destructive">已封禁</Badge>
                ) : profile.never_expires ? (
                  <Badge variant="success">永久有效</Badge>
                ) : profile.is_expired ? (
                  <Badge variant="warning">已到期</Badge>
                ) : (
                  <Badge variant="primary">会员有效</Badge>
                )
              )}
            </div>
            <p className="mt-1.5 text-[13.5px] text-muted-foreground">
              {profile
                ? `${profile.display_name || profile.emby_user_name} (@${profile.emby_user_name}) · 每日签到、积分商城兑换、邀请返利与订单查询`
                : "每日签到、积分商城兑换、邀请返利与订单查询"}
            </p>
          </div>
          <div className="flex shrink-0 items-center gap-2">
            {profile && (
              <span className="inline-flex h-8 items-center gap-1.5 rounded-full border border-border bg-card px-3 text-xs font-medium">
                <Coins className="h-3.5 w-3.5 text-warning" />
                <span className="font-semibold tabular-nums">{profile.granules}</span>
                <span className="text-muted-foreground">积分</span>
              </span>
            )}
            <Link
              to="/pay"
              className="inline-flex h-8 items-center gap-1.5 rounded-full border border-border bg-card px-3.5 text-xs font-medium text-foreground transition-colors hover:bg-secondary"
            >
              <CreditCard className="h-3.5 w-3.5 text-primary" />
              会员购买
            </Link>
          </div>
        </header>
      ) : (
        /* Clean Public Header */
        <header className="hg-glass sticky top-0 z-30 border-b border-border/80">
          <div className="mx-auto flex h-14 w-full max-w-[1120px] items-center justify-between gap-3 px-4 sm:px-6">
            <div className="flex items-center gap-2.5">
              {embedded && (
                <a
                  href="/"
                  className="inline-flex h-8 items-center gap-1 rounded-full border border-border bg-card px-2.5 text-xs font-medium text-foreground transition-colors hover:bg-secondary"
                  title="返回 Lux 媒体库"
                >
                  <ArrowLeft className="h-3.5 w-3.5 text-primary" />
                  <span>返回 Lux</span>
                </a>
              )}
              <span className="flex h-7.5 w-7.5 items-center justify-center rounded-[9px] bg-primary text-primary-foreground shadow-xs">
                <HexgateLogo className="h-[16px] w-[16px] text-primary-foreground" />
              </span>
              <span className="text-[15px] font-bold tracking-[-0.025em]">{embedded || embeddedInLuxShell ? "Lux" : "Hexgate"}</span>
              <span className="hidden sm:inline text-xs text-muted-foreground border-l border-border pl-2.5">
                个人中心与积分
              </span>
            </div>

            <div className="flex items-center gap-2">
              {profile && (
                <span className="inline-flex items-center gap-1.5 rounded-full border border-border bg-card px-3 py-1 text-xs font-medium">
                  <Coins className="h-3.5 w-3.5 text-warning" />
                  <span className="font-mono font-semibold">{profile.granules}</span>
                  <span className="text-muted-foreground hidden sm:inline">积分</span>
                </span>
              )}
              <Link
                to="/pay"
                className="inline-flex h-8 items-center gap-1.5 rounded-full border border-border bg-card px-3 text-xs font-medium text-foreground transition-colors hover:bg-secondary"
              >
                <CreditCard className="h-3.5 w-3.5 text-primary" />
                会员购买
              </Link>
              <button
                type="button"
                onClick={() => setColorMode(isDark ? "light" : "dark")}
                className="flex h-8 w-8 items-center justify-center rounded-full border border-border bg-card text-muted-foreground transition-colors hover:text-foreground cursor-pointer"
                aria-label={isDark ? "切换为浅色模式" : "切换为深色模式"}
                title={isDark ? "切换为浅色模式" : "切换为深色模式"}
              >
                {isDark ? <Sun className="h-3.5 w-3.5" /> : <Moon className="h-3.5 w-3.5" />}
              </button>
              {hasToken && (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  className="h-8 rounded-full text-xs"
                  onClick={handleLogout}
                >
                  <LogOut className="h-3.5 w-3.5" />
                  <span className="hidden sm:inline">退出</span>
                </Button>
              )}
            </div>
          </div>
        </header>
      )}

      <main className={embeddedInLuxShell ? "w-full flex-1" : "mx-auto w-full max-w-[1120px] flex-1 px-4 py-6 sm:px-6 sm:py-8"}>
        {!hasToken ? (
          /* UNAUTHENTICATED LOGIN VIEW */
          <section className="mx-auto max-w-md rounded-[20px] border border-border bg-card p-6 sm:p-7">
            <div className="mb-5">
              <h1 className="text-lg font-bold tracking-[-0.02em]">登录个人中心</h1>
              <p className="mt-1 text-[13px] text-muted-foreground">
                使用您的 {brand} 账号登录，进行每日签到、积分商城兑换、邀请返利与订单查询。
              </p>
            </div>

            <form onSubmit={handleLogin} noValidate className="space-y-4">
              <div className="space-y-1.5">
                <Label htmlFor="my-login-username">
                  {brand} 用户名 <span className="text-destructive" aria-hidden="true">*</span>
                </Label>
                <Input
                  ref={loginUsernameRef}
                  id="my-login-username"
                  name="username"
                  value={loginUsername}
                  onChange={e => setLoginUsername(e.target.value)}
                  onBlur={() => setLoginTouched(t => ({ ...t, username: true }))}
                  placeholder={`请输入您的 ${brand} 用户名`}
                  autoComplete="username"
                  autoCorrect="off"
                  autoCapitalize="none"
                  spellCheck={false}
                  enterKeyHint="next"
                  required
                  aria-invalid={Boolean(loginTouched.username && loginFieldErrors.username)}
                  aria-describedby={
                    loginTouched.username && loginFieldErrors.username ? "my-login-user-err" : undefined
                  }
                />
                {loginTouched.username && loginFieldErrors.username && (
                  <p id="my-login-user-err" className="flex items-center gap-1 text-xs text-destructive">
                    <AlertCircle className="h-3.5 w-3.5 shrink-0" />
                    <span>{loginFieldErrors.username}</span>
                  </p>
                )}
              </div>

              <div className="space-y-1.5">
                <Label htmlFor="my-login-password">
                  {brand} 密码 <span className="text-destructive" aria-hidden="true">*</span>
                </Label>
                <div className="relative">
                  <Input
                    ref={loginPasswordRef}
                    id="my-login-password"
                    name="password"
                    type={showPassword ? "text" : "password"}
                    value={loginPassword}
                    onChange={e => setLoginPassword(e.target.value)}
                    onBlur={() => setLoginTouched(t => ({ ...t, password: true }))}
                    placeholder={`请输入 ${brand} 登录密码`}
                    autoComplete="current-password"
                    enterKeyHint="done"
                    required
                    className="pr-10"
                    aria-invalid={Boolean(loginTouched.password && loginFieldErrors.password)}
                    aria-describedby={
                      loginTouched.password && loginFieldErrors.password ? "my-login-pass-err" : undefined
                    }
                  />
                  <button
                    type="button"
                    onClick={() => setShowPassword(v => !v)}
                    aria-pressed={showPassword}
                    aria-label={showPassword ? "隐藏密码" : "显示密码"}
                    className="absolute right-2.5 top-1/2 -translate-y-1/2 rounded-md p-1 text-muted-foreground hover:text-foreground cursor-pointer"
                  >
                    {showPassword ? <EyeOff className="h-4 w-4" /> : <Eye className="h-4 w-4" />}
                  </button>
                </div>
                {loginTouched.password && loginFieldErrors.password && (
                  <p id="my-login-pass-err" className="flex items-center gap-1 text-xs text-destructive">
                    <AlertCircle className="h-3.5 w-3.5 shrink-0" />
                    <span>{loginFieldErrors.password}</span>
                  </p>
                )}
              </div>

              {loginError && (
                <div
                  role="alert"
                  className="flex items-start gap-2 rounded-xl border border-destructive/30 bg-destructive/8 px-3.5 py-2.5 text-[13px] text-destructive"
                >
                  <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
                  <span>{loginError}</span>
                </div>
              )}

              <Button type="submit" className="w-full" disabled={loggingIn}>
                {loggingIn && <Loader2 className="h-4 w-4 animate-spin" />}
                {loggingIn ? "正在验证身份…" : "登录个人中心"}
              </Button>
            </form>

            <div className="mt-5 space-y-2 border-t border-border/80 pt-4 text-xs text-muted-foreground">
              <p>如因会员到期宽限期耗尽被自动封禁，仍可使用原密码登录此处进行积分解封或续费。</p>
              <p>
                还没有 {brand} 账号？前往{" "}
                <Link to="/pay" className="font-medium text-primary hover:underline">
                  会员自助服务页
                </Link>{" "}
                快速开号。
              </p>
            </div>
          </section>
        ) : loadingProfile && !profile ? (
          <div className="grid gap-6 md:grid-cols-[220px_1fr]">
            <div className="h-64 animate-pulse rounded-[18px] border border-border bg-card" />
            <div className="space-y-4">
              <div className="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
                <div className="h-24 animate-pulse rounded-[16px] border border-border bg-card" />
                <div className="h-24 animate-pulse rounded-[16px] border border-border bg-card" />
                <div className="h-24 animate-pulse rounded-[16px] border border-border bg-card" />
                <div className="h-24 animate-pulse rounded-[16px] border border-border bg-card" />
              </div>
              <div className="h-56 animate-pulse rounded-[18px] border border-border bg-card" />
            </div>
          </div>
        ) : profileError && !profile ? (
          <section className="mx-auto max-w-md rounded-[20px] border border-border bg-card p-7 text-center">
            <AlertTriangle className="mx-auto h-9 w-9 text-warning" />
            <h1 className="mt-3 text-base font-semibold">无法加载个人资料</h1>
            <p className="mt-1.5 text-[13px] text-muted-foreground">{profileError}</p>
            <div className="mt-5 flex justify-center gap-2">
              <Button onClick={() => void loadProfile()}>
                <RefreshCw className="h-4 w-4" />
                重试
              </Button>
              <Button variant="outline" onClick={handleLogout}>
                重新登录
              </Button>
            </div>
          </section>
        ) : profile ? (
          /* AUTHENTICATED PORTAL SHELL */
          <div
            className={
              embeddedInLuxShell
                ? "space-y-5"
                : "grid gap-6 md:grid-cols-[220px_minmax(0,1fr)] items-start"
            }
          >
            {embeddedInLuxShell ? (
              <nav
                ref={portalNavRef}
                aria-label="个人中心导航"
                className="flex items-center gap-1 overflow-x-auto rounded-full bg-secondary/80 p-1 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden w-fit max-w-full"
              >
                {NAV_ITEMS.map(item => {
                  const Icon = item.icon
                  const active = activeTab === item.id
                  return (
                    <button
                      key={item.id}
                      type="button"
                      onClick={() => setActiveTab(item.id)}
                      aria-current={active ? "page" : undefined}
                      className={cn(
                        "flex shrink-0 items-center gap-1.5 rounded-full px-3.5 py-1.5 text-[13px] transition-all cursor-pointer",
                        active
                          ? "bg-card text-foreground font-semibold shadow-xs"
                          : "text-muted-foreground hover:text-foreground"
                      )}
                    >
                      <Icon className="h-3.5 w-3.5 shrink-0" />
                      <span>{item.label}</span>
                    </button>
                  )
                })}
              </nav>
            ) : (
              /* Left Sidebar (standalone mode only) */
              <aside aria-label="个人中心导航" className="md:sticky md:top-20 space-y-4">
                <div className="hidden md:block rounded-[18px] border border-border bg-card p-4">
                  <div className="flex items-center justify-between gap-2">
                    <div className="min-w-0">
                      <div className="truncate text-[15px] font-bold tracking-[-0.02em]">
                        {profile.display_name || profile.emby_user_name}
                      </div>
                      <div className="truncate font-mono text-xs text-muted-foreground">
                        @{profile.emby_user_name}
                      </div>
                    </div>
                    {profile.ban.active ? (
                      <Badge variant="destructive">已封禁</Badge>
                    ) : profile.never_expires ? (
                      <Badge variant="success">永久</Badge>
                    ) : profile.is_expired ? (
                      <Badge variant="warning">已到期</Badge>
                    ) : (
                      <Badge variant="primary">有效</Badge>
                    )}
                  </div>
                  {(profile.groups ?? []).length > 0 && (
                    <div className="mt-2.5 flex flex-wrap gap-1">
                      {(profile.groups ?? []).map(g => (
                        <Badge key={g.id} variant="outline" className="text-[11px]">
                          {g.name}
                        </Badge>
                      ))}
                    </div>
                  )}
                </div>

                <nav className="flex gap-2 overflow-x-auto pb-1 md:flex-col md:gap-1 md:overflow-visible">
                  {NAV_ITEMS.map(item => {
                    const Icon = item.icon
                    const active = activeTab === item.id
                    return (
                      <button
                        key={item.id}
                        type="button"
                        onClick={() => setActiveTab(item.id)}
                        aria-current={active ? "page" : undefined}
                        className={cn(
                          "flex shrink-0 items-center gap-2.5 rounded-xl px-3.5 py-2.5 text-left text-[13.5px] transition-colors cursor-pointer",
                          active
                            ? "bg-primary text-primary-foreground font-semibold shadow-xs"
                            : "bg-card text-muted-foreground hover:bg-secondary hover:text-foreground border border-border md:border-transparent md:bg-transparent"
                        )}
                      >
                        <Icon className="h-4 w-4 shrink-0" />
                        <span>{item.label}</span>
                      </button>
                    )
                  })}
                </nav>
              </aside>
            )}

            {/* Right Main Content */}
            <div className="min-w-0 space-y-5">
              {/* Ban Banner */}
              {profile.ban.active && (
                <div
                  role="alert"
                  className="flex flex-wrap items-center justify-between gap-3 rounded-[18px] border border-destructive/35 bg-destructive/8 px-4 py-3.5"
                >
                  <div className="flex items-start gap-2.5 min-w-0">
                    <ShieldAlert className="mt-0.5 h-5 w-5 shrink-0 text-destructive" />
                    <div className="min-w-0">
                      <div className="text-sm font-semibold text-destructive">
                        {profile.ban.can_self_unban
                          ? "账号因会员到期宽限耗尽已自动封禁"
                          : "账号当前处于封禁状态"}
                      </div>
                      <p className="mt-0.5 text-xs text-muted-foreground">
                        {profile.ban.can_self_unban
                          ? `消耗 ${profile.ban.unban_cost} 积分即可立即自助解封，并获得 ${profile.ban.unban_buffer_days} 天缓冲期；也可以直接前往购买页续费自动恢复。`
                          : profile.ban.message || "该封禁原因不支持自助积分解封，请联系管理员处理。"}
                      </p>
                    </div>
                  </div>
                  <div className="flex items-center gap-2 shrink-0">
                    {profile.ban.can_self_unban && (
                      <Button
                        type="button"
                        size="sm"
                        variant="destructive"
                        disabled={profile.granules < profile.ban.unban_cost}
                        onClick={() => setUnbanConfirmOpen(true)}
                      >
                        <ShieldCheck className="h-4 w-4" />
                        消耗 {profile.ban.unban_cost} 积分解封
                      </Button>
                    )}
                    <Link
                      to="/pay"
                      className="inline-flex h-8 items-center rounded-lg border border-border bg-card px-3 text-xs font-medium text-foreground hover:bg-secondary"
                    >
                      现金续费恢复
                    </Link>
                  </div>
                </div>
              )}

              {/* Grace Deduction Banner */}
              {!profile.ban.active && profile.grace_deducted_days > 0 && graceProgress && (
                <div
                  className={cn(
                    "rounded-[18px] border px-4 py-3.5",
                    graceProgress.isWarning
                      ? "border-destructive/35 bg-destructive/8"
                      : "border-warning/35 bg-warning/8"
                  )}
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2 text-sm font-semibold">
                      <AlertTriangle
                        className={cn(
                          "h-4 w-4 shrink-0",
                          graceProgress.isWarning ? "text-destructive" : "text-warning"
                        )}
                      />
                      <span>
                        会员已到期，正在按每日 {profile.settings.daily_grace_cost} 积分宽限保号（第{" "}
                        {profile.grace_deducted_days} / {profile.settings.max_grace_days} 天）
                      </span>
                    </div>
                    <Link
                      to="/pay"
                      className="text-xs font-medium text-primary hover:underline"
                    >
                      立即续费停止扣分 →
                    </Link>
                  </div>
                  <div className="mt-2.5 h-2 w-full overflow-hidden rounded-full bg-secondary">
                    <div
                      className={cn(
                        "h-full rounded-full transition-all",
                        graceProgress.isWarning ? "bg-destructive" : "bg-warning"
                      )}
                      style={{ width: `${graceProgress.pct}%` }}
                    />
                  </div>
                  <p className="mt-1.5 text-xs text-muted-foreground">
                    剩余宽限 {graceProgress.remainingDays} 天；宽限满 {profile.settings.max_grace_days} 天或积分不足时账号将自动封禁。
                  </p>
                </div>
              )}

              {/* TAB 1: OVERVIEW & CHECKIN */}
              {activeTab === "overview" && (
                <div className="space-y-5">
                  {/* 4 Flat KPI Tiles */}
                  <div className="grid grid-cols-2 gap-2.5 sm:gap-3.5 lg:grid-cols-4">
                    <div className="rounded-[16px] border border-border bg-card p-3.5 sm:p-4">
                      <div className="text-[11.5px] sm:text-xs text-muted-foreground">当前可用积分</div>
                      <div className="mt-1 sm:mt-1.5 flex items-baseline gap-1">
                        <span className="text-xl sm:text-2xl font-bold tabular-nums tracking-[-0.03em]">
                          {profile.granules}
                        </span>
                        <span className="text-[11.5px] sm:text-xs text-muted-foreground">积分</span>
                      </div>
                      <div className="mt-1 text-[11px] sm:text-[11.5px] leading-snug text-muted-foreground">
                        {profile.settings.points_per_yuan} 积分 = ¥1.00（最高抵 {profile.settings.max_points_discount_pct}%）
                      </div>
                    </div>

                    <div className="rounded-[16px] border border-border bg-card p-3.5 sm:p-4">
                      <div className="text-[11.5px] sm:text-xs text-muted-foreground">会员有效期</div>
                      <div className="mt-1 sm:mt-1.5 text-lg sm:text-xl font-bold tracking-[-0.02em]">
                        {profile.never_expires
                          ? "永久有效"
                          : profile.is_expired
                            ? "已到期"
                            : `剩余 ${profile.days_left} 天`}
                      </div>
                      <div className="mt-1 text-[11px] sm:text-[11.5px] leading-snug text-muted-foreground font-mono">
                        {profile.never_expires
                          ? "无到期限制"
                          : profile.expires_at
                            ? `到期日：${formatDateOnly(profile.expires_at)}`
                            : "尚未设置到期时间"}
                      </div>
                    </div>

                    <div className="rounded-[16px] border border-border bg-card p-3.5 sm:p-4">
                      <div className="text-[11.5px] sm:text-xs text-muted-foreground">连续签到</div>
                      <div className="mt-1 sm:mt-1.5 flex items-baseline gap-1">
                        <Flame className="h-4 w-4 sm:h-5 sm:w-5 text-warning shrink-0" />
                        <span className="text-xl sm:text-2xl font-bold tabular-nums tracking-[-0.03em]">
                          {profile.checkin_calendar.streak}
                        </span>
                        <span className="text-[11.5px] sm:text-xs text-muted-foreground">天</span>
                      </div>
                      <div className="mt-1 text-[11px] sm:text-[11.5px] leading-snug text-muted-foreground">
                        {profile.checkin_calendar.next_milestone > 0
                          ? `距 ${profile.checkin_calendar.next_milestone} 天连签奖 (+${profile.checkin_calendar.next_bonus}) 还差 ${Math.max(0, profile.checkin_calendar.next_milestone - profile.checkin_calendar.streak)} 天`
                          : "已达成最高连签里程碑"}
                      </div>
                    </div>

                    <div className="rounded-[16px] border border-border bg-card p-3.5 sm:p-4">
                      <div className="text-[11.5px] sm:text-xs text-muted-foreground">同时在线 IP 上限</div>
                      <div className="mt-1 sm:mt-1.5 flex items-baseline gap-1">
                        <span className="text-xl sm:text-2xl font-bold tabular-nums tracking-[-0.03em]">
                          {profile.ip_threshold > 0 ? profile.ip_threshold : "默认"}
                        </span>
                        {profile.ip_threshold > 0 && (
                          <span className="text-[11.5px] sm:text-xs text-muted-foreground">个设备/IP</span>
                        )}
                      </div>
                      <div className="mt-1 text-[11px] sm:text-[11.5px] leading-snug text-muted-foreground">
                        可在积分商城兑换扩容特权
                      </div>
                    </div>
                  </div>

                  {/* Daily Checkin Card */}
                  <section className="rounded-[18px] border border-border bg-card p-5">
                    <div className="flex flex-wrap items-center justify-between gap-3">
                      <div>
                        <h2 className="text-base font-semibold tracking-[-0.015em] flex items-center gap-2">
                          <CalendarCheck className="h-4.5 w-4.5 text-primary" />
                          每日签到领积分
                        </h2>
                        <p className="mt-0.5 text-xs text-muted-foreground">
                          连续签到满 7 / 14 / 30 天额外发放连签里程碑奖励；有效会员享有倍率加成。
                        </p>
                      </div>
                      <Button
                        type="button"
                        disabled={checkingIn || profile.checkin_calendar.checked_in_today || !profile.settings.enabled}
                        onClick={() => void handleCheckin()}
                      >
                        {checkingIn && <Loader2 className="h-4 w-4 animate-spin" />}
                        {profile.checkin_calendar.checked_in_today ? (
                          <>
                            <Check className="h-4 w-4" />
                            今日已签到
                          </>
                        ) : (
                          <>
                            <Sparkles className="h-4 w-4" />
                            立即签到
                          </>
                        )}
                      </Button>
                    </div>

                    {lastCheckin && (
                      <div className="mt-3.5 rounded-xl border border-success/30 bg-success/8 px-3.5 py-2.5 text-xs text-foreground">
                        今日签到入账 <strong>+{lastCheckin.total_reward} 积分</strong>（基础 {lastCheckin.base_reward}
                        {lastCheckin.vip_bonus > 0 ? ` + 会员加成 ${lastCheckin.vip_bonus}` : ""}
                        {lastCheckin.milestone_bonus > 0 ? ` + 连签里程碑 ${lastCheckin.milestone_bonus}` : ""}
                        ），当前余额 <span className="font-mono font-semibold">{lastCheckin.balance_after}</span> 积分。
                      </div>
                    )}

                    {/* 7-Day Checkin Strip */}
                    <div className="mt-4 grid grid-cols-7 gap-1 sm:gap-2">
                      {(profile.checkin_calendar?.days ?? []).map(d => {
                        const shortDate = d.date.slice(5)
                        return (
                          <div
                            key={d.date}
                            className={cn(
                              "flex min-w-0 flex-col items-center justify-center rounded-xl border px-0.5 py-2 sm:px-2 sm:py-2.5 text-center",
                              d.checked_in
                                ? "border-success/35 bg-success/10 text-foreground"
                                : d.is_today
                                  ? "border-primary/45 bg-primary/8 text-foreground"
                                  : "border-border/70 bg-secondary/35 text-muted-foreground"
                            )}
                          >
                            <span className="whitespace-nowrap text-[10px] sm:text-[11px] font-mono">
                              {d.is_today ? "今天" : shortDate}
                            </span>
                            <span className="mt-1 sm:mt-1.5 flex h-5 w-5 sm:h-6 sm:w-6 items-center justify-center rounded-full">
                              {d.checked_in ? (
                                <Check className="h-3.5 w-3.5 sm:h-4 sm:w-4 text-success" />
                              ) : (
                                <span className="text-xs text-muted-foreground">—</span>
                              )}
                            </span>
                            <span className="mt-1 whitespace-nowrap text-[10px] sm:text-[11px] font-mono">
                              {d.checked_in ? `+${d.reward_granules}` : "未签"}
                            </span>
                          </div>
                        )
                      })}
                    </div>
                  </section>

                  {/* Active Temp Perks */}
                  <section className="rounded-[18px] border border-border bg-card p-5">
                    <div className="flex items-center justify-between gap-3">
                      <div>
                        <h2 className="text-base font-semibold tracking-[-0.015em]">生效中的限时特权</h2>
                        <p className="mt-0.5 text-xs text-muted-foreground">
                          临时并发扩容或分组体验到期后将由系统自动回退。
                        </p>
                      </div>
                      <Button type="button" variant="outline" size="sm" onClick={() => setActiveTab("shop")}>
                        去积分商城
                      </Button>
                    </div>
                    {(profile.active_perks ?? []).length === 0 ? (
                      <p className="mt-4 text-xs text-muted-foreground">暂无正在生效的限时特权。</p>
                    ) : (
                      <div className="mt-3.5 space-y-2.5">
                        {(profile.active_perks ?? []).map(perk => (
                          <div
                            key={perk.id}
                            className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border/80 bg-secondary/30 px-3.5 py-2.5 text-xs"
                          >
                            <div className="space-y-0.5">
                              <div className="font-medium text-foreground">{perk.item_name}</div>
                              <div className="text-muted-foreground">{perk.result_summary}</div>
                            </div>
                            <div className="text-right">
                              <Badge variant="success">生效中</Badge>
                              {perk.expires_at && (
                                <div className="mt-1 font-mono text-[11px] text-muted-foreground">
                                  到期：{formatDateTime(perk.expires_at)}
                                </div>
                              )}
                            </div>
                          </div>
                        ))}
                      </div>
                    )}
                  </section>
                </div>
              )}

              {/* TAB 2: POINTS SHOP */}
              {activeTab === "shop" && (
                <div className="space-y-4">
                  <div className="flex flex-wrap items-center justify-between gap-3">
                    <div>
                      <h1 className="text-base font-semibold tracking-[-0.015em]">积分商城</h1>
                      <p className="mt-0.5 text-xs text-muted-foreground">
                        用积分兑换会员天数、并发扩容、高级分组体验或专属邀请码。
                      </p>
                    </div>
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => void loadShop()}
                      disabled={loadingShop}
                    >
                      <RefreshCw className={cn("h-3.5 w-3.5", loadingShop && "animate-spin")} />
                      刷新
                    </Button>
                  </div>

                  {redeemedInviteUrl && (
                    <div className="flex flex-wrap items-center justify-between gap-2 rounded-[16px] border border-success/35 bg-success/8 px-4 py-3 text-xs">
                      <div className="min-w-0">
                        <div className="font-semibold text-foreground">邀请码兑换成功，注册链接已生成：</div>
                        <div className="mt-0.5 truncate font-mono text-primary">{redeemedInviteUrl}</div>
                      </div>
                      <Button
                        type="button"
                        size="xs"
                        onClick={() => void handleCopy("shop_inv", redeemedInviteUrl, "邀请链接")}
                      >
                        {copiedKey === "shop_inv" ? <Check className="h-3.5 w-3.5" /> : <Copy className="h-3.5 w-3.5" />}
                        复制链接
                      </Button>
                    </div>
                  )}

                  {shopCategories.length > 1 && (
                    <div className="flex flex-wrap gap-2">
                      <button
                        type="button"
                        onClick={() => setShopFilter("all")}
                        className={cn(
                          "rounded-full border px-3 py-1 text-xs font-medium transition-colors cursor-pointer",
                          shopFilter === "all"
                            ? "border-primary bg-primary text-primary-foreground"
                            : "border-border bg-card text-muted-foreground hover:text-foreground"
                        )}
                      >
                        全部 ({shopItems.length})
                      </button>
                      {shopCategories.map(c => (
                        <button
                          key={c.type}
                          type="button"
                          onClick={() => setShopFilter(c.type)}
                          className={cn(
                            "rounded-full border px-3 py-1 text-xs font-medium transition-colors cursor-pointer",
                            shopFilter === c.type
                              ? "border-primary bg-primary text-primary-foreground"
                              : "border-border bg-card text-muted-foreground hover:text-foreground"
                          )}
                        >
                          {c.label} ({c.count})
                        </button>
                      ))}
                    </div>
                  )}

                  {loadingShop ? (
                    <div className="grid gap-4 sm:grid-cols-2">
                      <div className="h-44 animate-pulse rounded-[18px] border border-border bg-card" />
                      <div className="h-44 animate-pulse rounded-[18px] border border-border bg-card" />
                    </div>
                  ) : filteredShopItems.length === 0 ? (
                    <div className="rounded-[18px] border border-border bg-card p-8 text-center text-sm text-muted-foreground">
                      当前暂无可兑换的积分商品。
                    </div>
                  ) : (
                    <div className="grid gap-4 sm:grid-cols-2">
                      {filteredShopItems.map(item => {
                        const meta = getShopItemTypeMeta(item.item_type)
                        const limitReached = item.per_user_limit > 0 && item.user_redeemed >= item.per_user_limit
                        const cannotAfford = profile.granules < item.cost_granules
                        const disabled = item.sold_out || limitReached || cannotAfford
                        return (
                          <article
                            key={item.id}
                            className={cn(
                              "flex flex-col justify-between rounded-[18px] border border-border bg-card p-5 transition-all",
                              item.sold_out ? "opacity-65" : "hover:border-primary/40"
                            )}
                          >
                            <div>
                              <div className="flex items-start justify-between gap-2">
                                <div>
                                  <h3 className="text-[15px] font-semibold tracking-[-0.015em]">{item.name}</h3>
                                  <span className="text-[11.5px] text-muted-foreground">
                                    {meta?.label || item.item_type}
                                  </span>
                                </div>
                                <div className="flex items-center gap-1 shrink-0">
                                  {item.badge && <Badge variant="primary">{item.badge}</Badge>}
                                  {item.sold_out && <Badge variant="destructive">已兑完</Badge>}
                                </div>
                              </div>

                              {item.description && (
                                <p className="mt-2 text-xs text-muted-foreground leading-relaxed">
                                  {item.description}
                                </p>
                              )}

                              <div className="mt-3.5 flex items-baseline gap-1.5">
                                <span className="text-2xl font-bold tabular-nums tracking-[-0.03em] text-foreground">
                                  {item.cost_granules}
                                </span>
                                <span className="text-xs text-muted-foreground">积分</span>
                              </div>

                              {(item.features ?? []).length > 0 && (
                                <ul className="mt-3 space-y-1 border-t border-border/70 pt-3 text-xs text-muted-foreground">
                                  {(item.features ?? []).map((f, i) => (
                                    <li key={i} className="flex items-start gap-1.5">
                                      <Check className="mt-0.5 h-3.5 w-3.5 shrink-0 text-success" />
                                      <span>{f}</span>
                                    </li>
                                  ))}
                                </ul>
                              )}
                            </div>

                            <div className="mt-4 flex items-center justify-between gap-2 pt-1">
                              <span className="text-[11.5px] text-muted-foreground">
                                {item.stock > 0
                                  ? `剩余 ${item.remaining} 份`
                                  : item.per_user_limit > 0
                                    ? `已兑 ${item.user_redeemed}/${item.per_user_limit} 次`
                                    : "立即生效"}
                              </span>
                              <Button
                                type="button"
                                size="sm"
                                disabled={disabled}
                                onClick={() => setConfirmItem(item)}
                              >
                                {item.sold_out
                                  ? "已兑完"
                                  : limitReached
                                    ? "已达上限"
                                    : cannotAfford
                                      ? "积分不足"
                                      : "立即兑换"}
                              </Button>
                            </div>
                          </article>
                        )
                      })}
                    </div>
                  )}
                </div>
              )}

              {/* TAB 3: INVITES */}
              {activeTab === "invites" && (
                <div className="space-y-4">
                  <section className="rounded-[18px] border border-border bg-card p-5">
                    <div className="flex flex-wrap items-center justify-between gap-4">
                      <div className="space-y-1">
                        <h1 className="text-base font-semibold tracking-[-0.015em] flex items-center gap-2">
                          <Users className="h-4.5 w-4.5 text-primary" />
                          邀请好友 · 首单返 {inviteRebatePct}% 等值积分
                        </h1>
                        <p className="text-xs text-muted-foreground">
                          消耗 {inviteCost} 积分生成专属注册链接（好友开号自带 {inviteAccountDays} 天有效期）；好友首次完成现金付费后，您自动获得实付金额 {inviteRebatePct}% 的等值积分返利。
                        </p>
                      </div>
                      <div className="flex items-center gap-3">
                        <div className="text-right">
                          <div className="text-[11px] text-muted-foreground">累计邀请返利</div>
                          <div className="text-lg font-bold tabular-nums text-success">+{totalRebate}</div>
                        </div>
                        <Button
                          type="button"
                          disabled={creatingInvite || profile.granules < inviteCost}
                          onClick={() => void handleCreateInvite()}
                        >
                          {creatingInvite && <Loader2 className="h-4 w-4 animate-spin" />}
                          <UserPlus className="h-4 w-4" />
                          生成邀请码 ({inviteCost} 积分)
                        </Button>
                      </div>
                    </div>

                    {latestInviteUrl && (
                      <div className="mt-4 flex flex-wrap items-center justify-between gap-2 rounded-xl border border-success/35 bg-success/8 px-3.5 py-2.5 text-xs">
                        <div className="min-w-0">
                          <span className="font-medium text-foreground">最新邀请链接（请妥善保存，仅本次完整显示）：</span>
                          <div className="mt-0.5 truncate font-mono text-primary">{latestInviteUrl}</div>
                        </div>
                        <Button
                          type="button"
                          size="xs"
                          onClick={() => void handleCopy("latest_inv", latestInviteUrl, "邀请链接")}
                        >
                          {copiedKey === "latest_inv" ? <Check className="h-3.5 w-3.5" /> : <Copy className="h-3.5 w-3.5" />}
                          复制链接
                        </Button>
                      </div>
                    )}
                  </section>

                  <section className="rounded-[18px] border border-border bg-card p-5">
                    <div className="mb-3 flex items-center justify-between">
                      <h2 className="text-sm font-semibold">我的邀请记录</h2>
                      <Button type="button" variant="outline" size="xs" onClick={() => void loadInvites()}>
                        <RefreshCw className={cn("h-3 w-3", loadingInvites && "animate-spin")} />
                        刷新
                      </Button>
                    </div>
                    {loadingInvites ? (
                      <div className="h-24 animate-pulse rounded-xl bg-secondary/50" />
                    ) : invites.length === 0 ? (
                      <p className="py-6 text-center text-xs text-muted-foreground">暂无邀请记录</p>
                    ) : (
                      <TableWrap>
                        <Table>
                          <TableHead>
                            <TableRow>
                              <TableHeaderCell>邀请码标识</TableHeaderCell>
                              <TableHeaderCell>状态</TableHeaderCell>
                              <TableHeaderCell>受邀用户</TableHeaderCell>
                              <TableHeaderCell>首单返利</TableHeaderCell>
                              <TableHeaderCell>创建时间</TableHeaderCell>
                            </TableRow>
                          </TableHead>
                          <tbody>
                            {invites.map(inv => (
                              <TableRow key={inv.code}>
                                <TableCell className="font-mono text-xs">{inv.token_prefix || inv.code}</TableCell>
                                <TableCell>
                                  <Badge
                                    variant={
                                      inv.status === "used"
                                        ? "success"
                                        : inv.status === "active"
                                          ? "primary"
                                          : "default"
                                    }
                                  >
                                    {inv.status === "used"
                                      ? "已注册"
                                      : inv.status === "active"
                                        ? "待使用"
                                        : inv.status === "expired"
                                          ? "已过期"
                                          : "已作废"}
                                  </Badge>
                                </TableCell>
                                <TableCell className="font-mono text-xs">
                                  {inv.invitee_emby_user_name || "—"}
                                </TableCell>
                                <TableCell className="font-mono text-xs">
                                  {inv.rebate_paid ? (
                                    <span className="font-semibold text-success">+{inv.rebate_granules} 积分</span>
                                  ) : inv.status === "used" ? (
                                    <span className="text-muted-foreground">待首单付费</span>
                                  ) : (
                                    "—"
                                  )}
                                </TableCell>
                                <TableCell className="font-mono text-[11px] text-muted-foreground">
                                  {formatDateTime(inv.created_at)}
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

              {/* TAB 4: COUPONS / RED PACKETS */}
              {activeTab === "coupons" && (
                <div className="space-y-5">
                  <div className="grid gap-4 lg:grid-cols-2">
                    {/* Claim Coupon Form */}
                    <section className="rounded-[18px] border border-border bg-card p-5">
                      <h2 id="claim-coupon-heading" className="text-base font-semibold tracking-[-0.015em] flex items-center gap-2">
                        <Ticket className="h-4.5 w-4.5 text-primary" />
                        领取口令红包
                      </h2>
                      <p className="mt-1 text-xs text-muted-foreground">
                        输入管理员或好友分享的口令码，即可实时领取积分入账。
                      </p>
                      <form
                        onSubmit={handleClaimCoupon}
                        aria-labelledby="claim-coupon-heading"
                        className="mt-4 space-y-3"
                      >
                        <div className="space-y-1.5">
                          <Label htmlFor="my-claim-code">口令码</Label>
                          <Input
                            id="my-claim-code"
                            name="coupon_code"
                            value={claimCode}
                            onChange={e => setClaimCode(e.target.value)}
                            placeholder="例如 NEWYEAR2026 或 RP..."
                            autoCorrect="off"
                            autoCapitalize="characters"
                            spellCheck={false}
                            required
                          />
                        </div>
                        <Button type="submit" disabled={claimingCoupon} className="w-full sm:w-auto">
                          {claimingCoupon && <Loader2 className="h-4 w-4 animate-spin" />}
                          立即领取
                        </Button>
                      </form>
                    </section>

                    {/* User Send Red Packet Form */}
                    <section className="rounded-[18px] border border-border bg-card p-5">
                      <h2 id="send-rp-heading" className="text-base font-semibold tracking-[-0.015em] flex items-center gap-2">
                        <Gift className="h-4.5 w-4.5 text-warning" />
                        发口令红包给好友
                      </h2>
                      {!profile.settings.user_redpacket_enabled ? (
                        <p className="mt-2 text-xs text-muted-foreground">
                          管理员暂未开启用户自发口令红包功能。
                        </p>
                      ) : (
                        <form
                          onSubmit={handleCreateRedPacket}
                          aria-labelledby="send-rp-heading"
                          className="mt-3 space-y-3"
                        >
                          <div className="grid gap-3 sm:grid-cols-2">
                            <div className="space-y-1">
                              <Label htmlFor="rp-title">红包标题</Label>
                              <Input
                                id="rp-title"
                                name="title"
                                value={rpTitle}
                                onChange={e => setRpTitle(e.target.value)}
                                required
                              />
                            </div>
                            <div className="space-y-1">
                              <Label htmlFor="rp-mode">分配方式</Label>
                              <Select
                                value={rpSplitMode}
                                onValueChange={v => setRpSplitMode(v as "random" | "fixed")}
                              >
                                <SelectTrigger id="rp-mode">
                                  <SelectValue />
                                </SelectTrigger>
                                <SelectContent>
                                  <SelectItem value="random">拼手气随机</SelectItem>
                                  <SelectItem value="fixed">等额平分</SelectItem>
                                </SelectContent>
                              </Select>
                            </div>
                          </div>
                          <div className="grid gap-3 grid-cols-3">
                            <div className="space-y-1">
                              <Label htmlFor="rp-total">总积分</Label>
                              <Input
                                id="rp-total"
                                name="total_granules"
                                type="number"
                                min={1}
                                value={rpTotal}
                                onChange={e => setRpTotal(e.target.value)}
                                required
                              />
                            </div>
                            <div className="space-y-1">
                              <Label htmlFor="rp-claims">份数</Label>
                              <Input
                                id="rp-claims"
                                name="max_claims"
                                type="number"
                                min={1}
                                value={rpMaxClaims}
                                onChange={e => setRpMaxClaims(e.target.value)}
                                required
                              />
                            </div>
                            <div className="space-y-1">
                              <Label htmlFor="rp-hours">有效小时</Label>
                              <Input
                                id="rp-hours"
                                name="expire_hours"
                                type="number"
                                min={1}
                                max={720}
                                value={rpExpireHours}
                                onChange={e => setRpExpireHours(e.target.value)}
                              />
                            </div>
                          </div>
                          <div className="rounded-xl border border-border/80 bg-secondary/40 px-3 py-2 text-xs text-muted-foreground">
                            预计实扣：<strong className="font-mono text-foreground">{rpCostPreview.totalDeduct}</strong> 积分（面额{" "}
                            {Number(rpTotal) || 0} + {profile.settings.user_redpacket_fee_pct}% 手续费 {rpCostPreview.fee} 积分）
                          </div>
                          <Button
                            type="submit"
                            disabled={creatingRp || profile.granules < rpCostPreview.totalDeduct}
                            className="w-full sm:w-auto"
                          >
                            {creatingRp && <Loader2 className="h-4 w-4 animate-spin" />}
                            包红包并生成口令
                          </Button>
                        </form>
                      )}
                    </section>
                  </div>

                  {/* My Sent Red Packets */}
                  <section className="rounded-[18px] border border-border bg-card p-5">
                    <div className="mb-3 flex items-center justify-between">
                      <h2 className="text-sm font-semibold">我发出的口令红包</h2>
                      <Button type="button" variant="outline" size="xs" onClick={() => void loadCoupons()}>
                        <RefreshCw className={cn("h-3 w-3", loadingCoupons && "animate-spin")} />
                        刷新
                      </Button>
                    </div>
                    {loadingCoupons ? (
                      <div className="h-20 animate-pulse rounded-xl bg-secondary/50" />
                    ) : myCoupons.length === 0 ? (
                      <p className="py-5 text-center text-xs text-muted-foreground">暂无发出的红包</p>
                    ) : (
                      <TableWrap>
                        <Table>
                          <TableHead>
                            <TableRow>
                              <TableHeaderCell>口令</TableHeaderCell>
                              <TableHeaderCell>标题</TableHeaderCell>
                              <TableHeaderCell>进度</TableHeaderCell>
                              <TableHeaderCell>剩余积分</TableHeaderCell>
                              <TableHeaderCell>状态</TableHeaderCell>
                            </TableRow>
                          </TableHead>
                          <tbody>
                            {myCoupons.map(cp => {
                              const st = deriveCouponStatus(cp)
                              return (
                                <TableRow key={cp.id}>
                                  <TableCell className="font-mono text-xs">
                                    <div className="flex items-center gap-1.5">
                                      <span>{cp.code}</span>
                                      <button
                                        type="button"
                                        onClick={() => void handleCopy(`cp_${cp.id}`, cp.code, "红包口令")}
                                        className="text-muted-foreground hover:text-foreground cursor-pointer"
                                        aria-label="复制口令"
                                      >
                                        {copiedKey === `cp_${cp.id}` ? (
                                          <Check className="h-3.5 w-3.5 text-success" />
                                        ) : (
                                          <Copy className="h-3.5 w-3.5" />
                                        )}
                                      </button>
                                    </div>
                                  </TableCell>
                                  <TableCell className="text-xs">{cp.title}</TableCell>
                                  <TableCell className="font-mono text-xs">
                                    {cp.claimed_count} / {cp.max_claims}
                                  </TableCell>
                                  <TableCell className="font-mono text-xs">
                                    {cp.remaining_granules} / {cp.total_granules}
                                  </TableCell>
                                  <TableCell>
                                    <Badge variant={st.code === "active" ? "success" : "default"}>
                                      {st.label}
                                    </Badge>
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

              {/* TAB 5: TRANSACTIONS */}
              {activeTab === "transactions" && (
                <section className="rounded-[18px] border border-border bg-card p-5 space-y-4">
                  <div className="flex flex-wrap items-center justify-between gap-3">
                    <div>
                      <h1 className="text-base font-semibold tracking-[-0.015em]">积分流水明细</h1>
                      <p className="mt-0.5 text-xs text-muted-foreground">每笔积分获取与消耗均有完整账本记录</p>
                    </div>
                    <div className="flex items-center gap-2">
                      <Select
                        value={txType}
                        onValueChange={v => {
                          setTxType(v)
                          setTxPage(1)
                        }}
                      >
                        <SelectTrigger className="w-[160px] h-8 text-xs">
                          <SelectValue placeholder="全部类型" />
                        </SelectTrigger>
                        <SelectContent>
                          <SelectItem value="all">全部变动类型</SelectItem>
                          {Object.entries(WALLET_TX_TYPE_LABELS).map(([k, label]) => (
                            <SelectItem key={k} value={k}>
                              {label}
                            </SelectItem>
                          ))}
                        </SelectContent>
                      </Select>
                      <Button type="button" variant="outline" size="icon-sm" onClick={() => void loadTransactions()}>
                        <RefreshCw className={cn("h-3.5 w-3.5", loadingTx && "animate-spin")} />
                      </Button>
                    </div>
                  </div>

                  {loadingTx ? (
                    <div className="h-32 animate-pulse rounded-xl bg-secondary/50" />
                  ) : txRows.length === 0 ? (
                    <p className="py-8 text-center text-xs text-muted-foreground">暂无积分流水记录</p>
                  ) : (
                    <TableWrap>
                      <Table>
                        <TableHead>
                          <TableRow>
                            <TableHeaderCell>类型</TableHeaderCell>
                            <TableHeaderCell>变动</TableHeaderCell>
                            <TableHeaderCell>变动后余额</TableHeaderCell>
                            <TableHeaderCell>说明</TableHeaderCell>
                            <TableHeaderCell>时间</TableHeaderCell>
                          </TableRow>
                        </TableHead>
                        <tbody>
                          {txRows.map(tx => (
                            <TableRow key={tx.id}>
                              <TableCell className="text-xs font-medium">
                                {getWalletTxTypeLabel(tx.type)}
                              </TableCell>
                              <TableCell
                                className={cn(
                                  "font-mono text-xs font-semibold",
                                  tx.amount_granules > 0 ? "text-success" : "text-destructive"
                                )}
                              >
                                {formatGranulesDelta(tx.amount_granules)}
                              </TableCell>
                              <TableCell className="font-mono text-xs">{tx.balance_after}</TableCell>
                              <TableCell className="text-xs text-muted-foreground max-w-[260px] truncate">
                                {tx.note || "—"}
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

              {/* TAB 6: ORDERS */}
              {activeTab === "orders" && (
                <section className="rounded-[18px] border border-border bg-card p-5 space-y-4">
                  <div className="flex flex-wrap items-center justify-between gap-3">
                    <SegmentedControl<"cash" | "redeem">
                      value={orderSubTab}
                      onChange={setOrderSubTab}
                      options={[
                        { value: "cash", label: `现金订单 (${cashOrders.length})` },
                        { value: "redeem", label: `积分兑换 (${redeemOrders.length})` },
                      ]}
                    />
                    <Button type="button" variant="outline" size="xs" onClick={() => void loadOrders()}>
                      <RefreshCw className={cn("h-3 w-3", loadingOrders && "animate-spin")} />
                      刷新
                    </Button>
                  </div>

                  {loadingOrders ? (
                    <div className="h-32 animate-pulse rounded-xl bg-secondary/50" />
                  ) : orderSubTab === "cash" ? (
                    cashOrders.length === 0 ? (
                      <p className="py-8 text-center text-xs text-muted-foreground">暂无现金购买记录</p>
                    ) : (
                      <TableWrap>
                        <Table>
                          <TableHead>
                            <TableRow>
                              <TableHeaderCell>订单号 / 套餐</TableHeaderCell>
                              <TableHeaderCell>实付金额</TableHeaderCell>
                              <TableHeaderCell>积分抵扣 / 返利</TableHeaderCell>
                              <TableHeaderCell>状态</TableHeaderCell>
                              <TableHeaderCell>下单时间</TableHeaderCell>
                            </TableRow>
                          </TableHead>
                          <tbody>
                            {cashOrders.map(ord => {
                              const ds = DISPLAY_STATUS_LABELS[ord.status as DisplayStatus] || {
                                label: ord.status,
                                tone: "neutral" as const,
                              }
                              return (
                                <TableRow key={ord.order_id}>
                                  <TableCell>
                                    <div className="text-xs font-medium">{ord.product_name}</div>
                                    <div className="font-mono text-[11px] text-muted-foreground">
                                      {ord.order_id}
                                    </div>
                                  </TableCell>
                                  <TableCell className="font-mono text-xs font-semibold">
                                    {formatYuan(ord.amount_cents)}
                                    {ord.original_amount_cents > ord.amount_cents && (
                                      <div className="text-[11px] font-normal text-muted-foreground line-through">
                                        {formatYuan(ord.original_amount_cents)}
                                      </div>
                                    )}
                                  </TableCell>
                                  <TableCell className="text-xs">
                                    {ord.points_used > 0 && (
                                      <div className="text-warning font-mono">
                                        抵扣 -{ord.points_used} 积分 ({formatYuan(ord.points_discount_cents)})
                                      </div>
                                    )}
                                    {ord.cashback_granules > 0 && (
                                      <div className="text-success font-mono">
                                        返利 +{ord.cashback_granules} 积分
                                      </div>
                                    )}
                                    {ord.points_used === 0 && ord.cashback_granules === 0 && (
                                      <span className="text-muted-foreground">—</span>
                                    )}
                                  </TableCell>
                                  <TableCell>
                                    <Badge
                                      variant={
                                        ds.tone === "success"
                                          ? "success"
                                          : ds.tone === "warning"
                                            ? "warning"
                                            : ds.tone === "danger"
                                              ? "destructive"
                                              : "default"
                                      }
                                    >
                                      {ds.label}
                                    </Badge>
                                  </TableCell>
                                  <TableCell className="font-mono text-[11px] text-muted-foreground">
                                    {formatDateTime(ord.created_at)}
                                  </TableCell>
                                </TableRow>
                              )
                            })}
                          </tbody>
                        </Table>
                      </TableWrap>
                    )
                  ) : redeemOrders.length === 0 ? (
                    <p className="py-8 text-center text-xs text-muted-foreground">暂无积分兑换记录</p>
                  ) : (
                    <TableWrap>
                      <Table>
                        <TableHead>
                          <TableRow>
                            <TableHeaderCell>兑换商品</TableHeaderCell>
                            <TableHeaderCell>消耗积分</TableHeaderCell>
                            <TableHeaderCell>结果说明</TableHeaderCell>
                            <TableHeaderCell>状态</TableHeaderCell>
                            <TableHeaderCell>时间</TableHeaderCell>
                          </TableRow>
                        </TableHead>
                        <tbody>
                          {redeemOrders.map(ord => (
                            <TableRow key={ord.id}>
                              <TableCell>
                                <div className="text-xs font-medium">{ord.item_name}</div>
                                <div className="text-[11px] text-muted-foreground">
                                  {getShopItemTypeMeta(ord.item_type)?.shortLabel || ord.item_type}
                                </div>
                              </TableCell>
                              <TableCell className="font-mono text-xs font-semibold text-destructive">
                                -{ord.cost_granules}
                              </TableCell>
                              <TableCell className="text-xs text-muted-foreground max-w-[260px]">
                                <div>{ord.result_summary || "—"}</div>
                                {ord.expires_at && (
                                  <div className="font-mono text-[11px]">
                                    到期：{formatDateTime(ord.expires_at)}
                                  </div>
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
                                      : "已到期回退"}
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
                </section>
              )}

              {activeTab === "requests" && <MyMediaRequestsSection />}
            </div>
          </div>
        ) : null}
      </main>

      {/* Redeem Confirm Dialog */}
      <Dialog open={Boolean(confirmItem)} onOpenChange={open => !open && setConfirmItem(null)}>
        <DialogContent className="max-w-sm">
          <DialogHeader>
            <DialogTitle>确认积分兑换？</DialogTitle>
            <DialogDescription>
              将消耗 <strong className="font-mono text-foreground">{confirmItem?.cost_granules}</strong> 积分兑换「
              {confirmItem?.name}」，兑换后立即生效且不支持退还。
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => setConfirmItem(null)} disabled={redeeming}>
              取消
            </Button>
            <Button type="button" onClick={() => void handleConfirmRedeem()} disabled={redeeming}>
              {redeeming && <Loader2 className="h-4 w-4 animate-spin" />}
              确认兑换
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* Self-Unban Confirm Dialog */}
      <Dialog open={unbanConfirmOpen} onOpenChange={setUnbanConfirmOpen}>
        <DialogContent className="max-w-sm">
          <DialogHeader>
            <DialogTitle>确认消耗积分解封账号？</DialogTitle>
            <DialogDescription>
              将扣除 <strong className="font-mono text-foreground">{profile?.ban.unban_cost}</strong> 积分立即解除到期封禁，并赠送{" "}
              {profile?.ban.unban_buffer_days} 天缓冲期与清零宽限天数。
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => setUnbanConfirmOpen(false)} disabled={unbanBusy}>
              取消
            </Button>
            <Button type="button" variant="destructive" onClick={() => void handleSelfUnban()} disabled={unbanBusy}>
              {unbanBusy && <Loader2 className="h-4 w-4 animate-spin" />}
              确认解封
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  )
}
