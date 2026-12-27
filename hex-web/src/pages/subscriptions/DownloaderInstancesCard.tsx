import {
  AppWindow,
  CheckCircle2,
  ChevronRight,
  FolderSearch,
  HardDrive,
  ListChecks,
  Pencil,
  Trash2,
  XCircle,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Badge } from "@/components/ui/badge"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { EmptyState } from "@/components/ui/empty-state"
import { formatDownloaderBytes } from "./downloaderPanelUtils"
import type {
  DownloaderStatus,
  LandingCheckResult,
  PluginDescriptor,
  PluginInstance,
} from "./types"

export function DownloaderInstancesCard({
  plugins,
  instances,
  statuses,
  detectingInstanceID,
  onCreatePlugin,
  onOpenConsole,
  onOpenSandbox,
  onQuickDetect,
  onEdit,
  onDelete,
}: {
  plugins: PluginDescriptor[]
  instances: PluginInstance[]
  statuses: Record<string, DownloaderStatus | null>
  detectingInstanceID: string | null
  onCreatePlugin: (desc: PluginDescriptor) => void
  onOpenConsole: (instanceId: string) => void
  onOpenSandbox: (target: { pluginId: string; instanceId: string; manifest: PluginDescriptor["manifest"]; title: string }) => void
  onQuickDetect: (inst: PluginInstance) => void
  onEdit: (inst: PluginInstance) => void
  onDelete: (inst: PluginInstance) => void
}) {
  return (
    <Card className="overflow-hidden">
      <CardHeader className="border-b border-border py-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div>
            <CardTitle className="text-sm font-semibold">已配置下载器（{instances.length}）</CardTitle>
            <CardDescription className="text-xs">
              点击下载器进入 Hexgate 独立控制台管理种子、文件选集、限速与 Tracker；完成后通过同盘硬链暂存上传至云盘
            </CardDescription>
          </div>
        </div>
      </CardHeader>
      <CardContent className="p-0">
        {instances.length === 0 ? (
          <div className="p-5">
            {plugins.length === 0 ? (
              <EmptyState title="未检测到下载器插件" description="请先运行 make build-downloaders 构建 qBittorrent / Transmission 下载器插件" />
            ) : (
              <div className="grid gap-3 sm:grid-cols-2">
                {plugins.map(desc => (
                  <button
                    key={desc.id}
                    type="button"
                    onClick={() => onCreatePlugin(desc)}
                    className="flex items-start gap-3 rounded-xl border border-border bg-card p-3.5 text-left transition-colors hover:border-primary/50 hover:bg-muted/30 cursor-pointer"
                  >
                    <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-xl bg-emerald-500/12 text-xs font-bold text-emerald-600 dark:text-emerald-400">
                      {desc.id === "qbittorrent" ? "qB" : desc.id === "transmission" ? "TR" : "DL"}
                    </div>
                    <div className="min-w-0">
                      <div className="flex items-center gap-1.5">
                        <span className="text-xs font-semibold text-foreground">{desc.manifest.display_name || desc.id}</span>
                        <Badge variant={desc.running ? "success" : "outline"} className="px-1.5 py-0 text-[10px]">
                          {desc.running ? `v${desc.manifest.version}` : "待启动"}
                        </Badge>
                      </div>
                      <p className="mt-1 text-[11px] text-muted-foreground">
                        支持整季包暂停挑集、已有整包扩选、并行换源与限速查询
                      </p>
                    </div>
                  </button>
                ))}
              </div>
            )}
          </div>
        ) : (
          <div className="divide-y divide-border">
            {instances.map(inst => {
              const st = statuses[inst.id]
              const isQB = inst.type === "qbittorrent"
              const desc = plugins.find(p => p.id === inst.type)
              return (
                <div
                  key={inst.id}
                  onClick={() => onOpenConsole(inst.id)}
                  className="group flex flex-wrap items-center justify-between gap-3 px-4 py-3 text-xs transition-colors hover:bg-muted/35 cursor-pointer"
                >
                  <div className="flex min-w-0 flex-1 items-center gap-3">
                    <div
                      className={`flex h-9 w-9 shrink-0 items-center justify-center rounded-xl text-xs font-bold ${
                        isQB
                          ? "bg-emerald-500/12 text-emerald-600 dark:text-emerald-400"
                          : "bg-amber-500/12 text-amber-600 dark:text-amber-400"
                      }`}
                    >
                      {isQB ? "qB" : "TR"}
                    </div>
                    <div className="min-w-0 flex-1">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="truncate text-[13px] font-semibold text-foreground transition-colors group-hover:text-primary">{inst.name}</span>
                        <Badge variant="outline" className="px-1.5 py-0 text-[10px]">{inst.type}</Badge>
                        {st?.ok ? (
                          <Badge variant="success" className="px-1.5 py-0 text-[10px]">
                            {st.version || "在线"} · 余 {formatDownloaderBytes(st.free_space_bytes)}
                          </Badge>
                        ) : (
                          <Badge variant={inst.enabled ? "warning" : "default"} className="px-1.5 py-0 text-[10px]">
                            {inst.enabled ? "未连通/检查中" : "已停用"}
                          </Badge>
                        )}
                      </div>
                      <p className="mt-0.5 truncate text-[11px] text-muted-foreground">
                        {inst.base_url} · ID: {inst.id}
                      </p>
                    </div>
                  </div>
                  <div className="flex w-full flex-wrap items-center justify-end gap-1.5 sm:w-auto" onClick={e => e.stopPropagation()}>
                    <Button
                      size="sm"
                      variant="secondary"
                      className="h-7 px-2.5 text-xs font-medium text-primary hover:bg-primary/14"
                      onClick={() => onOpenConsole(inst.id)}
                    >
                      <ListChecks className="mr-1 h-3.5 w-3.5" />
                      管理任务
                      <ChevronRight className="ml-0.5 h-3.5 w-3.5" />
                    </Button>
                    {desc?.manifest.ui_entry?.entry_path && (
                      <Button
                        size="sm"
                        variant="ghost"
                        className="h-7 px-2.5 text-xs"
                        onClick={() =>
                          onOpenSandbox({
                            pluginId: desc.id,
                            instanceId: inst.id,
                            manifest: desc.manifest,
                            title: `${inst.name} · ${desc.manifest.ui_entry?.title || "插件界面"}`,
                          })
                        }
                      >
                        <AppWindow className="mr-1 h-3.5 w-3.5" />
                        {desc.manifest.ui_entry.title || "插件界面"}
                      </Button>
                    )}
                    <Button
                      size="sm"
                      variant="ghost"
                      className="h-7 px-2.5 text-xs"
                      disabled={detectingInstanceID === inst.id}
                      onClick={() => onQuickDetect(inst)}
                      title="自动匹配下载器路径在 Hexgate 内的容器对应路径"
                    >
                      <FolderSearch className={`mr-1 h-3.5 w-3.5 ${detectingInstanceID === inst.id ? "animate-pulse" : ""}`} />
                      {detectingInstanceID === inst.id ? "匹配中..." : "匹配路径"}
                    </Button>
                    <Button size="sm" variant="outline" className="h-7 px-2.5 text-xs" onClick={() => onEdit(inst)}>
                      <Pencil className="mr-1 h-3 w-3" />
                      编辑
                    </Button>
                    <Button
                      size="sm"
                      variant="ghost"
                      className="h-7 px-1.5 text-muted-foreground hover:text-rose-500"
                      onClick={() => onDelete(inst)}
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                    </Button>
                  </div>
                </div>
              )
            })}
          </div>
        )}
      </CardContent>
    </Card>
  )
}

export function DownloaderLandingHealthCard({ checks }: { checks: LandingCheckResult[] }) {
  return (
    <Card>
      <CardHeader className="pb-2">
        <CardTitle className="flex items-center gap-1.5 text-sm">
          <HardDrive className="h-4 w-4 text-primary" />
          宿主机路径映射与同盘硬链（st_dev）体检
        </CardTitle>
        <CardDescription className="text-xs">
          支持通过已完成文件指纹或反向哈希探针（空 qB 也适用）一键自动识别容器路径，并在下载目录内自动建立同盘硬链暂存（
          <code className="rounded bg-muted px-1">.hexgate-staging</code>）；未配置时也会在首个任务下载完成后自动学习
        </CardDescription>
      </CardHeader>
      <CardContent>
        {checks.length === 0 ? (
          <p className="text-xs text-muted-foreground">暂无已配置的下载目录可体检（添加下载器并填写默认下载目录后将自动检测同盘硬链状态）</p>
        ) : (
          <div className="space-y-2">
            {checks.map((lc, i) => (
              <div
                key={`${lc.downloader_id}-${i}`}
                className="flex flex-col gap-2 rounded-md border border-border p-2.5 text-xs sm:flex-row sm:items-center sm:justify-between"
              >
                <div className="min-w-0">
                  <div className="break-all font-medium">
                    {lc.downloader_id || "通用"}：{lc.remote_prefix} → {lc.local_prefix}
                  </div>
                  <p className="text-[11px] text-muted-foreground">{lc.message}</p>
                </div>
                {lc.readable && lc.same_device ? (
                  <Badge className="shrink-0 self-start border-emerald-500/30 bg-emerald-500/15 text-emerald-600 sm:self-center">
                    <CheckCircle2 className="mr-1 h-3 w-3" />
                    同盘硬链就绪
                  </Badge>
                ) : lc.readable ? (
                  <Badge variant="warning" className="shrink-0 self-start sm:self-center">跨盘复制模式</Badge>
                ) : (
                  <Badge variant="destructive" className="shrink-0 self-start sm:self-center">
                    <XCircle className="mr-1 h-3 w-3" />
                    目录不可见
                  </Badge>
                )}
              </div>
            ))}
          </div>
        )}
      </CardContent>
    </Card>
  )
}
