import { memo, useMemo, useState } from "react"
import {
  CalendarDays,
  Coins,
  Infinity as InfinityIcon,
  Lock,
  Search,
  Trash2,
  Unlock,
  Users,
} from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Input } from "@/components/ui/input"
import { Pagination } from "@/components/ui/pagination"
import { useIsDesktop } from "@/lib/useMediaQuery"
import { isEmbeddedInLux } from "@/lib/utils"
import { isCurrentEmbyUser, type AdminUser } from "../userListData"
import {
  avatarLabel,
  displayName,
  shortDateText,
  type UserStatusFilter,
} from "./userListViewUtils"

const USER_DEFAULT_PAGE_SIZE = 50
const USER_PAGE_SIZE_OPTIONS = [25, 50, 100]

function UserAvatar({ user }: { user: AdminUser }) {
  const [failedUrl, setFailedUrl] = useState<string | null>(null)
  const failed = Boolean(user.avatar_url && failedUrl === user.avatar_url)
  if (user.avatar_url && !failed) {
    return (
      <img
        src={user.avatar_url}
        alt=""
        className="h-7 w-7 shrink-0 rounded border border-border object-cover"
        loading="lazy"
        decoding="async"
        onError={() => setFailedUrl(user.avatar_url || null)}
      />
    )
  }
  return (
    <span
      aria-hidden="true"
      className="flex h-7 w-7 shrink-0 items-center justify-center rounded border border-border bg-muted font-mono text-[11px] font-semibold text-foreground"
    >
      {avatarLabel(user)}
    </span>
  )
}

type UserRowProps = {
  user: AdminUser
  statusBusy: boolean
  deleteBusy: boolean
  onOpenUserDetail: (user: AdminUser) => void
  onToggleDisabled: (user: AdminUser) => void
  onDeleteLocalUser: (user: AdminUser) => void
}

const UserMobileRow = memo(function UserMobileRow({
  user,
  statusBusy,
  deleteBusy,
  onOpenUserDetail,
  onToggleDisabled,
  onDeleteLocalUser,
}: UserRowProps) {
  return (
    <div
      className="space-y-2 px-3.5 py-3 text-xs active:bg-[var(--color-surface-hover)]"
      onClick={() => onOpenUserDetail(user)}
    >
      <div className="flex items-start justify-between gap-2">
        <div className="flex min-w-0 items-center gap-2.5">
          <UserAvatar user={user} />
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-1.5 font-medium text-foreground">
              <span className="max-w-full truncate text-[13.5px]">{displayName(user)}</span>
              {user.is_disabled ? (
                <Badge variant="destructive">已封号</Badge>
              ) : user.is_expired && !user.never_expires ? (
                <Badge variant="warning">已到期</Badge>
              ) : (
                <span className="inline-flex items-center gap-1 text-[11px] text-muted-foreground">
                  <span className="h-1.5 w-1.5 rounded-full bg-success" />
                  正常
                </span>
              )}
            </div>
            <div className="mt-0.5 truncate font-mono text-[10.5px] text-muted-foreground">
              {user.emby_user_id}
            </div>
          </div>
        </div>
        <div className="inline-flex shrink-0 items-center gap-1" onClick={e => e.stopPropagation()}>
          <Button
            size="icon-sm"
            variant={user.is_disabled ? "outline" : "destructive"}
            disabled={statusBusy || !isCurrentEmbyUser(user)}
            title={user.is_disabled ? "解封" : "封号"}
            onClick={() => onToggleDisabled(user)}
          >
            {user.is_disabled ? <Unlock className="h-3.5 w-3.5" /> : <Lock className="h-3.5 w-3.5" />}
          </Button>
          <Button
            size="icon-sm"
            variant="ghost"
            className="text-destructive hover:text-destructive"
            disabled={deleteBusy}
            title="删除 Lux 本地记录"
            onClick={() => onDeleteLocalUser(user)}
          >
            <Trash2 className="h-3.5 w-3.5" />
          </Button>
        </div>
      </div>
      {(Boolean(user.groups?.length) || !isCurrentEmbyUser(user)) && (
        <div className="flex flex-wrap items-center gap-1">
          {!isCurrentEmbyUser(user) && <Badge variant="outline">历史记录</Badge>}
          {user.groups?.map(g => (
            <Badge key={g} variant="default">{g}</Badge>
          ))}
        </div>
      )}
      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-0.5 text-[11px] text-muted-foreground tabular-nums">
        <span className="inline-flex items-center gap-1 font-medium text-foreground">
          <Coins className="h-3 w-3 text-warning" />
          {(user.granules ?? 0).toLocaleString("zh-CN")} 积分
          {(user.checkin_streak ?? 0) > 0 ? ` · 连签 ${user.checkin_streak} 天` : ""}
        </span>
        <span>到期：{user.never_expires ? "永不过期" : shortDateText(user.expires_at)}</span>
        <span>IP 阈值：{user.ip_threshold || `默认 ${user.effective_ip_threshold || 2}`}</span>
      </div>
    </div>
  )
})

const UserDesktopRow = memo(function UserDesktopRow({
  user,
  statusBusy,
  deleteBusy,
  onOpenUserDetail,
  onToggleDisabled,
  onDeleteLocalUser,
}: UserRowProps) {
  return (
    <tr
      className="cursor-pointer transition-colors hover:bg-[var(--color-surface-hover)]"
      onClick={() => onOpenUserDetail(user)}
    >
      <td className="px-4 py-2.5">
        <div className="flex items-center gap-2.5">
          <UserAvatar user={user} />
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-1.5 font-medium text-foreground">
              <span className="truncate">{displayName(user)}</span>
              {!isCurrentEmbyUser(user) && <Badge variant="outline">历史记录</Badge>}
              {user.groups?.map(g => (
                <Badge key={g} variant="default">{g}</Badge>
              ))}
            </div>
            <div className="max-w-[220px] truncate font-mono text-[10.5px] text-muted-foreground">{user.emby_user_id}</div>
          </div>
        </div>
      </td>
      <td className="whitespace-nowrap px-3 py-2.5 font-mono text-xs tabular-nums">
        <div className="inline-flex items-center gap-1 font-semibold text-foreground">
          <Coins className="h-3.5 w-3.5 text-warning" />
          <span>{(user.granules ?? 0).toLocaleString("zh-CN")}</span>
        </div>
        {(user.checkin_streak ?? 0) > 0 && (
          <div className="mt-0.5 text-[10.5px] text-muted-foreground">连签 {user.checkin_streak} 天</div>
        )}
      </td>
      <td className="whitespace-nowrap px-3 py-2.5 font-mono text-xs text-muted-foreground tabular-nums">
        {user.never_expires ? "永不过期" : shortDateText(user.expires_at)}
      </td>
      <td className="whitespace-nowrap px-3 py-2.5 font-mono text-xs text-muted-foreground tabular-nums">
        {user.ip_threshold || `默认 ${user.effective_ip_threshold || 2}`}
      </td>
      <td className="whitespace-nowrap px-3 py-2.5">
        {user.is_disabled ? (
          <Badge variant="destructive">已封号</Badge>
        ) : user.is_expired && !user.never_expires ? (
          <Badge variant="warning">已到期</Badge>
        ) : (
          <span className="inline-flex items-center gap-1.5 text-muted-foreground">
            <span className="h-1.5 w-1.5 rounded-full bg-success" />
            正常
          </span>
        )}
      </td>
      <td className="whitespace-nowrap px-4 py-2.5 text-right" onClick={e => e.stopPropagation()}>
        <div className="inline-flex items-center gap-1">
          <Button
            size="icon-sm"
            variant={user.is_disabled ? "outline" : "destructive"}
            disabled={statusBusy || !isCurrentEmbyUser(user)}
            title={user.is_disabled ? "解封" : "封号"}
            onClick={() => onToggleDisabled(user)}
          >
            {user.is_disabled ? <Unlock className="h-3.5 w-3.5" /> : <Lock className="h-3.5 w-3.5" />}
          </Button>
          <Button
            size="icon-sm"
            variant="ghost"
            className="text-destructive hover:text-destructive"
            disabled={deleteBusy}
            title="删除 Lux 本地记录"
            onClick={() => onDeleteLocalUser(user)}
          >
            <Trash2 className="h-3.5 w-3.5" />
          </Button>
        </div>
      </td>
    </tr>
  )
})

type UserTableSectionProps = {
  users: AdminUser[]
  totalCount: number
  stats: {
    total: number
    disabled: number
    expired: number
    never: number
  }
  loading: boolean
  busy: string
  statusFilter: UserStatusFilter
  searchQuery: string
  onStatusFilterChange: (next: UserStatusFilter) => void
  onSearchQueryChange: (next: string) => void
  onOpenUserDetail: (user: AdminUser) => void
  onToggleDisabled: (user: AdminUser) => void
  onDeleteLocalUser: (user: AdminUser) => void
}

export function UserTableSection({
  users,
  totalCount,
  stats,
  loading,
  busy,
  statusFilter,
  searchQuery,
  onStatusFilterChange,
  onSearchQueryChange,
  onOpenUserDetail,
  onToggleDisabled,
  onDeleteLocalUser,
}: UserTableSectionProps) {
  const isDesktop = useIsDesktop()
  const [pageState, setPageState] = useState<{ scope: string; page: number }>({
    scope: `${statusFilter}:${searchQuery}`,
    page: 1,
  })
  const [pageSize, setPageSize] = useState(USER_DEFAULT_PAGE_SIZE)

  const currentScope = `${statusFilter}:${searchQuery}`
  const totalPages = Math.max(1, Math.ceil(users.length / pageSize))
  const rawPage = pageState.scope === currentScope ? pageState.page : 1
  const currentPage = Math.min(rawPage, totalPages)

  const visibleUsers = useMemo(() => {
    if (users.length <= pageSize) return users
    const start = (currentPage - 1) * pageSize
    return users.slice(start, start + pageSize)
  }, [users, currentPage, pageSize])

  return (
    <div className="space-y-3.5">
      {/* 可点击状态筛选胶囊条 */}
      <div className="flex flex-wrap items-center gap-2">
        {(
          [
            { key: "all" as const, label: "全部", value: stats.total, icon: Users, tone: "text-foreground" },
            { key: "disabled" as const, label: "已封号", value: stats.disabled, icon: Lock, tone: stats.disabled ? "text-destructive" : "text-foreground" },
            { key: "expired" as const, label: "已到期", value: stats.expired, icon: CalendarDays, tone: stats.expired ? "text-warning" : "text-foreground" },
            { key: "never" as const, label: "永不过期", value: stats.never, icon: InfinityIcon, tone: "text-foreground" },
          ]
        ).map(item => {
          const Icon = item.icon
          const active = statusFilter === item.key
          return (
            <button
              key={item.key}
              type="button"
              onClick={() => onStatusFilterChange(item.key)}
              className={`inline-flex items-center gap-1.5 rounded-full border px-3 py-1.5 text-xs transition-colors ${
                active
                  ? "border-primary/40 bg-primary/10 text-foreground"
                  : "border-border/70 bg-card text-muted-foreground hover:border-border hover:text-foreground"
              }`}
            >
              <Icon className="h-3.5 w-3.5 opacity-75" />
              <span>{item.label}</span>
              <strong className={`font-semibold tabular-nums ${active ? "text-primary" : item.tone}`}>
                {item.value}
              </strong>
            </button>
          )
        })}
      </div>

      {/* Filter & Table / Mobile Cards */}
      <div className="overflow-hidden rounded-[18px] border border-border bg-card shadow-[var(--hg-shadow-card)]">
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border/70 px-3.5 sm:px-4 py-3">
          <div className="relative w-full sm:max-w-xs">
            <Search className="pointer-events-none absolute left-2.5 top-2.5 h-3.5 w-3.5 text-muted-foreground" />
            <Input
              value={searchQuery}
              onChange={e => onSearchQueryChange(e.target.value)}
              placeholder={isEmbeddedInLux() ? "搜索用户名或用户 ID..." : "搜索用户名或 Emby ID..."}
              className="pl-8"
            />
          </div>
          <span className="text-xs text-muted-foreground tabular-nums">
            显示 {users.length} / {totalCount} 位用户
          </span>
        </div>

        {loading ? (
          <div className="h-44 animate-pulse bg-muted/30" />
        ) : users.length === 0 ? (
          <EmptyState title={isEmbeddedInLux() ? "未找到匹配的 Lux 用户" : "未找到匹配的 Emby 用户"} className="border-0" />
        ) : (
          <>
            {isDesktop ? (
              <div className="overflow-x-auto">
                <table className="w-full text-left text-xs">
                  <thead>
                    <tr className="border-b border-border/70 bg-secondary/40 text-[11px] text-muted-foreground">
                      <th className="px-4 py-2 font-medium">用户</th>
                      <th className="whitespace-nowrap px-3 py-2 font-medium">积分</th>
                      <th className="whitespace-nowrap px-3 py-2 font-medium">到期时间</th>
                      <th className="whitespace-nowrap px-3 py-2 font-medium">IP 阈值</th>
                      <th className="whitespace-nowrap px-3 py-2 font-medium">状态</th>
                      <th className="whitespace-nowrap px-4 py-2 text-right font-medium">操作</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-border">
                    {visibleUsers.map(user => (
                      <UserDesktopRow
                        key={user.emby_user_id}
                        user={user}
                        statusBusy={busy === `status:${user.emby_user_id}`}
                        deleteBusy={busy === `delete:${user.emby_user_id}`}
                        onOpenUserDetail={onOpenUserDetail}
                        onToggleDisabled={onToggleDisabled}
                        onDeleteLocalUser={onDeleteLocalUser}
                      />
                    ))}
                  </tbody>
                </table>
              </div>
            ) : (
              <div className="divide-y divide-border">
                {visibleUsers.map(user => (
                  <UserMobileRow
                    key={user.emby_user_id}
                    user={user}
                    statusBusy={busy === `status:${user.emby_user_id}`}
                    deleteBusy={busy === `delete:${user.emby_user_id}`}
                    onOpenUserDetail={onOpenUserDetail}
                    onToggleDisabled={onToggleDisabled}
                    onDeleteLocalUser={onDeleteLocalUser}
                  />
                ))}
              </div>
            )}

            {users.length > USER_PAGE_SIZE_OPTIONS[0] && (
              <div className="border-t border-border/70 px-4 pb-3.5">
                <Pagination
                  page={currentPage}
                  totalPages={totalPages}
                  totalItems={users.length}
                  pageSize={pageSize}
                  pageSizeOptions={USER_PAGE_SIZE_OPTIONS}
                  onPageChange={nextPage => setPageState({ scope: currentScope, page: nextPage })}
                  onPageSizeChange={nextSize => {
                    setPageSize(nextSize)
                    setPageState({ scope: currentScope, page: 1 })
                  }}
                />
              </div>
            )}
          </>
        )}
      </div>
    </div>
  )
}
