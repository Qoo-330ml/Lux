import {
  AlertCircle,
  Download,
  FolderOpen,
  Loader2,
  RefreshCw,
  Search,
  SlidersHorizontal,
  Zap,
} from "lucide-react"
import { cn } from "@/lib/utils"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { KIND_FILTER_OPTIONS, type KindFilter, type SortBy } from "./mediaResourceSearchUtils"
import type {
  ActiveSearchSourceStat,
  DiscoverCard,
  SourceSearchMeta,
  SourceSearchMetaDownloader,
  SourceSearchMetaStorage,
} from "./types"

interface SearchControlCardProps {
  media: DiscoverCard | null
  meta: SourceSearchMeta | null
  queryText: string
  seasonText: string
  searching: boolean
  noSearchableSources: boolean
  disabledSources: Set<string>
  includeHexPool: boolean
  sourceStats: ActiveSearchSourceStat[]
  erroredSourceStats: ActiveSearchSourceStat[]
  hasSearched: boolean
  filteredOutCount: number
  includeUnmatched: boolean
  shareCapableStorages: SourceSearchMetaStorage[]
  downloaders: SourceSearchMetaDownloader[]
  effectiveStorageID: string
  effectiveSavePath: string
  effectiveDownloaderID: string
  savePathTriggersOrganize: boolean
  showTargetConfig: boolean
  onChangeQuery: (value: string) => void
  onChangeSeason: (value: string) => void
  onSubmitSearch: () => void
  onToggleOriginalTitle: () => void
  onToggleSourceChip: (id: string) => void
  onToggleIncludeUnmatched: () => void
  onSelectDownloader: (id: string) => void
  onSelectStorage: (id: string) => void
  onToggleTargetConfig: () => void
}

export function SearchControlCard({
  media,
  meta,
  queryText,
  seasonText,
  searching,
  noSearchableSources,
  disabledSources,
  includeHexPool,
  sourceStats,
  erroredSourceStats,
  hasSearched,
  filteredOutCount,
  includeUnmatched,
  shareCapableStorages,
  downloaders,
  effectiveStorageID,
  effectiveSavePath,
  effectiveDownloaderID,
  savePathTriggersOrganize,
  showTargetConfig,
  onChangeQuery,
  onChangeSeason,
  onSubmitSearch,
  onToggleOriginalTitle,
  onToggleSourceChip,
  onToggleIncludeUnmatched,
  onSelectDownloader,
  onSelectStorage,
  onToggleTargetConfig,
}: SearchControlCardProps) {
  return (
    <div className="space-y-2.5 rounded-2xl border border-border bg-card/70 p-3">
      <form
        className="flex flex-wrap items-center gap-2"
        onSubmit={e => {
          e.preventDefault()
          onSubmitSearch()
        }}
      >
        <div className="relative min-w-[180px] flex-1">
          <Search className="pointer-events-none absolute top-1/2 left-2.5 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
          <Input
            value={queryText}
            onChange={e => onChangeQuery(e.target.value)}
            placeholder="搜索关键词..."
            className="h-8 pl-8 text-xs"
          />
        </div>
        {media?.kind === "tv" && (
          <Input
            value={seasonText}
            onChange={e => onChangeSeason(e.target.value)}
            placeholder="季号(如1)"
            className="h-8 w-24 text-xs"
            title="可选：按指定季数搜源，并在转存时附带季号"
          />
        )}
        {media?.original_title && media.original_title !== media.title && (
          <Button
            type="button"
            size="xs"
            variant="outline"
            className="h-8 text-[11px]"
            onClick={onToggleOriginalTitle}
          >
            {queryText === media.original_title ? "切中文名" : "用原名搜"}
          </Button>
        )}
        <Button type="submit" size="sm" className="h-8 px-3 text-xs" disabled={searching || noSearchableSources}>
          {searching ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="h-3.5 w-3.5" />}
          {searching ? "搜源中..." : "搜索"}
        </Button>
      </form>

      {/* Source chips + live stats (ordered by global source_order) */}
      {meta && (meta.sources.length > 0 || meta.hexpool_enabled) && (() => {
        const orderRank = new Map<string, number>()
        if (Array.isArray(meta.source_order)) {
          meta.source_order.forEach(raw => {
            const lower = raw.trim().toLowerCase()
            const key = lower === "hexpool_rapid" ? "hexpool" : lower
            if (key && !orderRank.has(key)) orderRank.set(key, orderRank.size)
          })
        }
        type ChipEntry =
          | { kind: "plugin"; id: string; name: string; fallbackIdx: number }
          | { kind: "hexpool"; id: "hexpool"; name: "HexPool"; fallbackIdx: number }
        const chips: ChipEntry[] = meta.sources.map((src, idx) => ({
          kind: "plugin",
          id: src.id,
          name: src.name,
          fallbackIdx: idx,
        }))
        if (meta.hexpool_enabled) {
          chips.push({ kind: "hexpool", id: "hexpool", name: "HexPool", fallbackIdx: meta.sources.length })
        }
        if (orderRank.size > 0) {
          chips.sort((a, b) => {
            const ra = orderRank.get(a.id.toLowerCase())
            const rb = orderRank.get(b.id.toLowerCase())
            if (ra !== undefined && rb !== undefined && ra !== rb) return ra - rb
            if (ra !== undefined && rb === undefined) return -1
            if (ra === undefined && rb !== undefined) return 1
            return a.fallbackIdx - b.fallbackIdx
          })
        }
        return (
          <div className="flex flex-wrap items-center gap-1.5">
            {chips.map(chip => {
              if (chip.kind === "hexpool") {
                const stat = sourceStats.find(s => s.source_id === "hexpool")
                return (
                  <button
                    key="hexpool"
                    type="button"
                    onClick={() => onToggleSourceChip("hexpool")}
                    title={stat?.error ? `错误：${stat.error}` : stat ? `耗时 ${stat.latency_ms}ms，命中 ${stat.count} 条` : "切换 HexPool 协作秒传"}
                    className={cn(
                      "inline-flex cursor-pointer items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-[11px] font-medium transition-colors",
                      includeHexPool
                        ? stat?.error
                          ? "border-destructive/40 bg-destructive/10 text-destructive"
                          : "border-emerald-500/40 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300"
                        : "border-border bg-secondary/50 text-muted-foreground line-through opacity-60",
                    )}
                  >
                    <Zap className="h-3 w-3" />
                    <span>HexPool</span>
                    {stat && !stat.error && (
                      <span className="rounded-full bg-background/80 px-1.5 text-[10px] text-foreground tabular-nums">
                        {stat.count}
                      </span>
                    )}
                    {stat?.error && <AlertCircle className="h-3 w-3" />}
                  </button>
                )
              }
              const enabled = !disabledSources.has(chip.id)
              const stat = sourceStats.find(s => s.source_id === chip.id)
              return (
                <button
                  key={chip.id}
                  type="button"
                  onClick={() => onToggleSourceChip(chip.id)}
                  title={stat?.error ? `错误：${stat.error}` : stat ? `耗时 ${stat.latency_ms}ms，命中 ${stat.count} 条` : `点击切换是否搜索 ${chip.name}`}
                  className={cn(
                    "inline-flex cursor-pointer items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-[11px] font-medium transition-colors",
                    enabled
                      ? stat?.error
                        ? "border-destructive/40 bg-destructive/10 text-destructive"
                        : "border-primary/35 bg-primary/10 text-primary"
                      : "border-border bg-secondary/50 text-muted-foreground line-through opacity-60",
                  )}
                >
                  <span>{chip.name}</span>
                  {stat && !stat.error && (
                    <span className="rounded-full bg-background/80 px-1.5 text-[10px] text-foreground tabular-nums">
                      {stat.count}
                    </span>
                  )}
                  {stat?.error && <AlertCircle className="h-3 w-3" />}
                </button>
              )
            })}
          </div>
        )
      })()}

      {/* Inline source error details */}
      {erroredSourceStats.length > 0 && (
        <div className="space-y-1 rounded-xl border border-destructive/30 bg-destructive/5 px-2.5 py-2 text-[11.5px] text-destructive">
          {erroredSourceStats.map(stat => (
            <div key={stat.source_id} className="flex items-start gap-1.5 leading-relaxed">
              <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
              <div className="min-w-0 break-words">
                <span className="font-medium">{stat.source_name}</span>
                <span className="mx-1 opacity-60">·</span>
                <span>{stat.error}</span>
                {stat.latency_ms > 0 && (
                  <span className="ml-1 text-[10.5px] opacity-70 tabular-nums">
                    ({(stat.latency_ms / 1000).toFixed(1)}s)
                  </span>
                )}
              </div>
            </div>
          ))}
        </div>
      )}

      {/* Filtered unrelated items notice + toggle */}
      {hasSearched && !searching && (filteredOutCount > 0 || includeUnmatched) && (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border/70 bg-background/60 px-2.5 py-1.5 text-[11px] text-muted-foreground">
          <span>
            {includeUnmatched
              ? `已包含模糊/低相关结果（共 ${filteredOutCount} 条低相关项已置底排序）`
              : `已自动过滤 ${filteredOutCount} 条不相关结果`}
          </span>
          <button
            type="button"
            onClick={onToggleIncludeUnmatched}
            className="cursor-pointer font-medium text-primary hover:underline"
          >
            {includeUnmatched ? "恢复精准过滤" : "仍查看模糊结果"}
          </button>
        </div>
      )}

      {/* Compact target bar (115 save path + downloader selector) */}
      {meta && (shareCapableStorages.length > 0 || downloaders.length > 0) && (
        <div className="border-t border-border/60 pt-2">
          <div className="flex flex-wrap items-center justify-between gap-2 text-[11.5px] text-muted-foreground">
            <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
              {shareCapableStorages.length > 0 && (
                <span className="flex max-w-full min-w-0 flex-wrap items-center gap-1">
                  <FolderOpen className="h-3.5 w-3.5 shrink-0 text-primary" />
                  <span className="shrink-0">115 转存：</span>
                  <span className="min-w-0 break-all font-mono text-foreground">{effectiveSavePath}</span>
                  {savePathTriggersOrganize && (
                    <Badge variant="success" className="shrink-0 px-1.5 py-0 text-[10px]">自动整理</Badge>
                  )}
                </span>
              )}
              {downloaders.length === 1 && (
                <span className="inline-flex min-w-0 items-center gap-1">
                  <Download className="h-3.5 w-3.5 shrink-0 text-primary" />
                  <span className="shrink-0">下载器：</span>
                  <span className="truncate text-foreground">{downloaders[0].name}</span>
                </span>
              )}
              {downloaders.length > 1 && (
                <label className="inline-flex items-center gap-1.5">
                  <Download className="h-3.5 w-3.5 shrink-0 text-primary" />
                  <span className="shrink-0">下载器：</span>
                  <select
                    className="h-8 rounded-md border border-input bg-background px-2 text-xs text-foreground sm:h-6 sm:px-1.5 sm:text-[11px]"
                    value={effectiveDownloaderID}
                    onChange={e => onSelectDownloader(e.target.value)}
                  >
                    {downloaders.map(d => (
                      <option key={d.id} value={d.id}>{d.name}</option>
                    ))}
                  </select>
                </label>
              )}
            </div>
            {shareCapableStorages.length > 1 && (
              <Button
                type="button"
                variant="ghost"
                size="xs"
                className="h-6 px-2 text-[11px]"
                onClick={onToggleTargetConfig}
              >
                <SlidersHorizontal className="h-3 w-3" />
                {showTargetConfig ? "收起账号" : "切换 115 账号"}
              </Button>
            )}
          </div>

          {showTargetConfig && shareCapableStorages.length > 1 && (
            <div className="mt-2.5 rounded-xl border border-border/80 bg-background/70 p-2.5">
              <div className="space-y-1">
                <div className="text-[11px] font-medium text-muted-foreground">115 账号</div>
                <select
                  className="h-8 w-full rounded-lg border border-input bg-card px-2.5 text-xs text-foreground"
                  value={effectiveStorageID}
                  onChange={e => onSelectStorage(e.target.value)}
                >
                  {shareCapableStorages.map(st => (
                    <option key={st.id} value={st.id}>{st.name}</option>
                  ))}
                </select>
              </div>
            </div>
          )}
        </div>
      )}
    </div>
  )
}

interface SearchLocalFilterBarProps {
  kindFilter: KindFilter
  kindCounts: Record<KindFilter, number>
  localKeyword: string
  sortBy: SortBy
  resFilter: "" | "2160p" | "1080p"
  onlyChineseSub: boolean
  onlyFree: boolean
  excludeHR: boolean
  hasFreeItems: boolean
  hasHRItems: boolean
  filteredCount: number
  totalCount: number
  deduplicatedCount: number
  onChangeKindFilter: (next: KindFilter) => void
  onChangeLocalKeyword: (next: string) => void
  onChangeSortBy: (next: SortBy) => void
  onToggleResFilter: (res: "2160p" | "1080p") => void
  onToggleChineseSub: () => void
  onToggleFree: () => void
  onToggleExcludeHR: () => void
}

export function SearchLocalFilterBar({
  kindFilter,
  kindCounts,
  localKeyword,
  sortBy,
  resFilter,
  onlyChineseSub,
  onlyFree,
  excludeHR,
  hasFreeItems,
  hasHRItems,
  filteredCount,
  totalCount,
  deduplicatedCount,
  onChangeKindFilter,
  onChangeLocalKeyword,
  onChangeSortBy,
  onToggleResFilter,
  onToggleChineseSub,
  onToggleFree,
  onToggleExcludeHR,
}: SearchLocalFilterBarProps) {
  return (
    <div className="space-y-2">
      <div className="flex flex-wrap items-center gap-1.5">
        {KIND_FILTER_OPTIONS
          .filter(opt => opt.key === "all" || kindCounts[opt.key] > 0)
          .map(opt => (
            <button
              key={opt.key}
              type="button"
              onClick={() => onChangeKindFilter(opt.key)}
              className={cn(
                "inline-flex cursor-pointer items-center gap-1 rounded-full px-2.5 py-1 text-[11.5px] font-medium transition-colors",
                kindFilter === opt.key
                  ? "bg-[var(--mdy-btn-primary)] text-[var(--mdy-btn-on-primary)] shadow-xs"
                  : "bg-secondary text-muted-foreground hover:text-foreground",
              )}
            >
              <span>{opt.label}</span>
              <span className="text-[10.5px] opacity-80 tabular-nums">{kindCounts[opt.key]}</span>
            </button>
          ))}

        <div className="flex w-full items-center gap-1.5 sm:ml-auto sm:w-auto">
          <Input
            value={localKeyword}
            onChange={e => onChangeLocalKeyword(e.target.value)}
            placeholder="结果内过滤..."
            className="h-9 min-w-0 flex-1 text-xs sm:h-7 sm:w-36 sm:flex-none sm:text-[11.5px]"
          />
          <select
            className="h-9 shrink-0 rounded-lg border border-input bg-card px-2 text-xs sm:h-7 sm:text-[11.5px]"
            value={sortBy}
            onChange={e => onChangeSortBy(e.target.value as SortBy)}
          >
            <option value="recommended">综合推荐</option>
            <option value="size">体积最大</option>
            <option value="seeders">做种最多</option>
            <option value="newest">最新发布</option>
          </select>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
        <button
          type="button"
          onClick={() => onToggleResFilter("2160p")}
          className={cn(
            "cursor-pointer rounded-md border px-2 py-0.5 font-medium transition-colors",
            resFilter === "2160p" ? "border-primary bg-primary/12 text-primary" : "border-border text-muted-foreground hover:text-foreground",
          )}
        >
          4K
        </button>
        <button
          type="button"
          onClick={() => onToggleResFilter("1080p")}
          className={cn(
            "cursor-pointer rounded-md border px-2 py-0.5 font-medium transition-colors",
            resFilter === "1080p" ? "border-primary bg-primary/12 text-primary" : "border-border text-muted-foreground hover:text-foreground",
          )}
        >
          1080p
        </button>
        <button
          type="button"
          onClick={onToggleChineseSub}
          className={cn(
            "cursor-pointer rounded-md border px-2 py-0.5 font-medium transition-colors",
            onlyChineseSub ? "border-primary bg-primary/12 text-primary" : "border-border text-muted-foreground hover:text-foreground",
          )}
        >
          仅中字
        </button>
        {hasFreeItems && (
          <button
            type="button"
            onClick={onToggleFree}
            className={cn(
              "cursor-pointer rounded-md border px-2 py-0.5 font-medium transition-colors",
              onlyFree ? "border-emerald-500 bg-emerald-500/12 text-emerald-700 dark:text-emerald-300" : "border-border text-muted-foreground hover:text-foreground",
            )}
          >
            仅 Free
          </button>
        )}
        {hasHRItems && (
          <button
            type="button"
            onClick={onToggleExcludeHR}
            className={cn(
              "cursor-pointer rounded-md border px-2 py-0.5 font-medium transition-colors",
              excludeHR ? "border-amber-500 bg-amber-500/12 text-amber-700 dark:text-amber-300" : "border-border text-muted-foreground hover:text-foreground",
            )}
          >
            排除 H&amp;R
          </button>
        )}
        <span className="ml-auto text-muted-foreground tabular-nums">
          显示 {filteredCount} / {totalCount} 条
          {deduplicatedCount > 0 ? `（已去重 ${deduplicatedCount} 条）` : ""}
        </span>
      </div>
    </div>
  )
}
