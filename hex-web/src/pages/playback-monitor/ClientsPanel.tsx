/**
 * 「客户端管控」面板（预设分组规则 + 审计发现的客户端候选词）。
 *
 * 拆分自 `PlaybackMonitor.tsx`：接管 clientRules / enabledClientRules 派生值与
 * updateClientRules / setClientRuleKeywords / addKeywordToGroup / restorePreset /
 * ignoreCandidate / candidateKeyword。所有规则改动仍写回
 * config.emby_monitor.client_control.rules（自动保存路径不变），忽略候选词仍走
 * POST /api/emby/client-candidates/{id}/ignore 并从候选词列表移除。
 */
import type { Dispatch, SetStateAction } from "react"
import { ArrowUpRight, ShieldAlert, Smartphone, X } from "lucide-react"
import { useNavigate } from "react-router-dom"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardHeader } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { apiFetch, isEmbeddedInLux } from "@/lib/utils"
import { useToast } from "@/lib/toast"
import { type ConfigData, type ConfigValue, getErrorMessage } from "@/lib/config"
import { clientLabel, splitKeywords, toLocalDateTime, uniqueKeywords } from "./format"
import { clientPresets, playbackPanelClass } from "./constants"
import { EmptyState } from "./shared"
import type { ClientCandidate } from "./types"

type ClientsPanelProps = {
  config: ConfigData
  clientCandidates: ClientCandidate[]
  setClientCandidates: Dispatch<SetStateAction<ClientCandidate[]>>
  updateConfig: (path: string[], value: ConfigValue) => void
}

export default function ClientsPanel({ config, clientCandidates, setClientCandidates, updateConfig }: ClientsPanelProps) {
  const { toast } = useToast()
  const navigate = useNavigate()
  const embedded = isEmbeddedInLux()
  const clientRules = config.emby_monitor.client_control.rules ?? []
  const enabledClientRules = clientRules.filter(rule => rule.enabled)

  const showMsg = (type: "success" | "error", text: string) => {
    toast({ text, variant: type })
  }

  const updateClientRules = (rules: ConfigData["emby_monitor"]["client_control"]["rules"]) => {
    updateConfig(["emby_monitor", "client_control", "rules"], rules)
  }

  const setClientRuleKeywords = (index: number, keywords: string[]) => {
    updateClientRules(clientRules.map((rule, i) => i === index ? { ...rule, match: uniqueKeywords(keywords) } : rule))
  }

  const addKeywordToGroup = (groupName: string, keyword: string) => {
    keyword = keyword.trim()
    if (!keyword) return
    const index = clientRules.findIndex(rule => rule.name === groupName)
    if (index >= 0) {
      setClientRuleKeywords(index, [...clientRules[index].match, keyword])
      return
    }
    updateClientRules([...clientRules, { name: groupName, enabled: true, match: [keyword] }])
  }

  const restorePreset = (name: string, keywords: string[]) => {
    const index = clientRules.findIndex(rule => rule.name === name)
    if (index >= 0) {
      updateClientRules(clientRules.map((rule, i) => i === index ? { ...rule, enabled: true, match: keywords } : rule))
    } else {
      updateClientRules([...clientRules, { name, enabled: true, match: keywords }])
    }
  }

  const ignoreCandidate = async (candidate: ClientCandidate) => {
    try {
      const res = await apiFetch(`/api/emby/client-candidates/${encodeURIComponent(candidate.id)}/ignore`, {
        method: "POST",
        body: JSON.stringify({ client: candidate.client, device: candidate.device }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "忽略失败")
      showMsg("success", "候选词已忽略")
      setClientCandidates(prev => prev.filter(item => item.id !== candidate.id))
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err, "忽略候选词失败"))
    }
  }

  const candidateKeyword = (candidate: ClientCandidate) => candidate.client || candidate.device

  return (
    <div className="space-y-5">
      <Card className={playbackPanelClass}>
        <CardHeader>
          <div className="flex flex-col gap-3 lg:flex-row lg:items-center lg:justify-between">
            <div className="flex items-center gap-3 min-w-0">
              <span className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg bg-muted text-foreground">
                <Smartphone className="h-5 w-5" />
              </span>
              <div className="min-w-0">
                <div className="flex flex-wrap items-center gap-2">
                  <h3 className="text-base font-semibold">客户端管控</h3>
                  <Badge variant={config.emby_monitor.client_control.enabled ? "success" : "warning"}>{config.emby_monitor.client_control.enabled ? "已启用" : "未启用"}</Badge>
                </div>
                <p className="mt-1 text-xs text-muted-foreground">
                  {embedded
                    ? "按播放器上报的 Client / Device 做关键词分组审计与动态处置；审计发现的新客户端会进入候选词池。"
                    : "按 Emby 上报的 Client / Device 识别播放器；审计发现的新客户端会进入候选词池。"}
                </p>
              </div>
            </div>
            <label className="flex items-center gap-2 text-sm">
              <Switch checked={config.emby_monitor.client_control.enabled} onCheckedChange={v => updateConfig(["emby_monitor", "client_control", "enabled"], v)} />
              启用客户端管控
            </label>
          </div>
        </CardHeader>
        {embedded && (
          <CardContent className={config.emby_monitor.client_control.enabled ? "pb-0 pt-0" : "pt-0"}>
            <div className="flex flex-wrap items-center justify-between gap-2.5 rounded-xl border border-border/70 bg-muted/35 px-3.5 py-2.5 text-xs text-muted-foreground">
              <div className="flex items-center gap-2 min-w-0">
                <ShieldAlert className="h-3.5 w-3.5 shrink-0 text-primary" />
                <span>如需按设备 ID、客户端名或 IP/CIDR 直接封禁登录与播放，请前往 Lux「用户与权限 → 全站黑名单」。</span>
              </div>
              <Button
                type="button"
                variant="outline"
                size="xs"
                className="h-7 shrink-0 rounded-full px-2.5 text-[11.5px]"
                onClick={() => navigate("/admin/users/settings?section=blocklist")}
              >
                全站黑名单
                <ArrowUpRight className="h-3 w-3" />
              </Button>
            </div>
          </CardContent>
        )}
        {config.emby_monitor.client_control.enabled && (
        <CardContent className="space-y-4">
          <div className="grid gap-4 md:grid-cols-3">
            <div className="space-y-2">
              <Label>执行模式</Label>
              <Select value={config.emby_monitor.client_control.risk_action} onValueChange={value => updateConfig(["emby_monitor", "client_control", "risk_action"], value)}>
                <SelectTrigger><SelectValue /></SelectTrigger>
                <SelectContent>
                  <SelectItem value="audit">仅审计</SelectItem>
                  <SelectItem value="stop_session">停止当前播放</SelectItem>
                  <SelectItem value="disable_user">禁用用户</SelectItem>
                </SelectContent>
              </Select>
            </div>
            <div className="space-y-2">
              <Label>命中冷却（秒）</Label>
              <Input type="number" min={60} value={config.emby_monitor.client_control.cooldown_seconds} onChange={e => updateConfig(["emby_monitor", "client_control", "cooldown_seconds"], Number(e.target.value) || 300)} />
            </div>
            <div className="rounded-lg border border-border/60 bg-background/35 p-3 text-xs leading-5 text-muted-foreground">
              当前启用 {enabledClientRules.length} 组规则。仅审计模式不会停止播放，适合先收集候选词。
            </div>
          </div>
        </CardContent>
        )}
      </Card>

      {config.emby_monitor.client_control.enabled && (
      <>
      <div className="grid gap-4 xl:grid-cols-2">
        {clientPresets.map(preset => {
          const index = clientRules.findIndex(rule => rule.name === preset.name)
          const rule = index >= 0 ? clientRules[index] : { name: preset.name, enabled: false, match: [] }
          return (
            <Card key={preset.name} className={playbackPanelClass}>
              <CardHeader className={rule.enabled ? undefined : "py-4"}>
                <div className="flex items-center justify-between gap-3">
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      <h3 className="text-sm font-semibold">{preset.name}</h3>
                      {rule.enabled && (
                        <Badge variant="success">{rule.match.length} 个关键词</Badge>
                      )}
                    </div>
                    <p className="mt-1 text-xs text-muted-foreground">{preset.description}</p>
                  </div>
                  <Switch className="shrink-0" checked={rule.enabled} onCheckedChange={v => {
                    if (index >= 0) updateClientRules(clientRules.map((item, i) => i === index ? { ...item, enabled: v } : item))
                    else updateClientRules([...clientRules, { name: preset.name, enabled: v, match: v ? preset.keywords : [] }])
                  }} />
                </div>
              </CardHeader>
              {rule.enabled && (
                <CardContent className="space-y-3">
                  <Input value={rule.match.join(", ")} onChange={e => {
                    if (index >= 0) setClientRuleKeywords(index, splitKeywords(e.target.value))
                    else updateClientRules([...clientRules, { name: preset.name, enabled: true, match: splitKeywords(e.target.value) }])
                  }} placeholder="多个关键词用逗号分隔" />
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex flex-wrap gap-1.5">
                      {rule.match.map(keyword => (
                        <button key={keyword} type="button" onClick={() => index >= 0 && setClientRuleKeywords(index, rule.match.filter(item => item !== keyword))} className="inline-flex h-6 items-center gap-1 rounded-md border border-border/70 bg-background/50 px-2 text-xs">
                          {keyword}<X className="h-3 w-3" />
                        </button>
                      ))}
                      {rule.match.length === 0 && <span className="text-xs text-muted-foreground">暂未配置关键词</span>}
                    </div>
                    <Button size="xs" variant="ghost" className="shrink-0 text-muted-foreground" onClick={() => restorePreset(preset.name, preset.keywords)}>恢复推荐</Button>
                  </div>
                </CardContent>
              )}
            </Card>
          )
        })}
        {clientRules
          .map((rule, index) => ({ rule, index }))
          .filter(({ rule }) => !clientPresets.some(preset => preset.name === rule.name))
          .map(({ rule, index }) => (
            <Card key={`custom-${rule.name}-${index}`} className={playbackPanelClass}>
              <CardHeader>
                <div className="flex items-center justify-between gap-3">
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      <h3 className="text-sm font-semibold">{rule.name || "自定义"}</h3>
                      <Badge variant={rule.enabled ? "success" : "outline"}>{rule.enabled ? "已启用" : "未启用"}</Badge>
                    </div>
                    <p className="mt-1 text-xs text-muted-foreground">自定义客户端风控规则组</p>
                  </div>
                  <Switch className="shrink-0" checked={rule.enabled} onCheckedChange={v => {
                    updateClientRules(clientRules.map((item, i) => i === index ? { ...item, enabled: v } : item))
                  }} />
                </div>
              </CardHeader>
              <CardContent className="space-y-3">
                <Input
                  value={rule.match.join(", ")}
                  onChange={e => setClientRuleKeywords(index, splitKeywords(e.target.value))}
                  placeholder="多个关键词用逗号分隔"
                />
                <div className="flex flex-wrap gap-2">
                  {rule.match.map(keyword => (
                    <button key={keyword} type="button" onClick={() => setClientRuleKeywords(index, rule.match.filter(item => item !== keyword))} className="inline-flex h-7 items-center gap-1 rounded-md border border-border/70 bg-background/50 px-2 text-xs">
                      {keyword}<X className="h-3 w-3" />
                    </button>
                  ))}
                  {rule.match.length === 0 && <span className="text-xs text-muted-foreground">暂未配置关键词</span>}
                </div>
                <div className="flex justify-end">
                  <Button size="xs" variant="outline" onClick={() => updateClientRules(clientRules.filter((_, i) => i !== index))}>删除规则组</Button>
                </div>
              </CardContent>
            </Card>
          ))}
      </div>

      <Card className={playbackPanelClass}>
        <CardHeader>
          <div className="flex items-center justify-between gap-3">
            <div>
              <h3 className="text-base font-semibold">审计发现的客户端</h3>
              <p className="mt-1 text-xs text-muted-foreground">来自播放历史中尚未命中规则的 Client / Device，加入规则后才会生效。</p>
            </div>
          </div>
        </CardHeader>
        <CardContent>
          {clientCandidates.length === 0 ? <EmptyState icon={Smartphone} text="暂无新的客户端候选词" /> : (
            <div className="space-y-2">
              {clientCandidates.map(candidate => (
                <div key={candidate.id} className="grid gap-2.5 rounded-lg border border-border/60 bg-background/35 p-3 xl:grid-cols-[1fr_auto] xl:items-center">
                  <div className="min-w-0">
                    <div className="truncate font-medium">{clientLabel(candidate.client, candidate.device)}</div>
                    <div className="mt-1 text-xs text-muted-foreground">出现 {candidate.count} 次 · {candidate.user_count} 个用户 · 最近 {toLocalDateTime(candidate.last_seen)}</div>
                    {candidate.recent_media && <div className="mt-1 truncate text-xs text-muted-foreground">最近媒体：{candidate.recent_media}</div>}
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    <div className="min-w-[140px] flex-1 sm:flex-initial">
                      <Select onValueChange={value => addKeywordToGroup(value, candidateKeyword(candidate))}>
                        <SelectTrigger><SelectValue placeholder="加入规则组..." /></SelectTrigger>
                        <SelectContent>
                          {clientPresets.map(preset => <SelectItem key={preset.name} value={preset.name}>{preset.name}</SelectItem>)}
                          <SelectItem value="自定义">自定义</SelectItem>
                        </SelectContent>
                      </Select>
                    </div>
                    <Button size="sm" variant="ghost" onClick={() => ignoreCandidate(candidate)}>忽略</Button>
                  </div>
                </div>
              ))}
            </div>
          )}
        </CardContent>
      </Card>
      </>
      )}
    </div>
  )
}
