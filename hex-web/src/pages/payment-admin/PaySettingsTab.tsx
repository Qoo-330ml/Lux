import { useCallback, useEffect, useState } from "react"
import {
  AlertCircle,
  Check,
  CheckCircle2,
  Copy,
  Eye,
  EyeOff,
  Loader2,
  Save,
  ShieldAlert,
  Wifi,
} from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import {
  centsToYuan,
  fetchAdminPaySettings,
  saveAdminPaySettings,
  testAdminPaySettings,
  yuanStringToCents,
  type AdminPaySettings,
  type PaySettingsTestResult,
} from "@/lib/payment"
import { useToast } from "@/lib/toast"
import { copyText } from "@/lib/utils"

interface PaySettingsTabProps {
  onSettingsUpdated?: (settings: AdminPaySettings) => void
}

export function PaySettingsTab({ onSettingsUpdated }: PaySettingsTabProps) {
  const { toast } = useToast()
  const [loading, setLoading] = useState(true)
  const [saving, setSaving] = useState(false)
  const [testing, setTesting] = useState(false)
  const [settings, setSettings] = useState<AdminPaySettings | null>(null)
  const [testResult, setTestResult] = useState<PaySettingsTestResult | null>(null)
  const [copiedNotify, setCopiedNotify] = useState(false)
  const [showSecret, setShowSecret] = useState(false)
  const [error, setError] = useState("")

  // Form fields
  const [enabled, setEnabled] = useState(false)
  const [refundEnabled, setRefundEnabled] = useState(false)
  const [supportContact, setSupportContact] = useState("")
  const [aid, setAid] = useState("")
  const [appSecret, setAppSecret] = useState("")
  const [payType, setPayType] = useState("alipay")
  const [apiBase, setApiBase] = useState("https://xorpay.com")
  const [notifyBaseURL, setNotifyBaseURL] = useState("")
  const [expireSeconds, setExpireSeconds] = useState("1800")
  const [queryInterval, setQueryInterval] = useState("60")
  const [pendingLimit, setPendingLimit] = useState("3")
  const [rateLimit, setRateLimit] = useState("5")
  const [minYuan, setMinYuan] = useState("0.01")
  const [maxYuan, setMaxYuan] = useState("1000.00")

  const applyFromSettings = useCallback((s: AdminPaySettings) => {
    setSettings(s)
    setEnabled(s.enabled)
    setRefundEnabled(s.refund_enabled)
    setSupportContact(s.support_contact || "")
    setAid(s.aid || "")
    setAppSecret("") // write-only; never populated with plaintext
    setPayType(s.pay_type || "alipay")
    setApiBase(s.api_base || "https://xorpay.com")
    setNotifyBaseURL(s.notify_base_url || "")
    setExpireSeconds(String(s.default_expire_seconds || 1800))
    setQueryInterval(String(s.query_interval_seconds || 60))
    setPendingLimit(String(s.order_pending_limit || 3))
    setRateLimit(String(s.rate_limit_per_ip_per_min || 5))
    setMinYuan(centsToYuan(s.min_amount_cents || 1))
    setMaxYuan(centsToYuan(s.max_amount_cents || 100000))
  }, [])

  useEffect(() => {
    let active = true
    setLoading(true)
    fetchAdminPaySettings()
      .then(s => {
        if (active) applyFromSettings(s)
      })
      .catch(err => {
        if (active) setError(err instanceof Error ? err.message : "加载配置失败")
      })
      .finally(() => {
        if (active) setLoading(false)
      })
    return () => {
      active = false
    }
  }, [applyFromSettings])

  const handleSave = async (e: React.FormEvent) => {
    e.preventDefault()
    setError("")
    const minCents = yuanStringToCents(minYuan)
    const maxCents = yuanStringToCents(maxYuan)
    if (minCents === null || maxCents === null || minCents < 1 || maxCents > 100000 || minCents > maxCents) {
      setError("单笔金额区间需在 ¥0.01 ~ ¥1000.00 之间且下限不高于上限")
      return
    }
    setSaving(true)
    try {
      const saved = await saveAdminPaySettings({
        enabled,
        provider: "xorpay",
        support_contact: supportContact.trim(),
        aid: aid.trim(),
        app_secret: appSecret.trim(),
        pay_type: payType.trim() || "alipay",
        api_base: apiBase.trim() || "https://xorpay.com",
        notify_base_url: notifyBaseURL.trim(),
        default_expire_seconds: Number.parseInt(expireSeconds, 10) || 1800,
        query_interval_seconds: Number.parseInt(queryInterval, 10) || 60,
        order_pending_limit: Number.parseInt(pendingLimit, 10) || 3,
        rate_limit_per_ip_per_min: Number.parseInt(rateLimit, 10) || 5,
        min_amount_cents: minCents,
        max_amount_cents: maxCents,
        refund_enabled: refundEnabled,
      })
      applyFromSettings(saved)
      onSettingsUpdated?.(saved)
      toast({ text: "支付与风控配置已保存并热重载", variant: "success" })
    } catch (err) {
      setError(err instanceof Error ? err.message : "保存配置失败")
    } finally {
      setSaving(false)
    }
  }

  const handleTest = async () => {
    setTesting(true)
    setTestResult(null)
    try {
      const res = await testAdminPaySettings()
      setTestResult(res)
      toast({
        text: res.ok ? "支付通道与配置检测全部通过" : "部分检测项未通过，请查看详情",
        variant: res.ok ? "success" : "error",
      })
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "连通性检测失败", variant: "error" })
    } finally {
      setTesting(false)
    }
  }

  const copyNotify = async () => {
    if (!settings?.effective_notify_url) return
    try {
      await copyText(settings.effective_notify_url)
      setCopiedNotify(true)
      toast({ text: "回调地址已复制", variant: "success" })
      window.setTimeout(() => setCopiedNotify(false), 1600)
    } catch {
      toast({ text: "复制失败", variant: "error" })
    }
  }

  if (loading) {
    return <div className="h-72 animate-pulse rounded-[18px] border border-border bg-card" />
  }

  return (
    <form onSubmit={handleSave} className="space-y-5">
      {/* Master Switches */}
      <section className="rounded-[18px] border border-border bg-card p-5 space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <h2 className="text-[15px] font-semibold">服务总开关与客服信息</h2>
            <p className="mt-0.5 text-xs text-muted-foreground">
              开启后，用户可直接访问公开页面 <code className="font-mono">/pay</code> 自助选购与付款。
            </p>
          </div>
          <div className="flex items-center gap-2.5">
            <Label htmlFor="pay-master-enabled" className="text-xs font-medium">
              {enabled ? "已开启收款" : "已关闭收款"}
            </Label>
            <Switch id="pay-master-enabled" checked={enabled} onCheckedChange={setEnabled} />
          </div>
        </div>

        <div className="grid gap-4 border-t border-border/70 pt-4 sm:grid-cols-2">
          <div className="space-y-1.5">
            <Label htmlFor="pay-support">客服联系方式（展示于 /pay 异常/关闭提示）</Label>
            <Input
              id="pay-support"
              value={supportContact}
              onChange={e => setSupportContact(e.target.value)}
              placeholder="例如 Telegram @your_support 或 客服邮箱"
            />
          </div>
          <div className="flex items-center justify-between rounded-xl border border-border bg-background/60 px-4 py-3">
            <div>
              <div className="text-[13px] font-medium">允许管理员发起原路退款</div>
              <div className="text-xs text-muted-foreground">关闭后订单详情中将禁用退款入口</div>
            </div>
            <Switch checked={refundEnabled} onCheckedChange={setRefundEnabled} />
          </div>
        </div>
      </section>

      {/* XorPay Channel Config */}
      <section className="rounded-[18px] border border-border bg-card p-5 space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <h2 className="text-[15px] font-semibold">XorPay 支付宝通道配置</h2>
            <p className="mt-0.5 text-xs text-muted-foreground">
              仅管理员可见；公开购买页不会向终端用户展示任何通道名称。
            </p>
          </div>
          <Button type="button" variant="outline" size="sm" onClick={() => void handleTest()} disabled={testing}>
            {testing ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Wifi className="h-3.5 w-3.5" />}
            测试通道连通性
          </Button>
        </div>

        <div className="grid gap-4 sm:grid-cols-2">
          <div className="space-y-1.5">
            <Label htmlFor="xp-aid">XorPay AID</Label>
            <Input
              id="xp-aid"
              value={aid}
              onChange={e => setAid(e.target.value)}
              placeholder="从 XorPay 后台获取"
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
            />
          </div>

          <div className="space-y-1.5">
            <div className="flex items-center justify-between gap-2">
              <Label htmlFor="xp-secret">App Secret</Label>
              {settings?.app_secret_set ? (
                <Badge variant="success" className="text-[11px]">已配置（留空保持不变）</Badge>
              ) : (
                <Badge variant="warning" className="text-[11px]">未配置</Badge>
              )}
            </div>
            <div className="relative">
              <Input
                id="xp-secret"
                type={showSecret ? "text" : "password"}
                value={appSecret}
                onChange={e => setAppSecret(e.target.value)}
                placeholder={settings?.app_secret_set ? "如需更换请输入新密钥，留空则保留原值" : "请输入 XorPay App Secret"}
                autoComplete="new-password"
                className="pr-10"
              />
              <button
                type="button"
                onClick={() => setShowSecret(v => !v)}
                aria-pressed={showSecret}
                aria-label={showSecret ? "隐藏密钥" : "显示密钥"}
                className="absolute right-2.5 top-1/2 -translate-y-1/2 p-1 text-muted-foreground hover:text-foreground cursor-pointer"
              >
                {showSecret ? <EyeOff className="h-4 w-4" /> : <Eye className="h-4 w-4" />}
              </button>
            </div>
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="xp-notify">公网回调基础域名（Notify Base URL）</Label>
            <Input
              id="xp-notify"
              value={notifyBaseURL}
              onChange={e => setNotifyBaseURL(e.target.value)}
              placeholder="留空则回退系统公网域名，如 https://pay.example.com"
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
            />
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="xp-apibase">API Base（默认 https://xorpay.com）</Label>
            <Input
              id="xp-apibase"
              value={apiBase}
              onChange={e => setApiBase(e.target.value)}
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
            />
          </div>
        </div>

        <div className="rounded-xl border border-border bg-background/60 p-3.5 text-xs">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-muted-foreground">当前生效的异步回调地址（Webhook）：</span>
            {settings?.effective_notify_url ? (
              <button
                type="button"
                onClick={() => void copyNotify()}
                className="inline-flex items-center gap-1.5 font-mono text-primary hover:underline cursor-pointer"
              >
                <span className="break-all">{settings.effective_notify_url}</span>
                {copiedNotify ? <Check className="h-3.5 w-3.5 text-success shrink-0" /> : <Copy className="h-3.5 w-3.5 shrink-0" />}
              </button>
            ) : (
              <span className="text-warning">未配置公网地址，支付回调将无法到达本机</span>
            )}
          </div>
        </div>

        {testResult && (
          <div className="rounded-xl border border-border bg-background/70 p-3.5 space-y-2">
            {testResult.checks.map(chk => (
              <div key={chk.name} className="flex items-start gap-2 text-xs">
                {chk.ok ? (
                  <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0 text-success" />
                ) : (
                  <ShieldAlert className="mt-0.5 h-4 w-4 shrink-0 text-destructive" />
                )}
                <span className={chk.ok ? "text-foreground" : "text-destructive"}>{chk.message}</span>
              </div>
            ))}
          </div>
        )}
      </section>

      {/* Risk & Limits */}
      <section className="rounded-[18px] border border-border bg-card p-5 space-y-4">
        <div>
          <h2 className="text-[15px] font-semibold">风控与超时参数</h2>
          <p className="mt-0.5 text-xs text-muted-foreground">
            控制单笔金额上下限、待支付并发上限、IP 下单限流与巡检间隔。
          </p>
        </div>

        <div className="grid gap-4 sm:grid-cols-3">
          <div className="space-y-1.5">
            <Label htmlFor="risk-expire">订单有效期（秒）</Label>
            <Input
              id="risk-expire"
              type="number"
              min={60}
              value={expireSeconds}
              onChange={e => setExpireSeconds(e.target.value)}
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="risk-poll">巡检间隔（秒）</Label>
            <Input
              id="risk-poll"
              type="number"
              min={15}
              value={queryInterval}
              onChange={e => setQueryInterval(e.target.value)}
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="risk-pending">每用户/IP 最大未付单数</Label>
            <Input
              id="risk-pending"
              type="number"
              min={1}
              value={pendingLimit}
              onChange={e => setPendingLimit(e.target.value)}
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="risk-rate">单 IP 每分钟最多下单数</Label>
            <Input
              id="risk-rate"
              type="number"
              min={1}
              value={rateLimit}
              onChange={e => setRateLimit(e.target.value)}
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="risk-min">单笔最低金额（元）</Label>
            <Input
              id="risk-min"
              inputMode="decimal"
              value={minYuan}
              onChange={e => setMinYuan(e.target.value)}
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="risk-max">单笔最高金额（元）</Label>
            <Input
              id="risk-max"
              inputMode="decimal"
              value={maxYuan}
              onChange={e => setMaxYuan(e.target.value)}
            />
          </div>
        </div>
      </section>

      {error && (
        <div
          role="alert"
          className="flex items-start gap-2 rounded-xl border border-destructive/30 bg-destructive/8 px-3.5 py-2.5 text-xs text-destructive"
        >
          <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
          <span>{error}</span>
        </div>
      )}

      <div className="flex justify-end">
        <Button type="submit" disabled={saving}>
          {saving ? <Loader2 className="h-4 w-4 animate-spin" /> : <Save className="h-4 w-4" />}
          保存支付配置
        </Button>
      </div>
    </form>
  )
}
