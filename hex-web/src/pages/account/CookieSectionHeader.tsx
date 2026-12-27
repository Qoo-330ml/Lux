/**
 * 管理员页每个账号分区（管理员账号 / 访客账号）的标题栏与签到结果。
 *
 * 拆分自 `Account.tsx` 的 `AdminAccountPage`：接管 signingIn / signInResult 两个 state、
 * handleSignIn 处理函数与 renderSignInResult 视图。原实现用 `Record<CookieType, ...>`
 * 保证两类账号互不影响，这里改由每个分区各持一份布尔值，语义等价。
 *
 * 请求 POST /api/115/signin（payload `{ cookie_type }`）、结果取值（total_points ?? points ?? 0）、
 * 失败/异常文案（"签到失败" / "签到请求失败"）与 Pro 门禁提示均保持原样。
 * 签到只影响本分区标题栏，不再带动整页重渲染。
 */
import { useCallback, useState } from "react"
import { Button } from "@/components/ui/button"
import { Loader2, LogIn, Plus } from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { formatSignInText } from "./format"
import type { CookieType, SignInResult } from "./types"

type CookieSectionHeaderProps = {
  type: CookieType
  title: string
  /** 添加按钮文案（原 "添加" / "添加访客"） */
  addLabel: string
  /** 原 `addCookie(type)` */
  onAdd: (type: CookieType) => void
}

export default function CookieSectionHeader({ type, title, addLabel, onAdd }: CookieSectionHeaderProps) {
  const [signingIn, setSigningIn] = useState(false)
  const [signInResult, setSignInResult] = useState<SignInResult | null>(null)

  const handleSignIn = useCallback(async () => {
    setSigningIn(true)
    setSignInResult(null)
    try {
      const res = await apiFetch("/api/115/signin", {
        method: "POST",
        body: JSON.stringify({ cookie_type: type }),
      })
      const data = await res.json()
      setSignInResult({
        success: data.success,
        points: data.total_points ?? data.points ?? 0,
        msg: data.msg || data.error || "签到失败",
        results: data.results,
      })
    } catch {
      setSignInResult({ success: false, points: 0, msg: "签到请求失败" })
    } finally {
      setSigningIn(false)
    }
  }, [type])

  const renderSignInResult = (result: SignInResult | null) => {
    if (!result) return null
    return (
      <div className={`space-y-1 text-xs ${result.success ? "text-success" : "text-warning"}`}>
        <div>{formatSignInText(result.msg, result.points)}</div>
        {result.results && result.results.length > 0 && (
          <div className="flex flex-wrap gap-x-3 gap-y-1">
            {result.results.map(item => (
              <span key={item.name} className={item.success ? "text-success" : "text-warning"}>
                {item.name}: {formatSignInText(item.msg || item.error || "签到失败", item.points)}
              </span>
            ))}
          </div>
        )}
      </div>
    )
  }

  return (
    <>
      <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-2">
        <h3 className="text-base font-semibold text-muted-foreground">{title}</h3>
        <div className="flex flex-wrap items-center gap-2">
          <Button variant="outline" size="xs" onClick={handleSignIn} disabled={signingIn} className="bg-card hover:bg-[var(--color-surface-hover)]">
            {signingIn ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <LogIn className="h-3.5 w-3.5" />}
            签到
          </Button>
          <Button variant="outline" size="xs" onClick={() => onAdd(type)} className="bg-card hover:bg-[var(--color-surface-hover)]">
            <Plus className="h-3.5 w-3.5" />{addLabel}
          </Button>
        </div>
      </div>
      {renderSignInResult(signInResult)}
    </>
  )
}
