import { useEffect, useState } from "react"
import { Film, Plus, Search, Tv, X } from "lucide-react"
import { apiFetch, cn, isEmbeddedInLux } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import SlidePanel from "@/components/SlidePanel"
import { resolveTmdbPosterUrl } from "@/lib/tmdbImage"
import type { DiscoverCard } from "./types"

type Props = {
  open: boolean
  clearSignal: number
  onClose: () => void
  onOpenSubscription: (subscriptionId: number) => void
  onPrepare: (kind: "movie" | "tv", tmdbId: number) => void
  onSearchResources: (item: DiscoverCard) => void
  onError: (msg: string) => void
}

export default function DiscoverMediaDrawer({
  open,
  clearSignal,
  onClose,
  onOpenSubscription,
  onPrepare,
  onSearchResources,
  onError,
}: Props) {
  const [searchQuery, setSearchQuery] = useState("")
  const [searchKind, setSearchKind] = useState<string>("multi")
  const [searching, setSearching] = useState(false)
  const [results, setResults] = useState<DiscoverCard[]>([])
  const [failedPosterKeys, setFailedPosterKeys] = useState<Record<string, boolean>>({})
  const [showAll, setShowAll] = useState(false)

  useEffect(() => {
    if (clearSignal > 0) {
      setResults([])
      setFailedPosterKeys({})
    }
  }, [clearSignal])

  const fetchDiscover = async (qRaw: string) => {
    const q = qRaw.trim()
    if (!q) return
    setSearching(true)
    setShowAll(false)
    try {
      const res = await apiFetch(
        `/api/discover/search?q=${encodeURIComponent(q)}&kind=${encodeURIComponent(searchKind)}`,
      )
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "检索失败")
      setFailedPosterKeys({})
      setResults(Array.isArray(data.results) ? data.results : [])
    } catch (err: unknown) {
      onError(getErrorMessage(err))
    } finally {
      setSearching(false)
    }
  }

  const handleSubmit = (e?: React.FormEvent) => {
    e?.preventDefault()
    void fetchDiscover(searchQuery)
  }

  const visibleResults = showAll ? results : results.slice(0, 9)

  return (
    <SlidePanel
      open={open}
      onClose={onClose}
      title="搜索并订阅影视"
      description="支持片名、TMDB ID（如 tv:1399）或豆瓣链接检索，自动与媒体库对账"
      width="760px"
    >
      <div className="space-y-4">
        <form
          onSubmit={handleSubmit}
          className="flex flex-col gap-2 rounded-2xl border border-[var(--hg-hairline-strong)] bg-card p-1.5 pl-3 shadow-[var(--hg-shadow-card)] transition-all focus-within:border-primary/60 focus-within:ring-4 focus-within:ring-primary/12 sm:flex-row sm:items-center"
        >
          <div className="flex min-w-0 flex-1 items-center gap-2">
            <Search className="h-4 w-4 shrink-0 text-primary" />
            <input
              type="text"
              autoFocus
              className="h-8 w-full min-w-0 bg-transparent text-[13px] text-foreground placeholder:text-muted-foreground focus:outline-none"
              placeholder="输入片名、TMDB ID（如 tv:1399）或豆瓣链接..."
              value={searchQuery}
              onChange={e => setSearchQuery(e.target.value)}
            />
            {(searchQuery || results.length > 0) && (
              <button
                type="button"
                onClick={() => {
                  setSearchQuery("")
                  setResults([])
                }}
                className="inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-full text-muted-foreground hover:bg-secondary hover:text-foreground cursor-pointer"
                title="清空搜索"
                aria-label="清空搜索"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            )}
          </div>

          <div className="flex flex-wrap items-center justify-between gap-1.5 sm:justify-end">
            <div className="inline-flex items-center rounded-[10px] bg-secondary p-0.5">
              {[
                { key: "multi", label: "全部" },
                { key: "tv", label: "剧集" },
                { key: "movie", label: "电影" },
              ].map(opt => (
                <button
                  key={opt.key}
                  type="button"
                  onClick={() => setSearchKind(opt.key)}
                  className={cn(
                    "rounded-lg px-2.5 py-1 text-[11.5px] font-medium transition-all cursor-pointer",
                    searchKind === opt.key
                      ? "bg-card text-foreground shadow-xs"
                      : "text-muted-foreground hover:text-foreground",
                  )}
                >
                  {opt.label}
                </button>
              ))}
            </div>
            <Button
              type="submit"
              size="sm"
              className="h-8 rounded-xl px-3.5 text-xs"
              disabled={searching || !searchQuery.trim()}
            >
              <Search className="h-3.5 w-3.5" />
              {searching ? "检索中..." : "检索"}
            </Button>
          </div>
        </form>

        {results.length > 0 ? (
          <div className="space-y-3.5">
            <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
              <span className="font-semibold text-foreground">
                检索到 {results.length} 条影视结果 · 已与本地媒体库对账
              </span>
              {results.length > 9 && (
                <Button variant="outline" size="xs" className="rounded-full" onClick={() => setShowAll(v => !v)}>
                  {showAll ? "仅看前 9 条" : `展开全部 ${results.length} 条`}
                </Button>
              )}
            </div>
            <div className="grid grid-cols-3 gap-2.5 sm:grid-cols-4 sm:gap-3">
              {visibleResults.map(item => {
                const cardKey = `${item.kind}-${item.tmdb_id}-${item.poster_path ?? ""}`
                const posterUrl = !failedPosterKeys[cardKey] ? resolveTmdbPosterUrl(item.poster_path, "w342") : null
                return (
                <div key={`${item.kind}-${item.tmdb_id}`} className="group flex flex-col">
                  <div className="hg-poster-frame relative aspect-[2/3] w-full overflow-hidden rounded-[10px] bg-secondary transition-transform duration-200 group-hover:-translate-y-0.5">
                    {posterUrl ? (
                      <img
                        src={posterUrl}
                        alt={item.title}
                        loading="lazy"
                        decoding="async"
                        className="h-full w-full object-cover transition-transform duration-300 group-hover:scale-[1.03]"
                        onError={() => setFailedPosterKeys(prev => ({ ...prev, [cardKey]: true }))}
                      />
                    ) : (
                      <div className="flex h-full w-full items-center justify-center bg-secondary text-muted-foreground">
                        {item.kind === "movie" ? <Film className="h-7 w-7 opacity-60" /> : <Tv className="h-7 w-7 opacity-60" />}
                      </div>
                    )}
                    <div className="pointer-events-none absolute inset-x-0 bottom-0 h-20 bg-gradient-to-t from-black/85 via-black/40 to-transparent" />

                    <span className="absolute left-1.5 top-1.5 sm:left-2 sm:top-2 rounded-full border border-white/15 bg-black/55 px-1.5 sm:px-2 py-0.5 text-[9.5px] sm:text-[10px] font-semibold text-white backdrop-blur-md">
                      {item.kind === "movie" ? "电影" : "剧集"}
                    </span>

                    {item.emby_episode_count ? (
                      <span className="absolute right-1.5 top-1.5 sm:right-2 sm:top-2 rounded-full bg-emerald-500/85 px-1.5 sm:px-2 py-0.5 text-[9.5px] sm:text-[10px] font-semibold text-white backdrop-blur-md">
                        {isEmbeddedInLux() ? "库内" : "Emby"} {item.emby_episode_count}集
                      </span>
                    ) : null}

                    <div className="absolute inset-x-1.5 bottom-1.5 sm:inset-x-2 sm:bottom-2 flex items-center gap-1 sm:gap-1.5">
                      {item.subscribed && item.subscription_id ? (
                        <Button
                          size="xs"
                          variant="secondary"
                          className="h-6.5 sm:h-7 min-w-0 flex-1 rounded-lg bg-white/90 px-1.5 text-[10.5px] sm:text-[11px] font-semibold text-slate-900 hover:bg-white"
                          onClick={() => {
                            onClose()
                            onOpenSubscription(item.subscription_id!)
                          }}
                        >
                          已订阅
                        </Button>
                      ) : (
                        <Button
                          size="xs"
                          className="h-6.5 sm:h-7 min-w-0 flex-1 rounded-lg px-1.5 text-[10.5px] sm:text-[11px] font-semibold"
                          onClick={() => onPrepare(item.kind, item.tmdb_id)}
                        >
                          <Plus className="h-3 w-3 shrink-0" />
                          订阅
                        </Button>
                      )}
                      <Button
                        size="icon-sm"
                        variant="secondary"
                        className="h-6.5 w-6.5 sm:h-7 sm:w-7 shrink-0 rounded-lg border border-white/15 bg-black/60 text-white backdrop-blur-md hover:bg-black/80"
                        title="多源搜资源"
                        onClick={() => onSearchResources(item)}
                      >
                        <Search className="h-3 w-3 sm:h-3.5 sm:w-3.5" />
                      </Button>
                    </div>
                  </div>

                  <div className="mt-1.5 min-w-0 px-0.5">
                    <h4 className="line-clamp-2 break-words text-[12px] sm:text-[12.5px] font-semibold leading-[1.3] text-foreground" title={item.title}>
                      {item.title}
                    </h4>
                    <div className="mt-0.5 flex items-center gap-1.5 text-[11px] text-muted-foreground tabular-nums">
                      {item.year > 0 && <span>{item.year}</span>}
                      {item.original_language && (
                        <span className="uppercase opacity-80">{item.original_language}</span>
                      )}
                    </div>
                  </div>
                </div>
                )
              })}
            </div>
          </div>
        ) : (
          <EmptyState
            icon={<Search className="h-6 w-6" />}
            title="输入关键词开始检索"
            description="可直接输入片名、TMDB ID（如 tv:1399 或 movie:603）或豆瓣链接，查到后可一键追更订阅或直接多源搜资源。"
          />
        )}
      </div>
    </SlidePanel>
  )
}
