/**
 * 访客转存小号「单行紧凑列表项」：
 * - 单条紧凑横排展示：账号与 VIP 可播状态 | 空间占比 | 归属池范围与用户/用户组绑定 | 快捷操作；
 * - 免费号 / VIP 已过期账号自动标红拦截出池，禁止切换至公共播放池（仍可保留启用用于每日签到）；
 * - 支持同 115 UID 多终端 Cookie 聚合，点击端数胶囊直达 CredentialsDialog。
 */
import { memo, useEffect, useRef, useState } from "react"
import {
  AlertTriangle,
  FolderOpen,
  Loader2,
  Plus,
  QrCode,
  RefreshCw,
  Settings,
  ShieldAlert,
  Trash2,
  User,
  Users,
  X,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { formatSize, type CookieEntry } from "@/lib/config"
import Account115Avatar from "@/features/account/Account115Avatar"
import type { AccountInfoData } from "@/features/account/types"
import type { EmbyUserAccount, EmbyUserGroup } from "./types"
import { shouldIgnoreCardClick } from "./cardClickUtils"
import {
  classify115VipStatus,
  getBoundEmbyGroups,
  getBoundEmbyUsers,
  getGuestPoolMode,
  getPublicPoolGroups,
  isEmbyUserBoundElsewhere,
  isSlotActive,
  resolveEmbyUserName,
  type GuestAccountGroup,
  type GuestPoolMode,
} from "./cookieUtils"

type GuestAccountRowProps = {
  group: GuestAccountGroup
  displayOrder: number
  guestCookies: CookieEntry[]
  embyUsers: EmbyUserAccount[]
  embyGroups: EmbyUserGroup[]
  info: AccountInfoData | null
  loading: boolean
  onRenameGroup: (indices: number[], name: string) => void
  onSetPoolMode: (indices: number[], mode: GuestPoolMode, info: AccountInfoData | null) => void
  onAddPublicPoolGroup: (indices: number[], groupID: string) => void
  onRemovePublicPoolGroup: (indices: number[], groupID: string) => void
  onAddUserBinding: (indices: number[], embyUserID: string) => void
  onRemoveUserBinding: (indices: number[], embyUserID: string) => void
  onAddGroupBinding: (indices: number[], groupID: string) => void
  onRemoveGroupBinding: (indices: number[], groupID: string) => void
  onRefreshInfo: (index: number) => void
  onQrScanReplace: (index: number) => void
  onOpenCredentials: (primaryIndex: number, expandedIndex?: number) => void
  onOpenFiles?: () => void
  onRemoveGroup: (indices: number[]) => void
}

const GuestAccountRow = memo(function GuestAccountRow({
  group,
  displayOrder,
  guestCookies,
  embyUsers,
  embyGroups,
  info,
  loading,
  onRenameGroup,
  onSetPoolMode,
  onAddPublicPoolGroup,
  onRemovePublicPoolGroup,
  onAddUserBinding,
  onRemoveUserBinding,
  onAddGroupBinding,
  onRemoveGroupBinding,
  onRefreshInfo,
  onQrScanReplace,
  onOpenCredentials,
  onOpenFiles,
  onRemoveGroup,
}: GuestAccountRowProps) {
  const [editingName, setEditingName] = useState(false)
  const [draftName, setDraftName] = useState("")
  const [bindPopoverOpen, setBindPopoverOpen] = useState(false)
  const [bindTab, setBindTab] = useState<"users" | "groups">("users")
  const [poolGroupPopoverOpen, setPoolGroupPopoverOpen] = useState(false)
  const [confirmDelete, setConfirmDelete] = useState(false)

  const bindPopoverRef = useRef<HTMLDivElement>(null)
  const poolGroupPopoverRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!bindPopoverOpen && !poolGroupPopoverOpen) return
    const handleClickOutside = (e: MouseEvent) => {
      if (bindPopoverOpen && bindPopoverRef.current && !bindPopoverRef.current.contains(e.target as Node)) {
        setBindPopoverOpen(false)
      }
      if (poolGroupPopoverOpen && poolGroupPopoverRef.current && !poolGroupPopoverRef.current.contains(e.target as Node)) {
        setPoolGroupPopoverOpen(false)
      }
    }
    document.addEventListener("mousedown", handleClickOutside)
    return () => document.removeEventListener("mousedown", handleClickOutside)
  }, [bindPopoverOpen, poolGroupPopoverOpen])

  const primary = group.slots[0]?.entry
  if (!primary) return null

  const displayName = primary.name?.trim() || info?.user_name || `访客小号 #${displayOrder}`
  const activeSlots = group.slots.filter(s => isSlotActive(s.entry))
  const activeCount = activeSlots.length
  const totalCount = group.slots.length
  const hasAnyCookie = group.slots.some(s => Boolean(s.entry.cookie?.trim()))
  const refreshTargetIdx = activeSlots[0]?.index ?? group.primaryIndex
  const uid = group.uid || (info?.user_id ? String(info.user_id) : "")

  const vip = classify115VipStatus(info)
  const poolMode = getGuestPoolMode(primary)
  const publicPoolGroups = getPublicPoolGroups(primary)
  const boundUsers = getBoundEmbyUsers(primary)
  const boundGroups = getBoundEmbyGroups(primary)

  const pct = info && info.total_size > 0 ? Math.min((info.used_size / info.total_size) * 100, 100) : 0
  const isSpaceHigh = info !== null && info.total_size > 0 && pct >= 85
  const isMissingPublicGroups = poolMode === "public_groups" && publicPoolGroups.length === 0
  const hasDisabledOrEmptySlot = group.slots.some(s => !s.entry.enabled || !s.entry.cookie?.trim())

  const accentBarClass = (!vip.playable || activeCount === 0)
    ? "bg-destructive"
    : (vip.kind === "vip_expiring" || isSpaceHigh || isMissingPublicGroups || hasDisabledOrEmptySlot)
      ? "bg-warning"
      : "bg-success/75"

  const vipBadgeClass = !vip.playable
    ? "bg-destructive/12 text-destructive border border-destructive/25"
    : vip.kind === "vip_expiring"
      ? "bg-warning/15 text-warning border border-warning/30"
      : vip.kind === "unknown"
        ? "bg-muted text-muted-foreground border border-border/70"
        : "bg-success/12 text-success border border-success/25"

  const barToneClass = pct >= 88 ? "bg-destructive" : pct >= 72 ? "bg-warning" : "bg-gradient-to-r from-primary to-teal-500"
  const pctToneClass = pct >= 88 ? "text-destructive" : pct >= 72 ? "text-warning" : "text-muted-foreground"

  const commitName = () => {
    const cleaned = draftName.trim()
    if (cleaned && cleaned !== primary.name) {
      onRenameGroup(group.indices, cleaned)
    }
    setEditingName(false)
  }

  const availablePoolGroups = embyGroups.filter(g => !publicPoolGroups.some(pg => pg.id === g.id))
  const availableBindUsers = embyUsers.filter(u => !boundUsers.some(bu => bu.id === u.emby_user_id))
  const availableBindGroups = embyGroups.filter(g => !boundGroups.some(bg => bg.id === g.id))

  return (
    <div
      onClick={e => {
        if (!hasAnyCookie || !onOpenFiles || editingName || confirmDelete) return
        if (shouldIgnoreCardClick(e.target, e.currentTarget)) return
        onOpenFiles()
      }}
      className={`group relative grid grid-cols-1 items-center gap-2.5 py-3 pl-4 pr-3 transition-colors last:rounded-b-2xl hover:bg-muted/25 @[560px]:grid-cols-[minmax(0,1.3fr)_minmax(108px,0.85fr)_minmax(0,1.55fr)_112px] @[560px]:gap-2 @[560px]:py-2.5 @[560px]:pl-3.5 @[560px]:pr-2.5 ${
        !vip.playable ? "bg-destructive/[0.025]" : ""
      } ${hasAnyCookie && onOpenFiles ? "cursor-pointer" : ""}`}
    >
      {/* Left Floating Rounded Status Accent Pill */}
      <span className={`absolute inset-y-2.5 left-1.5 w-[3px] rounded-full @[560px]:inset-y-2 @[560px]:left-1 ${accentBarClass}`} />

      {/* Col 1: Identity + VIP Gate Status + Cookie Count */}
      <div className="flex min-w-0 items-center gap-2.5">
        <Account115Avatar
          face={info?.face}
          uid={uid}
          className={`h-9 w-9 shrink-0 rounded-xl border border-border/60 object-cover @[560px]:h-8 @[560px]:w-8 @[560px]:rounded-lg ${!vip.playable ? "grayscale-[55%] opacity-75" : ""}`}
          fallback={
            <div
              className={`grid h-9 w-9 shrink-0 place-items-center rounded-xl text-xs font-bold @[560px]:h-8 @[560px]:w-8 @[560px]:rounded-lg ${
                !vip.playable
                  ? "bg-destructive/15 text-destructive"
                  : activeCount > 0
                    ? "bg-primary/14 text-primary"
                    : "bg-muted text-muted-foreground"
              }`}
            >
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
                className="h-5 w-28 rounded border border-primary bg-background px-1 text-[12.5px] font-semibold text-foreground outline-none"
              />
            ) : (
              <button
                type="button"
                title="点击修改小号备注名"
                onClick={() => {
                  setDraftName(primary.name || displayName)
                  setEditingName(true)
                }}
                className="-ml-1 max-w-full truncate rounded px-1 text-left text-[13.5px] font-semibold text-foreground transition-colors hover:bg-muted/70 @[560px]:max-w-[140px] @[560px]:text-[13px]"
              >
                {displayName}
              </button>
            )}

            <span
              className={`inline-flex h-[18px] shrink-0 items-center gap-1 rounded-full px-1.5 text-[10px] font-semibold ${vipBadgeClass}`}
              title={!vip.playable ? "115 免费号或过期会员无法播放，已自动拦截出转存播放池" : (vip.expireDateText ? `会员到期：${vip.expireDateText}` : undefined)}
            >
              {!vip.playable && <ShieldAlert className="h-2.5 w-2.5" />}
              {vip.label}
            </span>
          </div>

          <div className="mt-1 flex flex-wrap items-center gap-x-1.5 gap-y-1 text-[11px] text-muted-foreground tabular-nums @[560px]:mt-0.5">
            {uid && <span className="whitespace-nowrap font-mono text-[10.5px]">UID {uid}</span>}
            {vip.expireDateText && vip.playable && vip.kind !== "vip_forever" && (
              <span className={`whitespace-nowrap ${vip.kind === "vip_expiring" ? "font-medium text-warning" : ""}`}>
                · {vip.expireDateText}
              </span>
            )}
            <button
              type="button"
              onClick={() => onOpenCredentials(group.primaryIndex, group.primaryIndex)}
              className={`inline-flex items-center gap-1 whitespace-nowrap rounded-md bg-muted/75 px-1.5 py-0.5 text-[10.5px] font-medium transition-colors hover:bg-muted @[560px]:bg-transparent @[560px]:px-1 ${
                activeCount > 0 ? "text-foreground/85" : "text-destructive"
              }`}
              title="点击查看或管理多端 Cookie 与自动清理策略"
            >
              <span className={`h-1.5 w-1.5 rounded-full ${activeCount > 0 ? "bg-success" : "bg-destructive"}`} />
              {activeCount}/{totalCount} 端
            </button>
            {primary.guest_cleanup_enabled && (
              <span className="whitespace-nowrap rounded-md bg-muted px-1.5 py-0.5 text-[10px] text-muted-foreground @[560px]:py-0" title={`空间达 ${primary.guest_cleanup_high ?? 90}% 自动清理至 ${primary.guest_cleanup_low ?? 70}%`}>
                自清
              </span>
            )}
          </div>
        </div>
      </div>

      {/* Col 2: Compact Space Bar (on mobile, pending verify/scan action is rendered in the footer bar instead) */}
      <div className={`min-w-0 ${!info ? "hidden @[560px]:block" : ""}`}>
        {hasAnyCookie ? (
          info ? (
            <div className="space-y-1">
              <div className="flex items-baseline justify-between gap-2 text-[11px] tabular-nums">
                <span className="truncate">
                  <span className="font-semibold text-foreground">{formatSize(info.used_size)}</span>
                  <span className="ml-1 text-[10.5px] text-muted-foreground @[560px]:hidden">/ {formatSize(info.total_size)}</span>
                </span>
                <span className={`shrink-0 text-[10.5px] font-semibold ${pctToneClass}`}>{pct.toFixed(0)}%</span>
              </div>
              <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted @[560px]:h-1">
                <div className={`h-full rounded-full transition-all ${barToneClass}`} style={{ width: `${pct}%` }} />
              </div>
              <div className="hidden truncate text-[10px] text-muted-foreground tabular-nums @[560px]:block">
                共 {formatSize(info.total_size)}
              </div>
            </div>
          ) : (
            <Button
              variant="outline"
              size="xs"
              disabled={loading}
              onClick={() => onRefreshInfo(refreshTargetIdx)}
              className="h-6 bg-background/60 px-2 text-[11px]"
            >
              {loading ? <Loader2 className="h-3 w-3 animate-spin" /> : <RefreshCw className="h-3 w-3" />}
              校验 VIP
            </Button>
          )
        ) : (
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
      </div>

      {/* Col 3: Pool Scope & Emby User/Group Bindings */}
      <div className="flex min-w-0 flex-wrap items-center gap-1.5">
        {vip.playable ? (
          <Select
            value={poolMode}
            onValueChange={value => onSetPoolMode(group.indices, value as GuestPoolMode, info)}
          >
            <SelectTrigger
              aria-label={`${displayName} 归属池范围`}
              title="设置该小号是否加入公共转存池及可见范围"
              className={`h-7 w-auto min-w-[112px] max-w-full gap-1.5 rounded-lg px-2.5 py-0 text-[11.5px] font-medium @[560px]:h-6 @[560px]:min-w-[104px] @[560px]:rounded-md @[560px]:px-2 @[560px]:text-[11px] ${
                poolMode === "public_all"
                  ? "text-primary"
                  : poolMode === "public_groups"
                    ? "text-indigo-600 dark:text-indigo-400"
                    : "text-foreground"
              }`}
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent align="start">
              <SelectItem value="bound_only" className="text-[12px]">仅绑定专属</SelectItem>
              <SelectItem value="public_groups" className="text-[12px]">公共池 · 指定组</SelectItem>
              <SelectItem value="public_all" className="text-[12px]">公共池 · 全部用户</SelectItem>
            </SelectContent>
          </Select>
        ) : (
          <span
            className="inline-flex h-7 max-w-full items-center gap-1 rounded-lg border border-destructive/25 bg-destructive/8 px-2.5 text-[11px] font-medium text-destructive @[560px]:h-6 @[560px]:rounded-md @[560px]:px-2 @[560px]:text-[10.5px]"
            title="115 免费号或过期会员无法播放，已自动拦截出池；续费 115 VIP 并刷新后可加入公共池或启用专属转存"
          >
            <ShieldAlert className="h-3 w-3 shrink-0" />
            <span className="truncate">已拦截出池 · 仅签到</span>
          </span>
        )}

        {/* Public Pool Scoped Groups (P3a) */}
        {vip.playable && poolMode === "public_groups" && (
          <div className="flex flex-wrap items-center gap-1.5 @[560px]:gap-1">
            {publicPoolGroups.map(pg => (
              <span
                key={`pg-${pg.id}`}
                className="inline-flex h-7 items-center gap-1 rounded-lg border border-indigo-500/30 bg-indigo-500/10 px-2 text-[11px] font-medium text-indigo-600 dark:text-indigo-400 @[560px]:h-5 @[560px]:rounded-md @[560px]:px-1.5 @[560px]:text-[10.5px]"
                title="P3a 指定组公共池可见用户组"
              >
                <Users className="h-2.5 w-2.5 shrink-0" />
                <span className="max-w-[90px] truncate">{pg.name || pg.id}</span>
                <button
                  type="button"
                  onClick={() => onRemovePublicPoolGroup(group.indices, pg.id)}
                  className="rounded hover:bg-indigo-500/20"
                  aria-label={`移除公共池用户组 ${pg.name}`}
                >
                  <X className="h-2.5 w-2.5" />
                </button>
              </span>
            ))}

            <div ref={poolGroupPopoverRef} className="relative">
              <button
                type="button"
                onClick={() => setPoolGroupPopoverOpen(prev => !prev)}
                className={`inline-flex h-7 items-center gap-1 rounded-lg border border-dashed px-2 text-[11px] font-medium transition-colors @[560px]:h-5 @[560px]:gap-0.5 @[560px]:rounded-md @[560px]:px-1.5 @[560px]:text-[10.5px] ${
                  isMissingPublicGroups
                    ? "border-warning text-warning bg-warning/10 hover:bg-warning/15"
                    : "border-indigo-500/40 text-indigo-600 hover:bg-indigo-500/10 dark:text-indigo-400"
                }`}
              >
                {isMissingPublicGroups && <AlertTriangle className="h-2.5 w-2.5" />}
                <Plus className="h-2.5 w-2.5" />
                {isMissingPublicGroups ? "选可见组" : "公共组"}
              </button>

              {poolGroupPopoverOpen && (
                <div data-stop-card-click="true" className="absolute left-0 top-8 z-30 w-48 max-w-[calc(100vw-3rem)] rounded-xl border border-border bg-popover p-1.5 shadow-lg @[560px]:top-6">
                  <div className="px-2 py-1 text-[10.5px] font-semibold text-muted-foreground">
                    添加公共池可见用户组
                  </div>
                  {availablePoolGroups.length === 0 ? (
                    <div className="px-2 py-2 text-[11px] text-muted-foreground">
                      {embyGroups.length === 0 ? "暂无 Emby 用户组，请先在用户管理中创建" : "已添加全部用户组"}
                    </div>
                  ) : (
                    <div className="max-h-44 overflow-y-auto">
                      {availablePoolGroups.map(g => (
                        <button
                          key={g.id}
                          type="button"
                          onClick={() => {
                            onAddPublicPoolGroup(group.indices, g.id)
                            setPoolGroupPopoverOpen(false)
                          }}
                          className="flex w-full items-center justify-between gap-2 rounded-lg px-2 py-1.5 text-left text-[11.5px] text-foreground hover:bg-muted"
                        >
                          <span className="truncate">{g.name}</span>
                          <span className="shrink-0 text-[10px] text-muted-foreground tabular-nums">
                            {g.members?.length ?? 0}人
                          </span>
                        </button>
                      ))}
                    </div>
                  )}
                </div>
              )}
            </div>
          </div>
        )}

        {/* Bound Emby Users (P1) */}
        {boundUsers.map(u => {
          const label = resolveEmbyUserName(embyUsers, u.id, u.name)
          return (
            <span
              key={`bu-${u.id}`}
              className={`inline-flex h-7 items-center gap-1 rounded-lg border border-primary/25 bg-primary/8 px-2 text-[11px] font-medium text-primary @[560px]:h-5 @[560px]:rounded-md @[560px]:px-1.5 @[560px]:text-[10.5px] ${!vip.playable ? "opacity-65" : ""}`}
              title={!vip.playable ? "已预绑定（P1 个人专属），续费 115 VIP 后恢复生效" : "P1 个人专属绑定用户（优先使用此小号）"}
            >
              <User className="h-2.5 w-2.5 shrink-0" />
              <span className="max-w-[85px] truncate">{label}</span>
              <button
                type="button"
                onClick={() => onRemoveUserBinding(group.indices, u.id)}
                className="rounded hover:bg-primary/15"
                aria-label={`解绑 Emby 用户 ${label}`}
              >
                <X className="h-2.5 w-2.5" />
              </button>
            </span>
          )
        })}

        {/* Bound Emby Groups (P2) */}
        {boundGroups.map(bg => (
          <span
            key={`bg-${bg.id}`}
            className={`inline-flex h-7 items-center gap-1 rounded-lg border border-emerald-500/30 bg-emerald-500/10 px-2 text-[11px] font-medium text-emerald-700 dark:text-emerald-400 @[560px]:h-5 @[560px]:rounded-md @[560px]:px-1.5 @[560px]:text-[10.5px] ${!vip.playable ? "opacity-65" : ""}`}
            title={!vip.playable ? "已预绑定（P2 用户组专属），续费 115 VIP 后恢复生效" : "P2 用户组专属绑定（组内成员优先使用此小号）"}
          >
            <Users className="h-2.5 w-2.5 shrink-0" />
            <span className="max-w-[90px] truncate">{bg.name || bg.id}</span>
            <button
              type="button"
              onClick={() => onRemoveGroupBinding(group.indices, bg.id)}
              className="rounded hover:bg-emerald-500/20"
              aria-label={`解绑用户组 ${bg.name}`}
            >
              <X className="h-2.5 w-2.5" />
            </button>
          </span>
        ))}

        {/* Compact + 绑定 Popover (Users / Groups) */}
        <div ref={bindPopoverRef} className="relative">
          <button
            type="button"
            onClick={() => setBindPopoverOpen(prev => !prev)}
            className="inline-flex h-7 items-center gap-1 rounded-lg border border-dashed border-border px-2.5 text-[11.5px] font-medium text-muted-foreground transition-colors hover:border-primary/40 hover:bg-muted/60 hover:text-foreground @[560px]:h-5 @[560px]:gap-0.5 @[560px]:rounded-md @[560px]:px-1.5 @[560px]:text-[10.5px]"
            title="为该小号绑定 P1 专属 Emby 用户或 P2 专属 Emby 用户组"
          >
            <Plus className="h-3 w-3 @[560px]:h-2.5 @[560px]:w-2.5" />
            绑定
          </button>

          {bindPopoverOpen && (
            <div data-stop-card-click="true" className="absolute left-0 top-8 z-30 w-56 max-w-[calc(100vw-3rem)] rounded-xl border border-border bg-popover p-1.5 shadow-lg @[560px]:top-6">
              <div className="mb-1.5 grid grid-cols-2 gap-1 rounded-lg bg-muted/60 p-0.5 text-[11px] font-medium">
                <button
                  type="button"
                  onClick={() => setBindTab("users")}
                  className={`rounded-md py-1 transition-colors ${
                    bindTab === "users" ? "bg-card text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground"
                  }`}
                >
                  Emby 用户 (P1)
                </button>
                <button
                  type="button"
                  onClick={() => setBindTab("groups")}
                  className={`rounded-md py-1 transition-colors ${
                    bindTab === "groups" ? "bg-card text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground"
                  }`}
                >
                  用户组 (P2)
                </button>
              </div>

              {bindTab === "users" ? (
                availableBindUsers.length === 0 ? (
                  <div className="px-2 py-2 text-[11px] text-muted-foreground">
                    {embyUsers.length === 0 ? "暂无同步的 Emby 用户" : "全部用户已绑定"}
                  </div>
                ) : (
                  <div className="max-h-48 overflow-y-auto">
                    {availableBindUsers.map(u => {
                      const name = resolveEmbyUserName(embyUsers, u.emby_user_id, u.display_name, u.emby_user_name)
                      const boundElsewhere = isEmbyUserBoundElsewhere(guestCookies, u.emby_user_id, group.indices)
                      return (
                        <button
                          key={u.emby_user_id}
                          type="button"
                          onClick={() => {
                            onAddUserBinding(group.indices, u.emby_user_id)
                            setBindPopoverOpen(false)
                          }}
                          className="flex w-full items-center justify-between gap-2 rounded-lg px-2 py-1.5 text-left text-[11.5px] text-foreground hover:bg-muted"
                        >
                          <span className="truncate">{name}</span>
                          {boundElsewhere && (
                            <span className="shrink-0 rounded bg-warning/15 px-1 text-[9.5px] text-warning">将改绑</span>
                          )}
                        </button>
                      )
                    })}
                  </div>
                )
              ) : (
                availableBindGroups.length === 0 ? (
                  <div className="px-2 py-2 text-[11px] text-muted-foreground">
                    {embyGroups.length === 0 ? "暂无 Emby 用户组，请先在用户管理中创建" : "全部用户组已绑定"}
                  </div>
                ) : (
                  <div className="max-h-48 overflow-y-auto">
                    {availableBindGroups.map(g => (
                      <button
                        key={g.id}
                        type="button"
                        onClick={() => {
                          onAddGroupBinding(group.indices, g.id)
                          setBindPopoverOpen(false)
                        }}
                        className="flex w-full items-center justify-between gap-2 rounded-lg px-2 py-1.5 text-left text-[11.5px] text-foreground hover:bg-muted"
                      >
                        <span className="truncate">{g.name}</span>
                        <span className="shrink-0 text-[10px] text-muted-foreground tabular-nums">
                          {g.members?.length ?? 0}人
                        </span>
                      </button>
                    ))}
                  </div>
                )
              )}
            </div>
          )}
        </div>
      </div>

      {/* Col 4: Compact Actions (mobile footer pairs pending verify/scan CTA on left with icon actions on right) */}
      <div className="flex w-full shrink-0 items-center justify-between gap-2 border-t border-border/50 pt-2 @[560px]:w-[112px] @[560px]:justify-end @[560px]:gap-0.5 @[560px]:border-t-0 @[560px]:pt-0">
        <div className="flex items-center @[560px]:hidden">
          {!info && (
            hasAnyCookie ? (
              <Button
                variant="outline"
                size="xs"
                disabled={loading}
                onClick={() => onRefreshInfo(refreshTargetIdx)}
                className="h-7.5 bg-background/60 px-2.5 text-[11.5px]"
              >
                {loading ? <Loader2 className="h-3 w-3 animate-spin" /> : <RefreshCw className="h-3 w-3" />}
                校验 VIP
              </Button>
            ) : (
              <Button
                variant="outline"
                size="xs"
                onClick={() => onQrScanReplace(group.primaryIndex)}
                className="h-7.5 border-primary/30 bg-primary/10 px-2.5 text-[11.5px] text-primary hover:bg-primary/15"
              >
                <QrCode className="h-3 w-3" />
                扫码添加
              </Button>
            )
          )}
        </div>

        <div className="flex items-center justify-end gap-1 @[560px]:gap-0.5">
          {confirmDelete ? (
            <div className="flex items-center gap-1.5 rounded-md border border-destructive/30 bg-destructive/10 px-2 py-1 @[560px]:px-1.5 @[560px]:py-0.5">
              <button
                type="button"
                onClick={() => onRemoveGroup(group.indices)}
                className="text-[11px] font-semibold text-destructive hover:underline @[560px]:text-[10.5px]"
              >
                删除
              </button>
              <button
                type="button"
                onClick={() => setConfirmDelete(false)}
                className="text-[11px] text-muted-foreground hover:text-foreground @[560px]:text-[10.5px]"
              >
                取消
              </button>
            </div>
          ) : (
            <>
              {hasAnyCookie && onOpenFiles && (
                <Button
                  variant="ghost"
                  size="icon-sm"
                  onClick={onOpenFiles}
                  title="浏览该账号文件夹"
                  aria-label={`浏览 ${displayName} 文件夹`}
                  className="h-8 w-8 text-muted-foreground hover:text-primary @[560px]:h-7 @[560px]:w-7"
                >
                  <FolderOpen className="h-3.5 w-3.5" />
                </Button>
              )}
              {hasAnyCookie && (
                <Button
                  variant="ghost"
                  size="icon-sm"
                  disabled={loading}
                  onClick={() => onRefreshInfo(refreshTargetIdx)}
                  title="刷新 VIP 状态与容量"
                  aria-label={`刷新 ${displayName} VIP 状态与容量`}
                  className="h-8 w-8 text-muted-foreground hover:text-foreground @[560px]:h-7 @[560px]:w-7"
                >
                  {loading ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="h-3.5 w-3.5" />}
                </Button>
              )}
              <Button
                variant="ghost"
                size="icon-sm"
                onClick={() => onOpenCredentials(group.primaryIndex, group.primaryIndex)}
                title="管理多端 Cookie 与自动清理"
                aria-label={`管理 ${displayName} 凭据与自动清理`}
                className="h-8 w-8 text-muted-foreground hover:text-foreground @[560px]:h-7 @[560px]:w-7"
              >
                <Settings className="h-3.5 w-3.5" />
              </Button>
              <Button
                variant="ghost"
                size="icon-sm"
                onClick={() => setConfirmDelete(true)}
                title={totalCount > 1 ? `删除该账号及全部 ${totalCount} 条 Cookie` : "删除此访客小号"}
                aria-label={`删除 ${displayName}`}
                className="h-8 w-8 text-muted-foreground hover:text-destructive @[560px]:h-7 @[560px]:w-7"
              >
                <Trash2 className="h-3.5 w-3.5" />
              </Button>
            </>
          )}
        </div>
      </div>
    </div>
  )
})

export default GuestAccountRow
