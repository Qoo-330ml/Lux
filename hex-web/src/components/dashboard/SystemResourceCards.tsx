import { memo, useCallback, useEffect, useRef, useState } from "react"
import { Cpu, HardDrive, MemoryStick, Network } from "lucide-react"
import { Skeleton } from "@/components/ui/skeleton"
import { formatSize } from "@/lib/config"
import { usePolling } from "@/lib/usePolling"
import { apiFetch } from "@/lib/utils"
import {
  loadDashboardResourceSelection,
  sanitizeDashboardResourceSelection,
  saveDashboardResourceSelection,
  totalNetworkInterface,
} from "@/pages/dashboardData"

interface CPUStats {
  usage: number
  cores: number
}

interface MemStats {
  total: number
  used: number
  used_percent: number
  available: number
}

interface DiskStats {
  total: number
  used: number
  used_percent: number
  free: number
  mount_point: string
  paths?: DiskPathOption[]
}

interface DiskPathOption {
  kind: string
  label: string
  path: string
}

interface NetworkInterfaceStats {
  name: string
  bytes_sent: number
  bytes_recv: number
}

interface NetworkStats {
  bytes_sent: number
  bytes_recv: number
  interface_name?: string
  interfaces?: NetworkInterfaceStats[]
  sampled_at?: number
}

interface SystemStats {
  cpu: CPUStats
  mem: MemStats
  disk: DiskStats
  network?: NetworkStats
}

interface NetworkSample {
  time: number
  down: number
  up: number
}

const networkHistoryLimit = 15
const systemPollIntervalMs = 5000

function formatRate(bytesPerSecond: number): string {
  const bytes = Math.round(bytesPerSecond)
  if (bytes <= 0) return "0 B/s"
  const units = ["B", "KB", "MB", "GB", "TB", "PB"]
  const i = Math.floor(Math.log(bytes) / Math.log(1024))
  return `${Math.round(bytes / Math.pow(1024, i))} ${units[i]}/s`
}

function barColorClass(percent: number): string {
  if (percent >= 90) return "bg-destructive"
  if (percent >= 75) return "bg-warning"
  return "bg-primary"
}

const NetworkSparkline = memo(function NetworkSparkline({ samples }: { samples: NetworkSample[] }) {
  const width = 160
  const height = 28
  const pad = 2
  const maxValue = Math.max(1, ...samples.flatMap(s => [s.down, s.up]))

  const pointsFor = (key: "down" | "up") => {
    if (samples.length === 0) return ""
    if (samples.length === 1) {
      const y = height - pad - (samples[0][key] / maxValue) * (height - pad * 2)
      return `${pad},${y} ${width - pad},${y}`
    }
    return samples
      .map((s, idx) => {
        const x = pad + (idx / (samples.length - 1)) * (width - pad * 2)
        const y = height - pad - (s[key] / maxValue) * (height - pad * 2)
        return `${x},${y}`
      })
      .join(" ")
  }

  return (
    <svg viewBox={`0 0 ${width} ${height}`} className="h-7 w-full overflow-visible">
      <line x1={pad} y1={height - pad} x2={width - pad} y2={height - pad} className="stroke-border" strokeWidth="1" />
      <polyline points={pointsFor("down")} fill="none" stroke="var(--mdy-accent)" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round" />
      <polyline points={pointsFor("up")} fill="none" className="stroke-muted-foreground" strokeWidth="1.25" strokeDasharray="2 2" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  )
})

export const SystemResourceCards = memo(function SystemResourceCards() {
  const [initialResourceSelection] = useState(loadDashboardResourceSelection)
  const [systemStats, setSystemStats] = useState<SystemStats | null>(null)
  const [networkHistory, setNetworkHistory] = useState<NetworkSample[]>([])
  const previousNetworkRef = useRef<NetworkStats | null>(null)
  const [selectedNetworkInterface, setSelectedNetworkInterface] = useState(initialResourceSelection.networkInterface || totalNetworkInterface)
  const [selectedDiskPath, setSelectedDiskPath] = useState(initialResourceSelection.diskPath || "")
  const [systemLoading, setSystemLoading] = useState(true)
  const [pickingDisk, setPickingDisk] = useState(false)
  const [pickingNet, setPickingNet] = useState(false)

  useEffect(() => {
    saveDashboardResourceSelection({ diskPath: selectedDiskPath, networkInterface: selectedNetworkInterface })
  }, [selectedDiskPath, selectedNetworkInterface])

  const applySystemStats = useCallback((data: SystemStats) => {
    const sampledAt = Date.now()
    const selection = sanitizeDashboardResourceSelection(
      { diskPath: selectedDiskPath, networkInterface: selectedNetworkInterface },
      {
        diskPaths: data.disk.paths?.map(item => item.path),
        networkInterfaces: data.network?.interfaces?.map(item => item.name),
      },
    )
    if (selection.diskPath !== selectedDiskPath) setSelectedDiskPath(selection.diskPath)
    if (selection.networkInterface !== selectedNetworkInterface) setSelectedNetworkInterface(selection.networkInterface)

    const selectedCounter = selection.networkInterface === totalNetworkInterface
      ? data.network
      : data.network?.interfaces?.find(item => item.name === selection.networkInterface)
    const nextNetwork = data.network && selectedCounter
      ? {
          ...data.network,
          bytes_sent: selectedCounter.bytes_sent,
          bytes_recv: selectedCounter.bytes_recv,
          interface_name: selection.networkInterface,
          sampled_at: sampledAt,
        }
      : data.network
        ? { ...data.network, interface_name: totalNetworkInterface, sampled_at: sampledAt }
        : undefined
    const next = nextNetwork ? { ...data, network: nextNetwork } : data

    const prevNetwork = previousNetworkRef.current
    if (prevNetwork && next.network) {
      if (prevNetwork.interface_name === next.network.interface_name) {
        const elapsedSeconds = Math.max((sampledAt - (prevNetwork.sampled_at || sampledAt)) / 1000, 1)
        const down = Math.round(Math.max((next.network.bytes_recv - prevNetwork.bytes_recv) / elapsedSeconds, 0))
        const up = Math.round(Math.max((next.network.bytes_sent - prevNetwork.bytes_sent) / elapsedSeconds, 0))
        setNetworkHistory(history => [...history, { time: sampledAt, down, up }].slice(-networkHistoryLimit))
      } else {
        setNetworkHistory([{ time: sampledAt, down: 0, up: 0 }])
      }
    } else if (next.network) {
      setNetworkHistory(history => history.length ? history : [{ time: sampledAt, down: 0, up: 0 }])
    }
    if (next.network) {
      previousNetworkRef.current = {
        interface_name: next.network.interface_name,
        bytes_recv: next.network.bytes_recv,
        bytes_sent: next.network.bytes_sent,
        sampled_at: next.network.sampled_at,
      }
    }

    setSystemStats(next)
  }, [selectedDiskPath, selectedNetworkInterface])

  const fetchSystemStats = useCallback(async (signal: AbortSignal) => {
    const params = new URLSearchParams({ scope: "system" })
    if (selectedDiskPath) params.set("disk_path", selectedDiskPath)
    try {
      const res = await apiFetch(`/api/dashboard/overview?${params.toString()}`, { signal })
      const data = await res.json()
      if (data.system_stats) applySystemStats(data.system_stats)
    } catch {
      // keep previous snapshot
    } finally {
      setSystemLoading(false)
    }
  }, [applySystemStats, selectedDiskPath])

  usePolling(fetchSystemStats, systemPollIntervalMs, {
    restartKey: `${selectedDiskPath}\u0000${selectedNetworkInterface}`,
  })

  const diskPaths = systemStats?.disk.paths?.length
    ? systemStats.disk.paths
    : systemStats?.disk.mount_point
      ? [{ kind: "current", label: "当前路径", path: systemStats.disk.mount_point }]
      : []

  const interfaceOptions = [
    { name: totalNetworkInterface, label: "全部接口" },
    ...(systemStats?.network?.interfaces || []).map(item => ({ name: item.name, label: item.name })),
  ]
  const latestNet = networkHistory[networkHistory.length - 1]
  const selectedNetLabel = selectedNetworkInterface === totalNetworkInterface ? "全部接口" : selectedNetworkInterface

  return (
    <div className="grid grid-cols-2 gap-x-6 gap-y-5 lg:grid-cols-4 lg:gap-x-8">
      {/* CPU */}
      <div className="flex min-w-0 flex-col justify-between gap-2">
        <div className="flex items-center justify-between gap-1.5 text-xs text-muted-foreground">
          <span className="flex shrink-0 items-center gap-1.5 font-medium"><Cpu className="h-3.5 w-3.5 text-primary" />CPU</span>
          <span className="truncate text-[11px] font-medium tabular-nums">{systemStats ? `${systemStats.cpu.cores} 核` : "-"}</span>
        </div>
        {systemLoading ? (
          <Skeleton className="h-5 w-16" />
        ) : (
          <>
            <div className="text-[20px] font-bold leading-none tracking-[-0.025em] text-foreground tabular-nums">
              {systemStats ? `${systemStats.cpu.usage.toFixed(1)}%` : "-"}
            </div>
            <div className="h-[3.5px] w-full overflow-hidden rounded-full bg-secondary">
              <div
                className={`h-full rounded-full transition-all ${barColorClass(systemStats?.cpu.usage ?? 0)}`}
                style={{ width: `${Math.min(100, systemStats?.cpu.usage ?? 0)}%` }}
              />
            </div>
          </>
        )}
      </div>

      {/* Memory */}
      <div className="flex min-w-0 flex-col justify-between gap-2 lg:border-l lg:border-border lg:pl-6">
        <div className="flex items-center justify-between gap-1.5 text-xs text-muted-foreground">
          <span className="flex shrink-0 items-center gap-1.5 font-medium"><MemoryStick className="h-3.5 w-3.5 text-primary" />内存</span>
          <span className="truncate text-[11px] font-medium tabular-nums">{systemStats ? `${systemStats.mem.used_percent.toFixed(0)}%` : "-"}</span>
        </div>
        {systemLoading ? (
          <Skeleton className="h-5 w-20" />
        ) : (
          <>
            <div className="flex flex-wrap items-baseline justify-between gap-x-1.5 gap-y-0.5">
              <span className="text-[20px] font-bold leading-none tracking-[-0.025em] text-foreground tabular-nums">
                {systemStats ? formatSize(systemStats.mem.used) : "-"}
              </span>
              <span className="truncate text-[11px] text-muted-foreground tabular-nums">
                / {systemStats ? formatSize(systemStats.mem.total) : "-"}
              </span>
            </div>
            <div className="h-[3.5px] w-full overflow-hidden rounded-full bg-secondary">
              <div
                className={`h-full rounded-full transition-all ${barColorClass(systemStats?.mem.used_percent ?? 0)}`}
                style={{ width: `${Math.min(100, systemStats?.mem.used_percent ?? 0)}%` }}
              />
            </div>
          </>
        )}
      </div>

      {/* Disk */}
      <div className="flex min-w-0 flex-col justify-between gap-2 lg:border-l lg:border-border lg:pl-6">
        <div className="flex items-center justify-between gap-1.5 text-xs text-muted-foreground">
          <span className="flex shrink-0 items-center gap-1.5 whitespace-nowrap font-medium"><HardDrive className="h-3.5 w-3.5 text-primary" />磁盘</span>
          {diskPaths.length > 1 ? (
            <button
              type="button"
              onClick={() => setPickingDisk(v => !v)}
              className="min-w-0 max-w-[60%] truncate rounded-full bg-secondary px-2 py-0.5 font-mono text-[10px] text-muted-foreground transition-colors hover:text-foreground cursor-pointer"
            >
              {pickingDisk ? "完成" : (systemStats?.disk.mount_point || "切换")}
            </button>
          ) : (
            <span className="min-w-0 max-w-[60%] truncate font-mono text-[10.5px]">{systemStats?.disk.mount_point || "-"}</span>
          )}
        </div>
        {systemLoading ? (
          <Skeleton className="h-5 w-20" />
        ) : pickingDisk ? (
          <div className="max-h-28 space-y-1 overflow-y-auto">
            {diskPaths.map(item => (
              <button
                key={item.path}
                type="button"
                onClick={() => {
                  setSelectedDiskPath(item.path)
                  setPickingDisk(false)
                }}
                className={`block w-full truncate rounded-lg px-2 py-1 text-left font-mono text-[11px] cursor-pointer ${
                  item.path === (selectedDiskPath || systemStats?.disk.mount_point)
                    ? "bg-[var(--mdy-btn-primary)] text-[var(--mdy-btn-on-primary)]"
                    : "bg-secondary text-muted-foreground hover:text-foreground"
                }`}
              >
                {item.path}
              </button>
            ))}
          </div>
        ) : (
          <>
            <div className="flex flex-wrap items-baseline justify-between gap-x-1.5 gap-y-0.5">
              <span className="text-[20px] font-bold leading-none tracking-[-0.025em] text-foreground tabular-nums">
                {systemStats ? formatSize(systemStats.disk.used) : "-"}
              </span>
              <span className="truncate text-[11px] text-muted-foreground tabular-nums">
                / {systemStats ? formatSize(systemStats.disk.total) : "-"}
              </span>
            </div>
            <div className="h-[3.5px] w-full overflow-hidden rounded-full bg-secondary">
              <div
                className={`h-full rounded-full transition-all ${barColorClass(systemStats?.disk.used_percent ?? 0)}`}
                style={{ width: `${Math.min(100, systemStats?.disk.used_percent ?? 0)}%` }}
              />
            </div>
          </>
        )}
      </div>

      {/* Network */}
      <div className="flex min-w-0 flex-col justify-between gap-2 lg:border-l lg:border-border lg:pl-6">
        <div className="flex items-center justify-between gap-1.5 text-xs text-muted-foreground">
          <span className="flex shrink-0 items-center gap-1.5 whitespace-nowrap font-medium"><Network className="h-3.5 w-3.5 text-primary" />网络</span>
          <button
            type="button"
            onClick={() => setPickingNet(v => !v)}
            className="min-w-0 max-w-[60%] truncate rounded-full bg-secondary px-2 py-0.5 font-mono text-[10px] text-muted-foreground transition-colors hover:text-foreground cursor-pointer"
            title={selectedNetLabel}
          >
            {pickingNet ? "完成" : selectedNetLabel}
          </button>
        </div>
        {systemLoading ? (
          <Skeleton className="h-8 w-full" />
        ) : pickingNet ? (
          <div className="grid max-h-24 grid-cols-1 gap-1 overflow-y-auto">
            {interfaceOptions.map(item => (
              <button
                key={item.name}
                type="button"
                onClick={() => {
                  setSelectedNetworkInterface(item.name)
                  setNetworkHistory([])
                  setPickingNet(false)
                }}
                className={`truncate rounded-lg px-2 py-1 text-left font-mono text-[10.5px] cursor-pointer ${
                  item.name === selectedNetworkInterface
                    ? "bg-[var(--mdy-btn-primary)] text-[var(--mdy-btn-on-primary)]"
                    : "bg-secondary text-muted-foreground hover:text-foreground"
                }`}
              >
                {item.label}
              </button>
            ))}
          </div>
        ) : (
          <div className="flex items-end justify-between gap-2.5">
            <div className="shrink-0 space-y-0.5 whitespace-nowrap text-xs tabular-nums">
              <div className="font-semibold text-foreground">↓ {formatRate(latestNet?.down ?? 0)}</div>
              <div className="text-muted-foreground">↑ {formatRate(latestNet?.up ?? 0)}</div>
            </div>
            <div className="hidden min-w-0 flex-1 sm:block">
              <NetworkSparkline samples={networkHistory} />
            </div>
          </div>
        )}
      </div>
    </div>
  )
})
