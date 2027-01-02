import { useState, useEffect, useRef, useCallback } from "react"
import { createPortal } from "react-dom"
import { apiFetch } from "@/lib/utils"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { uiStyles } from "@/lib/ui-style"
import { X } from "lucide-react"

type ScanStatus = "loading" | "waiting" | "success" | "expired" | "error"

interface Open115ModalProps {
  open: boolean
  onClose: () => void
  onTokenReady: (accessToken: string, refreshToken: string, expiresIn?: number) => void
}

export default function Open115Modal({ open, onClose, onTokenReady }: Open115ModalProps) {
  const [status, setStatus] = useState<ScanStatus>("loading")
  const [qrcodeUrl, setQrcodeUrl] = useState("")
  const [errorMsg, setErrorMsg] = useState("")
  const runIdRef = useRef(0)
  const abortRef = useRef<AbortController | null>(null)
  const sleepTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const sleepResolveRef = useRef<(() => void) | null>(null)
  const sessionRef = useRef<{ uid: string; codeVerifier: string }>({ uid: "", codeVerifier: "" })
  const onCloseRef = useRef(onClose)
  const onTokenReadyRef = useRef(onTokenReady)

  useEffect(() => {
    onCloseRef.current = onClose
    onTokenReadyRef.current = onTokenReady
  }, [onClose, onTokenReady])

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

  const pollStatus = useCallback(async (runId: number) => {
    while (runIdRef.current === runId) {
      try {
        const ac = new AbortController()
        abortRef.current = ac

        const { uid } = sessionRef.current
        const res = await apiFetch(
          `/api/plugins/115/auth/open_qrcode/status?session_id=${encodeURIComponent(uid)}`,
          { signal: ac.signal }
        )
        if (runIdRef.current !== runId || ac.signal.aborted) return
        if (!res.ok) throw new Error("请求状态失败")
        const json = await res.json()
        if (runIdRef.current !== runId || ac.signal.aborted) return

        if (json.status === "completed") {
          setStatus("success")
          const { access_token, refresh_token, expires_in } = (json.result || {}) as Record<string, unknown>
          if (!access_token || !refresh_token) {
            setStatus("error")
            setErrorMsg("登录结果中无 Token 数据")
            return
          }
          onTokenReadyRef.current(String(access_token), String(refresh_token), Number(expires_in || 0))
          onCloseRef.current()
          return
        } else if (json.status === "pending" || json.status === "scanned") {
          setStatus("waiting")
        } else {
          setStatus("error")
          setErrorMsg(json.message || json.error || "出错了")
          return
        }
      } catch (e: unknown) {
        if (runIdRef.current !== runId || (e instanceof DOMException && e.name === "AbortError")) return
        setStatus("error")
        setErrorMsg(e instanceof Error ? e.message : "轮询认证状态失败")
        return
      }

      await waitPollInterval(2000)
    }
  }, [waitPollInterval])

  const startScan = useCallback(async (runId: number) => {
    if (runIdRef.current !== runId) return

    try {
      const ac = new AbortController()
      abortRef.current = ac

      const res = await apiFetch("/api/plugins/115/auth/open_qrcode/start", {
        method: "POST",
        body: JSON.stringify({ params: {} }),
        signal: ac.signal,
      })
      if (runIdRef.current !== runId || ac.signal.aborted) return
      if (!res.ok) throw new Error("获取 115 开放平台二维码 token 失败")
      const json = await res.json()
      if (runIdRef.current !== runId || ac.signal.aborted) return

      const { uid, qrcode, code_verifier } = (json.result || {}) as Record<string, string>
      sessionRef.current = { uid: uid || json.session_id || "", codeVerifier: code_verifier || "" }
      const qrPayload = qrcode || json.qrcode_url || ""

      let imgSrc = ""
      if (qrPayload) {
        if (qrPayload.startsWith("data:")) {
          imgSrc = qrPayload
        } else {
          const { default: QRCode } = await import("qrcode")
          if (runIdRef.current !== runId || ac.signal.aborted) return
          imgSrc = await QRCode.toDataURL(qrPayload, { width: 300, margin: 2 })
        }
      }
      if (runIdRef.current !== runId || ac.signal.aborted) return
      setQrcodeUrl(imgSrc)
      setStatus("waiting")

      void pollStatus(runId)
    } catch (e: unknown) {
      if (runIdRef.current !== runId || (e instanceof DOMException && e.name === "AbortError")) return
      setStatus("error")
      setErrorMsg(e instanceof Error ? e.message : "获取二维码失败")
    }
  }, [pollStatus])

  useEffect(() => {
    if (!open) {
      stopScan()
      queueMicrotask(() => {
        setStatus("loading")
        setQrcodeUrl("")
        setErrorMsg("")
      })
      sessionRef.current = { uid: "", codeVerifier: "" }
      return
    }

    stopScan()
    const runId = ++runIdRef.current
    void startScan(runId)

    return () => {
      stopScan()
    }
  }, [open, startScan, stopScan])

  function handleRetry() {
    stopScan()
    setStatus("loading")
    setQrcodeUrl("")
    setErrorMsg("")
    sessionRef.current = { uid: "", codeVerifier: "" }
    const runId = ++runIdRef.current
    void startScan(runId)
  }

  if (!open) return null

  const statusConfig: Record<ScanStatus, { text: string; className: string }> = {
    loading: { text: "正在生成二维码...", className: "bg-muted text-muted-foreground" },
    waiting: { text: "等待扫码授权", className: "bg-warning/10 text-warning border border-warning/30" },
    success: { text: "登录成功", className: "bg-success/10 text-success border border-success/30" },
    expired: { text: errorMsg ? `${errorMsg}` : "二维码已过期", className: "bg-destructive/10 text-destructive border border-destructive/30" },
    error: { text: `${errorMsg || "出错了"}`, className: "bg-destructive/10 text-destructive border border-destructive/30" },
  }

  const currentStatus = statusConfig[status]

  return createPortal(
    <div className="fixed inset-0 z-[1030] flex items-center justify-center">
      <div data-ui-slot="dialog-overlay" className="absolute inset-0 bg-slate-950/42" onClick={onClose} />
      <div data-ui-slot="dialog" className={`relative mx-3 w-full max-w-md max-h-[90dvh] overflow-y-auto ${uiStyles.glassPanel} shadow-xl`}>
        <div className="flex items-center justify-between p-4 border-b">
          <h3 className="text-base font-semibold">115 开放平台扫码登录</h3>
          <Button
            variant="ghost"
            size="icon-sm"
            onClick={onClose}
            aria-label="关闭"
          >
            <X className="h-5 w-5 text-muted-foreground" />
          </Button>
        </div>

        <div className="p-4 sm:p-6 space-y-4 sm:space-y-5">
          <div className="text-center">
            <Badge className={currentStatus.className}>
              {currentStatus.text}
            </Badge>
          </div>

          <div className="flex justify-center">
            {qrcodeUrl ? (
              <img
                src={qrcodeUrl}
                alt="QR Code"
                className="w-[min(240px,100%)] aspect-square h-auto rounded-xl shadow-md bg-muted/50"
              />
            ) : (
              <div className="w-[min(240px,100%)] aspect-square rounded-xl bg-muted animate-pulse flex items-center justify-center">
                <span className="text-muted-foreground text-sm">加载中...</span>
              </div>
            )}
          </div>

          {(status === "expired" || status === "error") && (
            <div className="flex justify-center">
              <Button onClick={handleRetry}>
                重新扫码
              </Button>
            </div>
          )}

          <p className="text-center text-xs text-muted-foreground">
            请使用 115 手机 App 扫描二维码，通过 115 开放平台授权登录
          </p>
        </div>
      </div>
    </div>,
    document.body
  )
}
