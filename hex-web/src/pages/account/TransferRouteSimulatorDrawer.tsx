/**
 * 按需滑出的「大号转小号 · 5 层路由模拟器」抽屉：
 * 实时基于当前内存配置（cookies + guestGroups + cookieAccountInfos + embyGroups）
 * 推演任意 Emby 用户的 P0 → P1 → P2 → P3a → P3b → P4 最终命中路径与 VIP 门禁拦截原因。
 */
import { useEffect, useMemo, useState } from "react"
import { CheckCircle2, Play, ShieldBan, SkipForward, UserCheck, Users, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import type { ConfigData } from "@/lib/config"
import type { AccountInfoData } from "@/features/account/types"
import type { EmbyUserAccount, EmbyUserGroup } from "./types"
import {
  resolveEmbyUserName,
  simulateTransferRoute,
  type GuestAccountGroup,
} from "./cookieUtils"

type TransferRouteSimulatorDrawerProps = {
  open: boolean
  onClose: () => void
  cookies: ConfigData["cookies"]
  guestGroups: GuestAccountGroup[]
  cookieAccountInfos: Record<string, AccountInfoData>
  embyUsers: EmbyUserAccount[]
  embyGroups: EmbyUserGroup[]
}

export default function TransferRouteSimulatorDrawer({
  open,
  onClose,
  cookies,
  guestGroups,
  cookieAccountInfos,
  embyUsers,
  embyGroups,
}: TransferRouteSimulatorDrawerProps) {
  const [selectedUserID, setSelectedUserID] = useState<string>("")

  useEffect(() => {
    if (!open) return
    if (!selectedUserID && embyUsers.length > 0) {
      setSelectedUserID(embyUsers[0].emby_user_id)
    }
  }, [open, selectedUserID, embyUsers])

  useEffect(() => {
    if (!open) return
    const handleKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose()
    }
    window.addEventListener("keydown", handleKey)
    return () => window.removeEventListener("keydown", handleKey)
  }, [open, onClose])

  const effectiveUserID = selectedUserID || embyUsers[0]?.emby_user_id || "__anonymous__"
  const effectiveUserName = effectiveUserID === "__anonymous__"
    ? "普通访客（示例）"
    : resolveEmbyUserName(embyUsers, effectiveUserID)

  const simulation = useMemo(() => {
    return simulateTransferRoute({
      embyUserID: effectiveUserID,
      embyUserName: effectiveUserName,
      cookies,
      guestGroups,
      cookieAccountInfos,
      embyGroups,
    })
  }, [effectiveUserID, effectiveUserName, cookies, guestGroups, cookieAccountInfos, embyGroups])

  if (!open) return null

  const verdictStyle = simulation.outcome === "guest"
    ? "border-success/35 bg-success/10 text-success"
    : simulation.outcome === "blocked"
      ? "border-destructive/35 bg-destructive/10 text-destructive"
      : "border-primary/35 bg-primary/10 text-primary"

  return (
    <div className="fixed inset-0 z-50">
      <div
        className="absolute inset-0 bg-slate-950/35 backdrop-blur-[2px] transition-opacity"
        onClick={onClose}
      />
      <aside
        role="dialog"
        aria-label="大号转小号路由模拟器"
        className="fixed inset-y-3 right-3 z-10 flex w-[min(500px,calc(100vw-24px))] flex-col overflow-hidden rounded-2xl border border-border bg-card shadow-2xl"
      >
        {/* Header */}
        <div className="flex items-center justify-between gap-3 border-b border-border/80 px-4 py-3.5">
          <div className="flex items-center gap-2.5">
            <div className="grid h-8 w-8 place-items-center rounded-lg bg-primary/12 text-primary">
              <Play className="h-4 w-4" />
            </div>
            <div>
              <div className="text-[14px] font-semibold text-foreground">大号转小号 · 路由模拟器</div>
              <div className="text-[11px] text-muted-foreground">
                按当前配置实时推演 P0 → P1 → P2 → P3a → P3b → P4 命中链路
              </div>
            </div>
          </div>
          <Button variant="ghost" size="icon-sm" onClick={onClose} aria-label="关闭模拟器">
            <X className="h-4 w-4" />
          </Button>
        </div>

        {/* Body */}
        <div className="flex-1 space-y-4 overflow-y-auto px-4 py-4">
          {/* User Selector */}
          <div className="space-y-1.5">
            <label className="text-[11.5px] font-semibold text-foreground">选择测试 Emby 用户</label>
            {embyUsers.length > 0 ? (
              <select
                value={effectiveUserID}
                onChange={e => setSelectedUserID(e.target.value)}
                className="h-8 w-full rounded-lg border border-border bg-background px-2.5 text-[12.5px] text-foreground outline-none focus:border-primary"
              >
                {embyUsers.map(u => {
                  const name = resolveEmbyUserName(embyUsers, u.emby_user_id, u.display_name, u.emby_user_name)
                  return (
                    <option key={u.emby_user_id} value={u.emby_user_id}>
                      {name}
                    </option>
                  )
                })}
                <option value="__anonymous__">未入组普通访客（对照示例）</option>
              </select>
            ) : (
              <div className="rounded-lg border border-dashed border-border bg-muted/30 px-3 py-2 text-[11.5px] text-muted-foreground">
                尚未同步 Emby 用户列表，当前以「未入组普通访客」模拟 P3b / P4 路由。
              </div>
            )}

            <div className="flex flex-wrap items-center gap-1.5 pt-0.5 text-[11px] text-muted-foreground">
              <span className="inline-flex items-center gap-1">
                <Users className="h-3 w-3" />
                所属用户组：
              </span>
              {simulation.userGroups.length > 0 ? (
                simulation.userGroups.map(g => (
                  <span key={g.id} className="rounded-md bg-muted px-1.5 py-0.5 text-[10.5px] font-medium text-foreground">
                    {g.name}
                  </span>
                ))
              ) : (
                <span>无</span>
              )}
              <span className="ml-auto">
                生效兜底：
                <strong className={simulation.effectiveFallback === "strict_no_main" ? "text-destructive" : "text-foreground"}>
                  {simulation.effectiveFallback === "strict_no_main" ? "严禁回退主号" : "自动回退主号"}
                </strong>
              </span>
            </div>
          </div>

          {/* Final Verdict Banner */}
          <div className={`rounded-xl border p-3 ${verdictStyle}`}>
            <div className="flex items-start gap-2">
              {simulation.outcome === "guest" ? (
                <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0" />
              ) : simulation.outcome === "blocked" ? (
                <ShieldBan className="mt-0.5 h-4 w-4 shrink-0" />
              ) : (
                <UserCheck className="mt-0.5 h-4 w-4 shrink-0" />
              )}
              <div className="min-w-0">
                <div className="text-[13px] font-bold">{simulation.headline}</div>
                <div className="mt-0.5 text-[11.5px] opacity-90">{simulation.summary}</div>
              </div>
            </div>
          </div>

          {/* Step-by-step Trace */}
          <div className="space-y-2">
            <div className="text-[11.5px] font-semibold text-muted-foreground">逐层匹配明细</div>
            <div className="space-y-2">
              {simulation.steps.map(step => {
                const badgeClass = step.status === "hit"
                  ? "bg-success/15 text-success border-success/30"
                  : step.status === "blocked"
                    ? "bg-destructive/15 text-destructive border-destructive/30"
                    : step.status === "skip"
                      ? "bg-warning/15 text-warning border-warning/30"
                      : "bg-muted text-muted-foreground border-border/70"

                const statusLabel = step.status === "hit"
                  ? "命中"
                  : step.status === "blocked"
                    ? "拦截"
                    : step.status === "skip"
                      ? "已跳过"
                      : "未命中"

                return (
                  <div
                    key={step.tier}
                    className={`rounded-xl border px-3 py-2.5 text-[12px] ${
                      step.status === "hit"
                        ? "border-success/35 bg-success/[0.04]"
                        : step.status === "blocked"
                          ? "border-destructive/35 bg-destructive/[0.04]"
                          : "border-border/80 bg-muted/20"
                    }`}
                  >
                    <div className="flex items-center justify-between gap-2">
                      <span className="font-semibold text-foreground">{step.title}</span>
                      <span className={`inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-[10px] font-semibold ${badgeClass}`}>
                        {step.status === "skip" && <SkipForward className="h-2.5 w-2.5" />}
                        {statusLabel}
                      </span>
                    </div>
                    <p className="mt-1 text-[11.5px] text-muted-foreground">{step.detail}</p>
                    {step.candidates && step.candidates.length > 0 && (
                      <div className="mt-1.5 flex flex-wrap gap-1">
                        {step.candidates.map(c => (
                          <span key={c} className="rounded-md bg-success/12 px-1.5 py-0.5 text-[10.5px] font-medium text-success">
                            {c}
                          </span>
                        ))}
                      </div>
                    )}
                    {step.skippedReasons && step.skippedReasons.length > 0 && (
                      <div className="mt-1.5 space-y-0.5">
                        {step.skippedReasons.map(reason => (
                          <div key={reason} className="text-[11px] text-warning">
                            • 已跳过：{reason}
                          </div>
                        ))}
                      </div>
                    )}
                  </div>
                )
              })}
            </div>
          </div>
        </div>
      </aside>
    </div>
  )
}
