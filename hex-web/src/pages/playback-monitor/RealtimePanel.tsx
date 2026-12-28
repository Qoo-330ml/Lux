/**
 * 「IP 管控」（多 IP 风控）面板。
 *
 * 拆分自 `PlaybackMonitor.tsx`：接管白名单相关的 availableWhitelistUsers / whitelistLabel /
 * addWhitelistUser / removeWhitelistUser 与 whitelist 派生值。面板本身没有局部 state，
 * 所有开关/输入仍然直接写回页面持有的 config（自动保存逻辑不变）。
 *
 * 配置项的 updateConfig 路径、文案、标记与样式类名保持原样。
 */
import { memo } from "react"
import { Shield, X } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Card, CardContent, CardHeader } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { isEmbeddedInLux, isUnifiedLuxSpa } from "@/lib/utils"
import type { ConfigData, ConfigValue } from "@/lib/config"
import { userDisplayName } from "./format"
import { playbackPanelClass } from "./constants"
import type { EmbyUserAccount } from "./types"

type RealtimePanelProps = {
  config: ConfigData
  monitorRunning: boolean
  sortedUsers: EmbyUserAccount[]
  updateConfig: (path: string[], value: ConfigValue) => void
}

const RealtimePanel = memo(function RealtimePanel({ config, monitorRunning, sortedUsers, updateConfig }: RealtimePanelProps) {
  const embedded = isEmbeddedInLux()
  const unified = isUnifiedLuxSpa()
  const whitelist = config.emby_monitor.whitelist ?? []

  const availableWhitelistUsers = sortedUsers.filter(user => {
    const name = userDisplayName(user)
    return name !== "未知用户" && !whitelist.some(item => item.toLowerCase() === name.toLowerCase())
  })

  const whitelistLabel = (value: string) => userDisplayName(sortedUsers.find(user => user.emby_user_id === value || user.emby_user_name === value || user.display_name === value) || { emby_user_id: value, emby_user_name: value })

  const addWhitelistUser = (username: string) => {
    username = username.trim()
    if (!username || username === "__empty__" || whitelist.some(item => item.toLowerCase() === username.toLowerCase())) return
    updateConfig(["emby_monitor", "whitelist"], [...whitelist, username])
  }

  const removeWhitelistUser = (username: string) => {
    updateConfig(["emby_monitor", "whitelist"], whitelist.filter(item => item !== username))
  }

  return (
    <div className="space-y-5">
      <Card className={playbackPanelClass}>
        <CardHeader>
          <div className="flex flex-col gap-3 lg:flex-row lg:items-center lg:justify-between">
            <div className="flex items-center gap-3 min-w-0">
              <span className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg bg-primary/10 text-primary">
                <Shield className="h-5 w-5" />
              </span>
              <div className="min-w-0">
                <div className="flex flex-wrap items-center gap-2">
                  <h3 className="text-base font-semibold">多 IP 风控</h3>
                  <Badge variant={monitorRunning ? "success" : "warning"}>{monitorRunning ? "运行中" : "未运行"}</Badge>
                </div>
                <p className="mt-1 text-xs text-muted-foreground">按同一用户的不同网络来源计数，达到阈值后执行处置。</p>
              </div>
            </div>
            <div className="flex flex-wrap items-center gap-2">
              <label className="flex items-center gap-2 text-sm">
                <Switch checked={config.emby_monitor.enabled} onCheckedChange={v => updateConfig(["emby_monitor", "enabled"], v)} />
                启用播放监控
              </label>
            </div>
          </div>
        </CardHeader>
        {config.emby_monitor.enabled && (
        <CardContent className="space-y-4">
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 sm:gap-4">
            <div className="space-y-1.5">
              <Label>全局 IP 阈值</Label>
              <Input type="number" min={2} value={config.emby_monitor.alert_threshold} onChange={e => updateConfig(["emby_monitor", "alert_threshold"], Number(e.target.value) || 2)} />
            </div>
            <div className="space-y-1.5">
              <Label>命中处置</Label>
              <Select value={config.emby_monitor.risk_action} onValueChange={value => updateConfig(["emby_monitor", "risk_action"], value)}>
                <SelectTrigger><SelectValue /></SelectTrigger>
                <SelectContent>
                  <SelectItem value="audit">仅审计</SelectItem>
                  <SelectItem value="stop_session">停止当前播放</SelectItem>
                  <SelectItem value="disable_user">禁用用户</SelectItem>
                </SelectContent>
              </Select>
            </div>
          </div>
          <div className="space-y-1.5">
            <Label>白名单用户</Label>
            <div className="flex flex-wrap items-center gap-2 rounded-lg border border-border/60 bg-background/35 p-2">
              {whitelist.length === 0 && <span className="text-xs text-muted-foreground">暂未选择白名单用户</span>}
              {whitelist.map(user => (
                <button key={user} type="button" onClick={() => removeWhitelistUser(user)} className="inline-flex h-7 items-center gap-1 rounded-md border border-primary/25 bg-primary/10 px-2 text-xs text-primary">
                  {whitelistLabel(user)}<X className="h-3 w-3" />
                </button>
              ))}
              <Select value="" onValueChange={addWhitelistUser}>
                <SelectTrigger className="h-8 w-full sm:w-[180px]"><SelectValue placeholder="添加白名单用户" /></SelectTrigger>
                <SelectContent>
                  {availableWhitelistUsers.map(user => {
                    const name = userDisplayName(user)
                    return <SelectItem key={user.emby_user_id || name} value={name}>{name}</SelectItem>
                  })}
                  {availableWhitelistUsers.length === 0 && <SelectItem value="__empty__" disabled>没有可添加的用户</SelectItem>}
                </SelectContent>
              </Select>
            </div>
          </div>
          <AdvancedSection
            title="高级调优与同播限制"
            summary={`巡检 ${config.emby_monitor.check_interval}s · IPv6 /${config.emby_monitor.ipv6_prefix_length} · 同播限制${config.emby_monitor.concurrent_stream.enabled ? "已开" : "关闭"}`}
            contentClassName="space-y-4"
          >
            <div className="grid grid-cols-1 gap-3 min-[400px]:grid-cols-2 sm:grid-cols-4">
              <div className="space-y-1.5">
                <Label className="text-xs leading-snug">巡检间隔（秒）</Label>
                <Input type="number" min={1} value={config.emby_monitor.check_interval} onChange={e => updateConfig(["emby_monitor", "check_interval"], Number(e.target.value) || 10)} />
              </div>
              <div className="space-y-1.5">
                <Label className="text-xs leading-snug">IPv6 前缀长度</Label>
                <Input type="number" min={32} max={128} value={config.emby_monitor.ipv6_prefix_length} onChange={e => updateConfig(["emby_monitor", "ipv6_prefix_length"], Number(e.target.value) || 64)} />
              </div>
              <div className="space-y-1.5">
                <Label className="text-xs leading-snug">IP 查询超时（秒）</Label>
                <Input type="number" min={1} value={config.ip_location.timeout} onChange={e => updateConfig(["ip_location", "timeout"], Number(e.target.value) || 3)} />
              </div>
              <div className="space-y-1.5">
                <Label className="text-xs leading-snug">IP 缓存（秒）</Label>
                <Input type="number" min={60} value={config.ip_location.cache_ttl} onChange={e => updateConfig(["ip_location", "cache_ttl"], Number(e.target.value) || 86400)} />
              </div>
            </div>
            <label className="flex items-center justify-between gap-3 rounded-lg border border-border/60 bg-background/35 px-3 py-2.5 text-sm">
              <div>
                <div>使用自建 IP 归属地库（hiofd 本地库）</div>
                {embedded && (
                  <div className="text-xs text-muted-foreground">
                    内嵌模式下 Lux 审计日志与 Hexgate 播放风控共享此处 IP 归属地查询配置与本地缓存，无需重复配置外部 IP 插件。
                  </div>
                )}
              </div>
              <Switch checked={config.ip_location.use_geocache} onCheckedChange={v => updateConfig(["ip_location", "use_geocache"], v)} />
            </label>
            <label className="flex cursor-pointer items-center justify-between gap-3 rounded-lg border border-border/60 bg-background/35 px-3 py-2.5 text-sm">
              <div>
                <div>IP 归属地在线查询使用系统代理</div>
                <div className="text-xs text-muted-foreground">
                  {unified
                    ? "默认直连；开启后外部 IP 查询接口走 Lux「服务器设置 → 媒体服务 → 网络代理设置」"
                    : "默认直连；开启后外部 IP 查询接口走「系统设置 → 出站 HTTP 代理」"}
                </div>
              </div>
              <Switch checked={Boolean(config.ip_location.use_proxy)} onCheckedChange={v => updateConfig(["ip_location", "use_proxy"], v)} />
            </label>
            <div className="space-y-3 rounded-lg border border-border/60 bg-background/35 p-3">
              <label className="flex items-center justify-between gap-2 text-sm font-medium">
                <div>
                  <div>{embedded ? "动态同播风控审计（可选叠加）" : "同播会话数限制"}</div>
                  {embedded && (
                    <div className="text-xs font-normal text-muted-foreground">
                      硬性单用户最大同时播放数已由 Lux「用户与权限」实时拦截；此处仅用于在超限时触发风控日志、自动停播或封禁联动。
                    </div>
                  )}
                </div>
                <Switch checked={config.emby_monitor.concurrent_stream.enabled} onCheckedChange={v => updateConfig(["emby_monitor", "concurrent_stream", "enabled"], v)} />
              </label>
              {config.emby_monitor.concurrent_stream.enabled && (
                <div className="grid gap-3 sm:grid-cols-3">
                  <div className="space-y-1.5">
                    <Label>最大同时播放</Label>
                    <Input type="number" min={1} value={config.emby_monitor.concurrent_stream.max_streams} onChange={e => updateConfig(["emby_monitor", "concurrent_stream", "max_streams"], Number(e.target.value) || 1)} />
                  </div>
                  <div className="space-y-1.5">
                    <Label>命中处置</Label>
                    <Select value={config.emby_monitor.concurrent_stream.risk_action} onValueChange={value => updateConfig(["emby_monitor", "concurrent_stream", "risk_action"], value)}>
                      <SelectTrigger><SelectValue /></SelectTrigger>
                      <SelectContent>
                        <SelectItem value="audit">仅审计</SelectItem>
                        <SelectItem value="stop_session">停止当前播放</SelectItem>
                        <SelectItem value="disable_user">禁用用户</SelectItem>
                      </SelectContent>
                    </Select>
                  </div>
                  <div className="space-y-1.5">
                    <Label>冷却（秒）</Label>
                    <Input type="number" min={30} value={config.emby_monitor.concurrent_stream.cooldown_seconds} onChange={e => updateConfig(["emby_monitor", "concurrent_stream", "cooldown_seconds"], Number(e.target.value) || 60)} />
                  </div>
                </div>
              )}
            </div>
          </AdvancedSection>
        </CardContent>
        )}
      </Card>
    </div>
  )
})

export default RealtimePanel
