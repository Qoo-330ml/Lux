import {
  CheckCircle2,
  Compass,
  Film,
  Loader2,
  Plus,
  Search,
  Tv,
} from "lucide-react";
import { lazy, Suspense, useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import { Link, useNavigate } from "react-router-dom";
import { apiFetch } from "@/lib/utils";
import { getErrorMessage } from "@/lib/config";
import { resolveTmdbPosterUrl } from "@/lib/tmdbImage";
import { ToastContext } from "@/lib/toast";
import type {
  DiscoverCard,
  PrepareSourceOption,
  PrepareSubscriptionResult,
  RuleSetView,
  SmartPolicy,
  StorageOption,
} from "@/pages/subscriptions/types";
import type { MediaItem } from "../../lib/api/types";
import { posterUrlWithFallback } from "../../lib/media/display";

const HexBridgeProvider = lazy(() =>
  import("../hex/HexBridgeProvider").then(({ HexBridgeProvider }) => ({ default: HexBridgeProvider })),
);
const PrepareSubscriptionDialog = lazy(() => import("@/pages/subscriptions/PrepareSubscriptionDialog"));
const MediaResourceSearchDrawer = lazy(() => import("@/pages/subscriptions/MediaResourceSearchDrawer"));

export type ReconciledDiscoverEntry = {
  item: DiscoverCard;
  inLibrary: boolean;
  localItemId?: string;
  localPosterUrl?: string;
};

type SubscriptionMetaCache = {
  loaded: boolean;
  rules: RuleSetView[];
  storages: StorageOption[];
  availableSources: PrepareSourceOption[];
  globalSourceOrder: string[];
};

function normalizeTitle(raw?: string | null): string {
  return (raw ?? "").trim().toLowerCase().replace(/\s+/g, " ");
}

function readLocalTmdbId(item: MediaItem): number | null {
  const providers = item.providerIds;
  if (!providers) return null;
  for (const [key, value] of Object.entries(providers)) {
    if (key.toLowerCase() === "tmdb") {
      const parsed = Number.parseInt(String(value).trim(), 10);
      if (Number.isFinite(parsed) && parsed > 0) return parsed;
    }
  }
  return null;
}

function localKindOf(item: MediaItem): "movie" | "tv" | null {
  if (item.itemType === "MOVIE") return "movie";
  if (item.itemType === "SERIES" || item.itemType === "SEASON") return "tv";
  return null;
}

/**
 * Reconciles TMDB discover cards with already-loaded Lux library items and sorts
 * items missing from the library first so users can immediately subscribe or search resources.
 */
export function partitionDiscoverItems(
  discoverItems: readonly DiscoverCard[],
  localMediaItems: readonly MediaItem[],
): ReconciledDiscoverEntry[] {
  const localByKindTmdb = new Map<string, MediaItem>();
  const localByKindTitleYear = new Map<string, MediaItem>();

  for (const local of localMediaItems) {
    const kind = localKindOf(local);
    if (!kind) continue;
    const tmdbId = readLocalTmdbId(local);
    if (tmdbId) {
      localByKindTmdb.set(`${kind}:${tmdbId}`, local);
    }
    const year = local.productionYear ?? 0;
    const title = normalizeTitle(local.title ?? local.name);
    if (title) {
      localByKindTitleYear.set(`${kind}:${title}:${year}`, local);
    }
    const originalTitle = normalizeTitle(local.originalTitle);
    if (originalTitle) {
      localByKindTitleYear.set(`${kind}:${originalTitle}:${year}`, local);
    }
  }

  const entries: ReconciledDiscoverEntry[] = discoverItems.map((item) => {
    const byTmdb = item.tmdb_id > 0 ? localByKindTmdb.get(`${item.kind}:${item.tmdb_id}`) : undefined;
    const byTitle =
      localByKindTitleYear.get(`${item.kind}:${normalizeTitle(item.title)}:${item.year || 0}`) ??
      (item.original_title
        ? localByKindTitleYear.get(`${item.kind}:${normalizeTitle(item.original_title)}:${item.year || 0}`)
        : undefined);
    const localItem = byTmdb ?? byTitle;
    const localItemId = localItem?.id;
    const localPosterUrl = localItem ? posterUrlWithFallback(localItem, undefined, 360) : undefined;
    const inLibrary = Boolean(localItemId) || Boolean(item.emby_episode_count && item.emby_episode_count > 0);
    return { item, inLibrary, localItemId, localPosterUrl };
  });

  // Prioritize items missing from the library while keeping original relevance order within each group.
  return entries.sort((a, b) => Number(a.inLibrary) - Number(b.inLibrary));
}

function DiscoverPosterImage({
  item,
  localPosterUrl,
}: {
  item: DiscoverCard;
  localPosterUrl?: string;
}) {
  const candidates = useMemo(() => {
    const list: string[] = [];
    if (localPosterUrl) list.push(localPosterUrl);
    const tmdbPoster = resolveTmdbPosterUrl(item.poster_path, "w342");
    if (tmdbPoster && !list.includes(tmdbPoster)) list.push(tmdbPoster);
    return list;
  }, [item.poster_path, localPosterUrl]);

  const candidateKey = candidates.join("|");
  const [candidateIndex, setCandidateIndex] = useState(0);

  useEffect(() => {
    setCandidateIndex(0);
  }, [candidateKey]);

  const activeSrc = candidates[candidateIndex];
  if (!activeSrc) {
    return (
      <div className="lux-search-discover-poster-fallback" aria-hidden="true">
        {item.kind === "movie" ? <Film size={26} /> : <Tv size={26} />}
      </div>
    );
  }

  return (
    <img
      src={activeSrc}
      alt={item.title}
      loading="lazy"
      decoding="async"
      className="lux-search-discover-poster-img"
      onError={() => setCandidateIndex((current) => current + 1)}
    />
  );
}

export function buildKeywordResourceCard(keyword: string): DiscoverCard {
  return {
    kind: "tv",
    tmdb_id: 0,
    title: keyword.trim(),
    year: 0,
    subscribed: false,
  };
}

type SearchDiscoverSectionProps = {
  query: string;
  items: readonly DiscoverCard[];
  localMediaItems: readonly MediaItem[];
  isPending: boolean;
  errorMessage?: string | null;
  hasLocalResults: boolean;
  hiddenSection?: boolean;
  externalResourceMedia?: DiscoverCard | null;
  onCloseExternalResourceMedia?: () => void;
  onSubscriptionCreated?: () => void;
};

export function SearchDiscoverSection({
  query,
  items,
  localMediaItems,
  isPending,
  errorMessage,
  hasLocalResults,
  hiddenSection = false,
  externalResourceMedia = null,
  onCloseExternalResourceMedia,
  onSubscriptionCreated,
}: SearchDiscoverSectionProps) {
  const navigate = useNavigate();
  const toastCtx = useContext(ToastContext);
  const [showAll, setShowAll] = useState(false);
  const [subscribedOverrides, setSubscribedOverrides] = useState<Record<string, number>>({});

  // Subscription prepare/create dialog state
  const [prepareOpen, setPrepareOpen] = useState(false);
  const [preparing, setPreparing] = useState(false);
  const [prepareData, setPrepareData] = useState<PrepareSubscriptionResult | null>(null);
  const [createSubmitting, setCreateSubmitting] = useState(false);
  const [metaState, setMetaState] = useState<SubscriptionMetaCache>({
    loaded: false,
    rules: [],
    storages: [],
    availableSources: [],
    globalSourceOrder: [],
  });
  const metaLoadingRef = useRef<Promise<void> | null>(null);

  // Resource search drawer state
  const [resourceDrawerMedia, setResourceDrawerMedia] = useState<DiscoverCard | null>(null);
  const [hexBridgeMounted, setHexBridgeMounted] = useState(false);

  useEffect(() => {
    setShowAll(false);
  }, [query]);

  const activeResourceMedia = externalResourceMedia ?? resourceDrawerMedia;
  useEffect(() => {
    if (prepareOpen || Boolean(activeResourceMedia)) {
      setHexBridgeMounted(true);
    }
  }, [activeResourceMedia, prepareOpen]);
  const closeResourceDrawer = useCallback(() => {
    setResourceDrawerMedia(null);
    onCloseExternalResourceMedia?.();
  }, [onCloseExternalResourceMedia]);

  const notify = useCallback(
    (variant: "success" | "error", text: string) => {
      toastCtx?.toast({ variant, text });
    },
    [toastCtx],
  );

  const ensureSubscriptionMeta = useCallback(async () => {
    if (metaState.loaded) return;
    if (metaLoadingRef.current) return metaLoadingRef.current;

    const promise = (async () => {
      const [rulesRes, settingsRes, storagesRes] = await Promise.allSettled([
        apiFetch("/api/subscription-rules").then(async (res) => (res.ok ? res.json() : null)),
        apiFetch("/api/subscriptions/settings").then(async (res) => (res.ok ? res.json() : null)),
        apiFetch("/api/storages").then(async (res) => (res.ok ? res.json() : null)),
      ]);

      const rules: RuleSetView[] =
        rulesRes.status === "fulfilled" && Array.isArray(rulesRes.value?.rules)
          ? rulesRes.value.rules
          : [];

      const settingsData = settingsRes.status === "fulfilled" ? settingsRes.value?.data : null;
      const availableSources: PrepareSourceOption[] = Array.isArray(settingsData?.available_sources)
        ? settingsData.available_sources
        : [];
      const globalSourceOrder: string[] = Array.isArray(settingsData?.source_order)
        ? settingsData.source_order.map((x: unknown) => String(x || "").trim()).filter(Boolean)
        : [];

      const rawStorages =
        storagesRes.status === "fulfilled"
          ? Array.isArray(storagesRes.value?.storages)
            ? storagesRes.value.storages
            : Array.isArray(storagesRes.value?.data)
              ? storagesRes.value.data
              : []
          : [];
      const storages: StorageOption[] = rawStorages
        .map((s: Record<string, unknown>) => ({
          id: String(s.id || s.name || ""),
          name: String(s.name || s.id || ""),
          type: String(s.type || "storage"),
          enabled: Boolean(s.enabled ?? true),
          base_url: typeof s.base_url === "string" ? s.base_url : undefined,
          root_path: typeof s.root_path === "string" ? s.root_path : undefined,
          username: typeof s.username === "string" ? s.username : undefined,
          uid: typeof s.uid === "string" ? s.uid : undefined,
          cookie_count: typeof s.cookie_count === "number" ? s.cookie_count : undefined,
          account_label: typeof s.account_label === "string" ? s.account_label : undefined,
          is_default: Boolean(s.is_default),
          aliases: Array.isArray(s.aliases)
            ? s.aliases.map((item) => String(item || "").trim()).filter(Boolean)
            : undefined,
        }))
        .filter((s: StorageOption) => s.id && s.enabled);

      setMetaState({
        loaded: true,
        rules,
        storages,
        availableSources,
        globalSourceOrder,
      });
    })().finally(() => {
      metaLoadingRef.current = null;
    });

    metaLoadingRef.current = promise;
    return promise;
  }, [metaState.loaded]);

  const handleOpenPrepare = useCallback(
    async (kind: "movie" | "tv", tmdbId: number) => {
      setPrepareOpen(true);
      setPreparing(true);
      setPrepareData(null);
      try {
        const [, prepRes] = await Promise.all([
          ensureSubscriptionMeta(),
          apiFetch("/api/subscriptions/prepare", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ kind, tmdb_id: tmdbId }),
          }),
        ]);
        const data = await prepRes.json();
        if (!prepRes.ok) throw new Error(data.error || "订阅预检失败");
        setPrepareData(data as PrepareSubscriptionResult);
      } catch (err: unknown) {
        notify("error", getErrorMessage(err));
        setPrepareOpen(false);
      } finally {
        setPreparing(false);
      }
    },
    [ensureSubscriptionMeta, notify],
  );

  const handleSubmitSubscription = useCallback(
    async (formPayload: {
      selection_mode: "smart" | "rule";
      rule_set_id?: number;
      smart_policy?: SmartPolicy;
      seasons?: number[];
      follow_future: boolean;
      target_storage_id: string;
      source_ids: string[];
      upgrade_enabled: boolean;
      searchImmediately: boolean;
    }) => {
      if (!prepareData) return;
      setCreateSubmitting(true);
      try {
        const res = await apiFetch("/api/subscriptions", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            kind: prepareData.kind,
            tmdb_id: prepareData.tmdb_id,
            selection_mode: formPayload.selection_mode,
            rule_set_id: formPayload.rule_set_id,
            smart_policy: formPayload.smart_policy,
            seasons: formPayload.seasons,
            follow_future: formPayload.follow_future,
            target_storage_id: formPayload.target_storage_id,
            source_ids: formPayload.source_ids,
            upgrade_enabled: formPayload.upgrade_enabled,
            search_immediately: formPayload.searchImmediately,
          }),
        });
        const data = await res.json();
        if (!res.ok) throw new Error(data.error || "创建订阅失败");

        const subId = Number(data.subscription?.id || 0);
        const key = `${prepareData.kind}:${prepareData.tmdb_id}`;
        setSubscribedOverrides((prev) => ({ ...prev, [key]: subId || 1 }));

        const bgRunning = Boolean(formPayload.searchImmediately && subId && data.search_running !== false);
        notify(
          "success",
          bgRunning
            ? `已创建订阅《${prepareData.title}》，后台正在搜源`
            : data.reused
              ? `已复用现有订阅《${prepareData.title}》`
              : `已创建订阅《${prepareData.title}》`,
        );
        setPrepareOpen(false);
        onSubscriptionCreated?.();
      } catch (err: unknown) {
        notify("error", getErrorMessage(err));
      } finally {
        setCreateSubmitting(false);
      }
    },
    [notify, onSubscriptionCreated, prepareData],
  );

  const entries = useMemo(() => {
    const merged = items.map((item) => {
      const overrideId = subscribedOverrides[`${item.kind}:${item.tmdb_id}`];
      if (!overrideId) return item;
      return { ...item, subscribed: true, subscription_id: item.subscription_id || overrideId };
    });
    return partitionDiscoverItems(merged, localMediaItems);
  }, [items, localMediaItems, subscribedOverrides]);

  const missingCount = useMemo(() => entries.filter((entry) => !entry.inLibrary).length, [entries]);
  const visibleEntries = showAll ? entries : entries.slice(0, 8);

  const openKeywordResourceSearch = () => {
    if (!query.trim()) return;
    setResourceDrawerMedia(buildKeywordResourceCard(query));
  };

  return (
    <>
      {!hiddenSection ? (
      <section className="lux-search-results-section lux-search-discover-section" aria-labelledby="discover-search-heading">
        <header className="lux-search-section-header">
          <h2 id="discover-search-heading" className="lux-search-discover-heading">
            <Compass size={16} aria-hidden="true" />
            <span>全网影视 · 订阅与资源搜索</span>
          </h2>
          <span className="lux-search-section-count">
            {isPending
              ? "检索中…"
              : entries.length > 0
                ? missingCount > 0
                  ? `${missingCount} 部未入库 · 共 ${entries.length} 部`
                  : `${entries.length} 部`
                : "暂无匹配"}
          </span>
          <span className="lux-search-section-rule" aria-hidden="true" />
          <button
            type="button"
            className="lux-search-discover-direct-btn"
            onClick={openKeywordResourceSearch}
          >
            <Search size={13} aria-hidden="true" />
            <span>直接多源搜资源</span>
          </button>
        </header>

        {!hasLocalResults && !isPending && entries.length > 0 ? (
          <p className="lux-search-discover-banner" role="status">
            媒体库中暂无“{query}”，可直接选择下方影视一键订阅追更或多源搜资源。
          </p>
        ) : null}

        {isPending && entries.length === 0 ? (
          <div className="lux-search-discover-loading" role="status" aria-busy="true">
            <Loader2 size={16} className="lux-spin" aria-hidden="true" />
            <span>正在检索全网影视（TMDB）并与媒体库对账…</span>
          </div>
        ) : null}

        {errorMessage && entries.length === 0 ? (
          <div className="lux-search-discover-error" role="alert">
            <span>全网影视检索暂不可用：{errorMessage}</span>
            <button
              type="button"
              className="lux-browse-pill"
              onClick={openKeywordResourceSearch}
            >
              直接按关键词多源搜资源
            </button>
          </div>
        ) : null}

        {visibleEntries.length > 0 ? (
          <>
            <div className="lux-search-discover-grid">
              {visibleEntries.map(({ item, inLibrary, localItemId, localPosterUrl }) => {
                const posterContent = (
                  <>
                    <DiscoverPosterImage item={item} localPosterUrl={localPosterUrl} />
                    <span className="lux-search-discover-kind">
                      {item.kind === "movie" ? "电影" : "剧集"}
                    </span>
                    {item.subscribed ? (
                      <span className="lux-search-discover-badge is-subscribed">已订阅</span>
                    ) : inLibrary ? (
                      <span className="lux-search-discover-badge is-owned">
                        {item.emby_episode_count ? `库内 ${item.emby_episode_count} 集` : "库内已有"}
                      </span>
                    ) : (
                      <span className="lux-search-discover-badge is-missing">未入库</span>
                    )}
                  </>
                );

                return (
                  <article key={`${item.kind}-${item.tmdb_id}`} className="lux-search-discover-card">
                    {localItemId ? (
                      <Link
                        to={`/items/${encodeURIComponent(localItemId)}`}
                        className="lux-search-discover-poster"
                        aria-label={`查看库内《${item.title}》详情`}
                      >
                        {posterContent}
                      </Link>
                    ) : (
                      <div className="lux-search-discover-poster">{posterContent}</div>
                    )}

                    <div className="lux-search-discover-meta">
                      <h3 className="lux-search-discover-title" title={item.title}>
                        {item.title}
                      </h3>
                      <div className="lux-search-discover-sub">
                        {item.year > 0 ? <span>{item.year}</span> : null}
                        {item.original_language ? (
                          <span className="lux-search-discover-lang">{item.original_language.toUpperCase()}</span>
                        ) : null}
                        {item.vote_average && item.vote_average > 0 ? (
                          <span>★ {item.vote_average.toFixed(1)}</span>
                        ) : null}
                      </div>
                    </div>

                    <div className="lux-search-discover-actions">
                      {item.subscribed ? (
                        <button
                          type="button"
                          className="lux-search-discover-btn is-subscribed"
                          onClick={() => navigate("/admin/discover")}
                        >
                          <CheckCircle2 size={13} aria-hidden="true" />
                          <span>已订阅</span>
                        </button>
                      ) : (
                        <button
                          type="button"
                          className="lux-search-discover-btn is-primary"
                          onClick={() => void handleOpenPrepare(item.kind, item.tmdb_id)}
                        >
                          <Plus size={13} aria-hidden="true" />
                          <span>订阅</span>
                        </button>
                      )}
                      <button
                        type="button"
                        className="lux-search-discover-btn is-secondary"
                        title="多源搜资源"
                        aria-label={`搜索《${item.title}》资源`}
                        onClick={() => setResourceDrawerMedia(item)}
                      >
                        <Search size={13} aria-hidden="true" />
                        <span>搜资源</span>
                      </button>
                    </div>
                  </article>
                );
              })}
            </div>

            {entries.length > 8 ? (
              <div className="lux-load-more-row">
                <button
                  type="button"
                  className="lux-browse-pill"
                  onClick={() => setShowAll((current) => !current)}
                >
                  {showAll ? "收起部分结果" : `展开全部 ${entries.length} 部全网结果`}
                </button>
              </div>
            ) : null}
          </>
        ) : null}
      </section>
      ) : null}

      {hexBridgeMounted ? (
        <Suspense fallback={null}>
          <HexBridgeProvider>
            {prepareOpen ? (
              <PrepareSubscriptionDialog
                open={prepareOpen}
                onOpenChange={setPrepareOpen}
                preparing={preparing}
                prepareData={prepareData}
                rules={metaState.rules}
                storages={metaState.storages}
                availableSources={metaState.availableSources}
                globalSourceOrder={metaState.globalSourceOrder}
                submitting={createSubmitting}
                onSubmit={handleSubmitSubscription}
              />
            ) : null}

            {activeResourceMedia ? (
              <MediaResourceSearchDrawer
                media={activeResourceMedia}
                open={Boolean(activeResourceMedia)}
                onClose={closeResourceDrawer}
              />
            ) : null}
          </HexBridgeProvider>
        </Suspense>
      ) : null}
    </>
  );
}
