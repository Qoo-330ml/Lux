import { useMemo, useRef, useState } from "react"
import { CalendarPlus, Coins, Loader2, Send } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import SlidePanel from "@/components/SlidePanel"
import { sendAdminPointsAirdrop, type WalletTransaction } from "@/lib/economy"
import { apiQuery, queryKeys, useApiMutation, useApiQuery } from "@/lib/query"
import { isEmbeddedInLux } from "@/lib/utils"
import { formatGranulesDelta, getWalletTxTypeLabel } from "@/pages/economyData"
import {
  buildAdminPointsTransactionsURL,
  buildPlaybackClientInfo,
  buildUserPlaybackURL,
  isCurrentEmbyUser,
  type AdminUser,
} from "../userListData"
import {
  dateText,
  dateValue,
  displayName,
  durationText,
  type UserDetailTab,
  type UserGroup,
  type UserPlayback,
} from "./userListViewUtils"

const USER_DATA_KEYS = [queryKeys.users.emby()] as const
const USER_GROUP_KEYS = [queryKeys.users.root] as const

type UserDetailPanelProps = {
  user: AdminUser | null
  groups: UserGroup[]
  busy: string
  onClose: () => void
  onUpdateUser: (updater: (cur: AdminUser | null) => AdminUser | null) => void
  onToggleDisabled: (user: AdminUser) => void
  onMutate: (key: string, action: () => Promise<void>, success: string) => Promise<void>
}

export function UserDetailPanel({
  user,
  groups,
  busy,
  onClose,
  onUpdateUser,
  onToggleDisabled,
  onMutate,
}: UserDetailPanelProps) {
  const [detailTab, setDetailTab] = useState<UserDetailTab>("overview")
  const [detailExpiry, setDetailExpiry] = useState(() => dateValue(user?.expires_at))
  const [detailNeverExpires, setDetailNeverExpires] = useState(() => Boolean(user?.never_expires))
  const [detailIP, setDetailIP] = useState(() => (user?.ip_threshold ? String(user.ip_threshold) : ""))
  const [detailGroups, setDetailGroups] = useState<Record<string, boolean>>(() =>
    user ? Object.fromEntries(groups.map(g => [g.id, Boolean(g.members?.includes(user.emby_user_id))])) : {}
  )
  const [airdropAmount, setAirdropAmount] = useState("50")
  const [airdropNote, setAirdropNote] = useState("管理员手工发放积分")
  const detailExpiryInput = useRef<HTMLInputElement>(null)

  const pointsTxQueryKey = useMemo(
    () => ["hexgate", "points", "tx", user?.emby_user_id || "none"] as const,
    [user?.emby_user_id]
  )

  const pointsTxQuery = useApiQuery<{ data?: WalletTransaction[]; total?: number }>(
    user ? buildAdminPointsTransactionsURL(user.emby_user_id, 1, 20) : "",
    {
      key: pointsTxQueryKey,
      enabled: Boolean(user) && detailTab === "points",
      staleTime: 0,
      refetchOnMount: "always",
    }
  )
  const pointsTransactions = useMemo(() => pointsTxQuery.data?.data || [], [pointsTxQuery.data])
  const pointsTxTotal = pointsTxQuery.data?.total ?? pointsTransactions.length
  const pointsTxLoading = Boolean(user) && detailTab === "points" && pointsTxQuery.isPending
  const pointsTxError = Boolean(user) && detailTab === "points" && pointsTxQuery.isError

  const airdropMutation = useApiMutation(
    (payload: { emby_user_id: string; emby_user_name: string; amount: number; note: string }) =>
      sendAdminPointsAirdrop({
        scope: "single",
        emby_user_id: payload.emby_user_id,
        emby_user_name: payload.emby_user_name,
        amount: payload.amount,
        note: payload.note,
      }),
    { invalidate: [queryKeys.users.emby(), pointsTxQueryKey] }
  )

  const playbackQuery = useApiQuery<{ data?: UserPlayback[] }>(
    user ? buildUserPlaybackURL(user.emby_user_id) : "",
    {
      key: queryKeys.playback.byUser(user?.emby_user_id || "none"),
      enabled: Boolean(user),
      staleTime: 0,
      refetchOnMount: "always",
    }
  )
  const playback = useMemo(() => playbackQuery.data?.data || [], [playbackQuery.data])
  const playbackLoading = Boolean(user) && playbackQuery.isPending
  const playbackError = Boolean(user) && playbackQuery.isError

  const userDataMutation = useApiMutation(
    (variables: { url: string; method: string; body?: string }) =>
      apiQuery(variables.url, { method: variables.method, body: variables.body }),
    { invalidate: USER_DATA_KEYS }
  )

  const saveDetailGroupsMutation = useApiMutation(
    async (variables: { userId: string; add: string[]; remove: string[] }) => {
      await Promise.all([
        ...variables.add.map(groupId =>
          apiQuery(`/api/users/emby/groups/${encodeURIComponent(groupId)}/members`, {
            method: "POST",
            body: JSON.stringify({ user_id: variables.userId }),
          })
        ),
        ...variables.remove.map(groupId =>
          apiQuery(`/api/users/emby/groups/${encodeURIComponent(groupId)}/members/${encodeURIComponent(variables.userId)}`, {
            method: "DELETE",
          })
        ),
      ])
    },
    { invalidate: USER_GROUP_KEYS }
  )

  const saveDetailExpiry = (clear = false) =>
    user &&
    onMutate(
      `detail-expiry:${user.emby_user_id}`,
      async () => {
        const payload = clear
          ? { expires_at: "", never_expires: false }
          : { expires_at: detailNeverExpires ? "" : detailExpiry, never_expires: detailNeverExpires }
        if (!clear && !detailNeverExpires && !detailExpiry) throw new Error("请选择到期日期")
        await userDataMutation.mutateAsync({
          url: `/api/users/emby/${encodeURIComponent(user.emby_user_id)}/expiry`,
          method: "PUT",
          body: JSON.stringify(payload),
        })
        const computedExpired =
          !payload.never_expires && Boolean(payload.expires_at) && new Date(payload.expires_at).getTime() < Date.now()
        onUpdateUser(cur =>
          cur ? { ...cur, expires_at: payload.expires_at || undefined, never_expires: payload.never_expires, is_expired: computedExpired } : cur
        )
        if (clear) {
          setDetailExpiry("")
          setDetailNeverExpires(false)
        }
      },
      clear ? "到期设置已清除" : "到期设置已更新"
    )

  const saveDetailIP = () =>
    user &&
    onMutate(
      `detail-ip:${user.emby_user_id}`,
      async () => {
        const threshold = detailIP.trim() === "" ? 0 : Number(detailIP)
        if (!Number.isInteger(threshold) || threshold < 0 || threshold === 1) throw new Error("IP 阈值至少为 2；留空表示默认")
        await userDataMutation.mutateAsync({
          url: `/api/users/emby/${encodeURIComponent(user.emby_user_id)}/ip-threshold`,
          method: "PUT",
          body: JSON.stringify({ ip_threshold: threshold }),
        })
        onUpdateUser(cur => (cur ? { ...cur, ip_threshold: threshold } : cur))
      },
      "IP 阈值已更新"
    )

  const saveDetailGroups = () =>
    user &&
    onMutate(
      `detail-groups:${user.emby_user_id}`,
      async () => {
        const currentIDs = new Set(groups.filter(g => g.members?.includes(user.emby_user_id)).map(g => g.id))
        const selectedIDs = new Set(groups.filter(g => detailGroups[g.id]).map(g => g.id))
        await saveDetailGroupsMutation.mutateAsync({
          userId: user.emby_user_id,
          add: groups.filter(g => selectedIDs.has(g.id) && !currentIDs.has(g.id)).map(g => g.id),
          remove: groups.filter(g => !selectedIDs.has(g.id) && currentIDs.has(g.id)).map(g => g.id),
        })
        onUpdateUser(cur => (cur ? { ...cur, groups: groups.filter(g => selectedIDs.has(g.id)).map(g => g.name) } : cur))
      },
      "用户组已更新"
    )

  const submitQuickAirdrop = () =>
    user &&
    onMutate(
      `detail-airdrop:${user.emby_user_id}`,
      async () => {
        const amount = Math.floor(Number(airdropAmount))
        if (!Number.isFinite(amount) || amount <= 0) {
          throw new Error("请输入大于 0 的发放积分数")
        }
        await airdropMutation.mutateAsync({
          emby_user_id: user.emby_user_id,
          emby_user_name: user.emby_user_name,
          amount,
          note: airdropNote.trim() || "管理员手工发放积分",
        })
        onUpdateUser(cur => (cur ? { ...cur, granules: (cur.granules ?? 0) + amount } : cur))
      },
      "积分已发放"
    )

  return (
    <SlidePanel
      open={Boolean(user)}
      onClose={onClose}
      title={user ? displayName(user) : "用户详情"}
      description={user?.emby_user_id}
      width="480px"
    >
      {user && (
        <div className="space-y-5">
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border pb-3">
            <div className="flex flex-wrap items-center gap-2">
              <Button size="xs" variant={detailTab === "overview" ? "default" : "ghost"} onClick={() => setDetailTab("overview")}>
                概览与设置
              </Button>
              <Button size="xs" variant={detailTab === "points" ? "default" : "ghost"} onClick={() => setDetailTab("points")}>
                积分与流水
              </Button>
              <Button size="xs" variant={detailTab === "playback" ? "default" : "ghost"} onClick={() => setDetailTab("playback")}>
                播放记录
              </Button>
            </div>
            <Badge variant={user.is_disabled ? "destructive" : user.is_expired && !user.never_expires ? "warning" : "success"}>
              {user.is_disabled ? "已封号" : user.is_expired && !user.never_expires ? "已到期" : "正常"}
            </Badge>
          </div>

          {detailTab === "overview" ? (
            <div className="space-y-5">
              <div className="divide-y divide-border/70 rounded-xl border border-border bg-card">
                <div className="flex items-center justify-between gap-2 px-3.5 py-2.5 text-xs">
                  <span className="text-muted-foreground">{isEmbeddedInLux() ? "账号启用状态" : "Emby 启用状态"}</span>
                  <div className="flex flex-wrap items-center gap-2">
                    <Switch
                      checked={!user.is_disabled}
                      disabled={busy === `status:${user.emby_user_id}` || !isCurrentEmbyUser(user)}
                      onCheckedChange={() => onToggleDisabled(user)}
                    />
                    <span className="text-foreground">{user.is_disabled ? "已封禁" : "正常"}</span>
                  </div>
                </div>
                <div className="flex items-center justify-between gap-2 px-3.5 py-2.5 text-xs">
                  <span className="text-muted-foreground">当前积分</span>
                  <span className="inline-flex items-center gap-1 text-right font-mono font-semibold text-foreground">
                    <Coins className="h-3.5 w-3.5 text-warning" />
                    {(user.granules ?? 0).toLocaleString("zh-CN")} 积分
                  </span>
                </div>
                <div className="flex items-center justify-between gap-2 px-3.5 py-2.5 text-xs">
                  <span className="text-muted-foreground">连续签到</span>
                  <span className="text-right font-mono text-foreground">
                    {(user.checkin_streak ?? 0) > 0 ? `${user.checkin_streak} 天` : "未签到"}
                  </span>
                </div>
                <div className="flex items-center justify-between gap-2 px-3.5 py-2.5 text-xs">
                  <span className="text-muted-foreground">到期时间</span>
                  <span className="text-right font-mono text-foreground">{user.never_expires ? "永不过期" : dateText(user.expires_at)}</span>
                </div>
                <div className="flex items-center justify-between gap-2 px-3.5 py-2.5 text-xs">
                  <span className="text-muted-foreground">IP 阈值</span>
                  <span className="text-right font-mono text-foreground">{user.ip_threshold || `默认 ${user.effective_ip_threshold || 2}`}</span>
                </div>
              </div>

              {/* Expiry Editor */}
              <div className="space-y-2.5 rounded-xl border border-border bg-secondary/25 p-4">
                <Label className="text-xs font-semibold">修改到期时间</Label>
                <div className="flex flex-wrap items-center gap-2">
                  <Input
                    ref={detailExpiryInput}
                    type="date"
                    className="w-full sm:w-40"
                    value={detailExpiry}
                    disabled={detailNeverExpires}
                    onChange={e => setDetailExpiry(e.target.value)}
                  />
                  <Button
                    size="xs"
                    variant="outline"
                    className="hidden sm:inline-flex"
                    disabled={detailNeverExpires}
                    onClick={() => {
                      try {
                        detailExpiryInput.current?.showPicker?.()
                      } catch {
                        detailExpiryInput.current?.focus()
                      }
                    }}
                  >
                    <CalendarPlus className="h-3.5 w-3.5" />
                    选日期
                  </Button>
                  <label className="flex items-center gap-1.5 text-xs text-muted-foreground">
                    <Switch checked={detailNeverExpires} onCheckedChange={setDetailNeverExpires} />
                    永不过期
                  </label>
                </div>
                <div className="flex gap-2">
                  <Button size="xs" disabled={busy === `detail-expiry:${user.emby_user_id}`} onClick={() => saveDetailExpiry()}>保存到期</Button>
                  <Button size="xs" variant="outline" disabled={busy === `detail-expiry:${user.emby_user_id}`} onClick={() => saveDetailExpiry(true)}>清除</Button>
                </div>
              </div>

              {/* IP Threshold Editor */}
              <div className="space-y-2 rounded-xl border border-border bg-secondary/25 p-4">
                <Label htmlFor="detail-ip" className="text-xs font-semibold">并发 IP 阈值</Label>
                <div className="flex flex-wrap items-center gap-2">
                  <Input
                    id="detail-ip"
                    type="number"
                    min={2}
                    value={detailIP}
                    onChange={e => setDetailIP(e.target.value)}
                    placeholder={`默认 ${user.effective_ip_threshold || 2}`}
                  />
                  <Button size="sm" variant="outline" className="shrink-0" disabled={busy === `detail-ip:${user.emby_user_id}`} onClick={saveDetailIP}>
                    保存
                  </Button>
                </div>
              </div>

              {/* Groups Editor */}
              <div className="space-y-2 rounded-xl border border-border bg-secondary/25 p-4">
                <Label className="text-xs font-semibold">所属用户组</Label>
                <div className="flex flex-wrap gap-3">
                  {groups.map(g => (
                    <label key={g.id} className="flex items-center gap-1.5 text-xs text-foreground">
                      <input
                        type="checkbox"
                        checked={Boolean(detailGroups[g.id])}
                        onChange={e => setDetailGroups(cur => ({ ...cur, [g.id]: e.target.checked }))}
                      />
                      {g.name}
                    </label>
                  ))}
                  {!groups.length && <span className="text-xs text-muted-foreground">暂无用户组</span>}
                </div>
                {groups.length > 0 && (
                  <Button size="xs" variant="outline" disabled={busy === `detail-groups:${user.emby_user_id}`} onClick={saveDetailGroups}>
                    保存分组
                  </Button>
                )}
              </div>
            </div>
          ) : detailTab === "points" ? (
            <div className="space-y-4">
              <div className="grid grid-cols-2 gap-2.5">
                <div className="rounded-xl border border-border bg-card p-3.5">
                  <div className="text-[11px] text-muted-foreground">当前积分余额</div>
                  <div className="mt-1 flex items-center gap-1.5 font-mono text-lg font-bold text-foreground tabular-nums">
                    <Coins className="h-4 w-4 text-warning" />
                    {(user.granules ?? 0).toLocaleString("zh-CN")}
                  </div>
                </div>
                <div className="rounded-xl border border-border bg-card p-3.5">
                  <div className="text-[11px] text-muted-foreground">连续签到</div>
                  <div className="mt-1 font-mono text-lg font-bold text-foreground tabular-nums">
                    {(user.checkin_streak ?? 0) > 0 ? `${user.checkin_streak} 天` : "未签到"}
                  </div>
                  {user.last_checkin_date && (
                    <div className="mt-0.5 font-mono text-[10.5px] text-muted-foreground">最近：{user.last_checkin_date}</div>
                  )}
                </div>
              </div>

              <div className="space-y-2.5 rounded-xl border border-border bg-secondary/25 p-4">
                <Label className="text-xs font-semibold">快速发放积分</Label>
                <div className="grid gap-2 sm:grid-cols-[110px_1fr]">
                  <Input
                    type="number"
                    min={1}
                    value={airdropAmount}
                    onChange={e => setAirdropAmount(e.target.value)}
                    placeholder="积分数"
                    aria-label="发放积分数"
                  />
                  <Input
                    value={airdropNote}
                    onChange={e => setAirdropNote(e.target.value)}
                    placeholder="流水备注（选填）"
                    aria-label="发放备注"
                  />
                </div>
                <Button
                  size="xs"
                  disabled={busy === `detail-airdrop:${user.emby_user_id}`}
                  onClick={() => void submitQuickAirdrop()}
                >
                  {busy === `detail-airdrop:${user.emby_user_id}` ? (
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  ) : (
                    <Send className="h-3.5 w-3.5" />
                  )}
                  发放积分
                </Button>
              </div>

              <div className="space-y-2">
                <div className="flex items-center justify-between text-xs">
                  <span className="font-semibold text-foreground">最近积分流水</span>
                  <span className="text-[11px] text-muted-foreground tabular-nums">共 {pointsTxTotal} 条</span>
                </div>
                {pointsTxLoading ? (
                  <div className="flex items-center justify-center py-8 text-xs text-muted-foreground">
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                    加载积分流水...
                  </div>
                ) : pointsTxError ? (
                  <div className="py-6 text-center text-xs text-destructive">积分流水加载失败</div>
                ) : pointsTransactions.length ? (
                  <div className="divide-y divide-border/70 rounded-xl border border-border bg-card">
                    {pointsTransactions.map(tx => (
                      <div key={tx.id} className="space-y-1 p-3 text-xs">
                        <div className="flex items-center justify-between gap-2">
                          <span className="font-medium text-foreground">{getWalletTxTypeLabel(tx.type)}</span>
                          <span
                            className={`font-mono font-semibold tabular-nums ${
                              tx.amount_granules >= 0 ? "text-success" : "text-destructive"
                            }`}
                          >
                            {formatGranulesDelta(tx.amount_granules)}
                          </span>
                        </div>
                        {tx.note && <div className="break-words text-[11px] text-muted-foreground">{tx.note}</div>}
                        <div className="flex items-center justify-between gap-2 font-mono text-[10.5px] text-muted-foreground">
                          <span>{dateText(tx.created_at)}</span>
                          <span>余额 {tx.balance_after.toLocaleString("zh-CN")}</span>
                        </div>
                      </div>
                    ))}
                  </div>
                ) : (
                  <EmptyState title="暂无积分流水" />
                )}
              </div>
            </div>
          ) : (
            <div className="space-y-2">
              {playbackLoading ? (
                <div className="flex items-center justify-center py-10 text-xs text-muted-foreground">
                  <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  加载播放记录...
                </div>
              ) : playbackError ? (
                <div className="py-8 text-center text-xs text-destructive">播放记录加载失败</div>
              ) : playback.length ? (
                <div className="divide-y divide-border/70 rounded-xl border border-border bg-card">
                  {playback.map(rec => (
                    <div key={rec.id} className="space-y-1 p-3 text-xs">
                      <div className="flex items-center justify-between gap-2">
                        <span className="truncate font-medium text-foreground">{rec.media || "未知媒体"}</span>
                        <span className="shrink-0 font-mono text-[11px] text-muted-foreground">
                          {Math.round(rec.last_progress_percent || 0)}%
                        </span>
                      </div>
                      <div className="break-words text-[11px] text-muted-foreground">
                        {buildPlaybackClientInfo([rec.client, rec.device, rec.ip, rec.network, rec.location]) || "无客户端信息"}
                      </div>
                      <div className="font-mono text-[10.5px] text-muted-foreground">
                        {dateText(rec.started_at)} · {durationText(rec.duration_seconds)}
                      </div>
                    </div>
                  ))}
                </div>
              ) : (
                <EmptyState title="暂无播放记录" />
              )}
            </div>
          )}
        </div>
      )}
    </SlidePanel>
  )
}
