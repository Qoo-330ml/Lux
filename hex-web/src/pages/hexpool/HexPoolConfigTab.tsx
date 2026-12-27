import { useState, type Dispatch, type SetStateAction } from "react"
import {
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Folder,
  KeyRound,
  RefreshCw,
  ShieldCheck,
  SlidersHorizontal,
  UserPlus,
} from "lucide-react"
import { cn } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Badge } from "@/components/ui/badge"
import { Switch } from "@/components/ui/switch"
import {
  formatTime,
  resolveAccount115Value,
  type Account115,
  type HexPoolConfig,
  type HexPoolStatus,
  type ShareScope,
} from "./hexPoolTypes"

type HexPoolConfigTabProps = {
  cfg: HexPoolConfig
  setCfg: Dispatch<SetStateAction<HexPoolConfig>>
  status: HexPoolStatus | null
  accounts115: Account115[]
  shareScopes: ShareScope[]
  excludedScopes: ShareScope[]
  isJoined: boolean
  saving: boolean
  joining: boolean
  syncing: boolean
  onSyncPublish: () => void
  onSaveConfig: () => void
  onApplyJoin: (note: string) => Promise<void>
  onCheckApproval: () => Promise<boolean>
  onInviteRegister: (code: string) => Promise<boolean>
}

const MIN_SIZE_PRESETS = [
  { label: "不限", mb: 0 },
  { label: "50 MB", mb: 50 },
  { label: "100 MB（推荐）", mb: 100 },
  { label: "300 MB", mb: 300 },
]

export function HexPoolConfigTab({
  cfg,
  setCfg,
  status,
  accounts115,
  shareScopes,
  excludedScopes,
  isJoined,
  saving,
  joining,
  syncing,
  onSyncPublish,
  onSaveConfig,
  onApplyJoin,
  onCheckApproval,
  onInviteRegister,
}: HexPoolConfigTabProps) {
  const [joinMethod, setJoinMethod] = useState<"invite" | "apply">("invite")
  const [showRejoin, setShowRejoin] = useState(false)
  const [showShareScopes, setShowShareScopes] = useState(false)
  const [showAdvanced, setShowAdvanced] = useState(false)
  const [applyNote, setApplyNote] = useState("")
  const [inviteCode, setInviteCode] = useState("")

  const resolvedReceiveDriver = resolveAccount115Value(accounts115, cfg.receive_driver)
  const hasUnmatchedReceiveDriver =
    resolvedReceiveDriver !== "" && !accounts115.some(a => a.name === resolvedReceiveDriver)
  const showAccountPicker = accounts115.length > 1 || Boolean(cfg.receive_driver)

  const handleInviteSubmit = async () => {
    const ok = await onInviteRegister(inviteCode)
    if (ok) {
      setInviteCode("")
      setShowRejoin(false)
    }
  }

  const handleCheckSubmit = async () => {
    const activated = await onCheckApproval()
    if (activated) setShowRejoin(false)
  }

  return (
    <Card className="max-w-2xl">
      <CardHeader className="pb-3">
        <CardTitle className="text-sm">HexPool 设置</CardTitle>
        <CardDescription className="text-xs">
          默认走 WebSocket 反向连接，家宽无需公网 IP；限流与风控已内置安全默认值。
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4 text-xs">
        {/* Master Enable */}
        <div className="flex items-center justify-between gap-3 rounded-md border border-border px-3 py-2.5">
          <div className="min-w-0 flex-1">
            <div className="font-medium">启用 HexPool</div>
            <div className="text-[11px] text-muted-foreground break-words">
              {isJoined ? `当前节点：${cfg.node_name || cfg.node_id}` : "接入网关后即可启用"}
            </div>
          </div>
          <Switch checked={cfg.enabled} onCheckedChange={v => setCfg(prev => ({ ...prev, enabled: v }))} />
        </div>

        {/* Gateway Connection & Onboarding */}
        <div className="space-y-3 rounded-md border border-border p-3.5">
          <div className="flex items-center justify-between">
            <span className="font-medium">网关接入</span>
            {isJoined && (
              <button
                type="button"
                className="text-[11px] text-primary hover:underline"
                onClick={() => setShowRejoin(prev => !prev)}
              >
                {showRejoin ? "收起重新加入" : "更换网关 / 重新加入"}
              </button>
            )}
          </div>

          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1">
              <label className="text-muted-foreground">网关地址</label>
              <Input
                value={cfg.pool_url}
                onChange={e => setCfg(prev => ({ ...prev, pool_url: e.target.value }))}
                placeholder="https://pool.example.com"
              />
            </div>
            <div className="space-y-1">
              <label className="text-muted-foreground">节点昵称</label>
              <Input
                value={cfg.node_name}
                onChange={e => setCfg(prev => ({ ...prev, node_name: e.target.value }))}
                placeholder="例如：MyNAS"
              />
            </div>
          </div>

          {(!isJoined || showRejoin) && (
            <div className="space-y-2.5 rounded-md bg-muted/30 p-3">
              <div className="flex items-center gap-1.5">
                <button
                  type="button"
                  onClick={() => setJoinMethod("invite")}
                  className={cn(
                    "inline-flex items-center gap-1 rounded px-2.5 py-1 text-xs font-medium transition-colors",
                    joinMethod === "invite" ? "bg-background text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground"
                  )}
                >
                  <KeyRound className="h-3 w-3" /> 邀请码加入
                </button>
                <button
                  type="button"
                  onClick={() => setJoinMethod("apply")}
                  className={cn(
                    "inline-flex items-center gap-1 rounded px-2.5 py-1 text-xs font-medium transition-colors",
                    joinMethod === "apply" ? "bg-background text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground"
                  )}
                >
                  <UserPlus className="h-3 w-3" /> 申请审批
                </button>
              </div>

              {joinMethod === "invite" ? (
                <div className="flex gap-2">
                  <Input
                    value={inviteCode}
                    onChange={e => setInviteCode(e.target.value)}
                    placeholder="输入邀请码 HP-XXXXXXXXXXXX"
                  />
                  <Button size="sm" onClick={() => void handleInviteSubmit()} disabled={joining || !cfg.pool_url || !inviteCode.trim()}>
                    加入
                  </Button>
                </div>
              ) : (
                <div className="space-y-2">
                  <Input
                    value={applyNote}
                    onChange={e => setApplyNote(e.target.value)}
                    placeholder="备注（可选，例如：我的家庭 NAS）"
                  />
                  <div className="flex flex-wrap gap-2">
                    <Button size="sm" variant="secondary" onClick={() => void onApplyJoin(applyNote)} disabled={joining || !cfg.pool_url}>
                      提交申请
                    </Button>
                    {cfg.node_id && (
                      <Button size="sm" variant="outline" onClick={() => void handleCheckSubmit()} disabled={joining}>
                        <CheckCircle2 className="mr-1.5 h-3.5 w-3.5" />
                        检查审批状态
                      </Button>
                    )}
                  </div>
                </div>
              )}
            </div>
          )}
        </div>

        {/* Core Receive Account & Behavior */}
        {showAccountPicker && (
          <div className="space-y-1">
            <label className="text-muted-foreground">接收 115 账号</label>
            <select
              value={resolvedReceiveDriver}
              onChange={e => setCfg(prev => ({ ...prev, receive_driver: e.target.value }))}
              className="h-9 w-full rounded-md border border-input bg-background px-2.5 text-xs"
            >
              <option value="">默认主 115 账号</option>
              {accounts115.map(a => (
                <option key={a.id} value={a.name}>
                  {a.name}（{a.role === "admin" ? "管理员" : a.role === "guest" ? "访客" : a.role}）
                </option>
              ))}
              {hasUnmatchedReceiveDriver && (
                <option value={resolvedReceiveDriver}>{resolvedReceiveDriver}（未匹配到已启用账号）</option>
              )}
            </select>
          </div>
        )}

        <div className="space-y-2">
          <div className="flex items-center justify-between gap-3 rounded-md border border-border px-3 py-2">
            <div className="min-w-0 flex-1">
              <div className="font-medium">入盘后自动整理 / 生成 STRM</div>
              <div className="text-[11px] text-muted-foreground">接收目录命中整理任务时自动触发整理</div>
            </div>
            <Switch checked={cfg.auto_pipeline} onCheckedChange={v => setCfg(prev => ({ ...prev, auto_pipeline: v }))} />
          </div>
        </div>

        {/* Sharing Status & Sync (Reuses STRM scans automatically) */}
        <div className="space-y-2.5 rounded-md border border-border p-3.5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="min-w-0 flex-1">
              <div className="font-medium">共享范围（自动复用 STRM 同步）</div>
              <div className="text-[11px] text-muted-foreground">
                已纳入 {shareScopes.length} 个 115 STRM 目录
                {excludedScopes.length > 0 ? `（已排除 ${excludedScopes.length} 个任务）` : ""}
                {" · "}已共享 {(status?.published_count ?? 0).toLocaleString("zh-CN")} 个文件；PickCode 始终留在本地
              </div>
            </div>
            <Button size="sm" variant="outline" onClick={onSyncPublish} disabled={syncing}>
              <RefreshCw className={cn("mr-1.5 h-3.5 w-3.5", syncing && "animate-spin")} />
              {syncing ? "同步中..." : "立即同步"}
            </Button>
          </div>

          {status?.last_sync_at && (
            <div className="flex flex-wrap items-center gap-2 text-[11px] text-muted-foreground">
              <span>上次同步：{formatTime(status.last_sync_at)}</span>
              {status.last_sync_summary && (
                <span>（扫描 {status.last_sync_summary.scanned} · 上报 {status.last_sync_summary.upserted}）</span>
              )}
              {status.last_sync_error && <span className="text-destructive">异常：{status.last_sync_error}</span>}
            </div>
          )}

          {/* Sharing Filter & Media Purity Gates */}
          <div className="space-y-3 border-t border-border/60 pt-3">
            <div className="flex items-center gap-1.5 font-medium text-foreground">
              <ShieldCheck className="h-3.5 w-3.5 text-primary" />
              <span>共享过滤与纯净度门控</span>
            </div>

            <div className="space-y-1.5">
              <label className="text-muted-foreground">排除目录名或路径前缀（每行一个）</label>
              <textarea
                rows={3}
                value={(cfg.exclude_dirs ?? []).join("\n")}
                onChange={e => {
                  const raw = e.target.value
                  setCfg(prev => ({
                    ...prev,
                    exclude_dirs: raw === "" ? [] : raw.split(/\r?\n/),
                  }))
                }}
                onBlur={() => {
                  setCfg(prev => ({
                    ...prev,
                    exclude_dirs: (prev.exclude_dirs ?? []).map(v => v.trim()).filter(Boolean),
                  }))
                }}
                placeholder={"私密\n学习课程\nBDMV\n/影音/私人录像"}
                className="w-full rounded-md border border-input bg-background px-2.5 py-2 font-mono text-xs text-foreground placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              />
              <div className="text-[11px] text-muted-foreground">
                支持目录名（如 <span className="font-mono">私密</span>、<span className="font-mono">课程</span>）或绝对路径前缀（如 <span className="font-mono">/影音/私人录像</span>）；保存后自动下架该目录已上报记录。如需整项排除，也可在 STRM 任务「高级选项」中关闭「加入 HexPool 共享池」。
              </div>
            </div>

            <div className="space-y-1.5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <label className="text-muted-foreground">最小入池文件体积（MB，0 表示不限）</label>
                <div className="flex flex-wrap items-center gap-1">
                  {MIN_SIZE_PRESETS.map(p => (
                    <button
                      key={p.mb}
                      type="button"
                      onClick={() => setCfg(prev => ({ ...prev, min_file_size_mb: p.mb }))}
                      className={cn(
                        "rounded border px-2 py-0.5 text-[11px] transition-colors",
                        (cfg.min_file_size_mb ?? 0) === p.mb
                          ? "border-primary bg-primary/10 font-medium text-primary"
                          : "border-border text-muted-foreground hover:text-foreground"
                      )}
                    >
                      {p.label}
                    </button>
                  ))}
                </div>
              </div>
              <Input
                type="number"
                min={0}
                value={cfg.min_file_size_mb ?? 0}
                onChange={e => setCfg(prev => ({ ...prev, min_file_size_mb: Math.max(0, Number(e.target.value) || 0) }))}
                className="max-w-[180px] font-mono"
              />
            </div>

            <div className="divide-y divide-border rounded-md border border-border bg-muted/15">
              <label className="flex cursor-pointer items-center justify-between gap-3 px-3 py-2">
                <div className="min-w-0 flex-1">
                  <div className="font-medium text-foreground">排除样片 / 预告片 / 蓝光杂项</div>
                  <div className="text-[11px] text-muted-foreground">
                    自动过滤 Sample、Trailer、Extras、Featurettes、BDMV 等非正片碎片
                  </div>
                </div>
                <Switch
                  checked={Boolean(cfg.exclude_samples)}
                  onCheckedChange={v => setCfg(prev => ({ ...prev, exclude_samples: v }))}
                />
              </label>
              <label className="flex cursor-pointer items-center justify-between gap-3 px-3 py-2">
                <div className="min-w-0 flex-1">
                  <div className="font-medium text-foreground">仅共享可识别影视资源</div>
                  <div className="text-[11px] text-muted-foreground">
                    仅入池符合电影/剧集命名规范或已关联整理器 TMDB 记录的文件，自动拦截个人录像、手机视频、录屏与网课
                  </div>
                </div>
                <Switch
                  checked={Boolean(cfg.only_recognized_media)}
                  onCheckedChange={v => setCfg(prev => ({ ...prev, only_recognized_media: v }))}
                />
              </label>
            </div>
          </div>

          <div className="border-t border-border/60 pt-2">
            <button
              type="button"
              onClick={() => setShowShareScopes(prev => !prev)}
              className="flex w-full items-center justify-between gap-2 rounded-md px-1.5 py-1 text-xs font-medium text-muted-foreground hover:bg-muted/50 hover:text-foreground"
            >
              <span className="inline-flex min-w-0 items-center gap-1.5 truncate">
                {showShareScopes ? <ChevronDown className="h-3.5 w-3.5 shrink-0" /> : <ChevronRight className="h-3.5 w-3.5 shrink-0" />}
                <span className="truncate">查看生效目录</span>
              </span>
              <span className="shrink-0 text-[11px] font-normal">
                {showShareScopes ? "收起" : "展开"}
              </span>
            </button>

            {showShareScopes && (
              <div className="mt-2.5">
                {shareScopes.length === 0 && excludedScopes.length === 0 ? (
                  <p className="text-muted-foreground">
                    暂未检测到已配置路径的 115 STRM 任务。前往 STRM 任务配置 115 目录后，将自动纳入 HexPool 共享范围。
                  </p>
                ) : (
                  <div className="space-y-1.5">
                    {shareScopes.map(scope => (
                      <div
                        key={`inc:${scope.task_index}:${scope.driver_name}:${scope.path}`}
                        className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-border bg-muted/20 px-2.5 py-1.5"
                      >
                        <div className="flex min-w-0 items-center gap-2">
                          <Folder className="h-3.5 w-3.5 shrink-0 text-amber-500" />
                          <span className="min-w-0 break-all font-mono text-xs text-foreground">{scope.path}</span>
                        </div>
                        <div className="flex flex-wrap items-center gap-1.5">
                          <Badge variant="outline">{scope.task_name}</Badge>
                          <Badge variant="default">{scope.driver_name || "默认主 115 账号"}</Badge>
                          {!scope.task_enabled && (
                            <Badge variant="outline">STRM 已暂停（仍共享）</Badge>
                          )}
                        </div>
                      </div>
                    ))}
                    {excludedScopes.map(scope => (
                      <div
                        key={`exc:${scope.task_index}:${scope.driver_name}:${scope.path}`}
                        className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-dashed border-border bg-muted/10 px-2.5 py-1.5 opacity-75"
                      >
                        <div className="flex min-w-0 items-center gap-2">
                          <Folder className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
                          <span className="min-w-0 break-all font-mono text-xs text-muted-foreground line-through">{scope.path}</span>
                        </div>
                        <div className="flex flex-wrap items-center gap-1.5">
                          <Badge variant="outline">{scope.task_name}</Badge>
                          <Badge variant="outline">已排除共享</Badge>
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            )}
          </div>
        </div>

        {/* Collapsible Advanced Settings */}
        <div className="border-t border-border pt-3">
          <button
            type="button"
            onClick={() => setShowAdvanced(prev => !prev)}
            className="flex w-full items-center justify-between rounded-md px-2 py-1.5 text-xs font-medium text-muted-foreground hover:bg-muted/50 hover:text-foreground"
          >
            <span className="inline-flex items-center gap-1.5">
              <SlidersHorizontal className="h-3.5 w-3.5" />
              高级设置（限流 / Webhook）
            </span>
            {showAdvanced ? <ChevronDown className="h-3.5 w-3.5" /> : <ChevronRight className="h-3.5 w-3.5" />}
          </button>

          {showAdvanced && (
            <div className="mt-3 space-y-3 rounded-md border border-border bg-muted/20 p-3">
              <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
                <div className="space-y-1">
                  <label className="text-muted-foreground">最大 QPS</label>
                  <Input
                    type="number"
                    step="0.1"
                    value={cfg.assist_max_qps}
                    onChange={e => setCfg(prev => ({ ...prev, assist_max_qps: Number(e.target.value) }))}
                  />
                </div>
                <div className="space-y-1">
                  <label className="text-muted-foreground">每小时上限</label>
                  <Input
                    type="number"
                    value={cfg.assist_max_per_hour}
                    onChange={e => setCfg(prev => ({ ...prev, assist_max_per_hour: Number(e.target.value) }))}
                  />
                </div>
                <div className="space-y-1">
                  <label className="text-muted-foreground">每日上限</label>
                  <Input
                    type="number"
                    value={cfg.assist_max_per_day}
                    onChange={e => setCfg(prev => ({ ...prev, assist_max_per_day: Number(e.target.value) }))}
                  />
                </div>
                <div className="space-y-1">
                  <label className="text-muted-foreground">并发上限</label>
                  <Input
                    type="number"
                    value={cfg.assist_max_concurrency}
                    onChange={e => setCfg(prev => ({ ...prev, assist_max_concurrency: Number(e.target.value) }))}
                  />
                </div>
              </div>

              <div className="grid gap-2 sm:grid-cols-2">
                <div className="space-y-1">
                  <label className="text-muted-foreground">公网回调 URL（可选）</label>
                  <Input
                    value={cfg.callback_url}
                    onChange={e => setCfg(prev => ({ ...prev, callback_url: e.target.value }))}
                    placeholder="留空使用纯 WS 连接"
                  />
                </div>
                <div className="space-y-1">
                  <label className="text-muted-foreground">Webhook Secret</label>
                  <Input
                    type="password"
                    value={cfg.callback_secret}
                    onChange={e => setCfg(prev => ({ ...prev, callback_secret: e.target.value }))}
                    placeholder="留空禁用"
                  />
                </div>
              </div>
            </div>
          )}
        </div>

        <div className="flex justify-end pt-1">
          <Button onClick={onSaveConfig} disabled={saving}>
            {saving ? "保存中..." : "保存设置"}
          </Button>
        </div>
      </CardContent>
    </Card>
  )
}
