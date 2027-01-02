/**
 * 115 网盘号池工作区（纯紧凑单行列表 + 策略侧栏）：
 * - 顶部精简管理员主号横条；
 * - 主区域采用纯紧凑单行列表展示全部访客转存小号（不提供臃肿卡片视图切换）；
 * - 右侧固定窄栏提供「可播 VIP 号池」3 项核心指标 + 「大号转小号策略」（总开关、转存目录、
 *   无可用小号回退策略与按组覆盖、P0 主号直连白名单、同播复制与每日签到）。
 */
import { useEffect, useMemo, useRef, useState } from "react"
import { Plus, ShieldAlert, User, Users, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import {
  formatSize,
  type ConfigData,
  type ConfigValue,
  type TransferFallbackPolicy,
} from "@/lib/config"
import type { AccountInfoData } from "@/features/account/types"
import type { CookieType, EmbyUserAccount, EmbyUserGroup, SignInResult } from "./types"
import {
  classify115VipStatus,
  extract115UserID,
  getBoundEmbyGroups,
  getBoundEmbyUsers,
  getCookieInfoKey,
  getGuestPoolMode,
  isSlotActive,
  resolveAccountInfoForIndices,
  resolveEmbyUserName,
  type GuestAccountGroup,
  type GuestPoolMode,
  type PoolCapacitySummary,
} from "./cookieUtils"
import type { FileManagerTarget } from "@/pages/file-manager/fileManagerUtils"
import { formatSignInText } from "./format"
import MainAccountCard from "./MainAccountCard"
import GuestAccountRow from "./GuestAccountRow"

export type GuestFilter = "all" | "playable" | "pool" | "bound" | "issue"

type Account115WorkspaceProps = {
  cookies: ConfigData["cookies"]
  cookieAccountInfos: Record<string, AccountInfoData>
  loadingCookieInfo: Record<string, boolean>
  embyUsers: EmbyUserAccount[]
  embyGroups: EmbyUserGroup[]
  guestGroups: GuestAccountGroup[]
  guestFilter: GuestFilter
  guestIssueCount: number
  isGuestGroupIssue: (group: GuestAccountGroup) => boolean
  poolSummary: PoolCapacitySummary
  mainInfo: AccountInfoData | null
  mainLoading: boolean
  signingInAll: boolean
  signInResult: SignInResult | null
  onGuestFilterChange: (filter: GuestFilter) => void
  onUpdateConfig: (path: string[], value: ConfigValue) => void
  onRenameMainPrimary: (name: string) => void
  onRefreshMainInfo: () => void
  onMainAddAndScan: () => void
  onAddMainCookie: () => void
  onAddGuestCookie: () => void
  onOpenCredentials: (type: CookieType, index: number, expandedIndex?: number) => void
  onRenameGuestGroup: (indices: number[], name: string) => void
  onSetGuestPoolMode: (indices: number[], mode: GuestPoolMode, info: AccountInfoData | null) => void
  onAddGuestPublicPoolGroup: (indices: number[], groupID: string) => void
  onRemoveGuestPublicPoolGroup: (indices: number[], groupID: string) => void
  onRefreshGuestInfo: (index: number) => void
  onGuestQrScanReplace: (index: number) => void
  onRemoveGuestGroup: (indices: number[]) => void
  onAddEmbyUserBinding: (indices: number[], embyUserID: string) => void
  onRemoveEmbyUserBinding: (indices: number[], embyUserID: string) => void
  onAddEmbyGroupBinding: (indices: number[], groupID: string) => void
  onRemoveEmbyGroupBinding: (indices: number[], groupID: string) => void
  onSignInAll: () => void
  onOpenAccountFiles?: (target: FileManagerTarget) => void
}

export function Account115Workspace({
  cookies,
  cookieAccountInfos,
  loadingCookieInfo,
  embyUsers,
  embyGroups,
  guestGroups,
  guestFilter,
  guestIssueCount,
  isGuestGroupIssue,
  poolSummary,
  mainInfo,
  mainLoading,
  signingInAll,
  signInResult,
  onGuestFilterChange,
  onUpdateConfig,
  onRenameMainPrimary,
  onRefreshMainInfo,
  onMainAddAndScan,
  onAddMainCookie,
  onAddGuestCookie,
  onOpenCredentials,
  onRenameGuestGroup,
  onSetGuestPoolMode,
  onAddGuestPublicPoolGroup,
  onRemoveGuestPublicPoolGroup,
  onRefreshGuestInfo,
  onGuestQrScanReplace,
  onRemoveGuestGroup,
  onAddEmbyUserBinding,
  onRemoveEmbyUserBinding,
  onAddEmbyGroupBinding,
  onRemoveEmbyGroupBinding,
  onSignInAll,
  onOpenAccountFiles,
}: Account115WorkspaceProps) {
  const [directPopoverOpen, setDirectPopoverOpen] = useState(false)
  const [directTab, setDirectTab] = useState<"users" | "groups">("users")
  const [overridePopoverOpen, setOverridePopoverOpen] = useState(false)
  const [overridePolicyDraft, setOverridePolicyDraft] = useState<TransferFallbackPolicy>("strict_no_main")

  const directPopoverRef = useRef<HTMLDivElement>(null)
  const overridePopoverRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!directPopoverOpen && !overridePopoverOpen) return
    const handleOutside = (e: MouseEvent) => {
      const targetEl = e.target instanceof Element ? e.target : (e.target as Node | null)?.parentElement
      if (
        targetEl?.closest('[data-ui-slot="select-content"], [data-radix-popper-content-wrapper]')
      ) {
        return
      }
      if (directPopoverOpen && directPopoverRef.current && !directPopoverRef.current.contains(e.target as Node)) {
        setDirectPopoverOpen(false)
      }
      if (overridePopoverOpen && overridePopoverRef.current && !overridePopoverRef.current.contains(e.target as Node)) {
        setOverridePopoverOpen(false)
      }
    }
    document.addEventListener("mousedown", handleOutside)
    return () => document.removeEventListener("mousedown", handleOutside)
  }, [directPopoverOpen, overridePopoverOpen])

  const groupMeta = useMemo(() => {
    return guestGroups.map((group, idx) => {
      const info = resolveAccountInfoForIndices("guest_cookies", group.indices, cookieAccountInfos, cookies.guest_cookies)
      const vip = classify115VipStatus(info)
      const active = group.slots.some(s => isSlotActive(s.entry))
      const primary = group.slots[0]?.entry
      const inPublicPool = Boolean(primary && vip.playable && getGuestPoolMode(primary) !== "bound_only")
      const hasBindings = Boolean(
        primary && (getBoundEmbyUsers(primary).length > 0 || getBoundEmbyGroups(primary).length > 0),
      )
      return {
        group,
        displayOrder: idx + 1,
        info,
        vip,
        playableActive: active && vip.playable,
        inPublicPool,
        hasBindings,
      }
    })
  }, [guestGroups, cookieAccountInfos, cookies.guest_cookies])

  const filteredGuestGroups = useMemo(() => {
    return groupMeta.filter(item => {
      if (guestFilter === "playable") return item.playableActive
      if (guestFilter === "pool") return item.inPublicPool
      if (guestFilter === "bound") return item.hasBindings
      if (guestFilter === "issue") return isGuestGroupIssue(item.group)
      return true
    })
  }, [groupMeta, guestFilter, isGuestGroupIssue])

  const playableCount = useMemo(() => groupMeta.filter(m => m.playableActive).length, [groupMeta])
  const publicPoolFilterCount = useMemo(() => groupMeta.filter(m => m.inPublicPool).length, [groupMeta])
  const boundFilterCount = useMemo(() => groupMeta.filter(m => m.hasBindings).length, [groupMeta])

  const barTone = poolSummary.percent >= 88
    ? "bg-destructive"
    : poolSummary.percent >= 72
      ? "bg-warning"
      : "bg-gradient-to-r from-primary to-teal-500"

  const transferEnabled = cookies.transfer_mode !== "off"
  const directUsers = cookies.direct_main_emby_users ?? []
  const directGroups = cookies.direct_main_emby_groups ?? []
  const directMainTotalCount = directUsers.length + directGroups.length
  const groupOverrides = cookies.group_fallback_policies ?? {}
  const overrideEntries = Object.entries(groupOverrides)

  const embyGroupNameByID = useMemo(() => {
    const map = new Map<string, string>()
    embyGroups.forEach(g => map.set(g.id, g.name))
    return map
  }, [embyGroups])

  const availableDirectUsers = embyUsers.filter(u => !directUsers.some(du => du.id === u.emby_user_id))
  const availableDirectGroups = embyGroups.filter(g => !directGroups.some(dg => dg.id === g.id))
  const availableOverrideGroups = embyGroups.filter(g => !(g.id in groupOverrides))

  const addDirectUser = (user: EmbyUserAccount) => {
    const name = resolveEmbyUserName(embyUsers, user.emby_user_id, user.display_name, user.emby_user_name)
    onUpdateConfig(["cookies", "direct_main_emby_users"], [...directUsers, { id: user.emby_user_id, name }])
    setDirectPopoverOpen(false)
  }

  const removeDirectUser = (id: string) => {
    onUpdateConfig(["cookies", "direct_main_emby_users"], directUsers.filter(u => u.id !== id))
  }

  const addDirectGroup = (group: EmbyUserGroup) => {
    onUpdateConfig(["cookies", "direct_main_emby_groups"], [...directGroups, { id: group.id, name: group.name }])
    setDirectPopoverOpen(false)
  }

  const removeDirectGroup = (id: string) => {
    onUpdateConfig(["cookies", "direct_main_emby_groups"], directGroups.filter(g => g.id !== id))
  }

  const upsertGroupOverride = (groupID: string, policy: TransferFallbackPolicy) => {
    onUpdateConfig(["cookies", "group_fallback_policies"], {
      ...groupOverrides,
      [groupID]: policy,
    })
  }

  const removeGroupOverride = (groupID: string) => {
    const next = { ...groupOverrides }
    delete next[groupID]
    onUpdateConfig(["cookies", "group_fallback_policies"], next)
  }

  return (
    <div className="grid grid-cols-1 items-start gap-4 xl:grid-cols-[minmax(0,1fr)_280px]">
      {/* Left Column: Slim Main Strip + Compact Guest List */}
      <div className="@container min-w-0 space-y-4">
        {/* Main Account Slim Strip */}
        <section className="space-y-2">
          <div className="flex flex-col gap-0.5 @[540px]:flex-row @[540px]:items-baseline @[540px]:justify-between @[540px]:gap-2">
            <div className="flex flex-col gap-0.5 @[540px]:flex-row @[540px]:items-baseline @[540px]:gap-2">
              <h3 className="text-[13px] font-bold text-foreground">管理员主账号</h3>
              <span className="text-[11px] text-muted-foreground">
                源盘直连与大转小秒传母源，点击卡片可浏览文件夹
              </span>
            </div>
          </div>
          {cookies.main_cookies.length > 0 ? (
            <MainAccountCard
              mainCookies={cookies.main_cookies}
              info={mainInfo}
              loading={mainLoading}
              directMainCount={directMainTotalCount}
              onRenamePrimary={onRenameMainPrimary}
              onRefreshInfo={onRefreshMainInfo}
              onAddAndScan={onMainAddAndScan}
              onOpenCredentials={slotIdx => onOpenCredentials("main_cookies", 0, slotIdx ?? 0)}
              onOpenFiles={
                onOpenAccountFiles
                  ? () => {
                      const activeUID =
                        (mainInfo?.user_id ? String(mainInfo.user_id).trim() : "") ||
                        cookies.main_cookies.filter(isSlotActive).map(c => extract115UserID(c.cookie)).find(Boolean) ||
                        cookies.main_cookies.map(c => extract115UserID(c.cookie)).find(Boolean) ||
                        ""
                      onOpenAccountFiles({
                        source: "cloud",
                        storageType: "115",
                        role: "admin",
                        uid: activeUID,
                        name: cookies.main_cookies[0]?.name?.trim() || mainInfo?.user_name || "",
                      })
                    }
                  : undefined
              }
            />
          ) : (
            <div className="hg-inset-group space-y-2 p-5 text-center">
              <p className="text-xs text-muted-foreground">尚未配置管理员 115 Cookie</p>
              <Button variant="secondary" size="xs" className="rounded-full" onClick={onAddMainCookie}>
                <Plus className="h-3.5 w-3.5" />
                添加主账号 Cookie
              </Button>
            </div>
          )}
        </section>

        {/* Guest Pool Compact Single-Row List (No Card View Toggle) */}
        <section className="space-y-2">
          <div className="flex flex-col gap-2 @[640px]:flex-row @[640px]:items-center @[640px]:justify-between">
            <div className="flex min-w-0 flex-col gap-2 @[640px]:flex-row @[640px]:items-center">
              <h3 className="shrink-0 text-[13px] font-bold text-foreground">访客转存号池</h3>
              <div className="flex items-center gap-1.5 overflow-x-auto pb-0.5 no-scrollbar @[640px]:flex-wrap @[640px]:overflow-visible @[640px]:pb-0">
                <button
                  type="button"
                  onClick={() => onGuestFilterChange("all")}
                  className={`h-7 shrink-0 whitespace-nowrap rounded-full border px-2.5 text-[11.5px] font-medium transition-colors @[640px]:h-6 @[640px]:text-[11px] ${
                    guestFilter === "all"
                      ? "border-primary/35 bg-primary/12 font-semibold text-primary"
                      : "border-transparent bg-muted/45 text-muted-foreground hover:bg-muted hover:text-foreground @[640px]:bg-transparent"
                  }`}
                >
                  全部 ({guestGroups.length})
                </button>
                <button
                  type="button"
                  onClick={() => onGuestFilterChange("playable")}
                  className={`h-7 shrink-0 whitespace-nowrap rounded-full border px-2.5 text-[11.5px] font-medium transition-colors @[640px]:h-6 @[640px]:text-[11px] ${
                    guestFilter === "playable"
                      ? "border-success/35 bg-success/12 font-semibold text-success"
                      : "border-transparent bg-muted/45 text-muted-foreground hover:bg-muted hover:text-foreground @[640px]:bg-transparent"
                  }`}
                >
                  可播 VIP ({playableCount})
                </button>
                <button
                  type="button"
                  onClick={() => onGuestFilterChange("pool")}
                  className={`h-7 shrink-0 whitespace-nowrap rounded-full border px-2.5 text-[11.5px] font-medium transition-colors @[640px]:h-6 @[640px]:text-[11px] ${
                    guestFilter === "pool"
                      ? "border-primary/35 bg-primary/12 font-semibold text-primary"
                      : "border-transparent bg-muted/45 text-muted-foreground hover:bg-muted hover:text-foreground @[640px]:bg-transparent"
                  }`}
                >
                  公共池 ({publicPoolFilterCount})
                </button>
                <button
                  type="button"
                  onClick={() => onGuestFilterChange("bound")}
                  className={`h-7 shrink-0 whitespace-nowrap rounded-full border px-2.5 text-[11.5px] font-medium transition-colors @[640px]:h-6 @[640px]:text-[11px] ${
                    guestFilter === "bound"
                      ? "border-primary/35 bg-primary/12 font-semibold text-primary"
                      : "border-transparent bg-muted/45 text-muted-foreground hover:bg-muted hover:text-foreground @[640px]:bg-transparent"
                  }`}
                >
                  专属绑定 ({boundFilterCount})
                </button>
                {guestIssueCount > 0 && (
                  <button
                    type="button"
                    onClick={() => onGuestFilterChange("issue")}
                    className={`h-7 shrink-0 whitespace-nowrap rounded-full border px-2.5 text-[11.5px] font-medium transition-colors @[640px]:h-6 @[640px]:text-[11px] ${
                      guestFilter === "issue"
                        ? "border-destructive/35 bg-destructive/12 font-semibold text-destructive"
                        : "border-destructive/20 bg-destructive/8 text-destructive hover:bg-destructive/12"
                    }`}
                  >
                    不可播 / 待处理 ({guestIssueCount})
                  </button>
                )}
              </div>
            </div>
            <span className="hidden text-[11px] text-muted-foreground @[760px]:inline">
              仅有效 VIP 参与转存播放 · 免费/过期自动拦截
            </span>
          </div>

          {guestGroups.length === 0 ? (
            <div className="hg-inset-group space-y-2 px-4 py-7 text-center">
              <p className="text-xs text-muted-foreground">暂未配置访客转存小号</p>
              <Button variant="secondary" size="xs" className="rounded-full" onClick={onAddGuestCookie}>
                <Plus className="h-3.5 w-3.5" />
                添加首个访客小号
              </Button>
            </div>
          ) : filteredGuestGroups.length === 0 ? (
            <div className="hg-inset-group px-4 py-7 text-center text-xs text-muted-foreground">
              当前筛选条件下没有访客账号
            </div>
          ) : (
            <div className="hg-inset-group overflow-visible">
              {/* Compact Table Header (Container-aware) */}
              <div className="hidden items-center gap-2 rounded-t-2xl border-b border-border/70 bg-muted/35 py-1.5 pl-3.5 pr-2.5 text-[10.5px] font-semibold text-muted-foreground @[560px]:grid @[560px]:grid-cols-[minmax(0,1.3fr)_minmax(108px,0.85fr)_minmax(0,1.55fr)_112px]">
                <span>小号与 VIP 门禁状态</span>
                <span>可用空间</span>
                <span>归属池范围与 Emby 绑定（P1–P3）</span>
                <span className="text-right">操作</span>
              </div>
              <div className="divide-y divide-border/70">
                {filteredGuestGroups.map(({ group, displayOrder, info }) => {
                  const loading = group.indices.some(idx => Boolean(loadingCookieInfo[getCookieInfoKey("guest_cookies", idx)]))
                  const guestUid = group.uid || (info?.user_id ? String(info.user_id).trim() : "")
                  const guestName = group.slots[0]?.entry?.name?.trim() || info?.user_name || ""
                  return (
                    <GuestAccountRow
                      key={group.key}
                      group={group}
                      displayOrder={displayOrder}
                      guestCookies={cookies.guest_cookies}
                      embyUsers={embyUsers}
                      embyGroups={embyGroups}
                      info={info}
                      loading={loading}
                      onRenameGroup={onRenameGuestGroup}
                      onSetPoolMode={onSetGuestPoolMode}
                      onAddPublicPoolGroup={onAddGuestPublicPoolGroup}
                      onRemovePublicPoolGroup={onRemoveGuestPublicPoolGroup}
                      onAddUserBinding={onAddEmbyUserBinding}
                      onRemoveUserBinding={onRemoveEmbyUserBinding}
                      onAddGroupBinding={onAddEmbyGroupBinding}
                      onRemoveGroupBinding={onRemoveEmbyGroupBinding}
                      onRefreshInfo={onRefreshGuestInfo}
                      onQrScanReplace={onGuestQrScanReplace}
                      onOpenCredentials={(primaryIdx, expandedIdx) => onOpenCredentials("guest_cookies", primaryIdx, expandedIdx)}
                      onOpenFiles={
                        onOpenAccountFiles
                          ? () =>
                              onOpenAccountFiles({
                                source: "cloud",
                                storageType: "115",
                                role: "guest",
                                uid: guestUid,
                                name: guestName,
                              })
                          : undefined
                      }
                      onRemoveGroup={onRemoveGuestGroup}
                    />
                  )
                })}
              </div>
            </div>
          )}
        </section>
      </div>

      {/* Right Sticky Rail: Playable VIP Pool Summary + Transfer V2 Policy */}
      <aside className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:sticky xl:top-4 xl:grid-cols-1">
        {/* Card 1: Playable VIP Pool */}
        <div className="rounded-2xl border border-border/80 bg-card p-3.5 shadow-xs">
          <div className="mb-2 flex items-center justify-between gap-2">
            <span className="text-[12.5px] font-bold text-foreground">可播 VIP 号池</span>
            <span
              className={`inline-flex h-[18px] items-center rounded-full px-2 text-[10px] font-semibold ${
                poolSummary.ineligibleGuestCount > 0
                  ? "bg-destructive/12 text-destructive"
                  : poolSummary.warningCount > 0
                    ? "bg-warning/12 text-warning"
                    : "bg-success/12 text-success"
              }`}
            >
              {poolSummary.ineligibleGuestCount > 0
                ? `${poolSummary.ineligibleGuestCount} 个已拦截`
                : poolSummary.warningCount > 0
                  ? `${poolSummary.warningCount} 个偏满`
                  : "状态健康"}
            </span>
          </div>

          {poolSummary.totalBytes > 0 ? (
            <div className="space-y-1">
              <div className="flex items-baseline justify-between gap-2 text-[11px] tabular-nums">
                <span className="font-semibold text-foreground">余 {formatSize(poolSummary.freeBytes)}</span>
                <span className="text-[10.5px] text-muted-foreground">
                  {formatSize(poolSummary.usedBytes)} / {formatSize(poolSummary.totalBytes)}
                </span>
              </div>
              <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
                <div className={`h-full rounded-full transition-all duration-300 ${barTone}`} style={{ width: `${poolSummary.percent}%` }} />
              </div>
            </div>
          ) : (
            <div className="rounded-lg bg-muted/40 px-2.5 py-1.5 text-[11px] text-muted-foreground">
              点击上方「刷新容量」校验各账号 VIP 与空间
            </div>
          )}

          {/* 3-col Mini Stats */}
          <div className="mt-2.5 grid grid-cols-3 gap-1.5 tabular-nums">
            <div className="rounded-xl bg-muted/50 px-2 py-1.5 text-center">
              <div className="text-[10px] text-muted-foreground">可播 VIP</div>
              <div className="mt-0.5 text-[15px] font-bold text-success">{poolSummary.playableVipGuestCount}</div>
            </div>
            <div className="rounded-xl bg-muted/50 px-2 py-1.5 text-center">
              <div className="text-[10px] text-muted-foreground">免费/过期</div>
              <div className={`mt-0.5 text-[15px] font-bold ${poolSummary.ineligibleGuestCount > 0 ? "text-destructive" : "text-foreground"}`}>
                {poolSummary.ineligibleGuestCount}
              </div>
            </div>
            <div className="rounded-xl bg-muted/50 px-2 py-1.5 text-center">
              <div className="text-[10px] text-muted-foreground">7天临期</div>
              <div className={`mt-0.5 text-[15px] font-bold ${poolSummary.expiringSoonGuestCount > 0 ? "text-warning" : "text-foreground"}`}>
                {poolSummary.expiringSoonGuestCount}
              </div>
            </div>
          </div>

          <div className="mt-2 flex items-center justify-between text-[10.5px] text-muted-foreground tabular-nums">
            <span>公共池 {poolSummary.publicPoolCount} 个 VIP</span>
            <span>在线槽位 {poolSummary.onlineSlotCount}/{poolSummary.totalSlotCount}</span>
          </div>
        </div>

        {/* Card 2: Big-to-Small Transfer Policy & Maintenance */}
        <div className="rounded-2xl border border-border/80 bg-card p-3.5 shadow-xs">
          <div className="mb-1.5 flex items-center justify-between gap-2">
            <span className="text-[12.5px] font-bold text-foreground">大号转小号策略</span>
            <span className="text-[10.5px] text-muted-foreground">即时保存</span>
          </div>

          <div className="divide-y divide-border/70">
            {/* Master Transfer Mode Switch */}
            <label className="flex cursor-pointer items-center justify-between gap-3 py-2">
              <div>
                <div className="text-[12px] font-semibold text-foreground">大号转小号播放</div>
                <div className="text-[10.5px] text-muted-foreground">
                  {transferEnabled ? "按 P0→P4 路由经 VIP 小号秒传" : "已关闭，所有用户直连主号"}
                </div>
              </div>
              <Switch
                checked={transferEnabled}
                onCheckedChange={v => onUpdateConfig(["cookies", "transfer_mode"], v ? "on" : "off")}
              />
            </label>

            {/* Instant Transfer Dir */}
            <div className="space-y-1.5 py-2">
              <div className="flex items-center justify-between text-[11.5px]">
                <span className="font-semibold text-foreground">小号转存目录</span>
                <span className="text-[10px] text-muted-foreground">默认 /Lux</span>
              </div>
              <Input
                value={cookies.instant_transfer_dir || "/Lux"}
                onChange={e => onUpdateConfig(["cookies", "instant_transfer_dir"], e.target.value)}
                placeholder="/Lux"
                className="h-7 bg-background/60 font-mono text-[11.5px]"
              />
            </div>

            {/* P4 Fallback Policy + Group Overrides */}
            <div className="space-y-2 py-2">
              <div className="flex items-center justify-between gap-2">
                <span className="text-[11.5px] font-semibold text-foreground">无可用 VIP 小号时</span>
                {cookies.transfer_fallback_policy === "strict_no_main" && (
                  <span className="inline-flex items-center gap-0.5 text-[10px] font-semibold text-destructive">
                    <ShieldAlert className="h-3 w-3" />
                    保护主号
                  </span>
                )}
              </div>
              <Select
                value={cookies.transfer_fallback_policy || "fallback_main"}
                onValueChange={v => onUpdateConfig(["cookies", "transfer_fallback_policy"], v)}
              >
                <SelectTrigger aria-label="无可用 VIP 小号时的回退策略" className="h-8 w-full rounded-lg px-2.5 py-0 text-[12px] xl:h-7 xl:text-[11.5px]">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="fallback_main" className="text-[12px]">自动回退管理员主号（推荐）</SelectItem>
                  <SelectItem value="strict_no_main" className="text-[12px]">严禁回退主号（直接拦截播放）</SelectItem>
                </SelectContent>
              </Select>

              {/* On-demand per-group fallback overrides */}
              <div className="flex flex-wrap items-center gap-1 pt-0.5">
                {overrideEntries.map(([gid, policy]) => {
                  const gName = embyGroupNameByID.get(gid) || gid
                  const isStrict = policy === "strict_no_main"
                  return (
                    <span
                      key={`ov-${gid}`}
                      className={`inline-flex h-5 items-center gap-1 rounded-md border px-1.5 text-[10px] font-medium ${
                        isStrict
                          ? "border-destructive/30 bg-destructive/10 text-destructive"
                          : "border-primary/30 bg-primary/10 text-primary"
                      }`}
                    >
                      <button
                        type="button"
                        title="点击切换该组覆盖策略"
                        onClick={() => upsertGroupOverride(gid, isStrict ? "fallback_main" : "strict_no_main")}
                        className="truncate hover:underline"
                      >
                        {gName}：{isStrict ? "禁回退" : "回退主号"}
                      </button>
                      <button
                        type="button"
                        onClick={() => removeGroupOverride(gid)}
                        aria-label={`移除 ${gName} 覆盖策略`}
                        className="rounded hover:bg-black/10"
                      >
                        <X className="h-2.5 w-2.5" />
                      </button>
                    </span>
                  )
                })}

                <div ref={overridePopoverRef} className="relative">
                  <button
                    type="button"
                    onClick={() => setOverridePopoverOpen(prev => !prev)}
                    className="inline-flex h-5 items-center gap-0.5 rounded-md border border-dashed border-border px-1.5 text-[10px] font-medium text-muted-foreground hover:border-primary/40 hover:text-foreground"
                  >
                    <Plus className="h-2.5 w-2.5" />
                    按组覆盖
                  </button>

                  {overridePopoverOpen && (
                    <div className="absolute left-0 top-7 z-30 w-56 max-w-[calc(100vw-3rem)] rounded-xl border border-border bg-popover p-2 shadow-lg xl:left-auto xl:right-0 xl:top-6">
                      <div className="mb-1.5 text-[10.5px] font-semibold text-muted-foreground">选择覆盖策略与 Emby 用户组</div>
                      <Select
                        value={overridePolicyDraft}
                        onValueChange={v => setOverridePolicyDraft(v as TransferFallbackPolicy)}
                      >
                        <SelectTrigger aria-label="按组覆盖回退策略" className="mb-1.5 h-8 w-full rounded-lg px-2 py-0 text-[11.5px] xl:h-7 xl:text-[11px]">
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          <SelectItem value="strict_no_main" className="text-[12px]">严禁回退主号</SelectItem>
                          <SelectItem value="fallback_main" className="text-[12px]">允许回退主号</SelectItem>
                        </SelectContent>
                      </Select>
                      {availableOverrideGroups.length === 0 ? (
                        <div className="px-1 py-1.5 text-[11px] text-muted-foreground">
                          {embyGroups.length === 0 ? "暂无 Emby 用户组" : "全部用户组已配置覆盖"}
                        </div>
                      ) : (
                        <div className="max-h-40 overflow-y-auto">
                          {availableOverrideGroups.map(g => (
                            <button
                              key={g.id}
                              type="button"
                              onClick={() => {
                                upsertGroupOverride(g.id, overridePolicyDraft)
                                setOverridePopoverOpen(false)
                              }}
                              className="flex w-full items-center justify-between rounded-lg px-2 py-1 text-left text-[11.5px] text-foreground hover:bg-muted"
                            >
                              <span className="truncate">{g.name}</span>
                              <span className="text-[10px] text-muted-foreground">{g.members?.length ?? 0}人</span>
                            </button>
                          ))}
                        </div>
                      )}
                    </div>
                  )}
                </div>
              </div>
            </div>

            {/* P0 Direct Main Whitelist */}
            <div className="space-y-1.5 py-2">
              <div className="flex items-center justify-between text-[11.5px]">
                <span className="font-semibold text-foreground">P0 主号直连白名单</span>
                <span className="text-[10px] text-muted-foreground">跳过转存</span>
              </div>
              <div className="flex flex-wrap items-center gap-1">
                {directUsers.map(u => {
                  const name = resolveEmbyUserName(embyUsers, u.id, u.name)
                  return (
                    <span
                      key={`du-${u.id}`}
                      className="inline-flex h-5 items-center gap-1 rounded-md border border-primary/25 bg-primary/8 px-1.5 text-[10px] font-medium text-primary"
                    >
                      <User className="h-2.5 w-2.5" />
                      <span className="max-w-[90px] truncate">{name}</span>
                      <button type="button" onClick={() => removeDirectUser(u.id)} aria-label={`移除直连用户 ${name}`}>
                        <X className="h-2.5 w-2.5" />
                      </button>
                    </span>
                  )
                })}
                {directGroups.map(g => (
                  <span
                    key={`dg-${g.id}`}
                    className="inline-flex h-5 items-center gap-1 rounded-md border border-emerald-500/30 bg-emerald-500/10 px-1.5 text-[10px] font-medium text-emerald-700 dark:text-emerald-400"
                  >
                    <Users className="h-2.5 w-2.5" />
                    <span className="max-w-[90px] truncate">{embyGroupNameByID.get(g.id) || g.name || g.id}</span>
                    <button type="button" onClick={() => removeDirectGroup(g.id)} aria-label={`移除直连组 ${g.name}`}>
                      <X className="h-2.5 w-2.5" />
                    </button>
                  </span>
                ))}

                <div ref={directPopoverRef} className="relative">
                  <button
                    type="button"
                    onClick={() => setDirectPopoverOpen(prev => !prev)}
                    className="inline-flex h-5 items-center gap-0.5 rounded-md border border-dashed border-border px-1.5 text-[10px] font-medium text-muted-foreground hover:border-primary/40 hover:text-foreground"
                  >
                    <Plus className="h-2.5 w-2.5" />
                    添加
                  </button>
                  {directPopoverOpen && (
                    <div className="absolute left-0 top-7 z-30 w-56 max-w-[calc(100vw-3rem)] rounded-xl border border-border bg-popover p-1.5 shadow-lg xl:left-auto xl:right-0 xl:top-6">
                      <div className="mb-1.5 grid grid-cols-2 gap-1 rounded-lg bg-muted/60 p-0.5 text-[10.5px] font-medium">
                        <button
                          type="button"
                          onClick={() => setDirectTab("users")}
                          className={`rounded-md py-1 ${directTab === "users" ? "bg-card text-foreground shadow-xs" : "text-muted-foreground"}`}
                        >
                          Emby 用户
                        </button>
                        <button
                          type="button"
                          onClick={() => setDirectTab("groups")}
                          className={`rounded-md py-1 ${directTab === "groups" ? "bg-card text-foreground shadow-xs" : "text-muted-foreground"}`}
                        >
                          Emby 用户组
                        </button>
                      </div>
                      {directTab === "users" ? (
                        availableDirectUsers.length === 0 ? (
                          <div className="px-2 py-2 text-[11px] text-muted-foreground">暂无可添加的 Emby 用户</div>
                        ) : (
                          <div className="max-h-44 overflow-y-auto">
                            {availableDirectUsers.map(u => (
                              <button
                                key={u.emby_user_id}
                                type="button"
                                onClick={() => addDirectUser(u)}
                                className="flex w-full items-center rounded-lg px-2 py-1 text-left text-[11.5px] text-foreground hover:bg-muted"
                              >
                                <span className="truncate">{resolveEmbyUserName(embyUsers, u.emby_user_id, u.display_name, u.emby_user_name)}</span>
                              </button>
                            ))}
                          </div>
                        )
                      ) : (
                        availableDirectGroups.length === 0 ? (
                          <div className="px-2 py-2 text-[11px] text-muted-foreground">暂无可添加的 Emby 用户组</div>
                        ) : (
                          <div className="max-h-44 overflow-y-auto">
                            {availableDirectGroups.map(g => (
                              <button
                                key={g.id}
                                type="button"
                                onClick={() => addDirectGroup(g)}
                                className="flex w-full items-center justify-between rounded-lg px-2 py-1 text-left text-[11.5px] text-foreground hover:bg-muted"
                              >
                                <span className="truncate">{g.name}</span>
                                <span className="text-[10px] text-muted-foreground">{g.members?.length ?? 0}人</span>
                              </button>
                            ))}
                          </div>
                        )
                      )}
                    </div>
                  )}
                </div>
              </div>
            </div>

            {/* CoPlay Copy & Auto Sign-in */}
            <label className="flex cursor-pointer items-center justify-between gap-3 py-2">
              <div>
                <div className="text-[12px] font-semibold text-foreground">同播复制</div>
                <div className="text-[10.5px] text-muted-foreground">多用户同看时自动分流转存</div>
              </div>
              <Switch
                checked={Boolean(cookies.coplay_copy_enabled)}
                onCheckedChange={v => onUpdateConfig(["cookies", "coplay_copy_enabled"], v)}
              />
            </label>
            <label className="flex cursor-pointer items-center justify-between gap-3 py-2">
              <div>
                <div className="text-[12px] font-semibold text-foreground">自动每日签到</div>
                <div className="text-[10.5px] text-muted-foreground">含免费小号，按 UID 自动去重</div>
              </div>
              <Switch
                checked={Boolean(cookies.sign_in_enabled)}
                onCheckedChange={v => onUpdateConfig(["cookies", "sign_in_enabled"], v)}
              />
            </label>
          </div>

          {/* Compact Recent Sign-in Status */}
          <div className="mt-2 space-y-1.5 border-t border-border/70 pt-2 text-[11px]">
            <div className="flex items-center justify-between text-muted-foreground">
              <span className="font-semibold">最近签到动态</span>
              <button
                type="button"
                disabled={signingInAll}
                onClick={onSignInAll}
                className="font-medium text-primary hover:underline disabled:opacity-50"
              >
                {signingInAll ? "签到中..." : "立即签到"}
              </button>
            </div>
            {signInResult ? (
              <div className="space-y-1">
                <div className={`rounded-lg bg-muted/45 px-2 py-1 font-medium ${signInResult.success ? "text-success" : "text-warning"}`}>
                  {formatSignInText(signInResult.msg, signInResult.points)}
                </div>
                {signInResult.results && signInResult.results.length > 0 && signInResult.results.map(item => (
                  <div key={item.name} className="flex items-center justify-between gap-2 rounded-lg bg-muted/40 px-2 py-1">
                    <span className="truncate text-foreground">{item.name}</span>
                    <span className={`shrink-0 font-semibold ${item.success ? "text-success" : "text-warning"}`}>
                      {formatSignInText(item.msg || item.error || "签到失败", item.points)}
                    </span>
                  </div>
                ))}
              </div>
            ) : (
              <div className="rounded-lg bg-muted/35 px-2 py-1.5 text-muted-foreground">
                点击「立即签到」对全部独立 115 账号执行一次签到
              </div>
            )}
          </div>
        </div>
      </aside>
    </div>
  )
}
