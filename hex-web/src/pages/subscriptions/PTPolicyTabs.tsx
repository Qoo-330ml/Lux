import {
  Check,
  Copy,
  FlaskConical,
  KeyRound,
  RefreshCw,
  ShieldCheck,
  Trash2,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Badge } from "@/components/ui/badge"
import { Switch } from "@/components/ui/switch"
import { isUnifiedLuxSpa } from "@/lib/utils"
import type { PTCookieSyncConfigView, PTCookieSyncReport } from "./types"

export function PTSearchPolicyTab({
  ptSearchMode,
  onSearchModeChange,
  ptVerifyRSS,
  onVerifyRSSChange,
  ptFallback24h,
  onFallback24hChange,
  feedPollInterval,
  onFeedPollIntervalChange,
  savingSync,
  onSave,
}: {
  ptSearchMode: "initial_then_rss" | "rss_only" | "always_active"
  onSearchModeChange: (mode: "initial_then_rss" | "rss_only" | "always_active") => void
  ptVerifyRSS: boolean
  onVerifyRSSChange: (checked: boolean) => void
  ptFallback24h: boolean
  onFallback24hChange: (checked: boolean) => void
  feedPollInterval: string
  onFeedPollIntervalChange: (value: string) => void
  savingSync: boolean
  onSave: () => void
}) {
  return (
    <div className="space-y-3.5">
      <div className="space-y-2">
        <Label className="text-xs font-medium">PT 站点日常找种模式（手动点击「立即搜索」始终可用）</Label>
        <div className="space-y-2">
          {[
            {
              value: "initial_then_rss" as const,
              title: "首搜后转纯 RSS（推荐）",
              desc: "新订阅 / 新集播出时主动搜站 1 次拉齐存量，日常只走 RSS 零刷站",
            },
            {
              value: "rss_only" as const,
              title: "仅走 RSS 被动追更",
              desc: "定时任务永不主动搜 PT 站，仅靠 RSS 匹配，老资源靠手动点搜",
            },
            {
              value: "always_active" as const,
              title: "持续定时主动补搜",
              desc: "保留传统退避定时搜站（30~180 分钟递增），适合无 RSS 站点",
            },
          ].map(opt => {
            const active = ptSearchMode === opt.value
            return (
              <button
                key={opt.value}
                type="button"
                onClick={() => onSearchModeChange(opt.value)}
                className={`w-full rounded-xl border p-3 text-left transition-colors cursor-pointer ${
                  active
                    ? "border-primary bg-primary/8"
                    : "border-border bg-card hover:bg-muted/40"
                }`}
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="font-semibold text-foreground">{opt.title}</span>
                  {active && <Badge variant="success" className="text-[10px]">当前</Badge>}
                </div>
                <p className="mt-1 text-[11px] text-muted-foreground">{opt.desc}</p>
              </button>
            )
          })}
        </div>
      </div>

      <div className="divide-y divide-border rounded-xl border border-border bg-card">
        <div className="flex items-start justify-between gap-3 p-3.5">
          <div className="space-y-0.5">
            <div className="font-medium text-foreground">RSS 命中按需核验 Free / H&amp;R / 做种数</div>
            <p className="text-[11px] text-muted-foreground">
              仅对通过标题与画质筛选的 1~3 条 RSS 命中候选查一次详情页补齐促销与 H&amp;R 并缓存 14 天
            </p>
          </div>
          <Switch checked={ptVerifyRSS} onCheckedChange={onVerifyRSSChange} />
        </div>

        <div className="flex items-start justify-between gap-3 p-3.5">
          <div className="space-y-0.5">
            <div className="font-medium text-foreground">24 小时缺集低频兜底搜索</div>
            <p className="text-[11px] text-muted-foreground">
              首搜后转纯 RSS 模式下，若已播缺口超过 24 小时仍未被 RSS 捕获，允许低频补搜 1 次 PT 站
            </p>
          </div>
          <Switch
            checked={ptFallback24h}
            disabled={ptSearchMode !== "initial_then_rss"}
            onCheckedChange={onFallback24hChange}
          />
        </div>

        <div className="space-y-1.5 p-3.5">
          <Label className="text-xs">被动 RSS / Feed 轮询间隔（分钟）</Label>
          <div className="flex flex-col gap-1.5 sm:flex-row sm:items-center sm:gap-2.5">
            <Input
              type="number"
              min={1}
              max={1440}
              className="h-9 sm:h-8 w-28 shrink-0 text-xs"
              value={feedPollInterval}
              onChange={e => onFeedPollIntervalChange(e.target.value)}
            />
            <span className="min-w-0 text-[11px] text-muted-foreground">
              默认 20 分钟；未被引用的站点及追平空窗期自动休眠，支持 ETag / 304 缓存
            </span>
          </div>
        </div>
      </div>

      <div className="flex justify-end">
        <Button type="button" size="sm" disabled={savingSync} onClick={onSave}>
          {savingSync ? "保存中..." : "保存策略配置"}
        </Button>
      </div>
    </div>
  )
}

export function PTCookieCloudTab({
  syncConfig,
  ccEnabled,
  onCcEnabledChange,
  ccAutoCreate,
  onCcAutoCreateChange,
  ccUseProxy,
  onCcUseProxyChange,
  ccURL,
  onCcURLChange,
  ccUUID,
  onCcUUIDChange,
  ccInterval,
  onCcIntervalChange,
  ccPassword,
  onCcPasswordChange,
  ccUserAgent,
  onCcUserAgentChange,
  savingSync,
  runningSync,
  onSave,
  onRunNow,
}: {
  syncConfig: PTCookieSyncConfigView | null
  ccEnabled: boolean
  onCcEnabledChange: (checked: boolean) => void
  ccAutoCreate: boolean
  onCcAutoCreateChange: (checked: boolean) => void
  ccUseProxy: boolean
  onCcUseProxyChange: (checked: boolean) => void
  ccURL: string
  onCcURLChange: (value: string) => void
  ccUUID: string
  onCcUUIDChange: (value: string) => void
  ccInterval: string
  onCcIntervalChange: (value: string) => void
  ccPassword: string
  onCcPasswordChange: (value: string) => void
  ccUserAgent: string
  onCcUserAgentChange: (value: string) => void
  savingSync: boolean
  runningSync: boolean
  onSave: () => void
  onRunNow: (dryRun: boolean) => void
}) {
  return (
    <div className="space-y-3.5">
      <div className="divide-y divide-border rounded-xl border border-border bg-card">
        <label className="flex items-center justify-between gap-3 p-3.5 cursor-pointer">
          <div>
            <div className="font-medium text-foreground">开启 CookieCloud 定时自动同步</div>
            <p className="text-[11px] text-muted-foreground">自动保活已接入 PT 站点 Cookie 并补全缺失 Passkey</p>
          </div>
          <Switch checked={ccEnabled} onCheckedChange={onCcEnabledChange} />
        </label>
        <label className="flex items-center justify-between gap-3 p-3.5 cursor-pointer">
          <div>
            <div className="font-medium text-foreground">命中内置 PT 站时自动创建源实例</div>
            <p className="text-[11px] text-muted-foreground">首次同步发现已登录的新站点时自动加入「我的 PT 站点」</p>
          </div>
          <Switch checked={ccAutoCreate} onCheckedChange={onCcAutoCreateChange} />
        </label>
        <label className="flex items-center justify-between gap-3 p-3.5 cursor-pointer">
          <div>
            <div className="font-medium text-foreground">使用系统代理</div>
            <p className="text-[11px] text-muted-foreground">
              {isUnifiedLuxSpa()
                ? "默认直连；开启后拉取 CookieCloud 时走 Lux「服务器设置 → 媒体服务 → 网络代理设置」"
                : "默认直连；开启后拉取 CookieCloud 时走「系统设置 → 出站 HTTP 代理」"}
            </p>
          </div>
          <Switch checked={ccUseProxy} onCheckedChange={onCcUseProxyChange} />
        </label>
      </div>

      <div className="space-y-3 rounded-xl border border-border bg-card p-3.5">
        <div className="space-y-1">
          <Label className="text-xs">CookieCloud 服务器地址</Label>
          <Input
            className="h-8 text-xs"
            placeholder="https://cookiecloud.example.com 或 http://127.0.0.1:8088"
            value={ccURL}
            onChange={e => onCcURLChange(e.target.value)}
          />
        </div>
        <div className="grid gap-3 sm:grid-cols-2">
          <div className="space-y-1">
            <Label className="text-xs">用户 Key (UUID)</Label>
            <Input
              className="h-8 text-xs"
              placeholder="CookieCloud 插件中的用户 KEY"
              value={ccUUID}
              onChange={e => onCcUUIDChange(e.target.value)}
            />
          </div>
          <div className="space-y-1">
            <Label className="text-xs">定时同步间隔（分钟）</Label>
            <Input
              type="number"
              min={15}
              max={1440}
              className="h-8 text-xs"
              value={ccInterval}
              onChange={e => onCcIntervalChange(e.target.value)}
            />
          </div>
        </div>
        <div className="space-y-1">
          <div className="flex items-center justify-between">
            <Label className="text-xs">端到端加密密码</Label>
            {syncConfig?.cookiecloud_has_password && ccPassword === "" && (
              <span className="text-[11px] text-emerald-600 dark:text-emerald-400">已保存（留空不变）</span>
            )}
          </div>
          <Input
            type="password"
            className="h-8 text-xs"
            placeholder="CookieCloud 端到端加密密码"
            value={ccPassword}
            onChange={e => onCcPasswordChange(e.target.value)}
          />
        </div>
        <div className="space-y-1">
          <Label className="text-xs">默认 User-Agent（可选）</Label>
          <Input
            className="h-8 text-xs"
            placeholder="留空使用默认 UA"
            value={ccUserAgent}
            onChange={e => onCcUserAgentChange(e.target.value)}
          />
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-2">
        <Button type="button" size="sm" disabled={savingSync} onClick={onSave}>
          {savingSync ? "保存中..." : "保存配置"}
        </Button>
        <Button type="button" size="sm" variant="outline" disabled={runningSync} onClick={() => onRunNow(true)}>
          <FlaskConical className="mr-1.5 h-3.5 w-3.5" />
          {runningSync ? "拉取中..." : "试运行预览"}
        </Button>
        <Button type="button" size="sm" variant="outline" disabled={runningSync} onClick={() => onRunNow(false)}>
          <RefreshCw className={`mr-1.5 h-3.5 w-3.5 ${runningSync ? "animate-spin" : ""}`} />
          立即同步一次
        </Button>
      </div>
    </div>
  )
}

export function PTExtensionSyncTab({
  syncConfig,
  freshExtToken,
  extAutoCreate,
  onExtAutoCreateChange,
  rotatingToken,
  savingSync,
  copiedKey,
  origin,
  pushCurlExample,
  onRotateToken,
  onRevokeToken,
  onCopyText,
  onSave,
}: {
  syncConfig: PTCookieSyncConfigView | null
  freshExtToken: string
  extAutoCreate: boolean
  onExtAutoCreateChange: (checked: boolean) => void
  rotatingToken: boolean
  savingSync: boolean
  copiedKey: string
  origin: string
  pushCurlExample: string
  onRotateToken: () => void
  onRevokeToken: () => void
  onCopyText: (key: string, text: string) => void
  onSave: () => void
}) {
  return (
    <div className="space-y-3.5">
      <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border bg-card p-3.5">
        <div className="flex min-w-0 flex-1 items-start gap-2.5">
          <KeyRound className="mt-0.5 h-4 w-4 shrink-0 text-primary" />
          <div className="min-w-0">
            <p className="font-medium text-foreground">
              浏览器扩展同步令牌{" "}
              {syncConfig?.extension_has_token ? (
                <Badge variant="success" className="ml-1 text-[10px]">已启用 ({syncConfig.extension_token_preview})</Badge>
              ) : (
                <Badge variant="outline" className="ml-1 text-[10px]">未生成</Badge>
              )}
            </p>
            <p className="text-[11px] text-muted-foreground">
              仅限调用 /api/pt/extension/* 同步 Cookie，不支持管理操作
            </p>
          </div>
        </div>
        <div className="flex items-center gap-1.5">
          <Button type="button" size="sm" variant="outline" className="h-7 text-xs" disabled={rotatingToken} onClick={onRotateToken}>
            {syncConfig?.extension_has_token ? "轮换令牌" : "生成同步令牌"}
          </Button>
          {syncConfig?.extension_has_token && (
            <Button
              type="button"
              size="sm"
              variant="ghost"
              className="h-7 px-2 text-rose-500"
              disabled={rotatingToken}
              onClick={onRevokeToken}
            >
              <Trash2 className="h-3.5 w-3.5" />
            </Button>
          )}
        </div>
      </div>

      {freshExtToken && (
        <div className="flex items-center justify-between gap-2 rounded-xl border border-emerald-500/40 bg-emerald-500/10 p-3">
          <div className="min-w-0">
            <p className="text-[11px] font-medium text-emerald-700 dark:text-emerald-300">
              新令牌仅显示一次，请立即复制到扩展中：
            </p>
            <code className="block truncate font-mono text-xs text-foreground">{freshExtToken}</code>
          </div>
          <Button
            type="button"
            size="sm"
            variant="outline"
            className="h-7 shrink-0 text-xs"
            onClick={() => onCopyText("token", freshExtToken)}
          >
            {copiedKey === "token" ? <Check className="mr-1 h-3 w-3" /> : <Copy className="mr-1 h-3 w-3" />}
            复制
          </Button>
        </div>
      )}

      <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border bg-card p-3">
        <label className="flex min-w-0 flex-1 items-center gap-2 cursor-pointer">
          <Switch checked={extAutoCreate} onCheckedChange={onExtAutoCreateChange} />
          <span>允许扩展推送命中内置 PT 站时自动创建源实例</span>
        </label>
        <Button type="button" size="sm" variant="outline" className="h-7 shrink-0 text-xs" disabled={savingSync} onClick={onSave}>
          保存开关
        </Button>
      </div>

      <div className="space-y-2 rounded-xl border border-border bg-card p-3.5">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="font-medium text-foreground">扩展推送接口示例（已开启 CORS）</span>
          <Button
            type="button"
            size="sm"
            variant="ghost"
            className="h-6 shrink-0 px-2 text-[11px]"
            onClick={() => onCopyText("curl", pushCurlExample)}
          >
            {copiedKey === "curl" ? <Check className="mr-1 h-3 w-3" /> : <Copy className="mr-1 h-3 w-3" />}
            复制示例
          </Button>
        </div>
        <p className="break-words text-[11px] text-muted-foreground">
          探活：<code className="break-all rounded bg-muted px-1">GET {origin}/api/pt/extension/ping</code> · 支持站：
          <code className="break-all rounded bg-muted px-1">GET {origin}/api/pt/extension/sites</code>
        </p>
        <pre className="max-w-full overflow-x-auto rounded-lg bg-muted/60 p-2.5 font-mono text-[11px] text-foreground">
          {pushCurlExample}
        </pre>
      </div>
    </div>
  )
}

export function PTSyncReportCard({ report }: { report: PTCookieSyncReport }) {
  return (
    <div className="space-y-2 rounded-xl border border-border bg-muted/30 p-3.5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <ShieldCheck className="h-3.5 w-3.5 text-emerald-500" />
          <span className="font-medium text-foreground">
            {report.dry_run ? "试运行预览结果" : "最近一次同步结果"}（{report.source === "cookiecloud" ? "CookieCloud" : "浏览器扩展"}）
          </span>
        </div>
        <span className="text-[11px] text-muted-foreground">
          {new Date(report.synced_at).toLocaleString()}
        </span>
      </div>
      <p className="text-[11px] text-foreground">{report.summary}</p>
      {report.items && report.items.length > 0 && (
        <div className="max-h-44 space-y-1 overflow-y-auto pr-1">
          {report.items.map((it, idx) => (
            <div
              key={`${it.site_id}-${it.instance_id || idx}`}
              className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border/70 bg-background/80 px-2.5 py-1.5 text-[11px]"
            >
              <div className="flex items-center gap-1.5">
                <span className="font-medium text-foreground">{it.site_name || it.site_id}</span>
                {it.matched_domain && <span className="text-muted-foreground">({it.matched_domain})</span>}
              </div>
              <div className="flex items-center gap-1.5">
                <Badge
                  variant={
                    it.action === "updated" || it.action === "created"
                      ? "success"
                      : it.action === "unchanged"
                        ? "outline"
                        : "default"
                  }
                  className="text-[10px]"
                >
                  {it.action === "updated"
                    ? "已更新"
                    : it.action === "created"
                      ? "已新建"
                      : it.action === "unchanged"
                        ? "无变化"
                        : "跳过"}
                </Badge>
                {it.message && <span className="text-muted-foreground">{it.message}</span>}
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  )
}
