/**
 * 管理员页右侧滑出式「多端 Cookie 凭据抽屉」：
 * - 统一承载主账号（全部 main_cookies）或某个访客小号分组（同 115 UID 的所有兄弟 Cookie）；
 * - 采用折叠式槽位列表（收起显 UID 掩码预览，展开编辑名称/原始 Cookie/扫码覆盖/删除），
 *   避免多条 Cookie 堆叠成大段文本框墙；
 * - 全局「同播复制」「自动签到」已上移到页面右侧策略栏，抽屉专注单账号凭据与清理策略。
 */
import { useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState, type Ref } from "react"
import { ChevronDown, ChevronUp, Loader2, Plus, QrCode, RefreshCw, Trash2, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { Textarea } from "@/components/ui/textarea"
import Account115Avatar from "@/features/account/Account115Avatar"
import type { AccountInfoData } from "@/features/account/types"
import { formatSize, type ConfigData, type CookieEntry } from "@/lib/config"
import GuestCleanupRange from "./GuestCleanupRange"
import {
  classify115VipStatus,
  extract115UserID,
  getCookieInfoKey,
  getCookieLabel,
  inferCookieAppLabel,
  isSlotActive,
  maskCookiePreview,
  resolveAccountInfoForIndices,
} from "./cookieUtils"
import type { CookieType, CredentialsTarget } from "./types"

export type CredentialsDialogHandle = {
  open: (target: CredentialsTarget) => void
  onCookieRemoved: (type: CookieType, index: number) => void
}

type CredentialsDialogProps = {
  cookies: ConfigData["cookies"]
  cookieAccountInfos: Record<string, AccountInfoData>
  loadingCookieInfo: Record<string, boolean>
  onFetchInfo: (type: CookieType, index: number, force?: boolean) => void
  onUpdateCookie: <K extends keyof CookieEntry>(type: CookieType, index: number, field: K, value: CookieEntry[K]) => void
  onAddCookie: (type: CookieType, templateEntry?: CookieEntry) => number
  onRemoveCookie: (type: CookieType, index: number) => void
  onScanReplace: (type: CookieType, index: number, usedApps: string[], title: string) => void
  onScanAppend: (type: CookieType, usedApps: string[], title: string, templateEntry?: CookieEntry) => void
  onGuestCleanupToggle: (indices: number[], enabled: boolean) => void
  onGuestCleanupLowChange: (indices: number[], value: number) => void
  onGuestCleanupHighChange: (indices: number[], value: number) => void
  ref?: Ref<CredentialsDialogHandle>
}

export default function CredentialsDialog({
  cookies,
  cookieAccountInfos,
  loadingCookieInfo,
  onFetchInfo,
  onUpdateCookie,
  onAddCookie,
  onRemoveCookie,
  onScanReplace,
  onScanAppend,
  onGuestCleanupToggle,
  onGuestCleanupLowChange,
  onGuestCleanupHighChange,
  ref,
}: CredentialsDialogProps) {
  const [target, setTarget] = useState<CredentialsTarget | null>(null)
  const [expandedIndex, setExpandedIndex] = useState<number>(-1)
  const [draftIndices, setDraftIndices] = useState<number[]>([])
  const targetRef = useRef<CredentialsTarget | null>(null)
  const draftIndicesRef = useRef<number[]>([])
  const liveCookiesRef = useRef(cookies)

  useEffect(() => {
    liveCookiesRef.current = cookies
  }, [cookies])

  const closeDrawer = useCallback(() => {
    targetRef.current = null
    draftIndicesRef.current = []
    setTarget(null)
    setDraftIndices([])
  }, [])

  useImperativeHandle(ref, () => ({
    open: (next: CredentialsTarget) => {
      targetRef.current = next
      draftIndicesRef.current = []
      setTarget(next)
      setDraftIndices([])
      setExpandedIndex(next.expandedIndex ?? next.index)
    },
    onCookieRemoved: (type: CookieType, index: number) => {
      const prevList = liveCookiesRef.current[type]
      const nextList = prevList.filter((_, i) => i !== index)
      liveCookiesRef.current = { ...liveCookiesRef.current, [type]: nextList }

      const prevTarget = targetRef.current
      if (!prevTarget || prevTarget.type !== type) return

      if (type === "main_cookies") {
        const nextTarget = nextList.length <= 0 ? null : { ...prevTarget, index: 0 }
        targetRef.current = nextTarget
        setTarget(nextTarget)
      } else {
        const anchor = prevList[prevTarget.index]
        const anchorUid = anchor ? extract115UserID(anchor.cookie) : ""
        const nextDrafts = draftIndicesRef.current
          .filter(i => i !== index)
          .map(i => (i > index ? i - 1 : i))

        let nextTarget: CredentialsTarget | null
        if (prevTarget.index === index) {
          let reanchorIdx = -1
          if (anchorUid) {
            reanchorIdx = nextList.findIndex(entry => extract115UserID(entry.cookie) === anchorUid)
          }
          if (reanchorIdx === -1) {
            reanchorIdx = nextDrafts.find(i => i >= 0 && i < nextList.length) ?? -1
          }
          nextTarget = reanchorIdx >= 0 ? { ...prevTarget, index: reanchorIdx } : null
        } else if (prevTarget.index > index) {
          nextTarget = { ...prevTarget, index: prevTarget.index - 1 }
        } else {
          nextTarget = prevTarget
        }

        targetRef.current = nextTarget
        draftIndicesRef.current = nextTarget ? nextDrafts : []
        setTarget(nextTarget)
        setDraftIndices(draftIndicesRef.current)
      }

      setExpandedIndex(prev => {
        if (prev === index) return -1
        if (prev > index) return prev - 1
        return prev
      })
    },
  }), [])

  useEffect(() => {
    if (!target) return
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") closeDrawer()
    }
    window.addEventListener("keydown", handleKeyDown)
    return () => window.removeEventListener("keydown", handleKeyDown)
  }, [closeDrawer, target])

  const slotItems = useMemo(() => {
    if (!target) return []
    const list = cookies[target.type]
    if (target.type === "main_cookies") {
      return list.map((entry, index) => ({ index, entry }))
    }
    const anchor = list[target.index]
    if (!anchor) return []
    const uid = extract115UserID(anchor.cookie)
    const draftSet = new Set(draftIndices)
    if (!uid) {
      return list
        .map((entry, index) => ({ index, entry }))
        .filter(item => item.index === target.index || draftSet.has(item.index))
    }
    return list
      .map((entry, index) => ({ index, entry }))
      .filter(item => {
        const itemUid = extract115UserID(item.entry.cookie)
        return itemUid === uid || (draftSet.has(item.index) && !itemUid)
      })
  }, [cookies, draftIndices, target])

  if (!target || slotItems.length === 0) return null

  const primary = slotItems[0].entry
  const indices = slotItems.map(item => item.index)
  const info = resolveAccountInfoForIndices(target.type, indices, cookieAccountInfos, cookies[target.type])
  const anyLoading = indices.some(idx => Boolean(loadingCookieInfo[getCookieInfoKey(target.type, idx)]))
  const activeSlots = slotItems.filter(item => isSlotActive(item.entry))
  const refreshIdx = activeSlots[0]?.index ?? slotItems[0].index
  const accountTitle = primary.name?.trim() || info?.user_name || (target.type === "main_cookies" ? "管理员主账号" : `访客小号 #${target.index + 1}`)
  const usedApps = slotItems
    .map(item => inferCookieAppLabel(item.entry.name, item.entry.cookie))
    .filter(Boolean)

  const vip = target.type === "guest_cookies" ? classify115VipStatus(info) : null
  const pct = info && info.total_size > 0 ? Math.min((info.used_size / info.total_size) * 100, 100) : 0
  const barTone = pct >= 88 ? "bg-destructive" : pct >= 72 ? "bg-warning" : "bg-gradient-to-r from-primary to-teal-500"
  const pctTone = pct >= 88 ? "text-destructive" : pct >= 72 ? "text-warning" : "text-teal-600 dark:text-teal-400"

  const handleManualAdd = () => {
    const newIndex = onAddCookie(target.type, target.type === "guest_cookies" ? primary : undefined)
    if (target.type === "guest_cookies" && !draftIndicesRef.current.includes(newIndex)) {
      const nextDrafts = [...draftIndicesRef.current, newIndex]
      draftIndicesRef.current = nextDrafts
      setDraftIndices(nextDrafts)
    }
    setExpandedIndex(newIndex)
  }

  const handleScanAppend = () => {
    const type = target.type
    const template = type === "guest_cookies" ? primary : undefined
    closeDrawer()
    onScanAppend(type, usedApps, `为「${accountTitle}」扫码新增终端 Cookie`, template)
  }

  const handleScanReplace = (slotIndex: number, slotLabel: string) => {
    const type = target.type
    closeDrawer()
    onScanReplace(type, slotIndex, usedApps, `扫码覆盖 · ${slotLabel}`)
  }

  return (
    <div className="fixed inset-0 z-50">
      {/* Backdrop */}
      <div
        className="absolute inset-0 bg-slate-950/35 backdrop-blur-[2px] transition-opacity"
        onClick={closeDrawer}
      />

      {/* Slide-over Panel */}
      <aside
        role="dialog"
        aria-label="账号凭据与多端 Cookie 管理"
        className="fixed inset-y-3 right-3 z-10 flex w-[min(510px,calc(100vw-24px))] flex-col overflow-hidden rounded-2xl border border-border bg-card shadow-2xl"
      >
        {/* Header */}
        <div className="flex items-center justify-between gap-3 border-b border-border/80 px-4 py-3.5">
          <div className="flex min-w-0 items-center gap-2.5">
            <Account115Avatar
              face={info?.face}
              uid={info?.user_id || slotItems.map(item => extract115UserID(item.entry.cookie)).find(Boolean)}
              className="h-8 w-8 shrink-0 rounded-lg border border-border/60 object-cover"
              fallback={
                <div className="grid h-8 w-8 shrink-0 place-items-center rounded-lg bg-primary text-xs font-bold text-primary-foreground">
                  {target.type === "main_cookies" ? "115" : accountTitle.slice(0, 1)}
                </div>
              }
            />
            <div className="min-w-0">
              <div className="truncate text-[14.5px] font-semibold text-foreground">{accountTitle}</div>
              <div className="text-[11px] text-muted-foreground tabular-nums">
                {target.type === "main_cookies" ? "管理员主账号" : "访客转存小号"} · 共 {slotItems.length} 条 Cookie（{activeSlots.length} 条在线）
              </div>
            </div>
          </div>
          <Button variant="ghost" size="icon-sm" onClick={closeDrawer} aria-label="关闭抽屉">
            <X className="h-4 w-4" />
          </Button>
        </div>

        {/* Scrollable Body */}
        <div className="flex-1 space-y-4 overflow-y-auto px-4 py-4">
          {/* Capacity Overview */}
          <div>
            {info ? (
              <div className="space-y-2 rounded-xl bg-muted/40 p-3">
                <div className="flex items-center justify-between gap-2 text-xs">
                  <div className="flex min-w-0 items-center gap-1.5">
                    <span className="truncate font-semibold text-foreground">{info.user_name || "已登录"}</span>
                    {info.level_name && (
                      <span
                        className={`rounded-full px-1.5 py-0.5 text-[10px] font-semibold ${
                          vip && !vip.playable
                            ? "bg-destructive/12 text-destructive"
                            : vip?.kind === "vip_expiring"
                              ? "bg-warning/15 text-warning"
                              : "bg-primary/10 text-primary"
                        }`}
                      >
                        {vip ? vip.label : info.level_name}
                      </span>
                    )}
                  </div>
                  <div className="flex shrink-0 items-center gap-2 tabular-nums">
                    <span className={`font-semibold ${pctTone}`}>
                      {formatSize(info.used_size)} / {formatSize(info.total_size)} ({pct.toFixed(1)}%)
                    </span>
                    <Button
                      variant="ghost"
                      size="icon-sm"
                      className="h-6 w-6"
                      disabled={anyLoading}
                      onClick={() => onFetchInfo(target.type, refreshIdx, true)}
                      title="刷新容量"
                    >
                      {anyLoading ? <Loader2 className="h-3 w-3 animate-spin" /> : <RefreshCw className="h-3 w-3" />}
                    </Button>
                  </div>
                </div>
                <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
                  <div className={`h-full rounded-full transition-all ${barTone}`} style={{ width: `${pct}%` }} />
                </div>
              </div>
            ) : (
              <div className="flex items-center justify-between gap-2 rounded-xl border border-dashed border-border bg-muted/20 px-3 py-2.5 text-xs text-muted-foreground">
                <span>尚未拉取该账号的 115 容量信息</span>
                <Button
                  variant="outline"
                  size="xs"
                  disabled={anyLoading}
                  onClick={() => onFetchInfo(target.type, refreshIdx, true)}
                  className="bg-card"
                >
                  {anyLoading ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="h-3.5 w-3.5" />}
                  立即获取
                </Button>
              </div>
            )}
          </div>

          {/* Guest Cleanup Section */}
          {target.type === "guest_cookies" && (
            <div className="space-y-2 border-t border-border/70 pt-4">
              <div className="flex items-center justify-between gap-3">
                <div>
                  <h4 className="text-[13px] font-semibold text-foreground">空间达量自动清理</h4>
                  <p className="text-[11px] text-muted-foreground">
                    达到 {primary.guest_cleanup_high ?? 90}% 后删除该账号 Lux 目录中最早文件，清理至 {primary.guest_cleanup_low ?? 70}%。
                  </p>
                </div>
                <Switch
                  checked={Boolean(primary.guest_cleanup_enabled)}
                  onCheckedChange={v => onGuestCleanupToggle(indices, v)}
                />
              </div>
              <GuestCleanupRange
                entry={primary}
                onLowChange={value => onGuestCleanupLowChange(indices, value)}
                onHighChange={value => onGuestCleanupHighChange(indices, value)}
              />
            </div>
          )}

          {/* Multi-Cookie Accordion List */}
          <div className="space-y-2.5 border-t border-border/70 pt-4">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div>
                <h4 className="text-[13px] font-semibold text-foreground tabular-nums">
                  多端 Cookie 凭据池 ({activeSlots.length}/{slotItems.length})
                </h4>
                <p className="text-[11px] text-muted-foreground">
                  同一账号可配置多个不同终端 Cookie 自动轮询，降低风控概率
                </p>
              </div>
              <div className="flex items-center gap-1.5">
                <Button variant="outline" size="xs" onClick={handleManualAdd} className="h-7 bg-background/60 px-2 text-[11px]">
                  <Plus className="h-3 w-3" />
                  手动加条
                </Button>
                <Button variant="outline" size="xs" onClick={handleScanAppend} className="h-7 border-primary/30 bg-primary/10 px-2 text-[11px] text-primary hover:bg-primary/15">
                  <QrCode className="h-3 w-3" />
                  扫码加端
                </Button>
              </div>
            </div>

            <div className="space-y-2">
              {slotItems.map(({ index: slotIdx, entry: slot }, order) => {
                const isOpen = expandedIndex === slotIdx
                const hasVal = Boolean(slot.cookie?.trim())
                const appLabel = inferCookieAppLabel(slot.name, slot.cookie) || "自定义"
                const slotLabel = getCookieLabel(target.type, slotIdx, slot)

                return (
                  <div
                    key={getCookieInfoKey(target.type, slotIdx)}
                    className={`overflow-hidden rounded-xl border transition-colors ${
                      !slot.enabled
                        ? "border-destructive/35 bg-destructive/5"
                        : isOpen
                          ? "border-primary/35 bg-background/80 shadow-xs"
                          : "border-border/70 bg-muted/30"
                    }`}
                  >
                    <div
                      onClick={() => setExpandedIndex(isOpen ? -1 : slotIdx)}
                      className="flex cursor-pointer items-center justify-between gap-2 px-3 py-2"
                    >
                      <div className="flex min-w-0 flex-1 items-center gap-1.5">
                        <span className="font-mono text-[11px] text-muted-foreground">#{order + 1}</span>
                        <span className="shrink-0 rounded-full bg-card px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground">
                          {appLabel}
                        </span>
                        <span className="truncate text-[12.5px] font-semibold text-foreground">{slotLabel}</span>
                        <span className={`shrink-0 rounded-full px-1.5 py-0.5 text-[10px] font-semibold ${
                          !hasVal
                            ? "bg-warning/12 text-warning"
                            : slot.enabled
                              ? "bg-success/12 text-success"
                              : "bg-destructive/12 text-destructive"
                        }`}>
                          {!hasVal ? "待填" : slot.enabled ? "在线" : "禁用"}
                        </span>
                      </div>
                      <div className="flex shrink-0 items-center gap-1.5" onClick={e => e.stopPropagation()}>
                        <Switch
                          checked={slot.enabled}
                          onCheckedChange={v => onUpdateCookie(target.type, slotIdx, "enabled", v)}
                          className="scale-90"
                        />
                        <button
                          type="button"
                          onClick={() => setExpandedIndex(isOpen ? -1 : slotIdx)}
                          className="grid h-6 w-6 place-items-center rounded-md text-muted-foreground hover:bg-muted hover:text-foreground"
                          aria-label={isOpen ? "收起" : "展开"}
                        >
                          {isOpen ? <ChevronUp className="h-3.5 w-3.5" /> : <ChevronDown className="h-3.5 w-3.5" />}
                        </button>
                      </div>
                    </div>

                    {!isOpen ? (
                      <div className="flex items-center justify-between gap-2 px-3 pb-2 text-[11px] text-muted-foreground">
                        <span className="truncate font-mono">{maskCookiePreview(slot.cookie)}</span>
                        <button
                          type="button"
                          onClick={() => setExpandedIndex(slotIdx)}
                          className="shrink-0 font-medium text-primary hover:underline"
                        >
                          展开编辑
                        </button>
                      </div>
                    ) : (
                      <div className="space-y-2.5 border-t border-border/70 px-3 py-2.5">
                        <div className="space-y-1">
                          <label className="text-[11px] font-medium text-muted-foreground">槽位备注名（建议含终端标识，如 QAndroid / TV）</label>
                          <Input
                            value={slot.name}
                            onChange={e => onUpdateCookie(target.type, slotIdx, "name", e.target.value)}
                            placeholder={`例如：${accountTitle} QAndroid`}
                            className="h-8 text-xs"
                          />
                        </div>
                        <div className="space-y-1">
                          <label className="text-[11px] font-medium text-muted-foreground">115 Cookie 凭据</label>
                          <Textarea
                            value={slot.cookie}
                            onChange={e => onUpdateCookie(target.type, slotIdx, "cookie", e.target.value)}
                            placeholder="从浏览器开发者工具复制 115 Cookie（UID=...; CID=...; SEID=...），或点击下方扫码覆盖"
                            className="min-h-[64px] font-mono text-[11px]"
                          />
                        </div>
                        <div className="flex items-center justify-between gap-2">
                          <Button
                            variant="outline"
                            size="xs"
                            onClick={() => handleScanReplace(slotIdx, slotLabel)}
                            className="h-7 border-primary/30 bg-primary/10 px-2.5 text-[11px] text-primary hover:bg-primary/15"
                          >
                            <QrCode className="h-3.5 w-3.5" />
                            扫码覆盖此 Cookie
                          </Button>
                          <Button
                            variant="ghost"
                            size="xs"
                            onClick={() => onRemoveCookie(target.type, slotIdx)}
                            className="h-7 text-[11px] text-destructive hover:bg-destructive/10 hover:text-destructive"
                          >
                            <Trash2 className="h-3.5 w-3.5" />
                            删除此条
                          </Button>
                        </div>
                      </div>
                    )}
                  </div>
                )
              })}
            </div>
          </div>
        </div>

        {/* Footer */}
        <div className="flex items-center justify-between border-t border-border/80 bg-muted/30 px-4 py-2.5">
          <span className="text-[11px] text-muted-foreground">所有改动将自动进入保存队列</span>
          <Button size="xs" onClick={closeDrawer}>
            完成
          </Button>
        </div>
      </aside>
    </div>
  )
}
