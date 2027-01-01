/**
 * 管理员主账号聚合卡：1 张主卡聚合 `main_cookies[]` 全部多端轮询 Cookie 槽位，
 * 避免重复渲染多张相同容量的主账号大卡，底部以紧凑标签条直显各端状态与快速入口。
 */
import { memo, useState } from "react"
import { AlertTriangle, FolderOpen, Loader2, Plus, QrCode, RefreshCw, Settings } from "lucide-react"
import { Button } from "@/components/ui/button"
import { formatSize, type CookieEntry } from "@/lib/config"
import Account115Avatar from "@/features/account/Account115Avatar"
import type { AccountInfoData } from "@/features/account/types"
import { shouldIgnoreCardClick } from "./cardClickUtils"
import {
  detectDistinctCookieUIDs,
  detectDuplicateSSOEntConflicts,
  extract115SSOEnt,
  extract115UserID,
  inferCookieAppLabel,
  isSlotActive,
} from "./cookieUtils"

type MainAccountCardProps = {
  mainCookies: CookieEntry[]
  info: AccountInfoData | null
  loading: boolean
  directMainCount?: number
  onRenamePrimary: (name: string) => void
  onRefreshInfo: () => void
  onAddAndScan: () => void
  onOpenCredentials: (expandedIndex?: number) => void
  onOpenFiles?: () => void
}

function formatVipExpire(expire: number): string | null {
  if (!expire) return null
  const date = new Date(expire * 1000)
  if (date.getTime() <= Date.now()) return null
  return date.toLocaleDateString("zh-CN", { year: "numeric", month: "2-digit", day: "2-digit" })
}

const MainAccountCard = memo(function MainAccountCard({
  mainCookies,
  info,
  loading,
  directMainCount = 0,
  onRenamePrimary,
  onRefreshInfo,
  onAddAndScan,
  onOpenCredentials,
  onOpenFiles,
}: MainAccountCardProps) {
  const [editingName, setEditingName] = useState(false)
  const [draftName, setDraftName] = useState("")

  const primary = mainCookies[0]
  const displayName = primary?.name?.trim() || info?.user_name || "管理员主账号"
  const activeCount = mainCookies.filter(isSlotActive).length
  const totalCount = mainCookies.length
  const hasAnyCookie = mainCookies.some(c => Boolean(c.cookie?.trim()))
  const distinctUIDs = detectDistinctCookieUIDs(mainCookies)
  const hasMixedUIDs = distinctUIDs.length > 1
  const ssoentConflicts = detectDuplicateSSOEntConflicts(mainCookies)
  const conflictSlotIndices = new Set(ssoentConflicts.flatMap(c => c.indices))
  const firstActiveUID = mainCookies.filter(isSlotActive).map(c => extract115UserID(c.cookie)).find(Boolean)
  const authoritativeUID = info?.user_id !== undefined && info?.user_id !== null && String(info.user_id).trim() !== ""
    ? String(info.user_id).trim()
    : ""
  const uid = authoritativeUID || firstActiveUID || distinctUIDs[0] || ""
  const pct = info && info.total_size > 0 ? Math.min((info.used_size / info.total_size) * 100, 100) : 0
  const barToneClass = pct >= 88 ? "bg-destructive" : pct >= 72 ? "bg-warning" : "bg-gradient-to-r from-primary to-teal-500"
  const pctToneClass = pct >= 88 ? "text-destructive" : pct >= 72 ? "text-warning" : "text-teal-600 dark:text-teal-400"
  const expireStr = info ? formatVipExpire(info.expire) : null

  const commitName = () => {
    const cleaned = draftName.trim()
    if (cleaned && cleaned !== primary?.name) {
      onRenamePrimary(cleaned)
    }
    setEditingName(false)
  }

  const metaSegments = info
    ? [
        info.user_name || "已登录",
        uid ? `UID ${uid}` : null,
        expireStr ? `到期 ${expireStr}` : null,
      ].filter((seg): seg is string => Boolean(seg))
    : [
        uid ? `UID ${uid}` : (hasAnyCookie ? "Cookie 已配置，未拉取信息" : "尚未配置主账号 Cookie"),
      ]

  return (
    <div
      onClick={e => {
        if (!hasAnyCookie || !onOpenFiles || editingName) return
        if (shouldIgnoreCardClick(e.target, e.currentTarget)) return
        onOpenFiles()
      }}
      className={`@container overflow-hidden rounded-2xl border border-border/80 bg-card shadow-xs transition-all ${
        hasAnyCookie && onOpenFiles
          ? "cursor-pointer hover:border-primary/45 hover:shadow-sm"
          : "hover:border-border"
      }`}
    >
      <div className="space-y-3 px-3.5 py-3.5 @[540px]:space-y-2.5 @[540px]:py-3">
        {/* Top Row: Identity + Quick Actions (stacked on narrow containers, inline on wide) */}
        <div className="flex flex-col gap-2.5 @[540px]:flex-row @[540px]:items-center @[540px]:justify-between">
          <div className="flex min-w-0 flex-1 items-start gap-3 @[540px]:items-center @[540px]:gap-2.5">
            <Account115Avatar
              face={info?.face}
              uid={uid}
              className="h-10 w-10 shrink-0 rounded-xl border border-border/60 object-cover @[540px]:h-9 @[540px]:w-9 @[540px]:rounded-lg"
              fallback={
                <div className="grid h-10 w-10 shrink-0 place-items-center rounded-xl bg-primary text-[12px] font-bold tracking-tight text-primary-foreground @[540px]:h-9 @[540px]:w-9 @[540px]:rounded-lg">
                  115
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
                    className="h-6 w-36 rounded-md border border-primary bg-background px-1.5 text-[13px] font-semibold text-foreground outline-none"
                  />
                ) : (
                  <button
                    type="button"
                    title="点击修改主账号备注名"
                    onClick={() => {
                      setDraftName(primary?.name || displayName)
                      setEditingName(true)
                    }}
                    className="-ml-1 max-w-full truncate rounded px-1 text-left text-[14.5px] font-semibold text-foreground transition-colors hover:bg-muted/70 @[540px]:text-[14px]"
                  >
                    {displayName}
                  </button>
                )}
                {info?.level_name && (
                  <span className="inline-flex h-[18px] shrink-0 items-center rounded-full bg-primary/12 px-2 text-[10.5px] font-semibold text-primary">
                    {info.level_name}
                  </span>
                )}
                <span className={`inline-flex h-[18px] shrink-0 items-center rounded-full px-2 text-[10.5px] font-semibold tabular-nums ${
                  activeCount > 0 ? "bg-success/12 text-success" : "bg-destructive/12 text-destructive"
                }`}>
                  {activeCount}/{totalCount} 在线
                </span>
                {directMainCount > 0 && (
                  <span className="inline-flex h-[18px] shrink-0 items-center rounded-full border border-primary/25 bg-primary/10 px-2 text-[10px] font-semibold text-primary tabular-nums">
                    P0 直连 {directMainCount}
                  </span>
                )}
              </div>
              <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[11.5px] text-muted-foreground tabular-nums @[540px]:mt-0.5">
                {metaSegments.map((seg, idx) => (
                  <span key={`${idx}-${seg}`} className="inline-flex items-center gap-2 whitespace-nowrap">
                    {idx > 0 && <span aria-hidden="true" className="text-muted-foreground/45">·</span>}
                    <span>{seg}</span>
                  </span>
                ))}
              </div>
            </div>
          </div>

          {/* Quick Actions */}
          <div className="flex flex-wrap items-center justify-between gap-1.5 border-t border-border/50 pt-2.5 @[540px]:shrink-0 @[540px]:justify-end @[540px]:border-t-0 @[540px]:pt-0">
            <div className="flex flex-wrap items-center gap-1.5">
              <Button variant="outline" size="xs" onClick={onAddAndScan} className="h-8 border-primary/30 bg-primary/10 px-3 text-[12px] font-medium text-primary hover:bg-primary/15 @[540px]:h-7 @[540px]:px-2.5 @[540px]:text-[11.5px]">
                <QrCode className="h-3.5 w-3.5" />
                扫码加端
              </Button>
              <Button variant="outline" size="xs" onClick={() => onOpenCredentials(0)} className="h-8 bg-background/60 px-3 text-[12px] @[540px]:h-7 @[540px]:px-2.5 @[540px]:text-[11.5px]">
                <Settings className="h-3.5 w-3.5" />
                管理凭据 ({totalCount})
              </Button>
            </div>
            {hasAnyCookie && (
              <div className="flex items-center gap-1">
                {onOpenFiles && (
                  <Button
                    variant="ghost"
                    size="icon-sm"
                    onClick={onOpenFiles}
                    title="浏览主账号文件夹"
                    aria-label="浏览主账号文件夹"
                    className="h-8 w-8 text-muted-foreground hover:text-primary @[540px]:h-7 @[540px]:w-7"
                  >
                    <FolderOpen className="h-3.5 w-3.5" />
                  </Button>
                )}
                <Button
                  variant="ghost"
                  size="icon-sm"
                  onClick={onRefreshInfo}
                  disabled={loading}
                  title="刷新主账号容量"
                  aria-label="刷新主账号容量"
                  className="h-8 w-8 @[540px]:h-7 @[540px]:w-7"
                >
                  {loading ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="h-3.5 w-3.5" />}
                </Button>
              </div>
            )}
          </div>
        </div>

        {/* Capacity Bar: 2-row grid on narrow cards, 3-col inline on wider cards */}
        {hasAnyCookie ? (
          info ? (
            <div className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-2 gap-y-1.5 text-[11.5px] tabular-nums @[420px]:grid-cols-[auto_minmax(60px,1fr)_auto] @[420px]:gap-x-3">
              <span className="truncate">
                <span className="font-semibold text-foreground">{formatSize(info.used_size)}</span>
                <span className="ml-1 text-[11px] text-muted-foreground">/ {formatSize(info.total_size)}</span>
              </span>
              <div className="col-span-2 row-start-2 h-1.5 w-full overflow-hidden rounded-full bg-muted @[420px]:col-span-1 @[420px]:col-start-2 @[420px]:row-start-1">
                <div className={`h-full rounded-full transition-all duration-300 ${barToneClass}`} style={{ width: `${pct}%` }} />
              </div>
              <span className={`justify-self-end text-[11px] font-semibold @[420px]:col-start-3 @[420px]:row-start-1 ${pctToneClass}`}>
                {pct.toFixed(1)}%
              </span>
            </div>
          ) : (
            <div className="flex items-center justify-between gap-2 rounded-lg border border-border/70 bg-muted/25 px-2.5 py-1.5 text-[11.5px] text-muted-foreground">
              <span>Cookie 已就绪，尚未拉取容量</span>
              <Button variant="outline" size="xs" onClick={onRefreshInfo} disabled={loading} className="h-6 bg-card px-2 text-[11px]">
                {loading ? <Loader2 className="h-3 w-3 animate-spin" /> : <RefreshCw className="h-3 w-3" />}
                获取信息
              </Button>
            </div>
          )
        ) : (
          <div className="flex items-center justify-between gap-2 rounded-lg border border-dashed border-border bg-muted/20 px-2.5 py-1.5 text-[11.5px] text-muted-foreground">
            <span>尚未配置管理员 115 Cookie</span>
            <Button variant="outline" size="xs" onClick={onAddAndScan} className="h-6 border-primary/30 bg-primary/10 px-2 text-[11px] text-primary hover:bg-primary/15">
              <QrCode className="h-3 w-3" />
              扫码添加
            </Button>
          </div>
        )}
      </div>

      {/* Multi-UID or Same-Terminal Conflict Alerts */}
      {(hasMixedUIDs || ssoentConflicts.length > 0) && (
        <div className="space-y-1.5 border-t border-warning/30 bg-warning/8 px-4 py-2 text-[11.5px] text-warning">
          {hasMixedUIDs && (
            <div className="flex items-start gap-2">
              <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
              <span>
                检测到主账号列表混入了 {distinctUIDs.length} 个不同 115 UID（{distinctUIDs.join("、")}），可能导致空间显示错乱与 302 路径缓存串号。建议主账号仅保留同一 115 账号的多端 Cookie，其余账号请移至下方访客小号池。
              </span>
            </div>
          )}
          {ssoentConflicts.length > 0 && (
            <div className="flex items-start gap-2">
              <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
              <span>
                检测到同账号配置了多个相同终端类型的在线 Cookie（
                {ssoentConflicts.map(c => `${c.appLabel}/${c.ssoent} · 槽位 ${c.indices.map(i => `#${i + 1}`).join("+")}`).join("；")}
                ），115 服务端可能互相踢下线，建议改用不同客户端（如 Web / iOS / Android / TV）扫码。
              </span>
            </div>
          )}
        </div>
      )}

      {/* Bottom Multi-Cookie Slot Strip (Full Width, No Half-Width Squeeze) */}
      <div className="flex flex-wrap items-center gap-1.5 border-t border-border/70 bg-muted/35 px-3.5 py-2.5 @[540px]:py-2">
        <span
          className="w-full text-[11px] font-semibold text-muted-foreground @[540px]:mr-0.5 @[540px]:w-auto @[540px]:text-[10.5px]"
          title="同账号多端共享限流配额与风控冷却，用于并发播放分担与单端掉线热备"
        >
          多端槽位
        </span>
        {mainCookies.map((slot, si) => {
          const hasVal = Boolean(slot.cookie?.trim())
          const slotUID = extract115UserID(slot.cookie)
          const slotSSOEnt = extract115SSOEnt(slot.cookie)
          const isConflictingSlot = conflictSlotIndices.has(si)
          const appLabel = inferCookieAppLabel(slot.name, slot.cookie) || slot.name?.trim() || `Cookie #${si + 1}`
          const dotClass = !hasVal ? "bg-warning" : !slot.enabled ? "bg-destructive" : isConflictingSlot ? "bg-warning" : "bg-success"
          const pillClass = !hasVal
            ? "border-dashed border-border text-warning bg-transparent"
            : !slot.enabled
              ? "border-border/60 bg-transparent text-muted-foreground opacity-65 hover:opacity-100"
              : isConflictingSlot
                ? "border-warning/60 bg-warning/10 text-foreground hover:border-warning"
                : "border-border/80 bg-card text-foreground hover:border-primary/40 hover:text-primary"

          return (
            <button
              key={`main-slot-${si}`}
              type="button"
              title={`${slot.name || `Cookie #${si + 1}`}${slotUID ? ` · UID ${slotUID}` : ""}${slotSSOEnt ? ` (${slotSSOEnt})` : ""} · ${!hasVal ? "待填写" : slot.enabled ? "已启用" : "已禁用"}${isConflictingSlot ? " · 同终端类型冲突" : ""} · 点击管理`}
              onClick={() => onOpenCredentials(si)}
              className={`inline-flex h-6 max-w-[180px] items-center gap-1.5 rounded-md border px-2 text-[11px] font-medium transition-all @[540px]:h-[22px] ${pillClass}`}
            >
              <span className={`h-1.5 w-1.5 shrink-0 rounded-full ${dotClass}`} />
              <span className="truncate">{appLabel}</span>
              {hasMixedUIDs && slotUID && (
                <span className="shrink-0 rounded bg-warning/15 px-1 font-mono text-[9.5px] leading-[15px] text-warning">
                  {slotUID}
                </span>
              )}
              <span className="shrink-0 rounded bg-muted px-1 font-mono text-[9.5px] leading-[15px] text-muted-foreground">
                {!hasVal ? "待填" : !slot.enabled ? "停用" : `#${si + 1}`}
              </span>
            </button>
          )
        })}
        <button
          type="button"
          onClick={onAddAndScan}
          className="inline-flex h-6 items-center gap-1 rounded-md border border-dashed border-border px-2 text-[11px] font-medium text-muted-foreground transition-colors hover:border-primary/40 hover:bg-primary/10 hover:text-primary @[540px]:h-[22px]"
        >
          <Plus className="h-3 w-3" />
          添加 Cookie
        </button>
      </div>
    </div>
  )
})

export default MainAccountCard
