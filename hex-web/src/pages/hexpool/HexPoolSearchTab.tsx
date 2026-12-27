import { CloudDownload, Loader2, Search, WifiOff, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Card, CardContent } from "@/components/ui/card"
import { Badge } from "@/components/ui/badge"
import { Switch } from "@/components/ui/switch"
import { formatBytes, type PoolResource } from "./hexPoolTypes"

type HexPoolSearchTabProps = {
  enabled: boolean
  searchInput: string
  lastSearchedQuery: string
  onlineOnly: boolean
  hasSearched: boolean
  poolItems: PoolResource[]
  poolTotal: number
  poolLoading: boolean
  receivingSha: string | null
  onSearchInputChange: (value: string) => void
  onOnlineOnlyChange: (checked: boolean) => void
  onRunSearch: () => void
  onClearSearch: () => void
  onGoConfig: () => void
  onReceiveOne: (item: PoolResource) => void
}

export function HexPoolSearchTab({
  enabled,
  searchInput,
  lastSearchedQuery,
  onlineOnly,
  hasSearched,
  poolItems,
  poolTotal,
  poolLoading,
  receivingSha,
  onSearchInputChange,
  onOnlineOnlyChange,
  onRunSearch,
  onClearSearch,
  onGoConfig,
  onReceiveOne,
}: HexPoolSearchTabProps) {
  return (
    <Card>
      <CardContent className="p-4 space-y-4">
        <div className="flex flex-wrap items-center gap-2">
          <div className="relative w-full sm:flex-1 sm:min-w-[220px] sm:max-w-md">
            <Input
              value={searchInput}
              onChange={e => onSearchInputChange(e.target.value)}
              onKeyDown={e => {
                if (e.key === "Enter") onRunSearch()
              }}
              placeholder="输入片名、TMDB ID 或 SHA1 搜索..."
              className="pr-8"
            />
            {searchInput && (
              <button
                type="button"
                onClick={onClearSearch}
                className="absolute right-2.5 top-1/2 -translate-y-1/2 text-muted-foreground hover:text-foreground"
                title="清空搜索"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            )}
          </div>
          <label className="flex items-center gap-1.5 text-xs text-muted-foreground">
            <Switch checked={onlineOnly} onCheckedChange={onOnlineOnlyChange} />
            仅在线
          </label>
          <Button size="sm" onClick={onRunSearch} disabled={poolLoading || !searchInput.trim() || !enabled}>
            {poolLoading ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <Search className="mr-1.5 h-3.5 w-3.5" />}
            搜索
          </Button>
          {hasSearched && (
            <span className="ml-auto text-xs text-muted-foreground">匹配 {poolTotal} 条</span>
          )}
        </div>

        {!enabled ? (
          <div className="flex flex-col items-center justify-center gap-2 rounded-md border border-dashed border-border py-10 text-center text-xs text-muted-foreground">
            <WifiOff className="h-5 w-5 opacity-60" />
            <p>尚未接入 HexPool 网关</p>
            <Button size="sm" variant="outline" onClick={onGoConfig}>
              前往设置接入
            </Button>
          </div>
        ) : !hasSearched ? (
          <div className="flex flex-col items-center justify-center gap-1.5 rounded-md border border-dashed border-border py-10 text-center text-xs text-muted-foreground">
            <Search className="h-5 w-5 opacity-50" />
            <p>默认不展示资源池列表，输入关键词后按需检索</p>
          </div>
        ) : poolLoading ? (
          <div className="flex items-center justify-center py-10 text-xs text-muted-foreground">
            <Loader2 className="mr-2 h-4 w-4 animate-spin" /> 搜索中...
          </div>
        ) : poolItems.length === 0 ? (
          <div className="rounded-md border border-dashed border-border py-10 text-center text-xs text-muted-foreground">
            未找到「{lastSearchedQuery}」相关资源{onlineOnly ? "，可尝试关闭「仅在线」后重试" : ""}
          </div>
        ) : (
          <>
            {/* 移动端搜索结果卡片 */}
            <div className="space-y-2.5 md:hidden">
              {poolItems.map(item => (
                <div key={item.sha1} className="space-y-2 rounded-xl border border-border bg-card/70 p-3 text-xs">
                  <div>
                    <div className="break-words text-[13.5px] font-medium text-foreground">
                      {item.tmdb_title || item.file_name}
                    </div>
                    {item.tmdb_title && item.tmdb_title !== item.file_name && (
                      <div className="mt-0.5 break-all font-mono text-[11px] text-muted-foreground">
                        {item.file_name}
                      </div>
                    )}
                  </div>
                  <div className="flex flex-wrap items-center gap-1.5">
                    {item.season ? (
                      <Badge variant="default">
                        S{String(item.season).padStart(2, "0")}E{String(item.episode || 0).padStart(2, "0")}
                      </Badge>
                    ) : null}
                    {item.quality ? <Badge variant="outline">{item.quality}</Badge> : null}
                    <Badge variant={item.online_holders_count > 0 ? "success" : "default"}>
                      在线 {item.online_holders_count}
                    </Badge>
                    <span className="ml-auto font-mono text-[11px] text-muted-foreground">
                      {formatBytes(item.file_size)}
                    </span>
                  </div>
                  <Button
                    size="sm"
                    className="w-full"
                    disabled={receivingSha === item.sha1}
                    onClick={() => onReceiveOne(item)}
                  >
                    <CloudDownload className="mr-1.5 h-3.5 w-3.5" />
                    {receivingSha === item.sha1 ? "提交中..." : "秒传到 115"}
                  </Button>
                </div>
              ))}
            </div>

            {/* 桌面端搜索结果表格 */}
            <div className="hidden overflow-x-auto rounded-md border border-border md:block">
              <table className="w-full text-left text-xs">
                <thead className="border-b border-border bg-muted/40 text-muted-foreground">
                  <tr>
                    <th className="px-3 py-2">资源</th>
                    <th className="px-3 py-2">规格 / 状态</th>
                    <th className="px-3 py-2">大小</th>
                    <th className="px-3 py-2 text-right">操作</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border">
                  {poolItems.map(item => (
                    <tr key={item.sha1} className="hover:bg-muted/20">
                      <td className="px-3 py-2.5">
                        <div className="font-medium text-foreground">{item.tmdb_title || item.file_name}</div>
                        {item.tmdb_title && item.tmdb_title !== item.file_name && (
                          <div className="mt-0.5 break-all font-mono text-[11px] text-muted-foreground">{item.file_name}</div>
                        )}
                      </td>
                      <td className="px-3 py-2.5">
                        <div className="flex flex-wrap items-center gap-1">
                          {item.season ? (
                            <Badge variant="default">
                              S{String(item.season).padStart(2, "0")}E{String(item.episode || 0).padStart(2, "0")}
                            </Badge>
                          ) : null}
                          {item.quality ? <Badge variant="outline">{item.quality}</Badge> : null}
                          <Badge variant={item.online_holders_count > 0 ? "success" : "default"}>
                            在线 {item.online_holders_count}
                          </Badge>
                        </div>
                      </td>
                      <td className="px-3 py-2.5 font-mono whitespace-nowrap">{formatBytes(item.file_size)}</td>
                      <td className="px-3 py-2.5 text-right whitespace-nowrap">
                        <Button
                          size="sm"
                          disabled={receivingSha === item.sha1}
                          onClick={() => onReceiveOne(item)}
                        >
                          <CloudDownload className="mr-1.5 h-3.5 w-3.5" />
                          {receivingSha === item.sha1 ? "提交中..." : "秒传到 115"}
                        </Button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </>
        )}
      </CardContent>
    </Card>
  )
}
