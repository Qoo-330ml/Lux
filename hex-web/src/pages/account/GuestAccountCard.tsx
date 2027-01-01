/**
 * 访客转存小号紧凑卡片（支持按 115 UID 聚合的单账号多端 Cookie 槽位、
 * 公共号池开关、达量清理标签与紧凑型 Emby 用户绑定气泡）。
 */
import { memo, useEffect, useRef, useState } from "react"
import { AlertTriangle, Loader2, Plus, QrCode, RefreshCw, Settings, Trash2, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Switch } from "@/components/ui/switch"
import { formatSize, type CookieEntry } from "@/lib/config"
import Account115Avatar from "@/features/account/Account115Avatar"
import type { AccountInfoData } from "@/features/account/types"
import {
  detectDuplicateSSOEntConflicts,
  getBoundEmbyUsers,
  getCookieOwner,
  inferCookieAppLabel,
  isEmbyUserBoundElsewhere,
  isSlotActive,
  resolveEmbyUserName,
  type GuestAccountGroup,
} from "./cookieUtils"
import type { EmbyUserAccount } from "./types"

type GuestAccountCardProps = {
  group: GuestAccountGroup
  displayOrder: number
  guestCookies: CookieEntry[]
  embyUsers: EmbyUserAccount[]
  info: AccountInfoData | null
  loading: boolean
  onRenameGroup: (indices: number[], name: string) => void
  onTogglePool: (indices: number[], enabled: boolean) => void
  onRefreshInfo: (index: number) => void
  onQrScanReplace: (index: number) => void
  onQrScanAppend: (group: GuestAccountGroup) => void
  onOpenCredentials: (primaryIndex: number, expandedIndex?: number) => void
  onRemoveGroup: (indices: number[]) => void
  onAddBinding: (indices: number[], embyUserID: string) => void
  onRemoveBinding: (indices: number[], embyUserID: string) => void
}

const AVATAR_PALETTE = [
  "bg-teal-600",
  "bg-sky-600",
  "bg-violet-600",
  "bg-pink-600",
  "bg-amber-600",
  "bg-indigo-600",
]

function formatVipExpire(expire: number): string | null {
  if (!expire) return null
  const date = new Date(expire * 1000)
  if (date.getTime() <= Date.now()) return null
  return date.toLocaleDateString("zh-CN", { year: "numeric", month: "2-digit", day: "2-digit" })
}

const GuestAccountCard = memo(function GuestAccountCard({
  group,
  displayOrder,
  guestCookies,
  embyUsers,
  info,
  loading,
  onRenameGroup,
  onTogglePool,
  onRefreshInfo,
  onQrScanReplace,
  onQrScanAppend,
  onOpenCredentials,
  onRemoveGroup,
  onAddBinding,
  onRemoveBinding,
}: GuestAccountCardProps) {
  const [editingName, setEditingName] = useState(false)
  const [draftName, setDraftName] = useState("")
  const [bindMenuOpen, setBindMenuOpen] = useState(false)
  const popoverRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!bindMenuOpen) return
    const handleOutside = (e: MouseEvent) => {
      if (popoverRef.current && !popoverRef.current.contains(e.target as Node)) {
        setBindMenuOpen(false)
      }
    }
    document.addEventListener("mousedown", handleOutside)
    return () => document.removeEventListener("mousedown", handleOutside)
  }, [bindMenuOpen])

  const primary = group.slots[0]?.entry
  if (!primary) return null

  const activeSlots = group.slots.filter(s => isSlotActive(s.entry))
  const totalSlots = group.slots.length
  const anyCookie = group.slots.some(s => Boolean(s.entry.cookie?.trim()))
  const allDisabled = totalSlots > 0 && anyCookie && activeSlots.length === 0

  const boundUsers = getBoundEmbyUsers(primary)
  const cookieOwner = getCookieOwner(primary)
  const isPersonalGuest = boundUsers.length > 0
  const poolEnabled = group.slots.some(s => Boolean(s.entry.load_balance_enabled))
  const cleanupEnabled = Boolean(primary.guest_cleanup_enabled)
  const cleanupLow = primary.guest_cleanup_low ?? 70
  const cleanupHigh = primary.guest_cleanup_high ?? 90

  const availableEmbyUsers = embyUsers.filter(user => (
    !boundUsers.some(bound => bound.id === user.emby_user_id)
    && !isEmbyUserBoundElsewhere(guestCookies, user.emby_user_id, group.indices)
  ))

  const displayName = primary.name?.trim() || info?.user_name || `${isPersonalGuest ? "个人访客" : "访客"} #${displayOrder}`
  const avatarBg = AVATAR_PALETTE[(displayOrder - 1) % AVATAR_PALETTE.length]
  const pct = info && info.total_size > 0 ? Math.min((info.used_size / info.total_size) * 100, 100) : 0
  const barToneClass = pct >= 88 ? "bg-destructive" : pct >= 72 ? "bg-warning" : "bg-gradient-to-r from-primary to-teal-500"
  const pctToneClass = pct >= 88 ? "text-destructive" : pct >= 72 ? "text-warning" : "text-teal-600 dark:text-teal-400"
  const expireStr = info ? formatVipExpire(info.expire) : null
  const ssoentConflicts = detectDuplicateSSOEntConflicts(group.slots.map(s => s.entry))

  const commitName = () => {
    const cleaned = draftName.trim()
    if (cleaned && cleaned !== primary.name) {
      onRenameGroup(group.indices, cleaned)
    }
    setEditingName(false)
  }

  return (
    <div className={`relative flex flex-col gap-2.5 rounded-2xl border p-3 transition-all ${
      allDisabled
        ? "border-destructive/35 bg-destructive/5"
        : !anyCookie
          ? "border-dashed border-border bg-muted/20"
          : "border-border/80 bg-card shadow-xs hover:border-border hover:shadow-sm"
    }`}>
      {/* Row 1: Identity + Compact Actions */}
      <div className="flex items-start justify-between gap-2">
        <div className="flex min-w-0 flex-1 items-center gap-2.5">
          <Account115Avatar
            face={info?.face}
            uid={group.uid || info?.user_id}
            className="h-8 w-8 shrink-0 rounded-lg border border-border/60 object-cover"
            fallback={
              <div className={`grid h-8 w-8 shrink-0 place-items-center rounded-lg text-xs font-bold text-white ${avatarBg}`}>
                {displayName.slice(0, 1)}
              </div>
            }
          />
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-1.5">
              {editingName ? (
                <input
                  value={draftName}
                  onChange={e => setDraftName(e.target.value)}
                  onBlur={commitName}
                  onKeyDown={e => {
                    if (e.key === "Enter") commitName()
                    if (e.key === "Escape") setEditingName(false)
                  }}
                  autoFocus
                  className="h-5 w-32 rounded border border-primary bg-background px-1.5 text-[12.5px] font-semibold text-foreground outline-none"
                />
              ) : (
                <button
                  type="button"
                  title="点击修改小号备注名"
                  onClick={() => {
                    setDraftName(primary.name || displayName)
                    setEditingName(true)
                  }}
                  className="-ml-1 max-w-[160px] truncate rounded px-1 text-left text-[13.5px] font-semibold text-foreground transition-colors hover:bg-muted/70"
                >
                  {displayName}
                </button>
              )}
              {info?.level_name && (
                <span className="inline-flex h-[17px] items-center rounded-full bg-primary/10 px-1.5 text-[10px] font-semibold text-primary">
                  {info.level_name}
                </span>
              )}
              {allDisabled && (
                <span className="inline-flex h-[17px] items-center rounded-full bg-destructive/10 px-1.5 text-[10px] font-semibold text-destructive">
                  已禁用
                </span>
              )}
            </div>
            <div className="mt-0.5 flex flex-wrap items-center gap-1.5 text-[11px] text-muted-foreground">
              <span className="truncate">
                {info?.user_name || (group.uid ? `UID ${group.uid}` : (isPersonalGuest ? "个人专属访客" : `访客 #${displayOrder}`))}
              </span>
              {expireStr && <span className="shrink-0">· {expireStr}</span>}
              {cleanupEnabled && (
                <span className="inline-flex h-4 items-center rounded-full bg-muted px-1.5 font-mono text-[9.5px] text-muted-foreground">
                  清理 {cleanupHigh}%→{cleanupLow}%
                </span>
              )}
            </div>
          </div>
        </div>

        <div className="flex shrink-0 items-center gap-1 sm:gap-0.5">
          {anyCookie && (
            <Button
              variant="ghost"
              size="icon-sm"
              className="h-7 w-7 sm:h-6 sm:w-6"
              disabled={loading}
              title="刷新容量信息"
              onClick={() => onRefreshInfo(activeSlots[0]?.index ?? group.primaryIndex)}
            >
              {loading ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="h-3.5 w-3.5" />}
            </Button>
          )}
          <Button
            variant="ghost"
            size="icon-sm"
            className="h-7 w-7 sm:h-6 sm:w-6"
            title="管理多端 Cookie 与清理策略"
            onClick={() => onOpenCredentials(group.primaryIndex, group.primaryIndex)}
          >
            <Settings className="h-3.5 w-3.5" />
          </Button>
          <Button
            variant="ghost"
            size="icon-sm"
            className="h-7 w-7 sm:h-6 sm:w-6 text-muted-foreground hover:bg-destructive/10 hover:text-destructive"
            title={totalSlots > 1 ? `删除此小号（含 ${totalSlots} 条 Cookie）` : "删除此小号"}
            onClick={() => onRemoveGroup(group.indices)}
          >
            <Trash2 className="h-3.5 w-3.5" />
          </Button>
        </div>
      </div>

      {/* Row 2: Capacity Bar or Single-Line Prompt */}
      {anyCookie ? (
        info ? (
          <div className="space-y-1">
            <div className="flex items-baseline justify-between gap-2 text-[11.5px] tabular-nums">
              <span>
                <span className="font-semibold text-foreground">{formatSize(info.used_size)}</span>
                <span className="ml-1 text-[11px] text-muted-foreground">/ {formatSize(info.total_size)}</span>
              </span>
              <span className={`text-[11px] font-semibold ${pctToneClass}`}>{pct.toFixed(1)}%</span>
            </div>
            <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
              <div className={`h-full rounded-full transition-all duration-300 ${barToneClass}`} style={{ width: `${pct}%` }} />
            </div>
          </div>
        ) : (
          <div className="flex items-center justify-between gap-2 rounded-lg border border-border/70 bg-muted/25 px-2.5 py-1.5 text-[11px] text-muted-foreground">
            <span>Cookie 已填，尚未拉取账号容量</span>
            <Button
              variant="outline"
              size="xs"
              disabled={loading}
              onClick={() => onRefreshInfo(activeSlots[0]?.index ?? group.primaryIndex)}
              className="h-6 bg-card px-2 text-[11px]"
            >
              {loading ? <Loader2 className="h-3 w-3 animate-spin" /> : <RefreshCw className="h-3 w-3" />}
              获取信息
            </Button>
          </div>
        )
      ) : (
        <div className="flex items-center justify-between gap-2 rounded-lg border border-border/70 bg-card/80 px-2.5 py-1.5 text-[11px] text-muted-foreground">
          <span>尚未配置 Cookie</span>
          <div className="flex items-center gap-1.5">
            {!isPersonalGuest && (
              <Button
                variant="outline"
                size="xs"
                onClick={() => onQrScanReplace(group.primaryIndex)}
                className="h-6 border-primary/30 bg-primary/10 px-2 text-[11px] text-primary hover:bg-primary/15"
              >
                <QrCode className="h-3 w-3" />
                扫码添加
              </Button>
            )}
            <Button
              variant="ghost"
              size="xs"
              onClick={() => onOpenCredentials(group.primaryIndex, group.primaryIndex)}
              className="h-6 px-1.5 text-[11px]"
            >
              手动粘贴
            </Button>
          </div>
        </div>
      )}

      {/* Row 3: Per-Account Multi-Cookie Pills */}
      {anyCookie && (
        <div className="space-y-1.5">
          {ssoentConflicts.length > 0 && (
            <div className="flex items-start gap-1.5 rounded-lg border border-warning/35 bg-warning/10 px-2 py-1 text-[10.5px] text-warning">
              <AlertTriangle className="mt-0.5 h-3 w-3 shrink-0" />
              <span>
                检测到同终端在线冲突（{ssoentConflicts.map(c => `${c.appLabel}/${c.ssoent}`).join("、")}），可能互相踢下线
              </span>
            </div>
          )}
          <div className="flex flex-wrap items-center gap-1.5">
          <span className="text-[10.5px] font-semibold text-muted-foreground tabular-nums">
            Cookie {activeSlots.length}/{totalSlots}
          </span>
          {group.slots.map((slot, si) => {
            const hasVal = Boolean(slot.entry.cookie?.trim())
            const appLabel = inferCookieAppLabel(slot.entry.name, slot.entry.cookie) || `端 #${si + 1}`
            const dotClass = !hasVal ? "bg-warning" : slot.entry.enabled ? "bg-success" : "bg-destructive"
            return (
              <button
                key={`guest-slot-${slot.index}`}
                type="button"
                title={`${slot.entry.name || `Cookie #${si + 1}`} · 点击管理或启停`}
                onClick={() => onOpenCredentials(group.primaryIndex, slot.index)}
                className={`inline-flex h-[21px] max-w-[130px] items-center gap-1.5 rounded-md border px-2 text-[10.5px] font-medium transition-colors ${
                  slot.entry.enabled
                    ? "border-border/70 bg-muted/45 text-foreground hover:border-primary/40 hover:bg-card hover:text-primary"
                    : "border-border/50 bg-transparent text-muted-foreground opacity-65 hover:opacity-100"
                }`}
              >
                <span className={`h-1.5 w-1.5 shrink-0 rounded-full ${dotClass}`} />
                <span className="truncate">{appLabel}</span>
              </button>
            )
          })}
          {!isPersonalGuest ? (
            <button
              type="button"
              title="为此小号追加另一个终端的 Cookie"
              onClick={() => onQrScanAppend(group)}
              className="inline-flex h-[21px] items-center gap-0.5 rounded-md border border-dashed border-border px-1.5 text-[10.5px] font-medium text-muted-foreground transition-colors hover:border-primary/40 hover:bg-primary/10 hover:text-primary"
            >
              <Plus className="h-3 w-3" />
              加端
            </button>
          ) : (
            <button
              type="button"
              title="在凭据抽屉中管理或追加 Cookie"
              onClick={() => onOpenCredentials(group.primaryIndex, group.primaryIndex)}
              className="inline-flex h-[21px] items-center gap-0.5 rounded-md border border-dashed border-border px-1.5 text-[10.5px] font-medium text-muted-foreground transition-colors hover:border-primary/40 hover:bg-primary/10 hover:text-primary"
            >
              <Plus className="h-3 w-3" />
              管理
            </button>
          )}
          </div>
        </div>
      )}

      {/* Row 4: Pool Toggle + Compact Emby Binding Chips */}
      <div className="mt-auto flex flex-wrap items-center justify-between gap-2 border-t border-border/70 pt-2">
        <label className="flex cursor-pointer items-center gap-1.5 select-none">
          <Switch
            checked={poolEnabled}
            onCheckedChange={v => onTogglePool(group.indices, v)}
            className="scale-90"
          />
          <span className="text-[11.5px] text-muted-foreground">公共号池</span>
        </label>

        <div ref={popoverRef} className="relative flex flex-wrap items-center justify-end gap-1">
          {boundUsers.map(user => {
            const isOwner = Boolean(cookieOwner && cookieOwner.id === user.id)
            const name = resolveEmbyUserName(embyUsers, user.id, user.name)
            return (
              <span
                key={user.id}
                title={isOwner ? "Cookie 归属用户" : "已授权 Emby 用户"}
                className={`inline-flex h-[21px] items-center gap-1 rounded-full px-2 text-[11px] font-semibold ${
                  isOwner
                    ? "bg-teal-500/12 text-teal-600 dark:text-teal-400"
                    : "bg-sky-500/12 text-sky-600 dark:text-sky-400"
                }`}
              >
                <span>{isOwner ? `★ ${name}` : name}</span>
                <button
                  type="button"
                  onClick={() => onRemoveBinding(group.indices, user.id)}
                  aria-label={`解除 ${name} 的绑定`}
                  className="opacity-70 transition-opacity hover:text-destructive hover:opacity-100"
                >
                  <X className="h-3 w-3" />
                </button>
              </span>
            )
          })}

          <button
            type="button"
            onClick={() => setBindMenuOpen(prev => !prev)}
            className="inline-flex h-[21px] items-center gap-0.5 rounded-full border border-dashed border-border px-2 text-[11px] text-muted-foreground transition-colors hover:border-primary/40 hover:bg-primary/10 hover:text-primary"
          >
            <Plus className="h-3 w-3" />
            绑定 Emby
          </button>

          {bindMenuOpen && (
            <div className="absolute left-0 sm:left-auto sm:right-0 bottom-full mb-1.5 z-30 w-44 max-w-[calc(100vw-3rem)] rounded-xl border border-border bg-card p-1.5 shadow-xl">
              {availableEmbyUsers.length > 0 ? (
                <div className="flex max-h-48 flex-col gap-0.5 overflow-y-auto">
                  {availableEmbyUsers.map(user => {
                    const name = resolveEmbyUserName(embyUsers, user.emby_user_id, user.display_name, user.emby_user_name)
                    return (
                      <button
                        key={user.emby_user_id}
                        type="button"
                        onClick={() => {
                          onAddBinding(group.indices, user.emby_user_id)
                          setBindMenuOpen(false)
                        }}
                        className="flex items-center justify-between rounded-lg px-2 py-1.5 text-left text-xs text-foreground transition-colors hover:bg-primary/10 hover:text-primary"
                      >
                        <span className="truncate">{name}</span>
                        <span className="shrink-0 text-[10px] text-muted-foreground">绑定</span>
                      </button>
                    )
                  })}
                </div>
              ) : (
                <div className="px-2 py-1.5 text-[11px] text-muted-foreground">
                  {embyUsers.length === 0 ? "未加载到 Emby 用户" : "所有 Emby 用户均已绑定"}
                </div>
              )}
            </div>
          )}
        </div>
      </div>
    </div>
  )
})

export default GuestAccountCard
