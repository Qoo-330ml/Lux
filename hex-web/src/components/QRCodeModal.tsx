import { useState, useEffect, useRef, useCallback } from "react"
import { createPortal } from "react-dom"
import { apiFetch } from "@/lib/utils"
import { pickAuthQrRawValue, renderQrToDataUrl } from "@/lib/qrcodeImage"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { X } from "lucide-react"

const APPS = [
  { value: "web", label: "网页版" },
  { value: "ios", label: "iOS" },
  { value: "115ios", label: "115 iOS" },
  { value: "android", label: "Android" },
  { value: "115android", label: "115 Android" },
  { value: "115ipad", label: "115 iPad" },
  { value: "tv", label: "TV" },
  { value: "qandroid", label: "QAndroid" },
  { value: "wechatmini", label: "微信小程序" },
  { value: "alipaymini", label: "支付宝小程序" },
]

type ScanStatus = "loading" | "waiting" | "scanned" | "success" | "expired" | "error"

interface QRCodeModalProps {
  open: boolean
  title?: string
  usedApps?: string[]
  onClose: () => void
  onCookieReady: (cookie: string, appName: string, accountName?: string) => void
}

function pickDefaultApp(usedApps?: string[]) {
  if (!usedApps || usedApps.length === 0) return "qandroid"
  const usedSet = new Set(usedApps.map(item => item.toLowerCase()))
  const preferredOrder = ["qandroid", "115ios", "tv", "web", "115android", "115ipad", "wechatmini", "alipaymini", "ios", "android"]
  for (const val of preferredOrder) {
    const found = APPS.find(a => a.value === val)
    if (found && !usedSet.has(found.label.toLowerCase())) return found.value
  }
  return "qandroid"
}

export default function QRCodeModal({ open, title, usedApps, onClose, onCookieReady }: QRCodeModalProps) {
  const [app, setApp] = useState("qandroid")
  const appRef = useRef(app)
  useEffect(() => { appRef.current = app }, [app])
  const [status, setStatus] = useState<ScanStatus>("loading")
  const [qrcodeUrl, setQrcodeUrl] = useState("")
  const [errorMsg, setErrorMsg] = useState("")
  const runIdRef = useRef(0)
  const abortRef = useRef<AbortController | null>(null)
  const sleepTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const sleepResolveRef = useRef<(() => void) | null>(null)
  const onCloseRef = useRef(onClose)
  const onCookieReadyRef = useRef(onCookieReady)
  const usedAppsRef = useRef(usedApps)

  useEffect(() => {
    onCloseRef.current = onClose
    onCookieReadyRef.current = onCookieReady
    usedAppsRef.current = usedApps
  }, [onClose, onCookieReady, usedApps])

  const clearSleep = useCallback(() => {
    if (sleepTimerRef.current !== null) {
      clearTimeout(sleepTimerRef.current)
      sleepTimerRef.current = null
    }
    if (sleepResolveRef.current) {
      const resolve = sleepResolveRef.current
      sleepResolveRef.current = null
      resolve()
    }
  }, [])

  const stopScan = useCallback(() => {
    runIdRef.current += 1
    clearSleep()
    if (abortRef.current) {
      abortRef.current.abort()
      abortRef.current = null
    }
  }, [clearSleep])

  const waitPollInterval = useCallback((ms: number) => {
    clearSleep()
    return new Promise<void>(resolve => {
      sleepResolveRef.current = resolve
      sleepTimerRef.current = setTimeout(() => {
        sleepTimerRef.current = null
        sleepResolveRef.current = null
        resolve()
      }, ms)
    })
  }, [clearSleep])

  const fetchResult = useCallback(async (uid: string, runId: number) => {
    if (runIdRef.current !== runId) return
    try {
      const ac = new AbortController()
      abortRef.current = ac
      const currentApp = appRef.current
      const res = await apiFetch("/api/plugins/115/actions/cookie_qrcode_result", {
        method: "POST",
        body: JSON.stringify({ params: { app: currentApp, uid } }),
        signal: ac.signal,
      })
      if (runIdRef.current !== runId || ac.signal.aborted) return
      if (!res.ok) throw new Error("获取登录结果失败")
      const json = await res.json()
      if (runIdRef.current !== runId || ac.signal.aborted) return

      const cookieObj = json.data?.cookie
      if (!cookieObj) {
        const errMsg = json.error || json.message || "115 登录失败"
        throw new Error(errMsg)
      }

      const cookieStr = Object.entries(cookieObj as Record<string, string>)
        .map(([k, v]) => `${k}=${v}`)
        .join("; ")

      const appLabel = APPS.find(a => a.value === currentApp)?.label || currentApp
      onCookieReadyRef.current(cookieStr, appLabel, json.data?.account_name || json.data?.user_name)
      onCloseRef.current()
    } catch (e: unknown) {
      if (runIdRef.current !== runId || (e instanceof DOMException && e.name === "AbortError")) return
      setStatus("error")
      setErrorMsg(e instanceof Error ? e.message : "获取Cookie失败")
    }
  }, [])

  const pollStatus = useCallback(async (uid: string, runId: number) => {
    while (runIdRef.current === runId) {
      try {
        const ac = new AbortController()
        abortRef.current = ac

        const res = await apiFetch(
          `/api/plugins/115/auth/cookie_qrcode/status?session_id=${encodeURIComponent(uid)}`,
          { signal: ac.signal }
        )
        if (runIdRef.current !== runId || ac.signal.aborted) return
        if (!res.ok) throw new Error("请求状态失败")
        const json = await res.json()
        if (runIdRef.current !== runId || ac.signal.aborted) return

        if (json.status === "pending") {
          setStatus("waiting")
        } else if (json.status === "scanned") {
          setStatus("scanned")
        } else if (json.status === "completed") {
          setStatus("success")
          await fetchResult(uid, runId)
          return
        } else if (json.status === "expired") {
          setStatus("expired")
          if (json.message) setErrorMsg(String(json.message))
          return
        } else {
          setStatus("error")
          setErrorMsg(String(json.error || json.message || "状态异常"))
          return
        }
      } catch (e: unknown) {
        if (runIdRef.current !== runId || (e instanceof DOMException && e.name === "AbortError")) return
        setStatus("error")
        setErrorMsg(e instanceof Error ? e.message : "轮询扫码状态失败")
        return
      }

      await waitPollInterval(2000)
    }
  }, [fetchResult, waitPollInterval])

  const startScan = useCallback(async (runId: number) => {
    if (runIdRef.current !== runId) return

    try {
      const ac = new AbortController()
      abortRef.current = ac

      const res = await apiFetch("/api/plugins/115/auth/cookie_qrcode/start", {
        method: "POST",
        body: JSON.stringify({ params: { auto_complete: false } }),
        signal: ac.signal,
      })
      if (runIdRef.current !== runId || ac.signal.aborted) return
      if (!res.ok) throw new Error("获取二维码token失败")
      const json = await res.json()
      if (runIdRef.current !== runId || ac.signal.aborted) return

      const uid = String(json.result?.uid || json.session_id || "")
      if (!uid) throw new Error(json.error || "115 插件认证会话为空")
      const rawQr = pickAuthQrRawValue(json) || `https://115.com/scan/dg-${uid}`
      const imgSrc = await renderQrToDataUrl(rawQr, 300)
      if (runIdRef.current !== runId || ac.signal.aborted) return
      setQrcodeUrl(imgSrc)
      setStatus("waiting")

      void pollStatus(uid, runId)
    } catch (e: unknown) {
      if (runIdRef.current !== runId || (e instanceof DOMException && e.name === "AbortError")) return
      setStatus("error")
      setErrorMsg(e instanceof Error ? e.message : "获取二维码失败")
    }
  }, [pollStatus])

  const usedAppsKey = (usedApps ?? []).join("|")

  useEffect(() => {
    if (!open) {
      stopScan()
      queueMicrotask(() => {
        setStatus("loading")
        setQrcodeUrl("")
        setErrorMsg("")
      })
      return
    }

    stopScan()
    const nextDefault = pickDefaultApp(usedAppsRef.current)
    appRef.current = nextDefault
    queueMicrotask(() => {
      setApp(nextDefault)
    })

    const runId = ++runIdRef.current
    void startScan(runId)

    return () => {
      stopScan()
    }
  }, [open, usedAppsKey, startScan, stopScan])

  function handleRetry() {
    stopScan()
    setStatus("loading")
    setQrcodeUrl("")
    setErrorMsg("")
    const runId = ++runIdRef.current
    void startScan(runId)
  }

  if (!open) return null

  const statusConfig: Record<ScanStatus, { text: string; className: string }> = {
    loading: { text: "正在生成二维码...", className: "bg-muted text-muted-foreground" },
    waiting: { text: "等待扫码", className: "bg-warning/10 text-warning border border-warning/30" },
    scanned: { text: "已扫码，请在手机上确认", className: "bg-info/10 text-info border border-info/25" },
    success: { text: "登录成功", className: "bg-success/10 text-success border border-success/30" },
    expired: { text: errorMsg ? errorMsg : "二维码已过期", className: "bg-destructive/10 text-destructive border border-destructive/30" },
    error: { text: errorMsg || "出错了", className: "bg-destructive/10 text-destructive border border-destructive/30" },
  }

  const currentStatus = statusConfig[status]
  const usedSet = new Set((usedApps ?? []).map(item => item.toLowerCase()))
  const selectedAppObj = APPS.find(a => a.value === app)
  const selectedIsUsed = Boolean(selectedAppObj && usedSet.has(selectedAppObj.label.toLowerCase()))

  return createPortal(
    <div className="fixed inset-0 z-[1030] flex items-center justify-center">
      <div data-ui-slot="dialog-overlay" className="absolute inset-0 bg-slate-950/42 backdrop-blur-[2px]" onClick={onClose} />
      <div data-ui-slot="dialog" className="relative mx-3 w-full max-w-md max-h-[90dvh] overflow-y-auto rounded-2xl border border-border/80 bg-card shadow-xl">
        <div className="flex items-center justify-between gap-2 border-b border-border/70 px-4 py-3.5">
          <div className="min-w-0">
            <h3 className="truncate text-sm font-semibold text-foreground">{title || "115 扫码登录"}</h3>
            {usedApps && usedApps.length > 0 && (
              <p className="mt-0.5 text-[11px] text-muted-foreground">建议选择未登录终端，避免同端互踢下线</p>
            )}
          </div>
          <Button
            variant="ghost"
            size="icon-sm"
            onClick={onClose}
            aria-label="关闭"
          >
            <X className="h-4 w-4 text-muted-foreground" />
          </Button>
        </div>

        <div className="space-y-4 p-4 sm:p-5">
          <div className="space-y-1.5">
            <div className="flex items-center justify-between text-[11px] font-medium text-muted-foreground">
              <span>选择 115 登录终端</span>
              {selectedIsUsed && (
                <span className="text-warning">该端已有 Cookie，重复扫码可能互踢</span>
              )}
            </div>
            <div className="grid grid-cols-2 gap-1.5 sm:grid-cols-3">
              {APPS.map(a => {
                const isUsed = usedSet.has(a.label.toLowerCase())
                const active = a.value === app
                return (
                  <button
                    key={a.value}
                    type="button"
                    onClick={() => setApp(a.value)}
                    className={`flex h-7 items-center justify-center gap-1 rounded-lg border px-2 text-[11.5px] transition-colors ${
                      active
                        ? "border-primary/40 bg-primary/10 font-semibold text-primary"
                        : "border-border/70 bg-muted/40 text-muted-foreground hover:border-border hover:text-foreground"
                    }`}
                  >
                    <span className="truncate">{a.label}</span>
                    {isUsed && <span className="text-[9.5px] opacity-70">·已登</span>}
                  </button>
                )
              })}
            </div>
          </div>

          <div className="flex flex-col items-center gap-3 rounded-xl bg-muted/35 p-4">
            <Badge className={currentStatus.className}>
              {currentStatus.text}
            </Badge>

            {qrcodeUrl ? (
              <img
                src={qrcodeUrl}
                alt="QR Code"
                className="h-auto w-[min(210px,100%)] aspect-square rounded-xl bg-white p-1.5 shadow-sm"
              />
            ) : (
              <div className="flex aspect-square w-[min(210px,100%)] animate-pulse items-center justify-center rounded-xl bg-muted">
                <span className="text-xs text-muted-foreground">加载二维码中...</span>
              </div>
            )}

            {(status === "expired" || status === "error") && (
              <Button size="xs" onClick={handleRetry}>
                重新获取二维码
              </Button>
            )}

            <p className="text-center text-[11.5px] text-muted-foreground">
              请使用 115 手机 App 扫描上方二维码确认登录
            </p>
          </div>
        </div>
      </div>
    </div>,
    document.body
  )
}
