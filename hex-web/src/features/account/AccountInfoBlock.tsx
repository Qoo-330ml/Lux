import type { ReactNode } from "react"
import { HardDrive, Loader2, RefreshCw, RotateCw } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Skeleton } from "@/components/ui/skeleton"
import { formatSize } from "@/lib/config"
import Account115Avatar from "./Account115Avatar"
import type { AccountInfoData } from "./types"

function getVipBadge(levelName: string) {
  if (!levelName) return null
  return { text: levelName, color: "bg-info/10 text-info" }
}

function getUsageColor(percent: number) {
  if (percent >= 90) return "bg-destructive"
  if (percent >= 70) return "bg-warning"
  return "bg-success"
}

function formatVipExpire(expire: number): string | null {
  if (!expire) return null
  const date = new Date(expire * 1000)
  return date.toLocaleDateString("zh-CN", { year: "numeric", month: "2-digit", day: "2-digit" })
}

export default function AccountInfoBlock({ info, loading, onRefresh, tokenRefreshTime, actions }: { info: AccountInfoData | null; loading: boolean; onRefresh: () => void; tokenRefreshTime?: string | null; actions?: ReactNode }) {
  if (loading && !info) {
    return (
      <div className="rounded-lg bg-muted/30 p-2.5 space-y-1.5 relative">
        <div className="absolute right-2.5 top-2.5">
          <Loader2 className="h-3.5 w-3.5 animate-spin text-muted-foreground" />
        </div>
        <div className="flex items-center gap-2">
          <Skeleton className="h-7 w-7 rounded-full" />
          <div className="space-y-1">
            <Skeleton className="h-4 w-20" />
            <Skeleton className="h-3 w-16" />
          </div>
          <Skeleton className="h-4 w-24 rounded-full" />
        </div>
        <div className="space-y-1">
          <div className="flex items-center justify-between">
            <Skeleton className="h-3 w-24" />
            <Skeleton className="h-3 w-10" />
          </div>
          <Skeleton className="h-1.5 w-full rounded-full" />
        </div>
      </div>
    )
  }
  if (!info) return null
  const percent = info.total_size > 0 ? Math.min((info.used_size / info.total_size) * 100, 100) : 0

  return (
    <div className="rounded-lg bg-muted/30 p-2.5 space-y-1.5">
      <div className="flex items-center gap-2">
        <Account115Avatar
          face={info.face}
          uid={info.user_id}
          className="h-7 w-7 shrink-0 rounded-full object-cover border"
          fallback={
            <div className="h-7 w-7 rounded-full bg-muted flex items-center justify-center border shrink-0">
              <HardDrive className="h-3.5 w-3.5 text-muted-foreground" />
            </div>
          }
        />
        <div className="flex flex-col min-w-0 flex-1">
          <div className="flex items-center gap-1.5">
            <span className="min-w-0 flex-1 text-sm font-medium leading-tight truncate">{info.user_name || "未知用户"}</span>
            {(() => {
              const vipInfo = getVipBadge(info.level_name)
              if (!vipInfo) return null
              return (
                <span className={`text-[10px] px-1.5 py-0 rounded font-medium leading-4 w-fit shrink-0 ${vipInfo.color}`}>
                  {vipInfo.text}
                </span>
              )
            })()}
            {(() => {
              const expireStr = formatVipExpire(info.expire)
              if (!expireStr) return null
              const now = new Date()
              const expireDate = new Date(info.expire * 1000)
              if (expireDate.getTime() <= now.getTime()) return null
              return (
                <span className="hidden sm:inline text-[10px] text-muted-foreground shrink-0">
                  到期 {expireStr}
                </span>
              )
            })()}
            <Button
              variant="ghost"
              size="icon-sm"
              onClick={onRefresh}
              disabled={loading}
              title="刷新账号信息"
              className="-mr-1 h-7 w-7 shrink-0"
            >
              {loading ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="h-3.5 w-3.5" />}
            </Button>
          </div>
          {(() => {
            const expireStr = formatVipExpire(info.expire)
            if (!expireStr) return null
            const now = new Date()
            const expireDate = new Date(info.expire * 1000)
            if (expireDate.getTime() <= now.getTime()) return null
            return (
              <span className="text-[10px] text-muted-foreground sm:hidden">
                VIP 到期 {expireStr}
              </span>
            )
          })()}
        </div>
      </div>
      <div className="space-y-0.5">
        <div className="flex items-center justify-between text-xs text-muted-foreground">
          <span>{formatSize(info.used_size)} / {formatSize(info.total_size)}</span>
          <span>{percent.toFixed(1)}%</span>
        </div>
        <div className="h-1.5 w-full rounded-full bg-muted overflow-hidden">
          <div
            className={`h-full rounded-full transition-all duration-500 ${getUsageColor(percent)}`}
            style={{ width: `${percent}%` }}
          />
        </div>
      </div>
      {(tokenRefreshTime || actions) && (
        <div className="flex flex-wrap items-center justify-between gap-2">
          {tokenRefreshTime ? (
            <div className="flex items-center gap-1 text-xs text-muted-foreground">
              <RotateCw className="h-3 w-3" />
              <span>Token {tokenRefreshTime}</span>
            </div>
          ) : <span />}
          {actions && <div className="flex items-center gap-1">{actions}</div>}
        </div>
      )}
    </div>
  )
}
