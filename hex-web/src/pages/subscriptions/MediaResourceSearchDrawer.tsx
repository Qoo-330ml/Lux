import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { useNavigate } from "react-router-dom"
import { Film, Loader2, Search, Settings, Tv } from "lucide-react"
import { apiFetch, copyText, hexRoute, isEmbeddedInLux } from "@/lib/utils"
import { DEFAULT_TRANSFER_INBOX_DIR, getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import SlidePanel from "@/components/SlidePanel"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { TMDB_THUMB_BASE } from "@/lib/tmdbImage"
import { PaidUnlockConfirmDialog, SharePreviewTransferDialog } from "./MediaResourceSearchDialogs"
import { SearchControlCard, SearchLocalFilterBar } from "./MediaResourceSearchFilters"
import MediaResourceSearchResultCard from "./MediaResourceSearchResultCard"
import {
  countSearchKinds,
  filterAndSortSearchItems,
  patchUnlockedSearchItem,
  PREF_DOWNLOADER_KEY,
  PREF_STORAGE_KEY,
  VIDEO_EXT_RE,
  type DispatchAction,
  type GuardedAction,
  type KindFilter,
  type SortBy,
  type UnlockConfirmState,
} from "./mediaResourceSearchUtils"
import type {
  ActiveSearchResultItem,
  ActiveSearchSourceStat,
  DiscoverCard,
  SharePreviewFile,
  SourceSearchMeta,
} from "./types"

type Props = {
  media: DiscoverCard | null
  open: boolean
  onClose: () => void
}

export default function MediaResourceSearchDrawer({ media, open, onClose }: Props) {
  const { toast } = useToast()
  const navigate = useNavigate()

  // Meta (sources, storages, downloaders, defaults)
  const [meta, setMeta] = useState<SourceSearchMeta | null>(null)
  const [metaLoading, setMetaLoading] = useState(false)

  // Search form state
  const [queryText, setQueryText] = useState("")
  const [seasonText, setSeasonText] = useState("")
  const [disabledSources, setDisabledSources] = useState<Set<string>>(new Set())
  const [includeHexPool, setIncludeHexPool] = useState(true)

  // Search results state
  const [searching, setSearching] = useState(false)
  const [searchError, setSearchError] = useState("")
  const [items, setItems] = useState<ActiveSearchResultItem[]>([])
  const [sourceStats, setSourceStats] = useState<ActiveSearchSourceStat[]>([])
  const [deduplicatedCount, setDeduplicatedCount] = useState(0)
  const [filteredOutCount, setFilteredOutCount] = useState(0)
  const [includeUnmatched, setIncludeUnmatched] = useState(false)
  const [hasSearched, setHasSearched] = useState(false)
  const searchSeqRef = useRef(0)

  // Local filters & sorting
  const [kindFilter, setKindFilter] = useState<KindFilter>("all")
  const [resFilter, setResFilter] = useState<"" | "2160p" | "1080p">("")
  const [onlyChineseSub, setOnlyChineseSub] = useState(false)
  const [onlyFree, setOnlyFree] = useState(false)
  const [excludeHR, setExcludeHR] = useState(false)
  const [localKeyword, setLocalKeyword] = useState("")
  const [sortBy, setSortBy] = useState<SortBy>("recommended")

  // Target delivery preferences (persisted in localStorage)
  const [storageID, setStorageID] = useState(() => localStorage.getItem(PREF_STORAGE_KEY) || "")
  const [downloaderID, setDownloaderID] = useState(() => localStorage.getItem(PREF_DOWNLOADER_KEY) || "")
  const [showTargetConfig, setShowTargetConfig] = useState(false)

  // Per-item dispatch state
  const [busyKey, setBusyKey] = useState("")
  const [doneMap, setDoneMap] = useState<Record<string, string>>({})

  // Share preview (selective transfer) dialog
  const [previewItem, setPreviewItem] = useState<ActiveSearchResultItem | null>(null)
  const [previewLoading, setPreviewLoading] = useState(false)
  const [previewTitle, setPreviewTitle] = useState("")
  const [previewFiles, setPreviewFiles] = useState<SharePreviewFile[]>([])
  const [previewSelected, setPreviewSelected] = useState<Set<string>>(new Set())
  const [previewSubmitting, setPreviewSubmitting] = useState(false)
  const [unlockConfirm, setUnlockConfirm] = useState<UnlockConfirmState | null>(null)

  const shareCapableStorages = useMemo(
    () => (meta?.storages || []).filter(s => s.supports_share_transfer),
    [meta],
  )
  const offlineCapableStorages = useMemo(
    () => (meta?.storages || []).filter(s => s.supports_offline_download),
    [meta],
  )
  const downloaders = useMemo(() => meta?.downloaders || [], [meta])

  const effectiveStorageID = useMemo(() => {
    const matchByIDOrAlias = (raw: string | undefined) => {
      const target = (raw || "").trim().toLowerCase()
      if (!target) return ""
      const found = shareCapableStorages.find(
        s =>
          s.id.toLowerCase() === target ||
          s.name.toLowerCase() === target ||
          s.aliases?.some(alias => alias.toLowerCase() === target),
      )
      return found?.id || ""
    }
    return (
      matchByIDOrAlias(storageID) ||
      matchByIDOrAlias(meta?.defaults.storage_id) ||
      shareCapableStorages[0]?.id ||
      ""
    )
  }, [storageID, shareCapableStorages, meta])

  const effectiveSavePath = useMemo(
    () => meta?.defaults.save_path || DEFAULT_TRANSFER_INBOX_DIR,
    [meta],
  )

  const effectiveDownloaderID = useMemo(() => {
    if (downloaderID && downloaders.some(d => d.id === downloaderID)) return downloaderID
    return meta?.defaults.downloader_id || downloaders[0]?.id || ""
  }, [downloaderID, downloaders, meta])

  const savePathTriggersOrganize = useMemo(() => {
    if (!meta?.defaults.auto_organize) return false
    const clean = effectiveSavePath.replace(/\/+$/, "")
    return (meta.defaults.organizer_source_paths || []).some(p => p.replace(/\/+$/, "") === clean)
  }, [meta, effectiveSavePath])

  const persistStorageID = (val: string) => {
    setStorageID(val)
    try { localStorage.setItem(PREF_STORAGE_KEY, val) } catch { /* ignore */ }
  }
  const persistDownloaderID = (val: string) => {
    setDownloaderID(val)
    try { localStorage.setItem(PREF_DOWNLOADER_KEY, val) } catch { /* ignore */ }
  }

  const runSearch = useCallback(async (
    targetMedia: DiscoverCard,
    qOverride?: string,
    seasonOverride?: string,
    metaSnapshot?: SourceSearchMeta | null,
    disabledOverride?: Set<string>,
    hexPoolOverride?: boolean,
    includeUnmatchedOverride?: boolean,
  ) => {
    const seq = ++searchSeqRef.current
    const q = (qOverride ?? targetMedia.title).trim()
    if (!q && !targetMedia.tmdb_id) return
    const seasonNum = Number((seasonOverride ?? "").replace(/[^0-9]/g, "")) || 0

    const activeMeta = metaSnapshot ?? meta
    const disabled = disabledOverride ?? disabledSources
    const sourceIDs = activeMeta
      ? activeMeta.sources.map(s => s.id).filter(id => !disabled.has(id))
      : undefined
    const wantHexPool = hexPoolOverride ?? includeHexPool
    const wantUnmatched = includeUnmatchedOverride ?? includeUnmatched

    setSearching(true)
    setSearchError("")
    try {
      const res = await apiFetch("/api/sources/search", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          query: q,
          original_title: targetMedia.original_title || undefined,
          source_ids: sourceIDs,
          include_hexpool: wantHexPool,
          include_unmatched: wantUnmatched || undefined,
          tmdb_id: targetMedia.tmdb_id || 0,
          douban_id: targetMedia.douban_id || undefined,
          kind: targetMedia.kind,
          year: targetMedia.year || 0,
          season: seasonNum > 0 ? seasonNum : undefined,
        }),
      })
      const data = await res.json()
      if (seq !== searchSeqRef.current) return
      if (!res.ok) throw new Error(data.error || "搜源失败")
      setItems(Array.isArray(data.items) ? data.items : [])
      setSourceStats(Array.isArray(data.source_stats) ? data.source_stats : [])
      setDeduplicatedCount(Number(data.deduplicated) || 0)
      setFilteredOutCount(Number(data.filtered_count) || 0)
      setHasSearched(true)
    } catch (err: unknown) {
      if (seq !== searchSeqRef.current) return
      setSearchError(getErrorMessage(err, "搜源失败"))
      setItems([])
      setSourceStats([])
      setFilteredOutCount(0)
      setHasSearched(true)
    } finally {
      if (seq === searchSeqRef.current) {
        setSearching(false)
      }
    }
  }, [meta, disabledSources, includeHexPool, includeUnmatched])

  useEffect(() => {
    if (!open || !media) return
    let cancelled = false

    setQueryText(media.title)
    setSeasonText("")
    setKindFilter("all")
    setResFilter("")
    setOnlyChineseSub(false)
    setOnlyFree(false)
    setExcludeHR(false)
    setLocalKeyword("")
    setSortBy("recommended")
    setItems([])
    setSourceStats([])
    setDeduplicatedCount(0)
    setFilteredOutCount(0)
    setIncludeUnmatched(false)
    setSearchError("")
    setHasSearched(false)
    setDoneMap({})
    setDisabledSources(new Set())

    const init = async () => {
      setMetaLoading(true)
      let loadedMeta: SourceSearchMeta | null = meta
      try {
        const res = await apiFetch("/api/sources/search-meta")
        const data = await res.json()
        if (!cancelled && res.ok) {
          loadedMeta = data as SourceSearchMeta
          setMeta(loadedMeta)
          setIncludeHexPool(Boolean(loadedMeta.hexpool_enabled))
        }
      } catch {
        // Non-fatal: proceed to search with defaults
      } finally {
        if (!cancelled) setMetaLoading(false)
      }
      if (!cancelled) {
        void runSearch(media, media.title, "", loadedMeta, new Set(), Boolean(loadedMeta?.hexpool_enabled), false)
      }
    }
    void init()

    return () => {
      cancelled = true
    }
  }, [open, media?.tmdb_id, media?.kind, media?.title])

  const kindCounts = useMemo(() => countSearchKinds(items), [items])
  const hasFreeItems = useMemo(() => items.some(it => it.download_factor === 0), [items])
  const hasHRItems = useMemo(() => items.some(it => it.hit_and_run === true), [items])
  const erroredSourceStats = useMemo(() => sourceStats.filter(s => Boolean(s.error)), [sourceStats])

  const filteredItems = useMemo(
    () =>
      filterAndSortSearchItems(items, {
        kindFilter,
        resFilter,
        onlyChineseSub,
        onlyFree,
        excludeHR,
        localKeyword,
        sortBy,
      }),
    [items, kindFilter, resFilter, onlyChineseSub, onlyFree, excludeHR, localKeyword, sortBy],
  )

  const buildMediaHint = () => {
    if (!media) return undefined
    const sNum = Number(seasonText.replace(/[^0-9]/g, "")) || 0
    return {
      tmdb_id: media.tmdb_id,
      media_type: media.kind,
      canonical_title: media.title,
      original_title: media.original_title || "",
      year: media.year || 0,
      season_number: media.kind === "tv" && sNum > 0 ? sNum : undefined,
    }
  }

  const applyUnlockedItemPatch = (fingerprint: string, unlockedURL?: string, receiveCode?: string) => {
    const cleanURL = (unlockedURL || "").trim()
    if (!cleanURL) return
    setItems(prev => prev.map(it => patchUnlockedSearchItem(it, fingerprint, cleanURL, receiveCode)))
    setPreviewItem(prev => (prev ? patchUnlockedSearchItem(prev, fingerprint, cleanURL, receiveCode) : prev))
  }

  const dispatchItem = async (
    item: ActiveSearchResultItem,
    action: DispatchAction,
    fileIDs?: string[],
  ) => {
    const key = `${item.fingerprint}:${action}`
    setBusyKey(key)
    try {
      const payload = {
        action,
        item: {
          source_instance_id: item.source_instance_id,
          plugin_type: item.plugin_type,
          external_id: item.external_id,
          source_kind: item.source_kind,
          provider: item.provider,
          title: item.title,
          download_url: item.download_url,
          payload_token: item.payload_token,
          receive_code: item.receive_code,
          sha1: item.sha1,
          ed2k: item.ed2k,
          info_hash: item.info_hash,
          size_bytes: item.size_bytes,
        },
        storage_id: effectiveStorageID || undefined,
        save_path: action === "hexpool_receive"
          ? (meta?.defaults.hexpool_save_path || undefined)
          : (action === "downloader_submit" ? undefined : effectiveSavePath),
        file_ids: fileIDs && fileIDs.length > 0 ? fileIDs : undefined,
        downloader_id: action === "downloader_submit" ? (effectiveDownloaderID || undefined) : undefined,
        media_hint: buildMediaHint(),
      }
      const res = await apiFetch("/api/sources/dispatch", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "执行失败")
      if (data.unlocked_url) {
        applyUnlockedItemPatch(item.fingerprint, data.unlocked_url, data.receive_code)
      }
      toast({ variant: "success", text: data.message || "已提交" })
      setDoneMap(prev => ({
        ...prev,
        [item.fingerprint]: action === "downloader_submit"
          ? "已推送"
          : action === "cloud_offline"
            ? "已离线"
            : action === "hexpool_receive"
              ? "已秒传"
              : "已转存",
      }))
      return true
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err, "操作失败") })
      return false
    } finally {
      setBusyKey("")
    }
  }

  const openSharePreview = async (item: ActiveSearchResultItem) => {
    if (!item.download_url && !item.requires_unlock && !item.payload_token) return
    setPreviewItem(item)
    setPreviewLoading(true)
    setPreviewTitle(item.title)
    setPreviewFiles([])
    setPreviewSelected(new Set())
    try {
      const res = await apiFetch("/api/sources/share-preview", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          storage_id: effectiveStorageID || undefined,
          share_url: item.download_url || "",
          receive_code: item.receive_code || "",
          source_instance_id: item.source_instance_id || undefined,
          external_id: item.external_id || undefined,
          payload_token: item.payload_token || undefined,
        }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "读取分享文件列表失败")
      if (data.share_url) {
        applyUnlockedItemPatch(item.fingerprint, data.share_url, data.receive_code)
        if (Number(data.cost_points) > 0) {
          toast({ variant: "success", text: `已消耗 ${data.cost_points} 积分解锁分享链接` })
        }
      }
      const files: SharePreviewFile[] = Array.isArray(data.files) ? data.files : []
      setPreviewTitle(data.share_title || item.title)
      setPreviewFiles(files)
      const nonDirs = files.filter(f => !f.is_dir)
      const videos = nonDirs.filter(f => VIDEO_EXT_RE.test(f.name))
      const initial = (videos.length > 0 ? videos : nonDirs).map(f => f.id)
      setPreviewSelected(new Set(initial))
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err, "读取分享文件列表失败") })
      setPreviewItem(null)
    } finally {
      setPreviewLoading(false)
    }
  }

  const requestActionWithUnlockGuard = (item: ActiveSearchResultItem, action: GuardedAction) => {
    const needsPaidUnlock = Boolean(item.requires_unlock && !item.download_url && (item.unlock_cost ?? 0) > 0)
    if (needsPaidUnlock) {
      setUnlockConfirm({ item, action })
      return
    }
    if (action === "share_preview") {
      void openSharePreview(item)
    } else {
      void dispatchItem(item, action)
    }
  }

  const handleConfirmUnlockAction = () => {
    if (!unlockConfirm) return
    const { item, action } = unlockConfirm
    setUnlockConfirm(null)
    if (action === "share_preview") {
      void openSharePreview(item)
    } else {
      void dispatchItem(item, action)
    }
  }

  const handleConfirmPreviewTransfer = async () => {
    if (!previewItem) return
    const ids = Array.from(previewSelected)
    if (ids.length === 0) {
      toast({ variant: "error", text: "请至少勾选 1 个文件" })
      return
    }
    setPreviewSubmitting(true)
    const ok = await dispatchItem(previewItem, "share_transfer", ids)
    setPreviewSubmitting(false)
    if (ok) {
      setPreviewItem(null)
    }
  }

  const handleCopyItemLink = async (item: ActiveSearchResultItem) => {
    const raw = item.download_url || item.ed2k || ""
    if (!raw) return
    const text = item.receive_code && !raw.includes(item.receive_code)
      ? `${raw} 提取码: ${item.receive_code}`
      : raw
    try {
      await copyText(text)
      toast({ variant: "success", text: "链接已复制到剪贴板" })
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err, "复制失败") })
    }
  }

  const toggleSourceChip = (id: string) => {
    if (id === "hexpool") {
      setIncludeHexPool(v => !v)
      return
    }
    setDisabledSources(prev => {
      const next = new Set(prev)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  }

  const noSearchableSources = !metaLoading && meta !== null && meta.sources.length === 0 && !meta.hexpool_enabled
  const nonDirPreviewFiles = useMemo(() => previewFiles.filter(f => !f.is_dir), [previewFiles])

  const drawerHeader = media ? (
    <div className="flex min-w-0 items-center gap-3">
      <div className="h-11 w-8 shrink-0 overflow-hidden rounded-md bg-muted">
        {media.poster_path ? (
          <img
            src={`${TMDB_THUMB_BASE}${media.poster_path}`}
            alt={media.title}
            loading="lazy"
            decoding="async"
            className="h-full w-full object-cover"
          />
        ) : (
          <div className="flex h-full w-full items-center justify-center text-muted-foreground">
            {media.kind === "movie" ? <Film className="h-4 w-4" /> : <Tv className="h-4 w-4" />}
          </div>
        )}
      </div>
      <div className="min-w-0">
        <div className="flex items-center gap-1.5">
          <h2 className="truncate text-[15px] font-semibold tracking-[-0.015em] text-foreground">
            搜源 · {media.title}
          </h2>
          {media.year > 0 && (
            <span className="shrink-0 text-xs text-muted-foreground tabular-nums">({media.year})</span>
          )}
        </div>
        <div className="mt-0.5 flex flex-wrap items-center gap-1.5 text-[11px] text-muted-foreground">
          <span>{media.kind === "movie" ? "电影" : "剧集"}</span>
          <span>·</span>
          <span className="font-mono">TMDB #{media.tmdb_id}</span>
          {media.emby_episode_count ? (
            <>
              <span>·</span>
              <span className="text-emerald-600 dark:text-emerald-400">{isEmbeddedInLux() ? "库内已有" : "Emby 已有"} {media.emby_episode_count} 集</span>
            </>
          ) : null}
        </div>
      </div>
    </div>
  ) : undefined

  return (
    <>
      <SlidePanel
        open={open}
        onClose={onClose}
        title={media ? `搜源 · ${media.title}` : "资源搜索"}
        header={drawerHeader}
        width="860px"
      >
        <div className="space-y-4">
          <SearchControlCard
            media={media}
            meta={meta}
            queryText={queryText}
            seasonText={seasonText}
            searching={searching}
            noSearchableSources={noSearchableSources}
            disabledSources={disabledSources}
            includeHexPool={includeHexPool}
            sourceStats={sourceStats}
            erroredSourceStats={erroredSourceStats}
            hasSearched={hasSearched}
            filteredOutCount={filteredOutCount}
            includeUnmatched={includeUnmatched}
            shareCapableStorages={shareCapableStorages}
            downloaders={downloaders}
            effectiveStorageID={effectiveStorageID}
            effectiveSavePath={effectiveSavePath}
            effectiveDownloaderID={effectiveDownloaderID}
            savePathTriggersOrganize={savePathTriggersOrganize}
            showTargetConfig={showTargetConfig}
            onChangeQuery={setQueryText}
            onChangeSeason={setSeasonText}
            onSubmitSearch={() => {
              if (media) void runSearch(media, queryText, seasonText)
            }}
            onToggleOriginalTitle={() => {
              if (!media?.original_title) return
              const nextQ = queryText === media.original_title ? media.title : media.original_title
              setQueryText(nextQ)
              void runSearch(media, nextQ, seasonText)
            }}
            onToggleSourceChip={toggleSourceChip}
            onToggleIncludeUnmatched={() => {
              const next = !includeUnmatched
              setIncludeUnmatched(next)
              if (media) {
                void runSearch(media, queryText, seasonText, meta, disabledSources, includeHexPool, next)
              }
            }}
            onSelectDownloader={persistDownloaderID}
            onSelectStorage={persistStorageID}
            onToggleTargetConfig={() => setShowTargetConfig(v => !v)}
          />

          {items.length > 0 && (
            <SearchLocalFilterBar
              kindFilter={kindFilter}
              kindCounts={kindCounts}
              localKeyword={localKeyword}
              sortBy={sortBy}
              resFilter={resFilter}
              onlyChineseSub={onlyChineseSub}
              onlyFree={onlyFree}
              excludeHR={excludeHR}
              hasFreeItems={hasFreeItems}
              hasHRItems={hasHRItems}
              filteredCount={filteredItems.length}
              totalCount={items.length}
              deduplicatedCount={deduplicatedCount}
              onChangeKindFilter={setKindFilter}
              onChangeLocalKeyword={setLocalKeyword}
              onChangeSortBy={setSortBy}
              onToggleResFilter={res => setResFilter(v => (v === res ? "" : res))}
              onToggleChineseSub={() => setOnlyChineseSub(v => !v)}
              onToggleFree={() => setOnlyFree(v => !v)}
              onToggleExcludeHR={() => setExcludeHR(v => !v)}
            />
          )}

          {noSearchableSources ? (
            <EmptyState
              icon={<Settings className="h-5 w-5" />}
              title="尚未配置可主动搜索的资源源"
              description="请先在设置中心启用 PanSou、TG 频道、PT 站点或动漫源插件，或接入 HexPool 协作。"
            >
              <Button size="sm" variant="outline" onClick={() => { onClose(); navigate(hexRoute("/settings/extensions")) }}>
                前往配置源插件
              </Button>
            </EmptyState>
          ) : searching && items.length === 0 ? (
            <div className="flex flex-col items-center justify-center gap-2 rounded-2xl border border-dashed border-border py-14 text-xs text-muted-foreground">
              <Loader2 className="h-5 w-5 animate-spin text-primary" />
              <p>正在并发检索已启用资源源...</p>
            </div>
          ) : searchError ? (
            <div className="rounded-xl border border-destructive/30 bg-destructive/8 p-4 text-xs text-destructive">
              {searchError}
            </div>
          ) : hasSearched && items.length === 0 ? (
            <EmptyState
              icon={<Search className="h-5 w-5" />}
              title="未找到相关资源"
              description="可以尝试切换原名、简化关键词，或确认上方已勾选对应的源插件。"
            />
          ) : filteredItems.length === 0 && items.length > 0 ? (
            <EmptyState
              icon={<Search className="h-5 w-5" />}
              title="当前筛选条件下无匹配项"
              description="点击下方按钮清空筛选项查看全部结果。"
            >
              <Button
                size="xs"
                variant="outline"
                onClick={() => {
                  setKindFilter("all")
                  setResFilter("")
                  setOnlyChineseSub(false)
                  setOnlyFree(false)
                  setExcludeHR(false)
                  setLocalKeyword("")
                }}
              >
                重置筛选
              </Button>
            </EmptyState>
          ) : (
            <div className="space-y-2">
              {filteredItems.map(item => (
                <MediaResourceSearchResultCard
                  key={item.fingerprint}
                  item={item}
                  doneLabel={doneMap[item.fingerprint]}
                  busyKey={busyKey}
                  hasShareStorages={shareCapableStorages.length > 0}
                  hasOfflineStorages={offlineCapableStorages.length > 0}
                  hasDownloaders={downloaders.length > 0}
                  onGuardedAction={requestActionWithUnlockGuard}
                  onHexPoolReceive={target => void dispatchItem(target, "hexpool_receive")}
                  onCopyLink={target => void handleCopyItemLink(target)}
                  onGoConfigureExtensions={() => {
                    onClose()
                    navigate(hexRoute("/settings/extensions"))
                  }}
                />
              ))}
            </div>
          )}
        </div>
      </SlidePanel>

      <SharePreviewTransferDialog
        previewItem={previewItem}
        previewTitle={previewTitle}
        effectiveSavePath={effectiveSavePath}
        previewLoading={previewLoading}
        previewSubmitting={previewSubmitting}
        nonDirPreviewFiles={nonDirPreviewFiles}
        previewSelected={previewSelected}
        onClose={() => setPreviewItem(null)}
        onChangeSelected={setPreviewSelected}
        onConfirmTransfer={() => void handleConfirmPreviewTransfer()}
      />

      <PaidUnlockConfirmDialog
        unlockConfirm={unlockConfirm}
        onClose={() => setUnlockConfirm(null)}
        onConfirm={handleConfirmUnlockAction}
      />
    </>
  )
}
