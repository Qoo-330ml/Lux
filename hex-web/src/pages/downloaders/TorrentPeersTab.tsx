import { Loader2, RefreshCw, Search, Users } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import type { DownloaderPeer } from "@/pages/subscriptions/types"
import { formatBytes, formatSpeed } from "./utils"

interface TorrentPeersTabProps {
  peers: DownloaderPeer[]
  filteredPeers: DownloaderPeer[]
  peerQuery: string
  loadingDetail: boolean
  onChangePeerQuery: (v: string) => void
  onRefresh: () => void
}

export default function TorrentPeersTab({
  peers,
  filteredPeers,
  peerQuery,
  loadingDetail,
  onChangePeerQuery,
  onRefresh,
}: TorrentPeersTabProps) {
  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="relative min-w-[180px] flex-1">
          <Search className="pointer-events-none absolute top-1/2 left-2.5 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
          <Input
            value={peerQuery}
            onChange={e => onChangePeerQuery(e.target.value)}
            placeholder="搜索 IP、客户端或国家..."
            className="h-8 pl-8 text-xs"
          />
        </div>
        <Button size="xs" variant="outline" disabled={loadingDetail} onClick={onRefresh}>
          <RefreshCw className={`mr-1 h-3 w-3 ${loadingDetail ? "animate-spin" : ""}`} />
          刷新节点 ({peers.length})
        </Button>
      </div>

      {loadingDetail && peers.length === 0 ? (
        <div className="flex items-center justify-center py-12 text-xs text-muted-foreground">
          <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          正在获取实时 Peer 节点...
        </div>
      ) : filteredPeers.length === 0 ? (
        <div className="space-y-1 rounded-xl border border-border bg-card p-8 text-center text-xs text-muted-foreground">
          <Users className="mx-auto h-5 w-5 opacity-50" />
          <div>{peers.length === 0 ? "当前没有活跃连接的 Peer 节点" : "没有匹配的 Peer 节点"}</div>
        </div>
      ) : (
        <div className="hg-inset-group max-h-[56vh] divide-y divide-border overflow-y-auto">
          {filteredPeers.map((p, idx) => {
            const pPct = Math.min(100, Math.max(0, (p.progress || 0) * 100))
            return (
              <div key={`${p.ip}-${p.port ?? idx}`} className="space-y-1.5 px-3.5 py-2.5 text-xs">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                    <span className="break-all font-mono font-semibold text-foreground">
                      {p.ip}{p.port ? `:${p.port}` : ""}
                    </span>
                    {(p.country_code || p.country) && (
                      <Badge variant="outline" className="px-1.5 py-0 text-[10px]">
                        {p.country_code || p.country}
                      </Badge>
                    )}
                    {p.connection && (
                      <Badge variant="default" className="px-1.5 py-0 text-[10px]">
                        {p.connection}
                      </Badge>
                    )}
                    {p.flags && (
                      <span className="font-mono text-[10px] text-muted-foreground">{p.flags}</span>
                    )}
                  </div>
                  <div className="flex items-center gap-2.5 font-mono text-[11px] tabular-nums">
                    <span className={p.download_speed > 0 ? "font-semibold text-primary" : "text-muted-foreground/70"}>
                      ↓ {formatSpeed(p.download_speed)}
                    </span>
                    <span className={p.upload_speed > 0 ? "font-semibold text-emerald-600 dark:text-emerald-400" : "text-muted-foreground/70"}>
                      ↑ {formatSpeed(p.upload_speed)}
                    </span>
                  </div>
                </div>
                <div className="flex flex-wrap items-center justify-between gap-2 text-[11px] text-muted-foreground">
                  <span className="truncate">{p.client || "未知客户端"}</span>
                  <span className="font-mono tabular-nums">
                    进度 {pPct.toFixed(1)}%
                    {(p.downloaded || p.uploaded) ? ` · 已下 ${formatBytes(p.downloaded)} / 已传 ${formatBytes(p.uploaded)}` : ""}
                  </span>
                </div>
                <div className="h-1 w-full overflow-hidden rounded-full bg-secondary">
                  <div className="h-full rounded-full bg-primary/75" style={{ width: `${pPct}%` }} />
                </div>
              </div>
            )
          })}
        </div>
      )}
    </div>
  )
}
