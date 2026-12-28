import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { Link, useParams, useSearchParams } from "react-router-dom"
import {
  AlertCircle,
  AlertTriangle,
  ArrowLeft,
  Check,
  CheckCircle2,
  Clock,
  Coins,
  Copy,
  Crown,
  ExternalLink,
  Eye,
  EyeOff,
  Loader2,
  Moon,
  RefreshCw,
  Search,
  ShieldCheck,
  Sparkles,
  Sun,
  UserCheck,
  UserPlus,
  XCircle,
} from "lucide-react"
import { HexgateLogo } from "@/components/HexgateLogo"
import { PayQRCode } from "@/components/PayQRCode"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { getUserToken } from "@/lib/economy"
import { usePolling } from "@/lib/usePolling"
import {
  DISPLAY_STATUS_LABELS,
  PRODUCT_TYPE_META,
  createPublicPayOrder,
  fetchPublicPayOrder,
  fetchPublicPayProducts,
  formatCountdown,
  formatDateOnly,
  formatDateTime,
  formatPerDayPrice,
  formatYuan,
  getProductTypeMeta,
  previewPublicPayDiscount,
  refreshPublicPayOrder,
  validateNewUsername,
  type PaymentProductType,
  type PointsDiscountQuote,
  type PublicPaymentCategory,
  type PublicPaymentOrder,
  type PublicPaymentProduct,
} from "@/lib/payment"
import { useTheme } from "@/lib/theme"
import { useToast } from "@/lib/toast"
import { appPath, cn, copyText, hexRoute, isEmbeddedInLux, isUnifiedLuxSpa } from "@/lib/utils"

const ACTIVE_ORDER_STORAGE_KEY = "hexgate:public-pay:active-order"

interface SavedOrderRef {
  order_id: string
  query_token: string
}

function loadSavedOrderRef(): SavedOrderRef | null {
  try {
    const raw = sessionStorage.getItem(ACTIVE_ORDER_STORAGE_KEY)
    if (!raw) return null
    const parsed = JSON.parse(raw) as Partial<SavedOrderRef>
    if (typeof parsed.order_id === "string" && typeof parsed.query_token === "string") {
      return { order_id: parsed.order_id, query_token: parsed.query_token }
    }
  } catch {
    // ignore storage errors
  }
  return null
}

function saveOrderRef(ref: SavedOrderRef | null) {
  try {
    if (!ref) {
      sessionStorage.removeItem(ACTIVE_ORDER_STORAGE_KEY)
    } else {
      sessionStorage.setItem(ACTIVE_ORDER_STORAGE_KEY, JSON.stringify(ref))
    }
  } catch {
    // ignore storage errors
  }
}

function categoryIcon(type: PaymentProductType) {
  switch (type) {
    case "plan_renew":
      return Sparkles
    case "permanent":
      return Crown
    case "plan_new":
      return UserPlus
    case "whitelist":
      return ShieldCheck
  }
}

type FlowStep = 1 | 2 | 3 | 4

function deriveStepFromOrder(order: PublicPaymentOrder | null): FlowStep {
  if (!order) return 1
  if (order.status === "pending") return 3
  return 4
}

function PayOrderCountdownDetails({
  order,
  copiedKey,
  onCopyOrderId,
}: {
  order: PublicPaymentOrder
  copiedKey: string
  onCopyOrderId: (orderId: string) => void
}) {
  const [nowMs, setNowMs] = useState(() => Date.now())

  useEffect(() => {
    if (order.status !== "pending") return
    let timer: ReturnType<typeof setInterval> | null = null
    const stop = () => {
      if (timer !== null) {
        clearInterval(timer)
        timer = null
      }
    }
    const start = () => {
      if (timer !== null) return
      timer = setInterval(() => setNowMs(Date.now()), 1000)
    }
    const onVisibilityChange = () => {
      if (document.hidden) {
        stop()
      } else {
        setNowMs(Date.now())
        start()
      }
    }
    if (typeof document === "undefined" || !document.hidden) {
      setNowMs(Date.now())
      start()
    }
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", onVisibilityChange)
    }
    return () => {
      stop()
      if (typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", onVisibilityChange)
      }
    }
  }, [order.status, order.expires_at])

  const remainingMs = useMemo(() => {
    if (!order.expires_at) return 0
    const ts = new Date(order.expires_at).getTime()
    if (Number.isNaN(ts)) return 0
    return Math.max(0, ts - nowMs)
  }, [order.expires_at, nowMs])

  const isCountdownOver = order.status === "pending" && remainingMs === 0

  return (
    <>
      <dl className="space-y-2 border-y border-border/80 py-3.5 text-[13px]">
        <div className="flex items-center justify-between gap-3">
          <dt className="text-muted-foreground">购买套餐</dt>
          <dd className="font-medium text-foreground">{order.product_name}</dd>
        </div>
        <div className="flex items-center justify-between gap-3">
          <dt className="text-muted-foreground">生效账号</dt>
          <dd className="font-mono text-foreground">{order.emby_user_name}</dd>
        </div>
        <div className="flex items-center justify-between gap-3">
          <dt className="text-muted-foreground">订单号</dt>
          <dd className="flex items-center gap-1.5 font-mono text-xs text-foreground">
            <span className="truncate max-w-[170px]">{order.order_id}</span>
            <button
              type="button"
              onClick={() => onCopyOrderId(order.order_id)}
              className="text-muted-foreground hover:text-foreground cursor-pointer"
              aria-label="复制订单号"
            >
              {copiedKey === "order_id" ? (
                <Check className="h-3.5 w-3.5 text-success" />
              ) : (
                <Copy className="h-3.5 w-3.5" />
              )}
            </button>
          </dd>
        </div>
        <div className="flex items-center justify-between gap-3">
          <dt className="text-muted-foreground">支付倒计时</dt>
          <dd
            className={cn(
              "inline-flex items-center gap-1 font-mono font-semibold",
              isCountdownOver ? "text-destructive" : "text-warning"
            )}
          >
            <Clock className="h-3.5 w-3.5" />
            {isCountdownOver ? "已超时" : formatCountdown(remainingMs)}
          </dd>
        </div>
      </dl>

      <div
        role="status"
        aria-live="polite"
        className="flex items-center gap-2 text-xs text-muted-foreground"
      >
        <Loader2 className="h-3.5 w-3.5 animate-spin text-primary shrink-0" />
        <span>
          {isCountdownOver
            ? "订单可能已超时，请点击刷新确认最终状态或重新下单。"
            : "系统每 3 秒自动检测付款结果，支付成功后将自动跳转。"}
        </span>
      </div>
    </>
  )
}

export default function PayPage() {
  const embedded = isEmbeddedInLux()
  const brand = embedded ? "Lux" : "Emby"
  const { orderId: routeOrderId = "" } = useParams<{ orderId?: string }>()
  const [searchParams, setSearchParams] = useSearchParams()
  const { colorMode, setColorMode } = useTheme()
  const { toast } = useToast()

  const isDark =
    colorMode === "dark" ||
    (colorMode === "system" &&
      typeof window !== "undefined" &&
      window.matchMedia("(prefers-color-scheme: dark)").matches)

  // Catalog state
  const [loadingCatalog, setLoadingCatalog] = useState(true)
  const [catalogError, setCatalogError] = useState("")
  const [payEnabled, setPayEnabled] = useState(true)
  const [supportContact, setSupportContact] = useState("")
  const [categories, setCategories] = useState<PublicPaymentCategory[]>([])
  const [products, setProducts] = useState<PublicPaymentProduct[]>([])
  const [activeCategory, setActiveCategory] = useState<PaymentProductType | "">("")
  const [pointsDiscountEnabled, setPointsDiscountEnabled] = useState(false)
  const [maxPointsDiscountPct, setMaxPointsDiscountPct] = useState(0)
  const [cashbackRatePct, setCashbackRatePct] = useState(0)

  // Mode & Flow state
  const [lookupMode, setLookupMode] = useState(false)
  const [step, setStep] = useState<FlowStep>(1)
  const [selectedProduct, setSelectedProduct] = useState<PublicPaymentProduct | null>(null)

  // Identity & Points Discount state (Step 2)
  const [username, setUsername] = useState("")
  const [password, setPassword] = useState("")
  const [confirmPassword, setConfirmPassword] = useState("")
  const [email, setEmail] = useState("")
  const [showPassword, setShowPassword] = useState(false)
  const [touched, setTouched] = useState<Record<string, boolean>>({})
  const [submitting, setSubmitting] = useState(false)
  const [submitError, setSubmitError] = useState("")
  const [useSessionAuth, setUseSessionAuth] = useState(false)
  const [sessionUserName, setSessionUserName] = useState("")
  const [discountQuote, setDiscountQuote] = useState<PointsDiscountQuote | null>(null)
  const [loadingDiscount, setLoadingDiscount] = useState(false)
  const [applyPoints, setApplyPoints] = useState(false)
  const [pointsInput, setPointsInput] = useState("")

  const usernameRef = useRef<HTMLInputElement>(null)
  const passwordRef = useRef<HTMLInputElement>(null)
  const confirmRef = useRef<HTMLInputElement>(null)
  const emailRef = useRef<HTMLInputElement>(null)

  // Active order state (Step 3 / 4)
  const [order, setOrder] = useState<PublicPaymentOrder | null>(null)
  const [orderToken, setOrderToken] = useState("")
  const [refreshingOrder, setRefreshingOrder] = useState(false)
  const [copiedKey, setCopiedKey] = useState("")

  // Order lookup form state
  const [lookupOrderId, setLookupOrderId] = useState(routeOrderId)
  const [lookupToken, setLookupToken] = useState(searchParams.get("token") || "")
  const [lookupLoading, setLookupLoading] = useState(false)
  const [lookupError, setLookupError] = useState("")

  const loadCatalog = useCallback(async () => {
    setLoadingCatalog(true)
    setCatalogError("")
    try {
      const res = await fetchPublicPayProducts()
      setPayEnabled(res.pay_enabled)
      setSupportContact(res.support_contact || "")
      setPointsDiscountEnabled(Boolean(res.points_discount_enabled))
      setMaxPointsDiscountPct(res.max_points_discount_pct || 0)
      setCashbackRatePct(res.cashback_rate_pct || 0)
      setCategories(res.categories || [])
      setProducts(res.data || [])
      if (res.categories && res.categories.length > 0) {
        setActiveCategory(prev =>
          prev && res.categories.some(c => c.type === prev) ? prev : res.categories[0].type
        )
      }
    } catch (err) {
      setCatalogError(err instanceof Error ? err.message : "加载套餐失败，请稍后重试")
    } finally {
      setLoadingCatalog(false)
    }
  }, [])

  useEffect(() => {
    void loadCatalog()
  }, [loadCatalog])

  // Restore order from deep link (/pay/order/:orderId?token=...) or sessionStorage
  useEffect(() => {
    const paramToken = searchParams.get("token") || ""
    const paramOrder = routeOrderId || searchParams.get("order_id") || ""
    if (paramOrder && paramToken) {
      setLookupOrderId(paramOrder)
      setLookupToken(paramToken)
      setLookupLoading(true)
      setLookupError("")
      fetchPublicPayOrder(paramOrder, paramToken)
        .then(ord => {
          setOrder(ord)
          setOrderToken(paramToken)
          saveOrderRef({ order_id: ord.order_id, query_token: paramToken })
          setLookupMode(false)
          setStep(deriveStepFromOrder(ord))
        })
        .catch(err => {
          setLookupMode(true)
          setLookupError(err instanceof Error ? err.message : "订单不存在或查询令牌无效")
        })
        .finally(() => setLookupLoading(false))
      return
    }
    if (searchParams.get("view") === "lookup") {
      setLookupMode(true)
      return
    }
    const saved = loadSavedOrderRef()
    if (saved) {
      setLookupOrderId(saved.order_id)
      setLookupToken(saved.query_token)
    }
  }, [routeOrderId, searchParams])

  // Automatic 3-second polling while pending or granting (pauses in background & avoids timer churn)
  const shouldPollOrder = Boolean(
    order?.order_id && orderToken && (order.status === "pending" || order.status === "paid")
  )
  const pollOrderId = order?.order_id ?? ""

  usePolling(
    async () => {
      if (!pollOrderId || !orderToken) return
      try {
        const latest = await fetchPublicPayOrder(pollOrderId, orderToken)
        setOrder(latest)
        const nextStep = deriveStepFromOrder(latest)
        setStep(prev => (nextStep !== prev && (latest.status !== "pending" || prev === 4) ? nextStep : prev))
      } catch {
        // transient poll error — wait for next cycle
      }
    },
    3000,
    {
      enabled: shouldPollOrder,
      immediate: false,
      restartKey: `${pollOrderId}:${orderToken}`,
    }
  )

  const visibleProducts = useMemo(
    () => products.filter(p => p.product_type === activeCategory),
    [products, activeCategory]
  )

  const activeCategoryMeta = useMemo(
    () => (activeCategory ? getProductTypeMeta(activeCategory, embedded) : null),
    [activeCategory, embedded]
  )

  // Field validation (shown only after blur or submit attempt)
  const isNewAccount = selectedProduct?.product_type === "plan_new"

  const fieldErrors = useMemo(() => {
    const errs: Record<string, string> = {}
    if (!selectedProduct) return errs
    if (isNewAccount) {
      const uErr = validateNewUsername(username, embedded)
      if (uErr) errs.username = uErr
      if (password.length < 6) errs.password = "密码长度至少需要 6 位字符"
      if (confirmPassword !== password) errs.confirmPassword = "两次输入的密码不一致"
      if (email.trim() && !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email.trim())) {
        errs.email = "邮箱格式不正确，例如 you@example.com"
      }
    } else if (!useSessionAuth) {
      if (!username.trim()) errs.username = `请输入您的 ${brand} 用户名`
      if (!password) errs.password = `请输入 ${brand} 账号密码以核验身份`
    }
    return errs
  }, [selectedProduct, isNewAccount, useSessionAuth, username, password, confirmPassword, email, embedded, brand])

  const effectivePointsUsed = useMemo(() => {
    if (!applyPoints || !discountQuote || !discountQuote.enabled) return 0
    const parsed = Math.floor(Number(pointsInput))
    if (!Number.isFinite(parsed) || parsed <= 0) return 0
    return Math.min(parsed, discountQuote.max_usable_points)
  }, [applyPoints, discountQuote, pointsInput])

  const effectiveDiscountCents = useMemo(() => {
    if (!selectedProduct || effectivePointsUsed <= 0 || !discountQuote || discountQuote.points_per_yuan <= 0) {
      return 0
    }
    const raw = Math.floor((effectivePointsUsed * 100) / discountQuote.points_per_yuan)
    return Math.min(raw, discountQuote.max_discount_cents, Math.max(0, selectedProduct.price_cents - 1))
  }, [selectedProduct, effectivePointsUsed, discountQuote])

  const effectivePayCents = useMemo(() => {
    if (!selectedProduct) return 0
    return Math.max(1, selectedProduct.price_cents - effectiveDiscountCents)
  }, [selectedProduct, effectiveDiscountCents])

  const handleSelectProduct = (prod: PublicPaymentProduct) => {
    if (prod.sold_out) return
    setSelectedProduct(prod)
    setSubmitError("")
    setTouched({})
    setPassword("")
    setConfirmPassword("")
    setShowPassword(false)
    setDiscountQuote(null)
    setApplyPoints(false)
    setPointsInput("")
    setSessionUserName("")
    setUseSessionAuth(false)
    setStep(2)

    if (prod.product_type !== "plan_new" && getUserToken()) {
      setLoadingDiscount(true)
      previewPublicPayDiscount({ product_id: prod.id, use_points: 0, use_session: true })
        .then(res => {
          setUseSessionAuth(true)
          setSessionUserName(res.emby_user_name)
          setDiscountQuote(res.quote)
          if (res.quote.enabled && res.quote.max_usable_points > 0) {
            setPointsInput(String(res.quote.max_usable_points))
          }
        })
        .catch(() => {
          setUseSessionAuth(false)
          setSessionUserName("")
        })
        .finally(() => setLoadingDiscount(false))
    }
  }

  const handlePreviewDiscountManual = async () => {
    if (!selectedProduct || isNewAccount) return
    setSubmitError("")
    setTouched(t => ({ ...t, username: true, password: true }))
    if (!username.trim()) {
      usernameRef.current?.focus()
      return
    }
    if (!password) {
      passwordRef.current?.focus()
      return
    }
    setLoadingDiscount(true)
    try {
      const res = await previewPublicPayDiscount({
        product_id: selectedProduct.id,
        username: username.trim(),
        password,
        use_points: 0,
      })
      setDiscountQuote(res.quote)
      if (res.quote.enabled && res.quote.max_usable_points > 0) {
        setApplyPoints(true)
        setPointsInput(String(res.quote.max_usable_points))
        toast({
          text: `账号已核验！可用 ${res.quote.user_balance} 积分，本单最多抵扣 ${res.quote.max_usable_points} 积分`,
          variant: "success",
        })
      } else {
        toast({ text: `账号已核验（当前积分 ${res.quote.user_balance}）`, variant: "info" })
      }
    } catch (err) {
      setSubmitError(err instanceof Error ? err.message : "账号核验失败")
    } finally {
      setLoadingDiscount(false)
    }
  }

  const handleBackToCatalog = () => {
    setLookupMode(false)
    setStep(1)
    setSubmitError("")
  }

  const handleResetPurchase = () => {
    saveOrderRef(null)
    setOrder(null)
    setOrderToken("")
    setSelectedProduct(null)
    setUsername("")
    setPassword("")
    setConfirmPassword("")
    setEmail("")
    setTouched({})
    setSubmitError("")
    setLookupMode(false)
    setStep(1)
    setSearchParams({}, { replace: true })
    void loadCatalog()
  }

  const handleCreateOrder = async (e: React.FormEvent) => {
    e.preventDefault()
    if (!selectedProduct) return
    setSubmitError("")
    setTouched({ username: true, password: true, confirmPassword: true, email: true })

    if (fieldErrors.username) {
      usernameRef.current?.focus()
      return
    }
    if (fieldErrors.password) {
      passwordRef.current?.focus()
      return
    }
    if (fieldErrors.confirmPassword) {
      confirmRef.current?.focus()
      return
    }
    if (fieldErrors.email) {
      emailRef.current?.focus()
      return
    }

    setSubmitting(true)
    try {
      const created = await createPublicPayOrder({
        product_id: selectedProduct.id,
        username: useSessionAuth ? undefined : username.trim(),
        password: useSessionAuth ? undefined : password,
        email: isNewAccount ? email.trim() : undefined,
        use_points: !isNewAccount ? effectivePointsUsed : 0,
        use_session: !isNewAccount && useSessionAuth,
      })
      const token = created.query_token || ""
      setOrder(created)
      setOrderToken(token)
      if (token) {
        saveOrderRef({ order_id: created.order_id, query_token: token })
        setLookupOrderId(created.order_id)
        setLookupToken(token)
        setSearchParams({ order_id: created.order_id, token }, { replace: true })
      }
      // Clear password from memory immediately after submission
      setPassword("")
      setConfirmPassword("")
      setStep(deriveStepFromOrder(created))
    } catch (err) {
      setSubmitError(err instanceof Error ? err.message : "创建订单失败，请稍后重试")
    } finally {
      setSubmitting(false)
    }
  }

  const handleRefreshOrder = async () => {
    if (!order || !orderToken) return
    setRefreshingOrder(true)
    try {
      const latest = await refreshPublicPayOrder(order.order_id, orderToken)
      setOrder(latest)
      setStep(deriveStepFromOrder(latest))
      if (latest.status === "fulfilled") {
        toast({ text: "支付已确认，权益已到账", variant: "success" })
      } else if (latest.status === "pending") {
        toast({ text: "暂未检测到付款到账，请完成扫码后再试", variant: "info" })
      }
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "刷新状态失败", variant: "error" })
    } finally {
      setRefreshingOrder(false)
    }
  }

  const handleLookupSubmit = async (e: React.FormEvent) => {
    e.preventDefault()
    setLookupError("")
    const oid = lookupOrderId.trim()
    const tok = lookupToken.trim()
    if (!oid || !tok) {
      setLookupError("请输入完整的订单号与查询令牌")
      return
    }
    setLookupLoading(true)
    try {
      const found = await fetchPublicPayOrder(oid, tok)
      setOrder(found)
      setOrderToken(tok)
      saveOrderRef({ order_id: found.order_id, query_token: tok })
      setLookupMode(false)
      setStep(deriveStepFromOrder(found))
      setSearchParams({ order_id: found.order_id, token: tok }, { replace: true })
    } catch (err) {
      setLookupError(err instanceof Error ? err.message : "订单不存在或查询令牌无效")
    } finally {
      setLookupLoading(false)
    }
  }

  const handleCopy = async (key: string, value: string, label: string) => {
    try {
      await copyText(value)
      setCopiedKey(key)
      toast({ text: `${label}已复制`, variant: "success" })
      window.setTimeout(() => setCopiedKey(curr => (curr === key ? "" : curr)), 1800)
    } catch {
      toast({ text: "复制失败，请手动选中复制", variant: "error" })
    }
  }

  const orderShareLink = useMemo(() => {
    if (!order || !orderToken || typeof window === "undefined") return ""
    return `${window.location.origin}${appPath(`/pay/order/${encodeURIComponent(order.order_id)}`)}?token=${encodeURIComponent(orderToken)}`
  }, [order, orderToken])

  const steps: { id: FlowStep; label: string }[] = [
    { id: 1, label: "选择套餐" },
    { id: 2, label: "核验账号" },
    { id: 3, label: "扫码付款" },
    { id: 4, label: "开通结果" },
  ]

  return (
    <div className="min-h-dvh bg-background text-foreground flex flex-col">
      {/* Clean Public Header */}
      <header className="hg-glass sticky top-0 z-30 border-b border-border/80">
        <div className="mx-auto flex h-14 w-full max-w-[1080px] items-center justify-between gap-3 px-4 sm:px-6">
          <div className="flex items-center gap-2.5">
            {isUnifiedLuxSpa() && (
              <Link
                to="/"
                className="inline-flex h-8 items-center gap-1 rounded-full border border-border bg-card px-2.5 text-xs font-medium text-foreground transition-colors hover:bg-secondary"
              >
                <ArrowLeft className="h-3.5 w-3.5 text-primary" />
                <span>返回 Lux</span>
              </Link>
            )}
            <button
              type="button"
              onClick={handleBackToCatalog}
              className="flex items-center gap-2.5 text-foreground cursor-pointer"
            >
              {isUnifiedLuxSpa() ? (
                <span className="flex h-7.5 w-7.5 items-center justify-center rounded-[9px] bg-foreground text-background shadow-xs">
                  <svg viewBox="0 0 24 24" className="h-4 w-4 fill-current" aria-hidden="true">
                    <path d="M8.2 5.4a1.2 1.2 0 0 1 1.82-1.03l10.2 6.2a1.2 1.2 0 0 1 0 2.06l-10.2 6.2A1.2 1.2 0 0 1 8.2 17.8V5.4Z" />
                  </svg>
                </span>
              ) : (
                <span className="flex h-7.5 w-7.5 items-center justify-center rounded-[9px] bg-primary text-primary-foreground shadow-xs">
                  <HexgateLogo className="h-[16px] w-[16px] text-primary-foreground" />
                </span>
              )}
              <span className="text-[15px] font-bold tracking-[-0.025em]">{isUnifiedLuxSpa() ? "Lux" : "Hexgate"}</span>
              <span className="hidden sm:inline text-xs text-muted-foreground border-l border-border pl-2.5">
                会员自助服务
              </span>
            </button>
          </div>

          <div className="flex items-center gap-2">
            <Link
              to={hexRoute("/my")}
              className="inline-flex h-8 items-center gap-1.5 rounded-full border border-border bg-card px-3 text-xs font-medium text-foreground transition-colors hover:bg-secondary"
            >
              <Coins className="h-3.5 w-3.5 text-warning" />
              个人中心
            </Link>
            <Button
              type="button"
              variant={lookupMode ? "default" : "outline"}
              size="sm"
              className="rounded-full h-8 text-xs"
              onClick={() => {
                setLookupMode(v => !v)
                setLookupError("")
              }}
            >
              <Search className="h-3.5 w-3.5" />
              {lookupMode ? "返回选购" : "查询订单"}
            </Button>
            <button
              type="button"
              onClick={() => setColorMode(isDark ? "light" : "dark")}
              className="flex h-8 w-8 items-center justify-center rounded-full border border-border bg-card text-muted-foreground transition-colors hover:text-foreground cursor-pointer"
              aria-label={isDark ? "切换为浅色模式" : "切换为深色模式"}
              title={isDark ? "切换为浅色模式" : "切换为深色模式"}
            >
              {isDark ? <Sun className="h-3.5 w-3.5" /> : <Moon className="h-3.5 w-3.5" />}
            </button>
          </div>
        </div>
      </header>

      <main className="mx-auto w-full max-w-[1080px] flex-1 px-4 py-6 sm:px-6 sm:py-8">
        {/* Progress Stepper (hidden in lookup mode or disabled state) */}
        {!lookupMode && payEnabled && !loadingCatalog && !catalogError && products.length > 0 && (
          <nav aria-label="购买进度" className="mb-7">
            <ol className="flex items-center gap-2 sm:gap-3 overflow-x-auto pb-1">
              {steps.map((s, idx) => {
                const done = step > s.id
                const current = step === s.id
                return (
                  <li
                    key={s.id}
                    aria-current={current ? "step" : undefined}
                    className="flex items-center gap-2 shrink-0"
                  >
                    <span
                      className={cn(
                        "flex h-6 w-6 items-center justify-center rounded-full text-xs font-semibold transition-colors",
                        done
                          ? "bg-success text-success-foreground"
                          : current
                            ? "bg-primary text-primary-foreground"
                            : "bg-secondary text-muted-foreground"
                      )}
                    >
                      {done ? <Check className="h-3.5 w-3.5" /> : s.id}
                    </span>
                    <span
                      className={cn(
                        "text-[13px]",
                        current ? "font-semibold text-foreground" : "text-muted-foreground"
                      )}
                    >
                      {s.label}
                    </span>
                    {idx < steps.length - 1 && (
                      <span className="h-px w-6 sm:w-10 bg-border" aria-hidden="true" />
                    )}
                  </li>
                )
              })}
            </ol>
          </nav>
        )}

        {/* LOOKUP VIEW */}
        {lookupMode ? (
          <section className="mx-auto max-w-lg rounded-[20px] border border-border bg-card p-6 sm:p-7">
            <div className="mb-5">
              <h1 className="text-lg font-bold tracking-[-0.02em]">查询订单状态</h1>
              <p className="mt-1 text-[13px] text-muted-foreground">
                输入下单后生成的订单号和查询令牌，可随时查看支付进度与开通结果。
              </p>
            </div>
            <form onSubmit={handleLookupSubmit} className="space-y-4">
              <div className="space-y-1.5">
                <Label htmlFor="lookup-order-id">订单号</Label>
                <Input
                  id="lookup-order-id"
                  name="order_id"
                  value={lookupOrderId}
                  onChange={e => setLookupOrderId(e.target.value)}
                  placeholder="例如 HG20261222..."
                  autoCorrect="off"
                  autoCapitalize="none"
                  spellCheck={false}
                  required
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="lookup-token">查询令牌</Label>
                <Input
                  id="lookup-token"
                  name="token"
                  value={lookupToken}
                  onChange={e => setLookupToken(e.target.value)}
                  placeholder="下单后页面提供的 32 位令牌"
                  autoCorrect="off"
                  autoCapitalize="none"
                  spellCheck={false}
                  required
                />
              </div>
              {lookupError && (
                <div
                  role="alert"
                  className="flex items-start gap-2 rounded-xl border border-destructive/30 bg-destructive/8 px-3.5 py-2.5 text-[13px] text-destructive"
                >
                  <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
                  <span>{lookupError}</span>
                </div>
              )}
              <div className="flex items-center justify-end gap-2 pt-2">
                <Button type="button" variant="outline" onClick={() => setLookupMode(false)}>
                  返回
                </Button>
                <Button type="submit" disabled={lookupLoading}>
                  {lookupLoading && <Loader2 className="h-4 w-4 animate-spin" />}
                  查询订单
                </Button>
              </div>
            </form>
          </section>
        ) : loadingCatalog ? (
          <div className="grid gap-5 md:grid-cols-[220px_1fr]">
            <div className="h-56 animate-pulse rounded-[18px] border border-border bg-card" />
            <div className="grid gap-4 sm:grid-cols-2">
              <div className="h-48 animate-pulse rounded-[18px] border border-border bg-card" />
              <div className="h-48 animate-pulse rounded-[18px] border border-border bg-card" />
            </div>
          </div>
        ) : catalogError ? (
          <section className="mx-auto max-w-md rounded-[20px] border border-border bg-card p-7 text-center">
            <AlertTriangle className="mx-auto h-9 w-9 text-warning" />
            <h1 className="mt-3 text-base font-semibold">无法加载套餐信息</h1>
            <p className="mt-1.5 text-[13px] text-muted-foreground">{catalogError}</p>
            <Button className="mt-5" onClick={() => void loadCatalog()}>
              <RefreshCw className="h-4 w-4" />
              重新加载
            </Button>
          </section>
        ) : !payEnabled || products.length === 0 ? (
          <section className="mx-auto max-w-md rounded-[20px] border border-border bg-card p-8 text-center">
            <Sparkles className="mx-auto h-9 w-9 text-muted-foreground" />
            <h1 className="mt-3 text-base font-semibold">自助开通服务暂未开启</h1>
            <p className="mt-1.5 text-[13px] text-muted-foreground">
              当前没有可购买的在线套餐，如需续费或开号请联系管理员。
            </p>
            {supportContact && (
              <p className="mt-4 inline-flex items-center gap-1.5 rounded-full border border-border bg-secondary/70 px-3.5 py-1.5 text-xs font-medium text-foreground">
                联系方式：{supportContact}
              </p>
            )}
          </section>
        ) : step === 1 ? (
          /* STEP 1: Left Sidebar Category Switcher + Flat Product Cards */
          <div className="grid gap-6 md:grid-cols-[220px_minmax(0,1fr)] items-start">
            {/* Desktop Sidebar / Mobile Pill Rail */}
            <aside aria-label="服务分类" className="md:sticky md:top-20">
              <div className="mb-3 hidden md:block px-2">
                <h1 className="text-[19px] font-bold tracking-[-0.025em]">选择服务</h1>
                <p className="mt-0.5 text-xs text-muted-foreground">免登录自助办理，支付后自动生效</p>
              </div>
              <nav className="flex gap-2 overflow-x-auto pb-1 md:flex-col md:gap-1 md:overflow-visible">
                {categories.map(cat => {
                  const Icon = categoryIcon(cat.type)
                  const active = cat.type === activeCategory
                  return (
                    <button
                      key={cat.type}
                      type="button"
                      onClick={() => setActiveCategory(cat.type)}
                      aria-current={active ? "page" : undefined}
                      className={cn(
                        "flex shrink-0 items-center justify-between gap-2.5 rounded-xl px-3.5 py-2.5 text-left text-[13.5px] transition-colors cursor-pointer",
                        active
                          ? "bg-primary text-primary-foreground font-semibold shadow-xs"
                          : "bg-card text-muted-foreground hover:bg-secondary hover:text-foreground border border-border md:border-transparent md:bg-transparent"
                      )}
                    >
                      <span className="flex items-center gap-2.5">
                        <Icon className="h-4 w-4 shrink-0" />
                        <span>{cat.label}</span>
                      </span>
                      <span
                        className={cn(
                          "rounded-full px-1.5 py-0.5 text-[11px] font-mono",
                          active
                            ? "bg-white/20 text-primary-foreground"
                            : "bg-secondary text-muted-foreground"
                        )}
                      >
                        {cat.count}
                      </span>
                    </button>
                  )
                })}
              </nav>

              {order && orderToken && (
                <div className="mt-4 hidden md:block rounded-xl border border-border bg-card p-3.5">
                  <div className="text-xs font-medium text-muted-foreground">最近一笔订单</div>
                  <div className="mt-1 truncate font-mono text-xs text-foreground">{order.order_id}</div>
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    className="mt-2.5 w-full h-7.5 text-xs"
                    onClick={() => setStep(deriveStepFromOrder(order))}
                  >
                    返回查看
                  </Button>
                </div>
              )}
            </aside>

            {/* Right Flat Product Grid (no nested outer wrapper card!) */}
            <section className="min-w-0">
              {activeCategoryMeta && (
                <div className="mb-4 flex items-baseline justify-between gap-3">
                  <div>
                    <h2 className="text-base font-semibold tracking-[-0.015em]">
                      {activeCategoryMeta.label}
                    </h2>
                    <p className="mt-0.5 text-xs text-muted-foreground">
                      {activeCategoryMeta.description}
                    </p>
                  </div>
                </div>
              )}

              <div className="grid gap-4 sm:grid-cols-2">
                {visibleProducts.map(prod => {
                  const perDay = formatPerDayPrice(prod.price_cents, prod.duration_days)
                  return (
                    <article
                      key={prod.id}
                      className={cn(
                        "flex flex-col justify-between rounded-[18px] border border-border bg-card p-5 transition-all",
                        prod.sold_out
                          ? "opacity-65"
                          : "hover:border-primary/45 hover:shadow-[var(--hg-shadow-card)]"
                      )}
                    >
                      <div>
                        <div className="flex items-start justify-between gap-2">
                          <h3 className="text-[15.5px] font-semibold tracking-[-0.015em] text-foreground">
                            {prod.name}
                          </h3>
                          <div className="flex items-center gap-1.5 shrink-0">
                            {prod.badge && (
                              <Badge variant="primary" className="text-[11px]">
                                {prod.badge}
                              </Badge>
                            )}
                            {prod.sold_out && (
                              <Badge variant="destructive" className="text-[11px]">
                                已售罄
                              </Badge>
                            )}
                          </div>
                        </div>

                        {prod.description && (
                          <p className="mt-1.5 text-[12.5px] text-muted-foreground leading-relaxed">
                            {prod.description}
                          </p>
                        )}

                        <div className="mt-4 flex items-baseline gap-2">
                          <span className="text-[28px] font-bold tracking-[-0.03em] font-mono text-foreground">
                            {formatYuan(prod.price_cents)}
                          </span>
                          {prod.duration_days > 0 ? (
                            <span className="text-xs text-muted-foreground">/ {prod.duration_days} 天</span>
                          ) : (
                            <span className="text-xs text-muted-foreground">/ 永久有效</span>
                          )}
                          {perDay && (
                            <span className="ml-auto text-xs text-muted-foreground">{perDay}</span>
                          )}
                        </div>

                        {prod.features.length > 0 && (
                          <ul className="mt-4 space-y-1.5 border-t border-border/70 pt-3.5 text-[12.5px] text-muted-foreground">
                            {prod.features.map((feat, i) => (
                              <li key={i} className="flex items-start gap-2">
                                <Check className="mt-0.5 h-3.5 w-3.5 shrink-0 text-success" />
                                <span>{feat}</span>
                              </li>
                            ))}
                          </ul>
                        )}
                      </div>

                      <div className="mt-5 flex items-center justify-between gap-3 pt-1">
                        <span className="text-[11.5px] text-muted-foreground">
                          {prod.stock > 0
                            ? prod.sold_out
                              ? "库存已空"
                              : `剩余 ${prod.remaining} 份`
                            : prod.per_user_limit > 0
                              ? `每人限购 ${prod.per_user_limit} 次`
                              : "实时自动生效"}
                        </span>
                        <Button
                          type="button"
                          size="sm"
                          disabled={prod.sold_out}
                          onClick={() => handleSelectProduct(prod)}
                        >
                          {prod.sold_out ? "已售罄" : "选择此套餐"}
                        </Button>
                      </div>
                    </article>
                  )
                })}
              </div>
            </section>
          </div>
        ) : step === 2 && selectedProduct ? (
          /* STEP 2: Identity Confirmation Form */
          <section className="mx-auto max-w-xl">
            <button
              type="button"
              onClick={handleBackToCatalog}
              className="mb-4 inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground hover:text-foreground cursor-pointer"
            >
              <ArrowLeft className="h-3.5 w-3.5" />
              返回重新选择套餐
            </button>

            <div className="rounded-[20px] border border-border bg-card p-6 sm:p-7">
              <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border pb-4">
                <div>
                  <div className="flex items-center gap-2">
                    <h1 className="text-[17px] font-bold tracking-[-0.02em]">
                      {selectedProduct.name}
                    </h1>
                    <Badge variant={PRODUCT_TYPE_META[selectedProduct.product_type].badgeVariant}>
                      {PRODUCT_TYPE_META[selectedProduct.product_type].shortLabel}
                    </Badge>
                  </div>
                  <p className="mt-1 text-xs text-muted-foreground">
                    {isNewAccount
                      ? `请设置您的新 ${brand} 账号与登录密码，支付完成后自动创建。`
                      : `请输入现有的 ${brand} 账号与密码以核验归属，密码仅作核验，绝不保存。`}
                  </p>
                </div>
                <div className="text-right">
                  <div className="text-xl font-bold font-mono text-foreground">
                    {formatYuan(selectedProduct.price_cents)}
                  </div>
                  <div className="text-[11px] text-muted-foreground">
                    {selectedProduct.duration_days > 0
                      ? `有效期 +${selectedProduct.duration_days} 天`
                      : "永久有效"}
                  </div>
                </div>
              </div>

              <form onSubmit={handleCreateOrder} noValidate className="mt-5 space-y-4">
                {!isNewAccount && useSessionAuth && sessionUserName ? (
                  <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-primary/30 bg-primary/8 px-3.5 py-2.5 text-xs">
                    <div className="flex items-center gap-2">
                      <UserCheck className="h-4 w-4 text-primary shrink-0" />
                      <span>
                        已使用个人中心登录账号：<strong className="font-mono">{sessionUserName}</strong>
                      </span>
                    </div>
                    <button
                      type="button"
                      onClick={() => {
                        setUseSessionAuth(false)
                        setSessionUserName("")
                        setDiscountQuote(null)
                        setApplyPoints(false)
                        setPointsInput("")
                      }}
                      className="font-medium text-primary hover:underline cursor-pointer"
                    >
                      切换其他账号
                    </button>
                  </div>
                ) : (
                  <>
                    <div className="space-y-1.5">
                      <Label htmlFor="pay-username">
                        {isNewAccount ? `设置 ${brand} 用户名` : `${brand} 用户名`}{" "}
                        <span className="text-destructive" aria-hidden="true">*</span>
                      </Label>
                      {isNewAccount && (
                        <p id="pay-username-hint" className="text-xs text-muted-foreground">
                          3~32 位，仅支持字母、数字及 . _ -
                        </p>
                      )}
                      <Input
                        ref={usernameRef}
                        id="pay-username"
                        name="username"
                        value={username}
                        onChange={e => setUsername(e.target.value)}
                        onBlur={() => setTouched(t => ({ ...t, username: true }))}
                        placeholder={isNewAccount ? "例如 alice_2026" : `请输入已有 ${brand} 用户名`}
                        autoComplete="username"
                        autoCorrect="off"
                        autoCapitalize="none"
                        spellCheck={false}
                        enterKeyHint="next"
                        required
                        aria-invalid={Boolean(touched.username && fieldErrors.username)}
                        aria-describedby={
                          [
                            isNewAccount ? "pay-username-hint" : "",
                            touched.username && fieldErrors.username ? "pay-username-err" : "",
                          ]
                            .filter(Boolean)
                            .join(" ") || undefined
                        }
                      />
                      {touched.username && fieldErrors.username && (
                        <p id="pay-username-err" className="flex items-center gap-1 text-xs text-destructive">
                          <AlertCircle className="h-3.5 w-3.5 shrink-0" />
                          <span>{fieldErrors.username}</span>
                        </p>
                      )}
                    </div>

                    <div className="space-y-1.5">
                      <Label htmlFor="pay-password">
                        {isNewAccount ? "设置登录密码" : `${brand} 账号密码`}{" "}
                        <span className="text-destructive" aria-hidden="true">*</span>
                      </Label>
                      {isNewAccount && (
                        <p id="pay-password-hint" className="text-xs text-muted-foreground">
                          至少 6 位字符，创建成功后立即生效
                        </p>
                      )}
                      <div className="relative">
                        <Input
                          ref={passwordRef}
                          id="pay-password"
                          name="password"
                          type={showPassword ? "text" : "password"}
                          value={password}
                          onChange={e => setPassword(e.target.value)}
                          onBlur={() => setTouched(t => ({ ...t, password: true }))}
                          placeholder={isNewAccount ? "请输入至少 6 位密码" : "仅用于验证本人操作"}
                          autoComplete={isNewAccount ? "new-password" : "current-password"}
                          enterKeyHint={isNewAccount ? "next" : "done"}
                          required
                          className="pr-10"
                          aria-invalid={Boolean(touched.password && fieldErrors.password)}
                          aria-describedby={
                            [
                              isNewAccount ? "pay-password-hint" : "",
                              touched.password && fieldErrors.password ? "pay-password-err" : "",
                            ]
                              .filter(Boolean)
                              .join(" ") || undefined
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
                      {touched.password && fieldErrors.password && (
                        <p id="pay-password-err" className="flex items-center gap-1 text-xs text-destructive">
                          <AlertCircle className="h-3.5 w-3.5 shrink-0" />
                          <span>{fieldErrors.password}</span>
                        </p>
                      )}
                    </div>
                  </>
                )}

                {/* Returning-user Points Discount Section */}
                {!isNewAccount && pointsDiscountEnabled && (
                  <div className="rounded-xl border border-border/80 bg-secondary/35 p-3.5 space-y-2.5">
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex items-center gap-1.5 text-xs font-medium text-foreground">
                        <Coins className="h-4 w-4 text-warning shrink-0" />
                        <span>积分抵扣现金（最高可抵 {maxPointsDiscountPct}%）</span>
                      </div>
                      {!discountQuote && !useSessionAuth && (
                        <Button
                          type="button"
                          variant="outline"
                          size="xs"
                          disabled={loadingDiscount}
                          onClick={() => void handlePreviewDiscountManual()}
                        >
                          {loadingDiscount && <Loader2 className="h-3 w-3 animate-spin" />}
                          核验并查询可用积分
                        </Button>
                      )}
                      {discountQuote && discountQuote.enabled && discountQuote.max_usable_points > 0 && (
                        <div className="flex items-center gap-2">
                          <Label htmlFor="pay-use-points-switch" className="text-xs">
                            使用积分
                          </Label>
                          <Switch
                            id="pay-use-points-switch"
                            checked={applyPoints}
                            onCheckedChange={checked => {
                              setApplyPoints(checked)
                              if (checked && !pointsInput) {
                                setPointsInput(String(discountQuote.max_usable_points))
                              }
                            }}
                          />
                        </div>
                      )}
                    </div>

                    {loadingDiscount && (
                      <p className="text-xs text-muted-foreground">正在查询账号可用积分…</p>
                    )}

                    {discountQuote && !loadingDiscount && (
                      <div className="space-y-2 text-xs text-muted-foreground">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <span>
                            可用余额：<strong className="font-mono text-foreground">{discountQuote.user_balance}</strong> 积分
                          </span>
                          <span>
                            本单上限：<strong className="font-mono text-foreground">{discountQuote.max_usable_points}</strong> 积分（可省{" "}
                            {formatYuan(discountQuote.max_discount_cents)}）
                          </span>
                        </div>
                        {applyPoints && discountQuote.max_usable_points > 0 && (
                          <div className="flex flex-wrap items-center gap-2 pt-1">
                            <Label htmlFor="pay-points-input" className="text-xs text-foreground">
                              抵扣积分
                            </Label>
                            <Input
                              id="pay-points-input"
                              type="number"
                              min={0}
                              max={discountQuote.max_usable_points}
                              value={pointsInput}
                              onChange={e => setPointsInput(e.target.value)}
                              className="h-8 w-28 font-mono text-xs"
                            />
                            <Button
                              type="button"
                              variant="outline"
                              size="xs"
                              onClick={() => setPointsInput(String(discountQuote.max_usable_points))}
                            >
                              用满上限
                            </Button>
                            <span className="ml-auto font-mono text-warning font-semibold">
                              -{formatYuan(effectiveDiscountCents)}
                            </span>
                          </div>
                        )}
                      </div>
                    )}

                    {cashbackRatePct > 0 && (
                      <p className="text-[11px] text-muted-foreground">
                        支付完成后还将按实付现金金额自动返还 {cashbackRatePct}% 等值积分。
                      </p>
                    )}
                  </div>
                )}

                {isNewAccount && (
                  <>
                    <div className="space-y-1.5">
                      <Label htmlFor="pay-confirm-password">
                        确认登录密码 <span className="text-destructive" aria-hidden="true">*</span>
                      </Label>
                      <Input
                        ref={confirmRef}
                        id="pay-confirm-password"
                        name="confirm_password"
                        type={showPassword ? "text" : "password"}
                        value={confirmPassword}
                        onChange={e => setConfirmPassword(e.target.value)}
                        onBlur={() => setTouched(t => ({ ...t, confirmPassword: true }))}
                        placeholder="请再次输入密码"
                        autoComplete="new-password"
                        enterKeyHint="next"
                        required
                        aria-invalid={Boolean(touched.confirmPassword && fieldErrors.confirmPassword)}
                        aria-describedby={
                          touched.confirmPassword && fieldErrors.confirmPassword
                            ? "pay-confirm-err"
                            : undefined
                        }
                      />
                      {touched.confirmPassword && fieldErrors.confirmPassword && (
                        <p id="pay-confirm-err" className="flex items-center gap-1 text-xs text-destructive">
                          <AlertCircle className="h-3.5 w-3.5 shrink-0" />
                          <span>{fieldErrors.confirmPassword}</span>
                        </p>
                      )}
                    </div>

                    <div className="space-y-1.5">
                      <Label htmlFor="pay-email">联系邮箱（选填）</Label>
                      <Input
                        ref={emailRef}
                        id="pay-email"
                        name="email"
                        type="email"
                        value={email}
                        onChange={e => setEmail(e.target.value)}
                        onBlur={() => setTouched(t => ({ ...t, email: true }))}
                        placeholder="you@example.com（仅用于账号记录）"
                        autoComplete="email"
                        autoCorrect="off"
                        autoCapitalize="none"
                        spellCheck={false}
                        enterKeyHint="done"
                        aria-invalid={Boolean(touched.email && fieldErrors.email)}
                        aria-describedby={
                          touched.email && fieldErrors.email ? "pay-email-err" : undefined
                        }
                      />
                      {touched.email && fieldErrors.email && (
                        <p id="pay-email-err" className="flex items-center gap-1 text-xs text-destructive">
                          <AlertCircle className="h-3.5 w-3.5 shrink-0" />
                          <span>{fieldErrors.email}</span>
                        </p>
                      )}
                    </div>
                  </>
                )}

                {submitError && (
                  <div
                    role="alert"
                    className="flex items-start gap-2 rounded-xl border border-destructive/30 bg-destructive/8 px-3.5 py-2.5 text-[13px] text-destructive"
                  >
                    <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
                    <span>{submitError}</span>
                  </div>
                )}

                <div className="flex items-center justify-between gap-3 pt-2">
                  <Button type="button" variant="outline" onClick={handleBackToCatalog} disabled={submitting}>
                    上一步
                  </Button>
                  <Button type="submit" disabled={submitting} className="min-w-[168px]">
                    {submitting && <Loader2 className="h-4 w-4 animate-spin" />}
                    {submitting ? "正在生成订单…" : `确认下单 · ${formatYuan(effectivePayCents)}`}
                  </Button>
                </div>
              </form>
            </div>
          </section>
        ) : step === 3 && order ? (
          /* STEP 3: Scan QR to Pay */
          <section className="mx-auto max-w-2xl rounded-[20px] border border-border bg-card p-6 sm:p-7">
            <div className="grid gap-6 md:grid-cols-[248px_1fr] items-center">
              <div className="flex flex-col items-center">
                <PayQRCode value={order.qr || ""} size={216} label="请使用支付宝扫码付款" />
                <p className="mt-3 text-xs text-muted-foreground">请使用支付宝“扫一扫”付款</p>
                {order.alipays_deeplink && (
                  <a
                    href={order.alipays_deeplink}
                    className="mt-2.5 inline-flex items-center gap-1.5 rounded-full bg-primary/12 px-3.5 py-1.5 text-xs font-medium text-primary hover:bg-primary/18 transition-colors"
                  >
                    打开支付宝 App 付款
                    <ExternalLink className="h-3 w-3" />
                  </a>
                )}
              </div>

              <div className="min-w-0 space-y-4">
                <div>
                  <div className="text-xs text-muted-foreground">应付金额</div>
                  <div className="mt-0.5 flex items-baseline gap-2">
                    <span className="text-[30px] font-bold font-mono tracking-[-0.03em] text-foreground">
                      {formatYuan(order.amount_cents)}
                    </span>
                    {order.points_used > 0 && (
                      <span className="text-xs text-warning font-mono">
                        已用 {order.points_used} 积分抵扣 {formatYuan(order.points_discount_cents)}
                      </span>
                    )}
                  </div>
                </div>

                <PayOrderCountdownDetails
                  order={order}
                  copiedKey={copiedKey}
                  onCopyOrderId={orderId => void handleCopy("order_id", orderId, "订单号")}
                />

                <div className="flex flex-wrap items-center gap-2 pt-1">
                  <Button
                    type="button"
                    size="sm"
                    onClick={() => void handleRefreshOrder()}
                    disabled={refreshingOrder}
                  >
                    <RefreshCw className={cn("h-3.5 w-3.5", refreshingOrder && "animate-spin")} />
                    我已支付，立即刷新
                  </Button>
                  {orderShareLink && (
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => void handleCopy("share_link", orderShareLink, "订单查询链接")}
                    >
                      {copiedKey === "share_link" ? (
                        <Check className="h-3.5 w-3.5 text-success" />
                      ) : (
                        <Copy className="h-3.5 w-3.5" />
                      )}
                      保存查询链接
                    </Button>
                  )}
                  <Button type="button" variant="ghost" size="sm" onClick={handleResetPurchase}>
                    重新选购
                  </Button>
                </div>
              </div>
            </div>
          </section>
        ) : order ? (
          /* STEP 4: Fulfillment / Terminal Result View */
          <section className="mx-auto max-w-xl rounded-[20px] border border-border bg-card p-6 sm:p-7">
            <div className="flex items-start gap-3.5">
              {order.status === "fulfilled" ? (
                <CheckCircle2 className="mt-0.5 h-8 w-8 shrink-0 text-success" />
              ) : order.status === "paid" ? (
                <Loader2 className="mt-0.5 h-8 w-8 shrink-0 animate-spin text-primary" />
              ) : order.status === "failed" ? (
                <AlertTriangle className="mt-0.5 h-8 w-8 shrink-0 text-destructive" />
              ) : (
                <XCircle className="mt-0.5 h-8 w-8 shrink-0 text-muted-foreground" />
              )}
              <div className="min-w-0">
                <h1 className="text-lg font-bold tracking-[-0.02em]">
                  {DISPLAY_STATUS_LABELS[order.status].label}
                </h1>
                <p className="mt-1 text-[13px] text-muted-foreground">
                  {order.status === "fulfilled"
                    ? order.grant_result?.summary || `您的权益已自动发放生效，现在即可登录 ${brand} 使用。`
                    : order.status === "paid"
                      ? "已确认收款，正在为您自动开通权益，请稍候片刻…"
                      : order.status === "failed"
                        ? order.error_message || "订单已支付，但自动发放出现异常，请联系管理员补发。"
                        : order.status === "expired"
                          ? "订单在规定时间内未完成支付，已自动关闭。"
                          : order.status === "refunded"
                            ? "该订单已完成退款处理。"
                            : "该订单已关闭。"}
                </p>
              </div>
            </div>

            <dl className="mt-5 space-y-2.5 border-y border-border/80 py-4 text-[13px]">
              <div className="flex items-center justify-between gap-3">
                <dt className="text-muted-foreground">订单号</dt>
                <dd className="flex items-center gap-1.5 font-mono text-xs">
                  <span>{order.order_id}</span>
                  <button
                    type="button"
                    onClick={() => void handleCopy("res_oid", order.order_id, "订单号")}
                    className="text-muted-foreground hover:text-foreground cursor-pointer"
                    aria-label="复制订单号"
                  >
                    {copiedKey === "res_oid" ? (
                      <Check className="h-3.5 w-3.5 text-success" />
                    ) : (
                      <Copy className="h-3.5 w-3.5" />
                    )}
                  </button>
                </dd>
              </div>
              <div className="flex items-center justify-between gap-3">
                <dt className="text-muted-foreground">购买套餐</dt>
                <dd className="font-medium">{order.product_name}</dd>
              </div>
              <div className="flex items-center justify-between gap-3">
                <dt className="text-muted-foreground">实付金额</dt>
                <dd className="font-mono font-semibold">
                  {formatYuan(order.amount_cents)}
                  {order.points_used > 0 && (
                    <span className="ml-1.5 text-xs font-normal text-warning">
                      （已抵 {order.points_used} 积分）
                    </span>
                  )}
                </dd>
              </div>
              {order.status === "fulfilled" && (order.cashback_granules ?? 0) > 0 && (
                <div className="flex items-center justify-between gap-3">
                  <dt className="text-muted-foreground">消费返积分</dt>
                  <dd className="font-mono font-semibold text-success">
                    +{order.cashback_granules} 积分
                  </dd>
                </div>
              )}
              <div className="flex items-center justify-between gap-3">
                <dt className="text-muted-foreground">{brand} 账号</dt>
                <dd className="font-mono font-medium">{order.emby_user_name}</dd>
              </div>
              {order.status === "fulfilled" && order.grant_result && (
                <>
                  {order.grant_result.never_expires ? (
                    <div className="flex items-center justify-between gap-3">
                      <dt className="text-muted-foreground">会员有效期</dt>
                      <dd>
                        <Badge variant="success">永久有效</Badge>
                      </dd>
                    </div>
                  ) : order.grant_result.new_expires_at ? (
                    <div className="flex items-center justify-between gap-3">
                      <dt className="text-muted-foreground">到期时间</dt>
                      <dd className="font-mono text-foreground">
                        {order.grant_result.prev_expires_at
                          ? `${formatDateOnly(order.grant_result.prev_expires_at)} → ${formatDateOnly(order.grant_result.new_expires_at)}`
                          : formatDateOnly(order.grant_result.new_expires_at)}
                      </dd>
                    </div>
                  ) : null}
                </>
              )}
              {order.paid_at && (
                <div className="flex items-center justify-between gap-3">
                  <dt className="text-muted-foreground">支付时间</dt>
                  <dd className="font-mono text-xs text-muted-foreground">
                    {formatDateTime(order.paid_at)}
                  </dd>
                </div>
              )}
              {order.status === "fulfilled" && order.emby_url && (
                <div className="flex items-center justify-between gap-3">
                  <dt className="text-muted-foreground">{brand} 地址</dt>
                  <dd className="flex items-center gap-1.5 font-mono text-xs">
                    <a
                      href={order.emby_url}
                      target="_blank"
                      rel="noreferrer"
                      className="text-primary hover:underline truncate max-w-[220px]"
                    >
                      {order.emby_url}
                    </a>
                    <button
                      type="button"
                      onClick={() => void handleCopy("emby_url", order.emby_url || "", `${brand} 地址`)}
                      className="text-muted-foreground hover:text-foreground cursor-pointer"
                      aria-label={`复制 ${brand} 地址`}
                    >
                      {copiedKey === "emby_url" ? (
                        <Check className="h-3.5 w-3.5 text-success" />
                      ) : (
                        <Copy className="h-3.5 w-3.5" />
                      )}
                    </button>
                  </dd>
                </div>
              )}
            </dl>

            {order.status === "fulfilled" && order.product_type === "plan_new" && (
              <div className="mt-4 rounded-xl border border-success/25 bg-success/8 px-3.5 py-2.5 text-xs text-foreground">
                新账号已创建完成，请使用您刚才自行设置的密码直接登录 {brand} {embedded ? "网页或客户端" : "客户端"}。
              </div>
            )}

            {supportContact && (order.status === "failed" || order.status === "expired") && (
              <p className="mt-4 text-xs text-muted-foreground">
                如需人工协助，请联系：{supportContact}
              </p>
            )}

            <div className="mt-5 flex flex-wrap items-center gap-2">
              {(order.status === "paid" || order.status === "failed") && (
                <Button
                  type="button"
                  size="sm"
                  onClick={() => void handleRefreshOrder()}
                  disabled={refreshingOrder}
                >
                  <RefreshCw className={cn("h-3.5 w-3.5", refreshingOrder && "animate-spin")} />
                  刷新状态
                </Button>
              )}
              <Button type="button" variant="outline" size="sm" onClick={handleResetPurchase}>
                继续选购其他套餐
              </Button>
              {order.status === "fulfilled" && (
                <Link
                  to={hexRoute("/my")}
                  className="inline-flex h-8 items-center gap-1.5 rounded-lg border border-border bg-card px-3 text-xs font-medium text-foreground hover:bg-secondary"
                >
                  <Coins className="h-3.5 w-3.5 text-warning" />
                  前往个人中心查看积分
                </Link>
              )}
            </div>
          </section>
        ) : null}
      </main>
    </div>
  )
}
