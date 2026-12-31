import { useState, type Dispatch, type SetStateAction } from "react"
import { ArrowUpRight, Check, Copy, DatabaseZap, Loader2, Pencil, Plus, ShieldCheck, Trash2 } from "lucide-react"
import { useNavigate } from "react-router-dom"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { apiFetch, copyText, isEmbeddedInLux } from "@/lib/utils"
import { type AdditionalEmbyServerConfig, type ConfigData, type ConfigValue, getErrorMessage } from "@/lib/config"
import { defaultAdditionalEmbyServer } from "./configUtils"

function EditableAdditionalEmbyName({ value, fallback, onSave }: { value: string; fallback: string; onSave: (name: string) => void }) {
  const [editing, setEditing] = useState(false)
  const [tempValue, setTempValue] = useState(value)

  if (!editing) {
    return (
      <div className="flex items-center gap-1">
        <span className="text-sm text-foreground">{value || fallback}</span>
        <button
          type="button"
          onClick={() => { setTempValue(value); setEditing(true) }}
          className="text-muted-foreground transition-colors hover:text-foreground"
          title="编辑名称"
        >
          <Pencil className="h-3 w-3" />
        </button>
      </div>
    )
  }

  return (
    <div className="flex items-center gap-1">
      <Input
        value={tempValue}
        onChange={e => setTempValue(e.target.value)}
        className="h-8 w-36 text-xs focus-visible:ring-0 focus-visible:ring-offset-0"
        autoFocus
      />
      <Button size="xs" onClick={() => { onSave(tempValue || value || fallback); setEditing(false) }}>
        确定
      </Button>
    </div>
  )
}

type EmbyConfigSectionProps = {
  config: ConfigData
  setConfig: Dispatch<SetStateAction<ConfigData>>
  updateConfig: (path: string[], value: ConfigValue) => void
  embyWebhookPath: string
  showMsg: (type: "success" | "error", text: string) => void
}

export function EmbyConfigSection({
  config,
  setConfig,
  updateConfig,
  embyWebhookPath,
  showMsg,
}: EmbyConfigSectionProps) {
  const [embyWebhookCopied, setEmbyWebhookCopied] = useState(false)
  const [syncingEmbyShadow, setSyncingEmbyShadow] = useState(false)
  const embedded = isEmbeddedInLux()
  const navigate = useNavigate()

  const addAdditionalEmbyServer = () => {
    setConfig(prev => ({
      ...prev,
      emby: {
        ...prev.emby,
        additional_servers: [
          ...(prev.emby.additional_servers ?? []),
          {
            ...defaultAdditionalEmbyServer,
            name: `附加 Emby ${(prev.emby.additional_servers?.length ?? 0) + 1}`,
          },
        ],
      },
    }))
  }

  const updateAdditionalEmbyServer = <K extends keyof AdditionalEmbyServerConfig>(index: number, field: K, value: AdditionalEmbyServerConfig[K]) => {
    setConfig(prev => {
      const additionalServers = [...(prev.emby.additional_servers ?? [])]
      additionalServers[index] = { ...additionalServers[index], [field]: value }
      return { ...prev, emby: { ...prev.emby, additional_servers: additionalServers } }
    })
  }

  const removeAdditionalEmbyServer = (index: number) => {
    setConfig(prev => ({
      ...prev,
      emby: {
        ...prev.emby,
        additional_servers: (prev.emby.additional_servers ?? []).filter((_, i) => i !== index),
      },
    }))
  }

  const copyEmbyWebhookPath = async () => {
    try {
      await copyText(embyWebhookPath)
      setEmbyWebhookCopied(true)
      setTimeout(() => setEmbyWebhookCopied(false), 1600)
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err, "复制失败"))
    }
  }

  const syncEmbyShadow = async () => {
    setSyncingEmbyShadow(true)
    try {
      const res = await apiFetch("/api/emby/shadow/sync", { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "Emby 影子库同步失败")
      const result = data.result || {}
      showMsg("success", `Emby 影子库全量同步完成：读取 ${result.total ?? 0} 集，入库 ${result.saved ?? 0} 集`)
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err, "Emby 影子库同步失败"))
    } finally {
      setSyncingEmbyShadow(false)
    }
  }

  return (
    <div className="space-y-4">
      <Card>
        <CardHeader>
          <CardTitle>{embedded ? "内置 Lux 媒体服务" : "主 Emby 服务器"}</CardTitle>
          <CardDescription>
            {embedded
              ? "云盘 302 引擎已内嵌运行于当前 Lux 服务端，302 直连播放、增量入库扫描、订阅去重、片头片尾与播放统计均通过进程内桥接直连，无需填写主 Emby 地址或 API 密钥。"
              : "连接主 Emby 实例以启用 302 直连播放与媒体库同步"}
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-4">
          {embedded ? (
            <div className="flex items-start gap-3 rounded-xl border border-primary/25 bg-primary/8 px-4 py-3 text-[13px] text-foreground">
              <ShieldCheck className="mt-0.5 h-4 w-4 shrink-0 text-primary" />
              <div className="space-y-0.5">
                <div className="font-medium">进程内直连已就绪（零回环 · 零二次登录）</div>
                <div className="text-xs text-muted-foreground">
                  STRM 写入后自动触发 Lux 增量扫描；订阅引擎直接读取 Lux 媒体库 SQL（无需影子库同步）；所有 302 播放与播放事件回调均在进程内完成。
                </div>
              </div>
            </div>
          ) : (
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label htmlFor="emby_url">Emby 地址</Label>
                <Input
                  id="emby_url"
                  value={config.emby.url}
                  onChange={e => updateConfig(["emby", "url"], e.target.value)}
                  placeholder="http://192.168.1.50:8096"
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="emby_api_key">API 密钥</Label>
                <Input
                  id="emby_api_key"
                  value={config.emby.api_key}
                  onChange={e => updateConfig(["emby", "api_key"], e.target.value)}
                  placeholder="Emby 控制台 → 高级 → API 密钥"
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="emby_hexgate_strm_path">Hexgate STRM 路径</Label>
                <Input
                  id="emby_hexgate_strm_path"
                  value={config.emby.hexgate_strm_path}
                  onChange={e => updateConfig(["emby", "hexgate_strm_path"], e.target.value)}
                  placeholder="/strm"
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="emby_emby_strm_path">Emby STRM 路径</Label>
                <Input
                  id="emby_emby_strm_path"
                  value={config.emby.emby_strm_path}
                  onChange={e => updateConfig(["emby", "emby_strm_path"], e.target.value)}
                  placeholder="/mnt/strm"
                />
              </div>
            </div>
          )}

          <div className="divide-y divide-border/70 overflow-hidden rounded-xl border border-border/75 bg-secondary/30">
            <label className="flex cursor-pointer items-center justify-between gap-4 px-4 py-3">
              <div>
                <div className="text-[13.5px] font-medium text-foreground">播放预热</div>
                <div className="text-xs text-muted-foreground">提前解析直链与下一集，缩短起播等待</div>
              </div>
              <Switch checked={config.emby.playback_preheat_enabled} onCheckedChange={v => updateConfig(["emby", "playback_preheat_enabled"], v)} />
            </label>
            {config.emby.playback_preheat_enabled && (
              <>
                <label className="flex cursor-pointer items-center justify-between gap-4 px-4 py-3">
                  <div>
                    <div className="text-[13px] font-medium text-foreground">详情页防抖预热</div>
                    <div className="text-xs text-muted-foreground">
                      {embedded
                        ? "打开影片详情页时经 SingleFlight 防抖异步预取直链"
                        : "打开 Emby 影片详情页时经 SingleFlight 防抖异步预取直链"}
                    </div>
                  </div>
                  <Switch
                    checked={config.emby.detail_preheat_enabled}
                    onCheckedChange={v => updateConfig(["emby", "detail_preheat_enabled"], v)}
                  />
                </label>
                {config.emby.detail_preheat_enabled && (
                  <div className="flex flex-wrap items-center justify-between gap-4 px-4 py-3">
                    <div>
                      <div className="text-[13px] font-medium text-foreground">详情页预热延迟（毫秒）</div>
                      <div className="text-xs text-muted-foreground">防抖等待时间（100–30000ms），过滤快速划过详情页</div>
                    </div>
                    <Input
                      type="number"
                      min={100}
                      max={30000}
                      step={100}
                      className="h-8 w-28 text-right font-mono text-xs"
                      value={config.emby.detail_preheat_delay_ms}
                      onChange={e => {
                        const raw = Number(e.target.value)
                        const clamped = Number.isFinite(raw) ? Math.min(30000, Math.max(100, Math.round(raw))) : 800
                        updateConfig(["emby", "detail_preheat_delay_ms"], clamped)
                      }}
                    />
                  </div>
                )}
              </>
            )}
          </div>

          {embedded ? (
            <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border/75 bg-secondary/30 px-4 py-3">
              <div>
                <div className="text-[13.5px] font-medium text-foreground">片头片尾跳过</div>
                <div className="text-xs text-muted-foreground">
                  片头片尾开关、Chapters 注入、IntroDB / TheIntroDB 源与手工季标已统一收口至「片头片尾」标签页管理。
                </div>
              </div>
              <Button
                type="button"
                variant="outline"
                size="xs"
                className="h-7 shrink-0 rounded-full px-2.5 text-[11.5px]"
                onClick={() => navigate("/admin/playback?tab=segments")}
              >
                前往片头片尾
                <ArrowUpRight className="h-3 w-3" />
              </Button>
            </div>
          ) : (
            <div className="divide-y divide-border/70 overflow-hidden rounded-xl border border-border/75 bg-secondary/30">
              <label className="flex cursor-pointer items-center justify-between gap-4 px-4 py-3">
                <div>
                  <div className="text-[13.5px] font-medium text-foreground">片头片尾跳过</div>
                  <div className="text-xs text-muted-foreground">
                    通过 302 网关按需拉取片头片尾并透明注入 Emby，无需安装 Emby 插件
                  </div>
                </div>
                <Switch
                  checked={config.emby.media_segments.enabled}
                  onCheckedChange={v => updateConfig(["emby", "media_segments", "enabled"], v)}
                />
              </label>
              {config.emby.media_segments.enabled && (
                <>
                  <label className="flex cursor-pointer items-center justify-between gap-4 px-4 py-3">
                    <div>
                      <div className="text-[13px] font-medium text-foreground">Chapters 章节标记注入（Emby 客户端必需）</div>
                      <div className="text-xs text-muted-foreground">
                        将 IntroStart / IntroEnd / CreditsStart 注入剧集详情与列表响应，Emby 官方端 / Infuse / VidHub 等依赖此项
                      </div>
                    </div>
                    <Switch
                      checked={config.emby.media_segments.merge_chapters}
                      onCheckedChange={v => updateConfig(["emby", "media_segments", "merge_chapters"], v)}
                    />
                  </label>
                  <label className="flex cursor-pointer items-center justify-between gap-4 px-4 py-3">
                    <div>
                      <div className="text-[13px] font-medium text-foreground">IntroDB 主源</div>
                      <div className="text-xs text-muted-foreground">免费公共源（api.introdb.app），使用剧集 IMDb ID 查询</div>
                    </div>
                    <Switch
                      checked={config.emby.media_segments.introdb_enabled}
                      onCheckedChange={v => updateConfig(["emby", "media_segments", "introdb_enabled"], v)}
                    />
                  </label>
                  <label className="flex cursor-pointer items-center justify-between gap-4 px-4 py-3">
                    <div>
                      <div className="text-[13px] font-medium text-foreground">TheIntroDB v4 辅源</div>
                      <div className="text-xs text-muted-foreground">支持 TVDB / TMDB / IMDb 查询，可在 IntroDB 未命中或剧集缺少 IMDb ID 时补全</div>
                    </div>
                    <Switch
                      checked={config.emby.media_segments.todb_enabled}
                      onCheckedChange={v => updateConfig(["emby", "media_segments", "todb_enabled"], v)}
                    />
                  </label>
                  {config.emby.media_segments.todb_enabled && (
                    <div className="grid grid-cols-1 gap-3 px-4 py-3 sm:grid-cols-2">
                      <div className="space-y-1">
                        <Label htmlFor="todb_base_url" className="text-xs text-muted-foreground">TheIntroDB 地址</Label>
                        <Input
                          id="todb_base_url"
                          className="h-8 text-xs font-mono"
                          value={config.emby.media_segments.todb_base_url}
                          onChange={e => updateConfig(["emby", "media_segments", "todb_base_url"], e.target.value)}
                          placeholder="https://api.theintrodb.org"
                        />
                      </div>
                      <div className="space-y-1">
                        <Label htmlFor="todb_api_key" className="text-xs text-muted-foreground">TheIntroDB API Key（可选）</Label>
                        <Input
                          id="todb_api_key"
                          className="h-8 text-xs font-mono"
                          value={config.emby.media_segments.todb_api_key}
                          onChange={e => updateConfig(["emby", "media_segments", "todb_api_key"], e.target.value)}
                          placeholder="留空走公共接口"
                        />
                      </div>
                    </div>
                  )}
                </>
              )}
            </div>
          )}

          {embedded ? (
            <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border/75 bg-secondary/30 px-4 py-3">
              <div>
                <div className="text-[13.5px] font-medium text-foreground">
                  STRM 删除联动（远端删源{config.emby.delete_remote_115_enabled ? "已开启" : "已关闭"}）
                </div>
                <div className="text-xs text-muted-foreground">
                  删除 STRM 时同步将 115 远端源文件排入 24 小时延迟清理队列的开关已收口至「云盘 → STRM 生成」页面管理。
                </div>
              </div>
              <Button
                type="button"
                variant="outline"
                size="xs"
                className="h-7 shrink-0 rounded-full px-2.5 text-[11.5px]"
                onClick={() => navigate("/admin/cloud?tab=strm")}
              >
                前往 STRM 生成
                <ArrowUpRight className="h-3 w-3" />
              </Button>
            </div>
          ) : (
            <AdvancedSection
              title="联动、Webhook 与附加 Emby"
              summary={`附加 Emby ${config.emby.additional_servers?.length ?? 0} 个 · 删除同步${config.emby.delete_sync_enabled ? "已开" : "关闭"}`}
              contentClassName="space-y-4"
            >
              <div className="divide-y divide-border/70 overflow-hidden rounded-xl border border-border/75 bg-secondary/25">
                <label className="flex cursor-pointer items-center justify-between gap-3 px-3 py-3 sm:gap-4 sm:px-4">
                  <div className="min-w-0 flex-1">
                    <div className="text-[13px] font-medium text-foreground">Emby 删除同步到 STRM</div>
                    <div className="text-xs text-muted-foreground">删除 Emby 媒体条目时自动清理本地对应 .strm 文件</div>
                  </div>
                  <Switch checked={config.emby.delete_sync_enabled} onCheckedChange={v => updateConfig(["emby", "delete_sync_enabled"], v)} />
                </label>
                <label className="flex cursor-pointer items-center justify-between gap-3 px-3 py-3 sm:gap-4 sm:px-4">
                  <div className="min-w-0 flex-1">
                    <div className="text-[13px] font-medium text-foreground">同步删除远端网盘源文件</div>
                    <div className="text-xs text-muted-foreground">
                      触发删除同步时一并清理 115 云端源文件（请谨慎开启）
                    </div>
                  </div>
                  <Switch checked={config.emby.delete_remote_115_enabled} onCheckedChange={v => updateConfig(["emby", "delete_remote_115_enabled"], v)} />
                </label>
                <label className="flex cursor-pointer items-center justify-between gap-3 px-3 py-3 sm:gap-4 sm:px-4">
                  <div className="min-w-0 flex-1">
                    <div className="text-[13px] font-medium text-foreground">Emby 播放事件通知</div>
                    <div className="text-xs text-muted-foreground">通过已启用的通知通道推送播放开始与结束事件</div>
                  </div>
                  <Switch checked={config.emby.event_notify_enabled} onCheckedChange={v => updateConfig(["emby", "event_notify_enabled"], v)} />
                </label>
                <div className="flex flex-wrap items-center justify-between gap-2.5 px-3 py-3 sm:flex-nowrap sm:gap-3 sm:px-4">
                  <div className="min-w-0 flex-1">
                    <div className="text-[13px] font-medium text-foreground">Emby 影子库全量同步</div>
                    <div className="text-xs text-muted-foreground">手动同步已入库剧集索引供订阅去重</div>
                  </div>
                  <Button type="button" variant="outline" size="xs" onClick={syncEmbyShadow} disabled={syncingEmbyShadow} className="shrink-0">
                    {syncingEmbyShadow ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <DatabaseZap className="h-3.5 w-3.5" />}
                    {syncingEmbyShadow ? "同步中" : "全量同步"}
                  </Button>
                </div>
              </div>

              <div className="space-y-1.5">
                <Label>Emby Webhook 回调地址</Label>
                <div className="flex items-center gap-2">
                  <Input readOnly value={embyWebhookPath} className="min-w-0 flex-1 font-mono text-xs" />
                  <Button type="button" variant="outline" size="icon" className="shrink-0" onClick={copyEmbyWebhookPath} title="复制 Webhook 地址">
                    {embyWebhookCopied ? <Check className="h-3.5 w-3.5" /> : <Copy className="h-3.5 w-3.5" />}
                  </Button>
                </div>
              </div>

              <div className="space-y-3 pt-1">
                <div className="flex items-center justify-between gap-2">
                  <div>
                    <div className="text-[13px] font-medium text-foreground">附加 Emby 实例</div>
                    <div className="text-xs text-muted-foreground">为副 Emby 分配独立 302 反代端口（留空自动分配 2077–2082，也可手动指定任意 1–65535 端口）</div>
                  </div>
                  <Button type="button" variant="outline" size="xs" onClick={addAdditionalEmbyServer} className="shrink-0">
                    <Plus className="h-3.5 w-3.5" />添加
                  </Button>
                </div>
                {(config.emby.additional_servers ?? []).length > 0 && (
                  <div className="grid grid-cols-1 gap-3 xl:grid-cols-2">
                    {(config.emby.additional_servers ?? []).map((server, index) => (
                      <div key={index} className="space-y-3 rounded-xl border border-border/75 bg-secondary/30 p-3.5">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <div className="flex min-w-0 flex-1 flex-wrap items-center gap-2">
                            <EditableAdditionalEmbyName
                              value={server.name}
                              fallback={`附加 Emby ${index + 1}`}
                              onSave={name => updateAdditionalEmbyServer(index, "name", name)}
                            />
                            <label className="flex cursor-pointer items-center gap-1.5">
                              <Switch checked={server.enabled} onCheckedChange={v => updateAdditionalEmbyServer(index, "enabled", v)} />
                              <span className="whitespace-nowrap text-xs text-muted-foreground">启用</span>
                            </label>
                          </div>
                          <Button type="button" variant="ghost" size="icon-sm" className="shrink-0" onClick={() => removeAdditionalEmbyServer(index)} title="删除附加 Emby">
                            <Trash2 className="h-3.5 w-3.5 text-destructive" />
                          </Button>
                        </div>
                        <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-[minmax(0,1fr)_104px]">
                          <Input
                            value={server.url}
                            onChange={e => updateAdditionalEmbyServer(index, "url", e.target.value)}
                            placeholder="http://192.168.1.50:8096"
                          />
                          <Input
                            type="number"
                            min={1}
                            max={65535}
                            value={server.port || ""}
                            onChange={e => {
                              const raw = e.target.value.trim()
                              if (!raw) {
                                updateAdditionalEmbyServer(index, "port", 0)
                                return
                              }
                              const parsed = Math.trunc(Number(raw))
                              if (Number.isFinite(parsed) && parsed >= 0 && parsed <= 65535) {
                                updateAdditionalEmbyServer(index, "port", parsed)
                              }
                            }}
                            placeholder={`自动(${2077 + index})`}
                          />
                        </div>
                        <Input
                          value={server.api_key}
                          onChange={e => updateAdditionalEmbyServer(index, "api_key", e.target.value)}
                          placeholder="Emby API 密钥"
                        />
                      </div>
                    ))}
                  </div>
                )}
              </div>
            </AdvancedSection>
          )}
        </CardContent>
      </Card>
    </div>
  )
}
