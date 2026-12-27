import { RefreshCw } from "lucide-react"
import { cn } from "@/lib/utils"
import { formatFriendlyHexPoolReason } from "@/lib/hexpoolErrors"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card"
import { Badge } from "@/components/ui/badge"
import { formatTime, type TransferLog } from "./hexPoolTypes"

function formatTransferStatusLabel(status: string): string {
  switch (status) {
    case "success":
      return "成功"
    case "failed":
      return "失败"
    case "skipped":
      return "已跳过"
    default:
      return status
  }
}

type HexPoolLogsTabProps = {
  logs: TransferLog[]
  logFilter: "" | "assist" | "receive"
  logsLoading: boolean
  onLogFilterChange: (value: "" | "assist" | "receive") => void
  onRefresh: () => void
}

export function HexPoolLogsTab({
  logs,
  logFilter,
  logsLoading,
  onLogFilterChange,
  onRefresh,
}: HexPoolLogsTabProps) {
  return (
    <Card>
      <CardHeader className="pb-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <CardTitle className="text-sm">传输与协助记录</CardTitle>
          <div className="flex items-center gap-2">
            <select
              value={logFilter}
              onChange={e => onLogFilterChange(e.target.value as "" | "assist" | "receive")}
              className="h-8 rounded-md border border-input bg-background px-2 text-xs"
            >
              <option value="">全部</option>
              <option value="receive">接收秒传</option>
              <option value="assist">协助算签</option>
            </select>
            <Button variant="outline" size="sm" onClick={onRefresh} disabled={logsLoading}>
              <RefreshCw className={cn("mr-1.5 h-3.5 w-3.5", logsLoading && "animate-spin")} />
              刷新
            </Button>
          </div>
        </div>
      </CardHeader>
      <CardContent>
        {/* 移动端传输记录卡片 */}
        <div className="divide-y divide-border overflow-hidden rounded-lg border border-border md:hidden">
          {logs.length === 0 ? (
            <div className="px-3 py-8 text-center text-xs text-muted-foreground">暂无记录</div>
          ) : (
            logs.map(log => (
              <div key={log.id} className="space-y-1.5 p-3 text-xs">
                <div className="flex flex-wrap items-center justify-between gap-1.5">
                  <div className="flex flex-wrap items-center gap-1">
                    <Badge variant={log.direction === "receive" ? "primary" : "default"}>
                      {log.direction === "receive" ? "接收" : "协助"}
                    </Badge>
                    {log.fallback_used && <Badge variant="outline">{log.fallback_used}</Badge>}
                    <Badge variant={log.status === "success" ? "success" : log.status === "skipped" ? "default" : "destructive"}>
                      {formatTransferStatusLabel(log.status)}
                    </Badge>
                  </div>
                  <span className="font-mono text-[10.5px] text-muted-foreground">
                    {log.latency_ms} ms · {formatTime(log.created_at)}
                  </span>
                </div>
                <div className="break-all font-medium text-foreground">{log.file_name || log.sha1}</div>
                {log.error_message && (
                  <div className="break-words text-[11px] text-destructive">
                    {formatFriendlyHexPoolReason(log.error_message, log.direction === "assist" ? "assist" : "receive")}
                  </div>
                )}
              </div>
            ))
          )}
        </div>

        {/* 桌面端传输记录表格 */}
        <div className="hidden overflow-x-auto rounded-md border border-border md:block">
          <table className="w-full text-left text-xs">
            <thead className="border-b border-border bg-muted/40 text-muted-foreground">
              <tr>
                <th className="px-3 py-2">时间</th>
                <th className="px-3 py-2">方向</th>
                <th className="px-3 py-2">文件</th>
                <th className="px-3 py-2">状态</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border">
              {logs.length === 0 ? (
                <tr><td colSpan={4} className="px-3 py-8 text-center text-muted-foreground">暂无记录</td></tr>
              ) : (
                logs.map(log => (
                  <tr key={log.id} className="hover:bg-muted/20">
                    <td className="px-3 py-2 text-muted-foreground whitespace-nowrap">{formatTime(log.created_at)}</td>
                    <td className="px-3 py-2 whitespace-nowrap">
                      <div className="flex items-center gap-1">
                        <Badge variant={log.direction === "receive" ? "primary" : "default"}>
                          {log.direction === "receive" ? "接收" : "协助"}
                        </Badge>
                        {log.fallback_used && <Badge variant="outline">{log.fallback_used}</Badge>}
                      </div>
                    </td>
                    <td className="px-3 py-2">
                      <div className="break-all font-medium">{log.file_name || log.sha1}</div>
                      {log.error_message && (
                        <div className="break-words text-[11px] text-destructive">
                          {formatFriendlyHexPoolReason(log.error_message, log.direction === "assist" ? "assist" : "receive")}
                        </div>
                      )}
                    </td>
                    <td className="px-3 py-2 whitespace-nowrap">
                      <Badge variant={log.status === "success" ? "success" : log.status === "skipped" ? "default" : "destructive"}>
                        {formatTransferStatusLabel(log.status)}
                      </Badge>
                      <span className="ml-1.5 font-mono text-[11px] text-muted-foreground">{log.latency_ms} ms</span>
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      </CardContent>
    </Card>
  )
}
