import { useState, type Dispatch, type SetStateAction } from "react"
import { Check, Copy, Loader2, Plus, Send, Trash2 } from "lucide-react"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { Textarea } from "@/components/ui/textarea"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle, DialogTrigger } from "@/components/ui/dialog"
import { apiFetch, copyText, isEmbeddedInLux, isUnifiedLuxSpa } from "@/lib/utils"
import {
  type BarkNotification,
  type ConfigData,
  type ConfigValue,
  type EmailNotification,
  type ServerChanNotification,
  type WeChatWorkAppNotification,
  type WebhookNotification,
  defaultBarkNotification,
  defaultEmailNotification,
  defaultServerChanNotification,
  defaultWeChatWorkAppNotification,
  defaultWebhookNotification,
  getErrorMessage,
} from "@/lib/config"
import {
  notificationEventOptions,
  type NotificationCard,
  type NotificationKind,
} from "./configUtils"

function EventSelector({
  label,
  options,
  value,
  onChange,
}: {
  label: string
  options: Array<{ key: string; label: string }>
  value: string[]
  onChange: (events: string[]) => void
}) {
  const selected = value ?? []
  const validSelectedCount = options.filter(event => selected.includes(event.key)).length
  const toggleEvent = (key: string) => {
    if (selected.includes(key)) {
      onChange(selected.filter(item => item !== key))
    } else {
      onChange([...selected, key])
    }
  }

  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between gap-2">
        <Label>{label}</Label>
        <span className="text-[11.5px] text-muted-foreground tabular-nums">
          已选 {validSelectedCount} / {options.length}
        </span>
      </div>
      <div className="flex flex-wrap gap-2">
        {options.map(event => {
          const active = selected.includes(event.key)
          return (
            <button
              key={event.key}
              type="button"
              onClick={() => toggleEvent(event.key)}
              className={`inline-flex h-8 items-center gap-1.5 rounded-full border px-3 text-xs font-medium transition-colors cursor-pointer ${
                active
                  ? "border-primary/40 bg-primary/12 text-primary"
                  : "border-border bg-background/60 text-muted-foreground hover:border-[var(--hg-hairline-strong)] hover:text-foreground"
              }`}
            >
              {active && <Check className="h-3 w-3" />}
              {event.label}
            </button>
          )
        })}
      </div>
    </div>
  )
}

function NotificationKindSelect({ value, onChange }: { value: NotificationKind; onChange: (kind: NotificationKind) => void }) {
  return (
    <Select value={value} onValueChange={v => onChange(v as NotificationKind)}>
      <SelectTrigger>
        <SelectValue />
      </SelectTrigger>
      <SelectContent>
        <SelectItem value="bark">Bark</SelectItem>
        <SelectItem value="webhook">Webhook</SelectItem>
        <SelectItem value="serverchan">Server 酱³</SelectItem>
        <SelectItem value="wechat_work_app">企业微信应用</SelectItem>
      </SelectContent>
    </Select>
  )
}

type NotificationConfigSectionProps = {
  config: ConfigData
  setConfig: Dispatch<SetStateAction<ConfigData>>
  updateConfig: (path: string[], value: ConfigValue) => void
  wechatWorkCallbackPath: (index: number) => string
  showMsg: (type: "success" | "error", text: string) => void
}

export function NotificationConfigSection({
  config,
  setConfig,
  updateConfig,
  wechatWorkCallbackPath,
  showMsg,
}: NotificationConfigSectionProps) {
  const embedded = isEmbeddedInLux()
  const unified = isUnifiedLuxSpa()
  const [testingNotification, setTestingNotification] = useState(false)
  const [notificationTest, setNotificationTest] = useState({
    title: "测试通知",
    content: "通知通道配置成功",
  })

  const nextNotificationName = (cfg: ConfigData) =>
    `通知 #${cfg.notification.barks.length + cfg.notification.webhooks.length + cfg.notification.serverchans.length + cfg.notification.wechat_work_apps.length + 1}`

  const updateBark = <K extends keyof BarkNotification>(index: number, field: K, value: BarkNotification[K]) => {
    setConfig(prev => {
      const barks = [...prev.notification.barks]
      barks[index] = { ...barks[index], [field]: value }
      return { ...prev, notification: { ...prev.notification, barks } }
    })
  }

  const updateWebhook = <K extends keyof WebhookNotification>(index: number, field: K, value: WebhookNotification[K]) => {
    setConfig(prev => {
      const webhooks = [...prev.notification.webhooks]
      webhooks[index] = { ...webhooks[index], [field]: value }
      return { ...prev, notification: { ...prev.notification, webhooks } }
    })
  }

  const updateServerChan = <K extends keyof ServerChanNotification>(index: number, field: K, value: ServerChanNotification[K]) => {
    setConfig(prev => {
      const serverchans = [...prev.notification.serverchans]
      serverchans[index] = { ...serverchans[index], [field]: value }
      return { ...prev, notification: { ...prev.notification, serverchans } }
    })
  }

  const updateWeChatWorkApp = <K extends keyof WeChatWorkAppNotification>(index: number, field: K, value: WeChatWorkAppNotification[K]) => {
    setConfig(prev => {
      const wechatWorkApps = [...prev.notification.wechat_work_apps]
      wechatWorkApps[index] = { ...wechatWorkApps[index], [field]: value }
      return { ...prev, notification: { ...prev.notification, wechat_work_apps: wechatWorkApps } }
    })
  }

  const updateEmailNotification = <K extends keyof EmailNotification>(field: K, value: EmailNotification[K]) => {
    setConfig(prev => ({
      ...prev,
      notification: {
        ...prev.notification,
        email: { ...defaultEmailNotification, ...prev.notification.email, [field]: value },
      },
    }))
  }

  const addNotification = () => {
    setConfig(prev => ({
      ...prev,
      notification: {
        ...prev.notification,
        barks: [...prev.notification.barks, { ...defaultBarkNotification, name: nextNotificationName(prev) }],
      },
    }))
  }

  const removeNotification = (card: NotificationCard) => {
    setConfig(prev => {
      if (card.kind === "bark") {
        return { ...prev, notification: { ...prev.notification, barks: prev.notification.barks.filter((_, i) => i !== card.index) } }
      }
      if (card.kind === "webhook") {
        return { ...prev, notification: { ...prev.notification, webhooks: prev.notification.webhooks.filter((_, i) => i !== card.index) } }
      }
      if (card.kind === "serverchan") {
        return { ...prev, notification: { ...prev.notification, serverchans: prev.notification.serverchans.filter((_, i) => i !== card.index) } }
      }
      return { ...prev, notification: { ...prev.notification, wechat_work_apps: prev.notification.wechat_work_apps.filter((_, i) => i !== card.index) } }
    })
  }

  const changeNotificationKind = (card: NotificationCard, kind: NotificationKind) => {
    if (card.kind === kind) return
    setConfig(prev => {
      const barks = card.kind === "bark" ? prev.notification.barks.filter((_, i) => i !== card.index) : prev.notification.barks
      const webhooks = card.kind === "webhook" ? prev.notification.webhooks.filter((_, i) => i !== card.index) : prev.notification.webhooks
      const serverchans = card.kind === "serverchan" ? prev.notification.serverchans.filter((_, i) => i !== card.index) : prev.notification.serverchans
      const wechatWorkApps = card.kind === "wechat_work_app" ? prev.notification.wechat_work_apps.filter((_, i) => i !== card.index) : prev.notification.wechat_work_apps
      if (kind === "webhook") {
        return { ...prev, notification: { ...prev.notification, barks, serverchans, wechat_work_apps: wechatWorkApps, webhooks: [...webhooks, {
          ...defaultWebhookNotification,
          enabled: card.data.enabled,
          name: card.data.name || nextNotificationName(prev),
        }] } }
      }
      if (kind === "serverchan") {
        return { ...prev, notification: { ...prev.notification, barks, webhooks, wechat_work_apps: wechatWorkApps, serverchans: [...serverchans, {
          ...defaultServerChanNotification,
          enabled: card.data.enabled,
          name: card.data.name || nextNotificationName(prev),
        }] } }
      }
      if (kind === "wechat_work_app") {
        return { ...prev, notification: { ...prev.notification, barks, webhooks, serverchans, wechat_work_apps: [...wechatWorkApps, {
          ...defaultWeChatWorkAppNotification,
          enabled: card.data.enabled,
          name: card.data.name || nextNotificationName(prev),
        }] } }
      }
      return { ...prev, notification: { ...prev.notification, webhooks, serverchans, wechat_work_apps: wechatWorkApps, barks: [...barks, {
        ...defaultBarkNotification,
        enabled: card.data.enabled,
        name: card.data.name || nextNotificationName(prev),
      }] } }
    })
  }

  const copyWeChatWorkCallbackPath = async (index: number) => {
    try {
      await copyText(wechatWorkCallbackPath(index))
      showMsg("success", "企业微信回调地址已复制")
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err, "复制失败"))
    }
  }

  const testNotification = async () => {
    setTestingNotification(true)
    try {
      const res = await apiFetch("/api/notification/test", {
        method: "POST",
        body: JSON.stringify(notificationTest),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      showMsg("success", data.message)
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err))
    } finally {
      setTestingNotification(false)
    }
  }

  const notificationCards: NotificationCard[] = [
    ...config.notification.barks.map((data, index) => ({ kind: "bark" as const, index, data })),
    ...config.notification.webhooks.map((data, index) => ({ kind: "webhook" as const, index, data })),
    ...config.notification.serverchans.map((data, index) => ({ kind: "serverchan" as const, index, data })),
    ...config.notification.wechat_work_apps.map((data, index) => ({ kind: "wechat_work_app" as const, index, data })),
  ]

  const visibleEventOptions = embedded
    ? notificationEventOptions.filter(opt => opt.key !== "playback" && opt.key !== "emby")
    : notificationEventOptions

  return (
    <Card>
      <CardHeader className="flex flex-col gap-3 space-y-0 sm:flex-row sm:items-center sm:justify-between">
        <div className="min-w-0 space-y-1">
          <CardTitle>{embedded ? "云盘与自动化通知通道" : "全局通知与推送通道"}</CardTitle>
          <CardDescription>
            {embedded
              ? "管理云盘 STRM、整理、上传、115 账号与系统事件的 Bark / Webhook / Server酱 / 企业微信推送（媒体库入库、播放通知与 SMTP 邮件已由 Lux 统一管理）"
              : "统一管理 Bark、Webhook、Server酱、企业微信应用及 SMTP 邀请邮件"}
          </CardDescription>
        </div>
        <div className="flex shrink-0 flex-wrap items-center gap-3">
          <label className="flex cursor-pointer items-center gap-2 whitespace-nowrap text-[13px] font-medium">
            <Switch checked={config.notification.enabled} onCheckedChange={v => updateConfig(["notification", "enabled"], v)} />
            启用通知
          </label>
          <Button type="button" size="xs" variant="outline" onClick={addNotification}>
            <Plus className="h-3.5 w-3.5" />
            新增通道
          </Button>
        </div>
      </CardHeader>
      <CardContent className="space-y-4">
        <EventSelector
          label="通知事件"
          options={visibleEventOptions}
          value={config.notification.events ?? []}
          onChange={events => updateConfig(["notification", "events"], events)}
        />

        <label className="flex cursor-pointer items-center justify-between gap-3 rounded-xl border border-border/75 bg-secondary/30 p-3.5 sm:p-4">
          <div className="min-w-0 flex-1">
            <h4 className="text-sm font-medium">通知请求使用系统代理</h4>
            <p className="mt-0.5 text-xs text-muted-foreground">
              {unified
                ? "默认直连；开启后 Bark、Webhook、Server 酱与企业微信请求走 Lux「服务器设置 → 媒体服务 → 网络代理设置」"
                : "默认直连；开启后 Bark、Webhook、Server 酱与企业微信请求走「系统设置 → 出站 HTTP 代理」"}
            </p>
          </div>
          <Switch
            checked={Boolean(config.notification.use_proxy)}
            onCheckedChange={v => updateConfig(["notification", "use_proxy"], v)}
          />
        </label>

        {!embedded && (
          <div className="rounded-xl border border-border/75 bg-secondary/30 p-3.5 sm:p-4">
            <div className="flex items-start justify-between gap-3">
              <div className="min-w-0 flex-1">
                <h4 className="text-sm font-medium">邀请邮件 SMTP</h4>
                <p className="mt-0.5 text-xs text-muted-foreground">仅用于向新用户发送邀请注册链接，未启用时自动收起</p>
              </div>
              <label className="flex shrink-0 cursor-pointer items-center gap-2 whitespace-nowrap text-sm">
                <Switch checked={config.notification.email?.enabled ?? false} onCheckedChange={v => updateEmailNotification("enabled", v)} />
                启用
              </label>
            </div>
            {config.notification.email?.enabled && (
              <div className="mt-3.5 grid grid-cols-1 gap-3 border-t border-border/70 pt-3.5 md:grid-cols-2 xl:grid-cols-3">
                <div className="space-y-1.5">
                  <Label>SMTP 主机</Label>
                  <Input value={config.notification.email?.host ?? ""} onChange={e => updateEmailNotification("host", e.target.value)} placeholder="smtp.example.com" />
                </div>
                <div className="space-y-1.5">
                  <Label>端口</Label>
                  <Input value={config.notification.email?.port ?? "587"} onChange={e => updateEmailNotification("port", e.target.value)} placeholder="587" />
                </div>
                <div className="space-y-1.5">
                  <Label>发件人</Label>
                  <Input value={config.notification.email?.from ?? ""} onChange={e => updateEmailNotification("from", e.target.value)} placeholder="Hexgate <noreply@example.com>" />
                </div>
                <div className="space-y-1.5">
                  <Label>账号</Label>
                  <Input value={config.notification.email?.username ?? ""} onChange={e => updateEmailNotification("username", e.target.value)} placeholder="SMTP 用户名" />
                </div>
                <div className="space-y-1.5 md:col-span-2">
                  <Label>密码 / 授权码</Label>
                  <Input type="password" value={config.notification.email?.password ?? ""} onChange={e => updateEmailNotification("password", e.target.value)} placeholder="SMTP 密码或授权码" />
                </div>
              </div>
            )}
          </div>
        )}

        {notificationCards.length === 0 && (
          <div className="rounded-xl border border-dashed border-border px-4 py-6 text-center text-xs text-muted-foreground">还没有通知通道，点击右上角「新增通道」添加</div>
        )}
        <div className="space-y-3">
          {notificationCards.map((card, cardIdx) => (
            <div key={`${card.kind}-${card.index}`} className="rounded-xl border border-border/75 bg-secondary/30 p-4">
              {card.kind === "bark" ? (
                <div className="grid gap-3 lg:grid-cols-[104px_minmax(0,140px)_minmax(0,1fr)_auto] lg:items-start">
                  <div className="space-y-2">
                    <Label>通知方式</Label>
                    <NotificationKindSelect value={card.kind} onChange={kind => changeNotificationKind(card, kind)} />
                  </div>
                  <div className="space-y-2">
                    <Label>名称</Label>
                    <Input
                      value={card.data.name}
                      onChange={e => updateBark(card.index, "name", e.target.value)}
                      placeholder={`通知 #${cardIdx + 1}`}
                    />
                  </div>
                  <div className="space-y-2">
                    <Label>完整推送地址</Label>
                    <Input value={card.data.url} onChange={e => updateBark(card.index, "url", e.target.value)} placeholder="https://api.day.app/你的Key" />
                  </div>
                  <div className="flex items-center justify-between gap-2 lg:justify-end lg:pt-7">
                    <label className="flex items-center gap-2 text-sm">
                      <Switch checked={card.data.enabled} onCheckedChange={v => updateBark(card.index, "enabled", v)} />
                      启用
                    </label>
                    <Button type="button" size="icon-sm" variant="ghost" onClick={() => removeNotification(card)} title="删除通知">
                      <Trash2 className="h-4 w-4" />
                    </Button>
                  </div>
                </div>
              ) : card.kind === "webhook" ? (
                <div className="grid gap-3 lg:grid-cols-[104px_minmax(0,140px)_minmax(0,1fr)_auto] lg:items-start">
                  <div className="space-y-2">
                    <Label>通知方式</Label>
                    <NotificationKindSelect value={card.kind} onChange={kind => changeNotificationKind(card, kind)} />
                  </div>
                  <div className="space-y-2">
                    <Label>名称</Label>
                    <Input
                      value={card.data.name}
                      onChange={e => updateWebhook(card.index, "name", e.target.value)}
                      placeholder={`通知 #${cardIdx + 1}`}
                    />
                  </div>
                  <div className="space-y-2 lg:row-span-2 lg:flex lg:h-full lg:flex-col lg:self-stretch">
                    <Label>Body 模板</Label>
                    <Textarea
                      value={card.data.body}
                      onChange={e => updateWebhook(card.index, "body", e.target.value)}
                      placeholder={`{
  "source": "hexgate",
  "title": "{{title}}",
  "content": "{{content}}",
  "image": "{{image}}",
  "icon": "{{icon}}",
  "timestamp": "{{timestamp}}"
}`}
                      className="min-h-[104px] resize-y overflow-y-auto font-mono lg:flex-1"
                    />
                  </div>
                  <div className="flex items-center justify-between gap-2 lg:justify-end lg:pt-7">
                    <label className="flex items-center gap-2 text-sm">
                      <Switch checked={card.data.enabled} onCheckedChange={v => updateWebhook(card.index, "enabled", v)} />
                      启用
                    </label>
                    <Button type="button" size="icon-sm" variant="ghost" onClick={() => removeNotification(card)} title="删除通知">
                      <Trash2 className="h-4 w-4" />
                    </Button>
                  </div>
                  <div className="space-y-2 lg:col-span-2">
                    <Label>Webhook URL</Label>
                    <Input value={card.data.url} onChange={e => updateWebhook(card.index, "url", e.target.value)} placeholder="https://example.com/webhook" />
                  </div>
                </div>
              ) : card.kind === "serverchan" ? (
                <div className="grid gap-3 lg:grid-cols-[104px_minmax(0,140px)_minmax(0,1fr)_minmax(0,1fr)_auto] lg:items-start">
                  <div className="space-y-2">
                    <Label>通知方式</Label>
                    <NotificationKindSelect value={card.kind} onChange={kind => changeNotificationKind(card, kind)} />
                  </div>
                  <div className="space-y-2">
                    <Label>名称</Label>
                    <Input
                      value={card.data.name}
                      onChange={e => updateServerChan(card.index, "name", e.target.value)}
                      placeholder={`通知 #${cardIdx + 1}`}
                    />
                  </div>
                  <div className="space-y-2">
                    <Label>UID</Label>
                    <Input value={card.data.uid} onChange={e => updateServerChan(card.index, "uid", e.target.value)} placeholder="你的 UID" />
                  </div>
                  <div className="space-y-2">
                    <Label>SendKey</Label>
                    <Input value={card.data.sendkey} onChange={e => updateServerChan(card.index, "sendkey", e.target.value)} placeholder="你的 SendKey" />
                  </div>
                  <div className="flex items-center justify-between gap-2 lg:justify-end lg:pt-7">
                    <label className="flex items-center gap-2 text-sm">
                      <Switch checked={card.data.enabled} onCheckedChange={v => updateServerChan(card.index, "enabled", v)} />
                      启用
                    </label>
                    <Button type="button" size="icon-sm" variant="ghost" onClick={() => removeNotification(card)} title="删除通知">
                      <Trash2 className="h-4 w-4" />
                    </Button>
                  </div>
                  <div className="space-y-2 lg:col-start-3">
                    <Label>标签</Label>
                    <Input value={card.data.tags} onChange={e => updateServerChan(card.index, "tags", e.target.value)} placeholder="Hexgate" />
                  </div>
                  <div className="space-y-2">
                    <Label>摘要</Label>
                    <Input value={card.data.short} onChange={e => updateServerChan(card.index, "short", e.target.value)} placeholder="留空自动使用正文" />
                  </div>
                </div>
              ) : (
                <div className="space-y-3">
                  <div className="grid gap-3 lg:grid-cols-[104px_minmax(0,180px)_minmax(0,1fr)_auto] lg:items-start">
                    <div className="space-y-2">
                      <Label>通知方式</Label>
                      <NotificationKindSelect value={card.kind} onChange={kind => changeNotificationKind(card, kind)} />
                    </div>
                    <div className="space-y-2">
                      <Label>名称</Label>
                      <Input
                        value={card.data.name}
                        onChange={e => updateWeChatWorkApp(card.index, "name", e.target.value)}
                        placeholder={`通知 #${cardIdx + 1}`}
                      />
                    </div>
                    <div className="space-y-2">
                      <Label>管理员白名单</Label>
                      <Input value={card.data.admin_users} onChange={e => updateWeChatWorkApp(card.index, "admin_users", e.target.value)} placeholder="默认 @all，多个 UserID 用逗号或换行分隔" />
                    </div>
                    <div className="flex items-center justify-between gap-2 lg:justify-end lg:pt-7">
                      <label className="flex items-center gap-2 text-sm">
                        <Switch checked={card.data.enabled} onCheckedChange={v => updateWeChatWorkApp(card.index, "enabled", v)} />
                        启用
                      </label>
                      <Button type="button" size="icon-sm" variant="ghost" onClick={() => removeNotification(card)} title="删除通知">
                        <Trash2 className="h-4 w-4" />
                      </Button>
                    </div>
                  </div>
                  <div className="grid gap-3 md:grid-cols-2 xl:grid-cols-4">
                    <div className="space-y-2">
                      <Label>企业ID</Label>
                      <Input value={card.data.corp_id} onChange={e => updateWeChatWorkApp(card.index, "corp_id", e.target.value)} placeholder="wwxxxxxxxxxxxxxxxx" />
                    </div>
                    <div className="space-y-2">
                      <Label>应用 AgentId</Label>
                      <Input value={card.data.agent_id} onChange={e => updateWeChatWorkApp(card.index, "agent_id", e.target.value)} placeholder="1000005" />
                    </div>
                    <div className="space-y-2">
                      <Label>应用 Secret</Label>
                      <Input value={card.data.secret} onChange={e => updateWeChatWorkApp(card.index, "secret", e.target.value)} placeholder="企业微信自建应用的 Secret" />
                    </div>
                    <div className="space-y-2">
                      <Label>代理地址</Label>
                      <Input value={card.data.proxy_url} onChange={e => updateWeChatWorkApp(card.index, "proxy_url", e.target.value)} placeholder="留空使用企业微信官方接口" />
                    </div>
                    <div className="space-y-2">
                      <Label>Token</Label>
                      <Input value={card.data.token} onChange={e => updateWeChatWorkApp(card.index, "token", e.target.value)} placeholder="API 接收消息配置中的 Token" />
                    </div>
                    <div className="space-y-2">
                      <Label>EncodingAESKey</Label>
                      <Input value={card.data.encoding_aes_key} onChange={e => updateWeChatWorkApp(card.index, "encoding_aes_key", e.target.value)} placeholder="API 接收消息配置中的 EncodingAESKey" />
                    </div>
                    <div className="space-y-2 md:col-span-2 xl:col-span-2">
                      <Label>接收消息服务器 URL</Label>
                      <div className="flex items-center gap-2">
                        <Input readOnly value={wechatWorkCallbackPath(card.index)} className="min-w-0 flex-1" />
                        <Button type="button" variant="outline" size="icon" className="shrink-0" onClick={() => copyWeChatWorkCallbackPath(card.index)} title="复制企业微信回调地址">
                          <Copy className="h-3.5 w-3.5" />
                        </Button>
                      </div>
                    </div>
                  </div>
                </div>
              )}
              {card.kind === "webhook" && (
                <p className="mt-2 text-xs text-muted-foreground">留空使用默认 JSON；支持 {"{{title}}"}、{"{{content}}"}、{"{{image}}"}、{"{{icon}}"}</p>
              )}
            </div>
          ))}
        </div>

        <Dialog>
          <DialogTrigger asChild>
            <Button size="xs" variant="outline" disabled={!config.notification.enabled}>
              <Send className="mr-2 h-3.5 w-3.5" />
              测试通知
            </Button>
          </DialogTrigger>
          <DialogContent className="max-w-lg">
            <DialogHeader>
              <DialogTitle>测试通知</DialogTitle>
              <DialogDescription>发送一条测试消息到已启用的通知通道。</DialogDescription>
            </DialogHeader>
            <div className="grid gap-4">
              <div className="space-y-2">
                <Label>测试标题</Label>
                <Input value={notificationTest.title} onChange={e => setNotificationTest(prev => ({ ...prev, title: e.target.value }))} />
              </div>
              <div className="space-y-2">
                <Label>测试内容</Label>
                <Textarea value={notificationTest.content} onChange={e => setNotificationTest(prev => ({ ...prev, content: e.target.value }))} className="min-h-[88px]" />
              </div>
            </div>
            <DialogFooter>
              <Button size="xs" onClick={testNotification} disabled={testingNotification || !config.notification.enabled}>
                {testingNotification ? <Loader2 className="mr-2 h-3.5 w-3.5 animate-spin" /> : <Send className="mr-2 h-3.5 w-3.5" />}
                发送测试通知
              </Button>
            </DialogFooter>
          </DialogContent>
        </Dialog>
      </CardContent>
    </Card>
  )
}
