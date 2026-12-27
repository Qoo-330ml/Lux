/**
 * 管理员页的单条 Cookie 卡片（启用/禁用、改名、公共号池开关、扫码、账号凭据、删除、
 * 访客的 Emby 用户绑定、账号信息块）。
 *
 * 拆分自 `Account.tsx` 的 `AdminAccountPage.renderCookieEntry`：判定顺序（isPersonalGuest、
 * cookieOwner/sharedUsers、availableEmbyUsers 的过滤条件）、类名、文案、按钮显隐条件与原实现
 * 逐字节一致。渲染结果只依赖传入的 entry/info/loading 与稳定回调，因此某一行拉取账号信息或
 * 签到结果变化时，其它行不会重渲染。
 */
import { memo } from "react"
import { Button } from "@/components/ui/button"
import { Switch } from "@/components/ui/switch"
import { Loader2, QrCode, RefreshCw, Settings, Trash2 } from "lucide-react"
import EditableName from "@/features/account/EditableName"
import AccountInfoBlock from "@/features/account/AccountInfoBlock"
import { type CookieEntry } from "@/lib/config"
import type { AccountInfoData } from "@/features/account/types"
import {
  getBoundEmbyUsers,
  getCookieInfoKey,
  getCookieLabel,
  getCookieOwner,
  isEmbyUserBoundElsewhere,
  resolveEmbyUserName,
} from "./cookieUtils"
import type { CookieType, EmbyUserAccount } from "./types"

type CookieEntryRowProps = {
  type: CookieType
  entry: CookieEntry
  index: number
  embyUsers: EmbyUserAccount[]
  /** 原 `config.cookies.guest_cookies`（判断是否已绑定在其它访客上） */
  guestCookies: CookieEntry[]
  /** 原 `cookieAccountInfos[getCookieInfoKey(type, index)] || null` */
  info: AccountInfoData | null
  /** 原 `loadingCookieInfo[getCookieInfoKey(type, index)] || false` */
  loading: boolean
  onUpdateCookie: <K extends keyof CookieEntry>(type: CookieType, index: number, field: K, value: CookieEntry[K]) => void
  onQrScan: (type: CookieType, index: number) => void
  onOpenCredentials: (type: CookieType, index: number) => void
  onRemoveCookie: (type: CookieType, index: number) => void
  onAddBinding: (cookieIndex: number, embyUserID: string) => void
  onRemoveBinding: (cookieIndex: number, embyUserID: string) => void
  onFetchInfo: (type: CookieType, index: number, force?: boolean) => void
}

const CookieEntryRow = memo(function CookieEntryRow({ type, entry, index, embyUsers, guestCookies, info, loading, onUpdateCookie, onQrScan, onOpenCredentials, onRemoveCookie, onAddBinding, onRemoveBinding, onFetchInfo }: CookieEntryRowProps) {
  const activeIndex = index
  const activeEntry = entry
  const rowKey = getCookieInfoKey(type, index)
  const label = getCookieLabel(type, activeIndex, activeEntry)
  const boundUsers = getBoundEmbyUsers(activeEntry)
  const cookieOwner = getCookieOwner(activeEntry)
  const sharedUsers = cookieOwner ? boundUsers.filter(user => user.id !== cookieOwner.id) : boundUsers
  const isPersonalGuest = type === "guest_cookies" && boundUsers.length > 0
  const availableEmbyUsers = type === "guest_cookies"
    ? embyUsers.filter(user => (
      !boundUsers.some(bound => bound.id === user.emby_user_id)
      && !isEmbyUserBoundElsewhere(guestCookies, user.emby_user_id, activeIndex)
    ))
    : []
  const title = type === "guest_cookies" ? `${isPersonalGuest ? "个人访客" : "访客"} #${index + 1}` : `Cookie #${activeIndex + 1}`

  return (
    <div key={rowKey} className={`rounded-lg p-2.5 space-y-2  ${activeEntry.enabled ? "bg-card/50" : "border border-destructive/35 bg-destructive/5"}`}>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <h5 className="font-medium text-sm whitespace-nowrap">{title}</h5>
          {!activeEntry.enabled && (
            <span className="rounded-md bg-destructive/10 px-1.5 py-0.5 text-xs font-medium text-destructive">已禁用</span>
          )}
          <EditableName value={activeEntry.name} onSave={(name) => onUpdateCookie(type, activeIndex, "name", name)} />
          {type === "guest_cookies" && (
            <div className="flex shrink-0 items-center gap-2">
              <label className="flex items-center gap-1.5 cursor-pointer">
                <Switch checked={Boolean(activeEntry.load_balance_enabled)} onCheckedChange={v => onUpdateCookie(type, activeIndex, "load_balance_enabled", v)} />
                <span className="text-xs text-muted-foreground whitespace-nowrap">加入公共号池</span>
              </label>
            </div>
          )}
        </div>
        <div className="flex max-w-full flex-wrap items-center gap-1">
          {activeEntry.cookie && (
            <>
              {!isPersonalGuest && (
                <Button variant="ghost" size="xs" onClick={() => onQrScan(type, activeIndex)}>
                  <QrCode className="h-3.5 w-3.5" />{activeEntry.cookie ? "扫码获取" : "扫码添加"}
                </Button>
              )}
              {activeEntry.cookie && (
                <Button variant="ghost" size="xs" onClick={() => onOpenCredentials(type, activeIndex)}>
                  <Settings className="h-3.5 w-3.5" />账号凭据
                </Button>
              )}
            </>
          )}
          <Button variant="ghost" size="xs" onClick={() => onRemoveCookie(type, activeIndex)} className="text-destructive hover:text-destructive">
            <Trash2 className="h-3.5 w-3.5" />删除
          </Button>
        </div>
      </div>

      {type === "guest_cookies" && (
        <div className="flex flex-wrap items-center gap-1.5 rounded-md bg-muted/20 px-2 py-1.5">
          {cookieOwner && (
            <>
              <span className="text-xs text-muted-foreground">Cookie 属于</span>
              <span className="rounded-full bg-brand-teal/10 px-2 py-0.5 text-xs font-medium text-foreground">
                  {resolveEmbyUserName(embyUsers, cookieOwner.id, cookieOwner.name)}
              </span>
              <span className="text-xs text-muted-foreground">，</span>
            </>
          )}
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="text-xs text-muted-foreground">{cookieOwner ? "已授权" : "已绑定"}</span>
            {(cookieOwner ? sharedUsers : boundUsers).map(user => (
              <span key={user.id} className="inline-flex h-6 items-center gap-1 rounded-full bg-brand-blue/10 px-2 text-xs font-medium text-info">
                {resolveEmbyUserName(embyUsers, user.id, user.name)}
                <button
                  type="button"
                  className="text-info/70 hover:text-destructive"
                  onClick={() => onRemoveBinding(activeIndex, user.id)}
                  aria-label={`解除 ${resolveEmbyUserName(embyUsers, user.id, user.name)} 的绑定`}
                >
                  ×
                </button>
              </span>
            ))}
            {cookieOwner && sharedUsers.length === 0 && (
              <span className="text-xs text-muted-foreground">暂无其他 Emby 用户</span>
            )}
            <select
              value=""
              onChange={event => {
                if (event.target.value) onAddBinding(activeIndex, event.target.value)
              }}
              className="h-8 sm:h-7 w-full sm:w-[140px] max-w-full rounded-md border border-input bg-background/45 px-2 text-xs text-foreground"
            >
              <option value="">绑定 Emby 用户</option>
              {availableEmbyUsers.map(user => (
                <option key={user.emby_user_id} value={user.emby_user_id}>
                  {resolveEmbyUserName(embyUsers, user.emby_user_id, user.display_name, user.emby_user_name)}
                </option>
              ))}
            </select>
            {availableEmbyUsers.length === 0 && (
              <span className="text-xs text-muted-foreground">
                {embyUsers.length === 0 ? "未加载到 Emby 用户" : "所有 Emby 用户都已绑定"}
              </span>
            )}
          </div>
        </div>
      )}

      {activeEntry.cookie ? (
        <>
          {info || loading ? (
            <AccountInfoBlock
              info={info}
              loading={loading}
              onRefresh={() => onFetchInfo(type, activeIndex, true)}
            />
          ) : (
            <div className="flex min-h-[70px] flex-col items-center justify-center gap-2 rounded-lg border border-dashed bg-muted/20 p-2.5 text-center">
              <p className="text-xs text-muted-foreground">尚未获取账号信息</p>
              <div className="flex flex-wrap justify-center gap-1">
                <Button variant="outline" size="xs" onClick={() => onFetchInfo(type, activeIndex, true)} disabled={loading} className="bg-card hover:bg-[var(--color-surface-hover)]">
                  {loading ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="h-3.5 w-3.5" />}
                  获取账号信息
                </Button>
              </div>
            </div>
          )}
        </>
      ) : (
        <div className="rounded-md border border-dashed bg-muted/20 p-3 text-center space-y-2">
          <p className="text-xs text-muted-foreground">{label} 尚未配置 Cookie</p>
          <Button variant="outline" size="xs" onClick={() => onQrScan(type, activeIndex)} className="bg-card hover:bg-[var(--color-surface-hover)]">
            <QrCode className="h-3.5 w-3.5" />扫码添加 Cookie
          </Button>
        </div>
      )}
    </div>
  )
})

export default CookieEntryRow
