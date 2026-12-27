import { Loader2, Plus } from "lucide-react"
import { Button } from "@/components/ui/button"
import { normalizePluginType, type PluginDescriptor, type PluginInstance, type PluginManifest } from "@/lib/config"
import { getDriverBadgeColor, getDriverShort } from "./storagePoolUtils"

interface StoragePoolSidebarProps {
  instances: PluginInstance[]
  availablePlugins: PluginManifest[]
  descriptorMap: Record<string, PluginDescriptor>
  loadingPlugins: boolean
  connectedCount: number
  runningDrivers: number
  onAddInstance: (pluginID: string) => void
}

export default function StoragePoolSidebar({
  instances,
  availablePlugins,
  descriptorMap,
  loadingPlugins,
  connectedCount,
  runningDrivers,
  onAddInstance,
}: StoragePoolSidebarProps) {
  const enabledInstances = instances.filter(i => i.enabled)
  const lbCount = enabledInstances.filter(i => Boolean(i.host_policy?.load_balance_enabled)).length
  const rateLimitedCount = enabledInstances.filter(
    i => (i.host_policy?.qps ?? 0) > 0 || (i.host_policy?.max_concurrent ?? 0) > 0,
  ).length
  const boundEmbyTotal = instances.reduce((s, i) => s + (i.host_policy?.bound_emby_users?.length ?? 0), 0)
  const healthPct = enabledInstances.length > 0 ? Math.min((connectedCount / enabledInstances.length) * 100, 100) : 0

  return (
    <aside className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:sticky xl:top-4 xl:grid-cols-1">
      <div className="rounded-2xl border border-border/80 bg-card p-3.5 shadow-xs">
        <div className="mb-2.5 flex items-center justify-between gap-2">
          <span className="text-[12.5px] font-bold text-foreground">插件实例健康度</span>
          <span className={`inline-flex h-[18px] items-center rounded-full px-2 text-[10.5px] font-semibold tabular-nums ${
            enabledInstances.length > 0 && connectedCount === enabledInstances.length
              ? "bg-success/12 text-success"
              : "bg-muted text-muted-foreground"
          }`}>
            {connectedCount}/{enabledInstances.length} 已测通
          </span>
        </div>
        <div className="space-y-1.5">
          <div className="flex items-baseline justify-between text-[11.5px] tabular-nums">
            <span className="font-semibold text-foreground">启用实例 {enabledInstances.length} 个</span>
            <span className="text-[11px] font-semibold text-teal-600 dark:text-teal-400">{healthPct.toFixed(0)}%</span>
          </div>
          <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
            <div
              className="h-full rounded-full bg-gradient-to-r from-primary to-teal-500 transition-all duration-300"
              style={{ width: `${healthPct}%` }}
            />
          </div>
        </div>
        <div className="mt-2.5 grid grid-cols-2 gap-1.5 tabular-nums">
          <div className="rounded-xl bg-muted/50 px-2.5 py-2">
            <div className="text-[10.5px] text-muted-foreground">负载均衡池</div>
            <div className="mt-0.5 text-[15px] font-bold text-foreground">
              {lbCount} <span className="text-[11px] font-medium text-muted-foreground">实例</span>
            </div>
          </div>
          <div className="rounded-xl bg-muted/50 px-2.5 py-2">
            <div className="text-[10.5px] text-muted-foreground">宿主 QPS 受控</div>
            <div className="mt-0.5 text-[15px] font-bold text-foreground">
              {rateLimitedCount} <span className="text-[11px] font-medium text-muted-foreground">实例</span>
            </div>
          </div>
          <div className="rounded-xl bg-muted/50 px-2.5 py-2">
            <div className="text-[10.5px] text-muted-foreground">Emby 绑定</div>
            <div className="mt-0.5 text-[15px] font-bold text-foreground">
              {boundEmbyTotal} <span className="text-[11px] font-medium text-muted-foreground">用户</span>
            </div>
          </div>
          <div className="rounded-xl bg-muted/50 px-2.5 py-2">
            <div className="text-[10.5px] text-muted-foreground">UDS 驱动在线</div>
            <div className="mt-0.5 text-[15px] font-bold text-foreground">
              {runningDrivers}
              <span className="text-[11px] font-medium text-muted-foreground"> / {availablePlugins.length}</span>
            </div>
          </div>
        </div>
      </div>

      <div className="rounded-2xl border border-border/80 bg-card p-3.5 shadow-xs">
        <div className="mb-2.5 flex items-center justify-between gap-2">
          <span className="text-[12.5px] font-bold text-foreground">已加载存储驱动</span>
          {loadingPlugins ? (
            <Loader2 className="h-3.5 w-3.5 animate-spin text-muted-foreground" />
          ) : (
            <span className="text-[11px] text-muted-foreground">UDS 动态</span>
          )}
        </div>
        {availablePlugins.length === 0 ? (
          <p className="py-3 text-center text-xs text-muted-foreground">
            {loadingPlugins ? "正在扫描存储插件..." : "暂无可用外部存储插件"}
          </p>
        ) : (
          <div className="space-y-1.5">
            {availablePlugins.map(plug => {
              const desc = descriptorMap[plug.id]
              const count = instances.filter(i => (normalizePluginType(i.type) || "webdav") === plug.id).length
              return (
                <div
                  key={plug.id}
                  className="flex items-center justify-between gap-2 rounded-xl border border-transparent bg-muted/45 px-2.5 py-2 transition-colors hover:border-border"
                >
                  <div className="flex min-w-0 items-center gap-2">
                    <span className={`grid h-6 w-6 shrink-0 place-items-center rounded-md text-[10px] font-bold text-white ${getDriverBadgeColor(plug.id)}`}>
                      {getDriverShort(plug.id, plug.display_name)}
                    </span>
                    <div className="min-w-0">
                      <div className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
                        <span className={`h-1.5 w-1.5 shrink-0 rounded-full ${desc?.running ? "bg-success" : "bg-warning"}`} />
                        <span className="truncate">{plug.display_name || plug.id}</span>
                        <span className="shrink-0 font-mono text-[10px] font-normal text-muted-foreground">v{plug.version}</span>
                      </div>
                      <div className="truncate text-[10.5px] text-muted-foreground">
                        {plug.capabilities.slice(0, 3).join(" · ") || "VFS 存储"}
                        {count > 0 ? ` · ${count} 实例` : ""}
                      </div>
                    </div>
                  </div>
                  <Button
                    variant="outline"
                    size="xs"
                    onClick={() => onAddInstance(plug.id)}
                    className="h-6 shrink-0 border-primary/30 bg-primary/10 px-2 text-[11px] text-primary hover:bg-primary/15"
                  >
                    <Plus className="h-3 w-3" />
                    添加
                  </Button>
                </div>
              )
            })}
          </div>
        )}
      </div>
    </aside>
  )
}
