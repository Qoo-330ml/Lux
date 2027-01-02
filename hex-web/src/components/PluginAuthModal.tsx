import { useCallback, useEffect, useRef, useState } from "react"
import { createPortal } from "react-dom"
import { ChevronDown, ChevronRight, Copy, ExternalLink, KeyRound, Lock, QrCode, X } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import type { PluginAuthFlowSpec } from "@/lib/config"
import { pickAuthQrRawValue, renderQrToDataUrl } from "@/lib/qrcodeImage"
import { apiFetch, copyText, safeHttpUrl } from "@/lib/utils"

interface PluginAuthModalProps {
  open: boolean
  pluginId: string
  flow: PluginAuthFlowSpec | null
  startParams?: Record<string, unknown>
  onClose: () => void
  onCompleted: (result: Record<string, unknown>) => void
}

type AuthStatus = "loading" | "waiting" | "scanned" | "success" | "expired" | "error"

export default function PluginAuthModal({
  open,
  pluginId,
  flow,
  startParams,
  onClose,
  onCompleted,
}: PluginAuthModalProps) {
  const [status, setStatus] = useState<AuthStatus>("loading")
  const [qrcodeUrl, setQrcodeUrl] = useState("")
  const [authUrl, setAuthUrl] = useState("")
  const [message, setMessage] = useState("")
  const [errorMsg, setErrorMsg] = useState("")
  const [needPassword, setNeedPassword] = useState(false)
  const [twoFactorPassword, setTwoFactorPassword] = useState("")
  const [submitting2FA, setSubmitting2FA] = useState(false)
  const [showManualCallback, setShowManualCallback] = useState(false)
  const [manualCallbackUrl, setManualCallbackUrl] = useState("")
  const [submittingCallback, setSubmittingCallback] = useState(false)
  const [copiedAuthUrl, setCopiedAuthUrl] = useState(false)
  const [externalRelayOAuth, setExternalRelayOAuth] = useState(false)
  const runIdRef = useRef(0)
  const abortRef = useRef<AbortController | null>(null)
  const sleepTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const sleepResolveRef = useRef<(() => void) | null>(null)
  const sessionIdRef = useRef("")
  const lastQrRawRef = useRef("")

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

  const stop = useCallback(() => {
    runIdRef.current += 1
    clearSleep()
    abortRef.current?.abort()
    abortRef.current = null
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

  const renderQRImage = async (raw: string) => {
    if (!raw) return ""
    try {
      return await renderQrToDataUrl(raw, 280)
    } catch {
      return raw
    }
  }

  const onCloseRef = useRef(onClose)
  const onCompletedRef = useRef(onCompleted)
  const startParamsRef = useRef(startParams)
  useEffect(() => {
    onCloseRef.current = onClose
    onCompletedRef.current = onCompleted
    startParamsRef.current = startParams
  }, [onClose, onCompleted, startParams])
  const flowId = flow?.id ?? ""

  const startFlow = useCallback(async () => {
    if (!flowId) return
    stop()
    const runId = ++runIdRef.current
    setStatus("loading")
    setErrorMsg("")
    setMessage("")
    setQrcodeUrl("")
    setAuthUrl("")
    setNeedPassword(false)
    setTwoFactorPassword("")
    setShowManualCallback(false)
    setManualCallbackUrl("")
    setSubmittingCallback(false)
    setCopiedAuthUrl(false)
    setExternalRelayOAuth(false)
    sessionIdRef.current = ""
    lastQrRawRef.current = ""

    try {
      const ac = new AbortController()
      abortRef.current = ac

      const res = await apiFetch(`/api/plugins/${encodeURIComponent(pluginId)}/auth/${encodeURIComponent(flowId)}/start`, {
        method: "POST",
        body: JSON.stringify({ params: startParamsRef.current ?? {} }),
        signal: ac.signal,
      })
      const json = await res.json()
      if (runIdRef.current !== runId || ac.signal.aborted) return
      if (!res.ok) {
        throw new Error(json.error || "启动认证流程失败")
      }

      if (json.status === "completed") {
        setStatus("success")
        onCompletedRef.current((json.result as Record<string, unknown>) || {})
        onCloseRef.current()
        return
      }

      const rawQR = pickAuthQrRawValue(json)
      if (rawQR) {
        lastQrRawRef.current = rawQR
        const img = await renderQRImage(rawQR)
        if (runIdRef.current !== runId) return
        setQrcodeUrl(img)
      }
      if (json.auth_url) {
        const validatedAuthUrl = safeHttpUrl(String(json.auth_url))
        if (validatedAuthUrl) {
          setAuthUrl(validatedAuthUrl)
        } else if (!rawQR) {
          setStatus("error")
          setErrorMsg("插件返回了无效或不安全的授权链接")
          return
        }
      }
      if (json.result && typeof json.result === "object" && json.result.external_relay_oauth) {
        setExternalRelayOAuth(true)
      }
      if (json.message) {
        setMessage(String(json.message))
      }
      setStatus("waiting")

      const sessionId = String(json.session_id || "")
      sessionIdRef.current = sessionId
      if (!sessionId) {
        return
      }

      while (runIdRef.current === runId) {
        await waitPollInterval(2000)
        if (runIdRef.current !== runId) return

        try {
          const pollAc = new AbortController()
          abortRef.current = pollAc
          const pollRes = await apiFetch(
            `/api/plugins/${encodeURIComponent(pluginId)}/auth/${encodeURIComponent(flowId)}/status?session_id=${encodeURIComponent(sessionId)}`,
            { signal: pollAc.signal }
          )
          const pollJson = await pollRes.json()
          if (runIdRef.current !== runId || pollAc.signal.aborted) return
          if (!pollRes.ok) {
            throw new Error(pollJson.error || "轮询认证状态失败")
          }
          if (pollJson.message) {
            setMessage(String(pollJson.message))
          }
          const refreshedQR = String(pollJson.result?.qrcode || "")
          if (refreshedQR && refreshedQR !== lastQrRawRef.current) {
            lastQrRawRef.current = refreshedQR
            const img = await renderQRImage(refreshedQR)
            if (runIdRef.current !== runId) return
            setQrcodeUrl(img)
          }
          if (pollJson.result?.need_password) {
            setNeedPassword(true)
          }
          if (pollJson.status === "completed") {
            setNeedPassword(false)
            setStatus("success")
            onCompletedRef.current((pollJson.result as Record<string, unknown>) || {})
            onCloseRef.current()
            return
          }
          if (pollJson.status === "scanned") {
            setStatus("scanned")
          } else if (pollJson.status === "expired") {
            setNeedPassword(false)
            setStatus("expired")
            setErrorMsg(String(pollJson.message || "认证会话已过期"))
            return
          } else if (pollJson.status === "failed") {
            setNeedPassword(false)
            setStatus("error")
            setErrorMsg(String(pollJson.message || "认证失败"))
            return
          } else {
            setStatus("waiting")
          }
        } catch (err: unknown) {
          if (runIdRef.current !== runId || (err instanceof DOMException && err.name === "AbortError")) return
          setStatus("error")
          setErrorMsg(err instanceof Error ? err.message : "轮询认证状态失败")
          return
        }
      }
    } catch (err: unknown) {
      if (runIdRef.current !== runId || (err instanceof DOMException && err.name === "AbortError")) return
      setStatus("error")
      setErrorMsg(err instanceof Error ? err.message : "启动认证失败")
    }
  }, [flowId, pluginId, stop, waitPollInterval])

  useEffect(() => {
    if (!open || !flowId) {
      stop()
      return
    }
    void startFlow()
    return () => stop()
  }, [flowId, open, startFlow, stop])

  const submit2FA = async () => {
    const pwd = twoFactorPassword.trim()
    if (!pwd || !sessionIdRef.current) return
    setSubmitting2FA(true)
    setErrorMsg("")
    try {
      const res = await apiFetch(`/api/plugins/${encodeURIComponent(pluginId)}/actions/submit_2fa`, {
        method: "POST",
        body: JSON.stringify({
          params: {
            session_id: sessionIdRef.current,
            password: pwd,
          },
        }),
      })
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json.error || "提交两步验证密码失败")
      }
      setTwoFactorPassword("")
      setNeedPassword(false)
      setMessage(String(json.message || "已提交两步验证密码，正在校验..."))
    } catch (err: unknown) {
      setErrorMsg(err instanceof Error ? err.message : "提交两步验证密码失败")
    } finally {
      setSubmitting2FA(false)
    }
  }

  const submitManualCallback = async () => {
    const raw = manualCallbackUrl.trim()
    if (!raw || !sessionIdRef.current) return
    setSubmittingCallback(true)
    setErrorMsg("")
    try {
      const callbackAction = flow?.callback_action?.trim() || "complete_oauth_callback"
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(pluginId)}/actions/${encodeURIComponent(callbackAction)}`,
        {
          method: "POST",
          body: JSON.stringify({
            params: {
              session_id: sessionIdRef.current,
              callback_url: raw,
            },
          }),
        },
      )
      const json = await res.json().catch(() => ({}))
      if (!res.ok || json.ok === false) {
        throw new Error(json.error || json.message || "回调链接校验失败")
      }
      stop()
      setStatus("success")
      onCompletedRef.current((json.data as Record<string, unknown>) || {})
      onCloseRef.current()
    } catch (err: unknown) {
      setErrorMsg(err instanceof Error ? err.message : "提交回调链接失败")
    } finally {
      setSubmittingCallback(false)
    }
  }

  useEffect(() => {
    if (!open || !flow) return
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation()
        onCloseRef.current()
      }
    }
    document.addEventListener("keydown", handleKeyDown)
    return () => document.removeEventListener("keydown", handleKeyDown)
  }, [flow, open])

  if (!open || !flow) return null

  const statusConfig: Record<AuthStatus, { text: string; className: string }> = {
    loading: { text: "正在初始化认证会话...", className: "bg-muted text-muted-foreground" },
    waiting: { text: message || "等待确认", className: "bg-warning/10 text-warning border border-warning/30" },
    scanned: { text: "已扫码，请在客户端确认", className: "bg-info/10 text-info border border-info/25" },
    success: { text: "认证成功", className: "bg-success/10 text-success border border-success/30" },
    expired: { text: errorMsg || "认证会话已过期", className: "bg-destructive/10 text-destructive border border-destructive/30" },
    error: { text: errorMsg || "认证出错", className: "bg-destructive/10 text-destructive border border-destructive/30" },
  }
  const badge = statusConfig[status]
  const safeAuthUrl = safeHttpUrl(authUrl)

  return createPortal(
    <div className="fixed inset-0 z-[1040] flex items-center justify-center">
      <div data-ui-slot="dialog-overlay" className="absolute inset-0 bg-slate-950/42" onClick={onClose} />
      <div data-ui-slot="dialog" className="relative mx-3 w-full max-w-md max-h-[90dvh] overflow-y-auto rounded-xl border border-border/70 bg-card shadow-xl">
        <div className="flex items-center justify-between p-4 border-b">
          <div className="flex items-center gap-2">
            {flow.kind === "oauth" ? (
              <KeyRound className="h-4 w-4 text-primary" />
            ) : (
              <QrCode className="h-4 w-4 text-primary" />
            )}
            <h3 className="text-base font-semibold">{flow.title || "插件认证向导"}</h3>
          </div>
          <Button variant="ghost" size="icon-sm" onClick={onClose} aria-label="关闭">
            <X className="h-4 w-4 text-muted-foreground" />
          </Button>
        </div>

        <div className="p-4 sm:p-6 space-y-4 sm:space-y-5">
          <div className="text-center">
            <Badge className={badge.className}>{badge.text}</Badge>
          </div>

          {flow.kind === "qrcode" && !needPassword && (
            <div className="flex justify-center">
              {qrcodeUrl ? (
                <img src={qrcodeUrl} alt="Auth QR" className="w-[min(240px,100%)] aspect-square h-auto rounded-xl shadow-md bg-white p-2" />
              ) : (
                <div className="w-[min(240px,100%)] aspect-square rounded-xl bg-muted animate-pulse flex items-center justify-center text-xs text-muted-foreground">
                  生成中...
                </div>
              )}
            </div>
          )}

          {needPassword && (
            <div className="space-y-3 rounded-lg border border-border bg-muted/30 p-3.5">
              <div className="flex items-center gap-1.5 text-xs font-medium text-foreground">
                <Lock className="h-3.5 w-3.5 text-primary" />
                <span>请输入账号两步验证（2FA）密码</span>
              </div>
              <Input
                type="password"
                placeholder="输入 Telegram 云端密码"
                value={twoFactorPassword}
                onChange={e => setTwoFactorPassword(e.target.value)}
                onKeyDown={e => {
                  if (e.key === "Enter") {
                    e.preventDefault()
                    void submit2FA()
                  }
                }}
              />
              {errorMsg && <p className="text-xs text-destructive">{errorMsg}</p>}
              <div className="flex justify-end">
                <Button size="sm" onClick={() => void submit2FA()} disabled={submitting2FA || !twoFactorPassword.trim()}>
                  {submitting2FA ? "提交中..." : "确认密码"}
                </Button>
              </div>
            </div>
          )}

          {safeAuthUrl && flow.kind === "oauth" ? (
            <div className="space-y-3">
              <div className="space-y-2 rounded-xl border border-border bg-muted/30 p-3.5 text-xs text-muted-foreground">
                <p className="font-medium text-foreground">两步完成登录：</p>
                <p>1. 点击下方按钮前往授权页面登录并确认授权；</p>
                <p>
                  {externalRelayOAuth
                    ? "2. 授权成功后回到此窗口稍候，系统会自动轮询同步登录状态（免本地回调）。"
                    : "2. 授权成功后会自动跳回 Lux，本弹窗会自动完成登录。"}
                </p>
              </div>
              <div className="flex flex-col gap-2 sm:flex-row">
                <Button asChild className="flex-1">
                  <a href={safeAuthUrl} target="_blank" rel="noopener noreferrer">
                    <ExternalLink className="mr-1.5 h-4 w-4" />
                    前往网页授权
                  </a>
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => {
                    void copyText(safeAuthUrl)
                    setCopiedAuthUrl(true)
                    setTimeout(() => setCopiedAuthUrl(false), 1800)
                  }}
                >
                  <Copy className="mr-1.5 h-3.5 w-3.5" />
                  {copiedAuthUrl ? "已复制" : "复制链接"}
                </Button>
              </div>
              {!externalRelayOAuth && (
                <div className="rounded-xl border border-border/70 bg-muted/20 p-3">
                  <button
                    type="button"
                    className="flex w-full items-center gap-1.5 text-left text-xs font-medium text-muted-foreground hover:text-foreground"
                    onClick={() => setShowManualCallback(prev => !prev)}
                  >
                    {showManualCallback ? (
                      <ChevronDown className="h-3.5 w-3.5 shrink-0" />
                    ) : (
                      <ChevronRight className="h-3.5 w-3.5 shrink-0" />
                    )}
                    <span>授权后未自动跳回？手动粘贴回调链接</span>
                  </button>
                  {showManualCallback && (
                    <div className="mt-2.5 space-y-2">
                      <p className="text-[11px] text-muted-foreground">
                        如果授权完成后页面提示无法连接，直接复制浏览器地址栏里的完整链接粘贴到下方即可完成登录。
                      </p>
                      <Input
                        type="text"
                        placeholder="粘贴回调链接（含 code=... / access_token=... / userid=...）"
                        value={manualCallbackUrl}
                        onChange={e => setManualCallbackUrl(e.target.value)}
                        onKeyDown={e => {
                          if (e.key === "Enter") {
                            e.preventDefault()
                            void submitManualCallback()
                          }
                        }}
                      />
                      {errorMsg && status === "waiting" && (
                        <p className="text-xs text-destructive">{errorMsg}</p>
                      )}
                      <div className="flex justify-end">
                        <Button
                          type="button"
                          size="sm"
                          disabled={submittingCallback || !manualCallbackUrl.trim()}
                          onClick={() => void submitManualCallback()}
                        >
                          {submittingCallback ? "校验中..." : "提交回调链接"}
                        </Button>
                      </div>
                    </div>
                  )}
                </div>
              )}
            </div>
          ) : safeAuthUrl ? (
            <div className="space-y-2 rounded-lg border border-border bg-muted/30 p-3">
              <div className="text-xs text-muted-foreground break-all">{safeAuthUrl}</div>
              <div className="flex items-center justify-end gap-2">
                <Button variant="outline" size="xs" onClick={() => void copyText(safeAuthUrl)}>
                  <Copy className="h-3.5 w-3.5" />
                  复制链接
                </Button>
                <Button
                  size="xs"
                  onClick={() => {
                    const validated = safeHttpUrl(safeAuthUrl)
                    if (validated) window.open(validated, "_blank", "noopener,noreferrer")
                  }}
                >
                  <ExternalLink className="h-3.5 w-3.5" />
                  前往授权
                </Button>
              </div>
            </div>
          ) : null}

          {(status === "expired" || status === "error") && (
            <div className="flex justify-center">
              <Button size="sm" onClick={() => { void startFlow() }}>
                重试
              </Button>
            </div>
          )}
        </div>
      </div>
    </div>,
    document.body
  )
}
