import { Check, ExternalLink, Film, Loader2, Play, Plus, Search, Star, Tv, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { useNavigate } from "react-router-dom";
import { api } from "../../lib/api/client";
import type { DiscoverChartItem } from "../../lib/api/types";

const PLATFORM_LABELS: Record<string, string> = {
  douban: "豆瓣",
  iqiyi: "爱奇艺",
  tencent: "腾讯视频",
  youku: "优酷",
  bilibili: "B站",
  mgtv: "芒果TV",
};

type DiscoverDetailModalProps = {
  item: DiscoverChartItem | null;
  canManageServer: boolean;
  onClose: () => void;
  onSubscribed: (
    tmdbId: number,
    kind: DiscoverChartItem["kind"],
    subscriptionId?: number,
    matchedItem?: { id: string; title: string },
  ) => void;
};

type HexDiscoverCandidate = {
  kind?: string;
  tmdb_id?: number;
  title?: string;
  original_title?: string;
  year?: number;
  subscribed?: boolean;
  subscription_id?: number;
};

function normalizeTitleForMatch(value: string | null | undefined): string {
  return (value ?? "")
    .trim()
    .toLowerCase()
    .replace(/[\s·:：\-—_《》【】()（）'"“”‘’,.，。!?！？/]+/g, "");
}

function pickBestHexDiscoverCandidate(
  candidates: readonly HexDiscoverCandidate[] | undefined,
  item: DiscoverChartItem,
  hexKind: "movie" | "tv",
): (HexDiscoverCandidate & { tmdb_id: number }) | null {
  if (!candidates || candidates.length === 0) return null;
  const targetTitle = normalizeTitleForMatch(item.title);
  const targetOrig = normalizeTitleForMatch(item.originalTitle);

  let best: (HexDiscoverCandidate & { tmdb_id: number }) | null = null;
  let bestScore = Number.NEGATIVE_INFINITY;

  for (const candidate of candidates) {
    const tmdbId = candidate.tmdb_id;
    if (typeof tmdbId !== "number" || !Number.isFinite(tmdbId) || tmdbId <= 0) continue;

    const candKind = (candidate.kind ?? "").trim().toLowerCase();
    const normalizedCandKind = candKind === "series" ? "tv" : candKind;
    if (normalizedCandKind && normalizedCandKind !== hexKind) continue;

    let score = 0;
    const candTitle = normalizeTitleForMatch(candidate.title);
    const candOrig = normalizeTitleForMatch(candidate.original_title);

    if (
      (targetTitle && (candTitle === targetTitle || candOrig === targetTitle))
      || (targetOrig && (candTitle === targetOrig || candOrig === targetOrig))
    ) {
      score += 100;
    } else if (
      targetTitle
      && ((candTitle && (candTitle.includes(targetTitle) || targetTitle.includes(candTitle)))
        || (candOrig && (candOrig.includes(targetTitle) || targetTitle.includes(candOrig))))
    ) {
      score += 40;
    }

    if (item.year && candidate.year && candidate.year > 0) {
      const diff = Math.abs(item.year - candidate.year);
      if (diff === 0) score += 30;
      else if (diff === 1) score += 15;
      else if (diff > 3) score -= 20;
    }

    if (score > bestScore) {
      bestScore = score;
      best = { ...candidate, tmdb_id: tmdbId };
    }
  }

  return best;
}

export function DiscoverDetailModal({
  item,
  canManageServer,
  onClose,
  onSubscribed,
}: DiscoverDetailModalProps) {
  const navigate = useNavigate();
  const [submitting, setSubmitting] = useState(false);
  const [feedback, setFeedback] = useState<{ tone: "success" | "error"; text: string } | null>(null);
  const activeItemIdRef = useRef<string | null>(item?.id ?? null);
  const subscribeReqIdRef = useRef(0);

  useEffect(() => {
    activeItemIdRef.current = item?.id ?? null;
    subscribeReqIdRef.current += 1;
    setSubmitting(false);
    setFeedback(null);
    return () => {
      activeItemIdRef.current = null;
      subscribeReqIdRef.current += 1;
    };
  }, [item?.id]);

  useEffect(() => {
    if (!item) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [item, onClose]);

  if (!item) return null;

  const bannerSrc = item.backdropUrl || item.posterUrl;
  const kindLabel = item.kind === "movie" ? "电影" : "剧集";
  const KindIcon = item.kind === "movie" ? Film : Tv;

  const handleQuickSubscribe = async () => {
    if (submitting) return;
    const targetItem = item;
    const targetItemId = targetItem.id;
    const reqId = ++subscribeReqIdRef.current;
    const isStillCurrent = () =>
      subscribeReqIdRef.current === reqId && activeItemIdRef.current === targetItemId;

    setSubmitting(true);
    setFeedback(null);
    try {
      const hexKind: "movie" | "tv" = targetItem.kind === "movie" ? "movie" : "tv";
      const matchedItemRef = { id: targetItem.id, title: targetItem.title };
      let resolvedTmdbId = targetItem.tmdbId && targetItem.tmdbId > 0 ? targetItem.tmdbId : null;

      if (!resolvedTmdbId) {
        let searchResp = await api.searchHexDiscover(targetItem.title, hexKind, targetItem.year ?? undefined);
        if (!isStillCurrent()) return;
        let matched = pickBestHexDiscoverCandidate(searchResp.results, targetItem, hexKind);
        if (!matched && targetItem.year) {
          searchResp = await api.searchHexDiscover(targetItem.title, hexKind);
          if (!isStillCurrent()) return;
          matched = pickBestHexDiscoverCandidate(searchResp.results, targetItem, hexKind);
        }
        if (!matched) {
          const tmdbUnavailable = Boolean(searchResp.tmdb_warning) || searchResp.source === "douban";
          if (isStillCurrent()) {
            setFeedback({
              tone: "error",
              text: tmdbUnavailable
                ? `未能从 TMDB 匹配《${targetItem.title}》，请检查 TMDB API Key 配置或前往订阅管理手动检索。`
                : `未能在 TMDB 匹配到《${targetItem.title}》，可点击「前往订阅管理」手动检索。`,
            });
          }
          return;
        }
        resolvedTmdbId = matched.tmdb_id;
        if (matched.subscribed && matched.subscription_id && matched.subscription_id > 0) {
          onSubscribed(resolvedTmdbId, targetItem.kind, matched.subscription_id, matchedItemRef);
          if (isStillCurrent()) {
            setFeedback({ tone: "success", text: `《${targetItem.title}》已在订阅列表中。` });
          }
          return;
        }
      }

      const prepared = await api.prepareHexSubscription(hexKind, resolvedTmdbId);
      if (!isStillCurrent()) return;
      const existingSubId = prepared.existing_subscription_id || prepared.existing_subscription?.id;
      if (existingSubId && existingSubId > 0) {
        onSubscribed(resolvedTmdbId, targetItem.kind, existingSubId, matchedItemRef);
        if (isStillCurrent()) {
          setFeedback({ tone: "success", text: `《${targetItem.title}》已在订阅列表中。` });
        }
        return;
      }
      const rawSeasons = prepared.seasons ?? prepared.available_seasons ?? [];
      const seasons = hexKind === "tv"
        ? rawSeasons
          .map((season) => season.season_number)
          .filter((n) => n > 0)
        : [];
      const created = await api.createHexSubscription({
        kind: hexKind,
        tmdb_id: resolvedTmdbId,
        selection_mode: prepared.selection_mode || prepared.default_selection_mode || "smart",
        rule_set_id: prepared.matched_rule_set_id ?? prepared.default_rule_set_id ?? null,
        seasons,
        follow_future: hexKind === "tv",
        target_storage_id: prepared.default_storage_id || prepared.default_target_storage_id || "",
        source_ids: prepared.default_source_ids ?? [],
        upgrade_enabled: false,
        search_immediately: true,
      });
      onSubscribed(resolvedTmdbId, targetItem.kind, created.subscription?.id, matchedItemRef);
      if (isStillCurrent()) {
        setFeedback({
          tone: "success",
          text: created.reused
            ? `已关联现有订阅《${targetItem.title}》，后台正在搜源。`
            : `已加入订阅追更《${targetItem.title}》，后台正在搜源。`,
        });
      }
    } catch (error) {
      if (isStillCurrent()) {
        const message = error instanceof Error ? error.message : "订阅失败，请前往订阅管理查看配置";
        setFeedback({ tone: "error", text: message });
      }
    } finally {
      if (isStillCurrent()) {
        setSubmitting(false);
      }
    }
  };

  return (
    <div
      className="lux-discover-modal-backdrop"
      role="presentation"
      onClick={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div
        className="lux-discover-modal"
        role="dialog"
        aria-modal="true"
        aria-labelledby="lux-discover-modal-title"
      >
        <div className="lux-discover-modal-banner">
          {bannerSrc ? <img src={bannerSrc} alt="" /> : null}
          <div className="lux-discover-modal-banner-scrim" />
          <button
            type="button"
            className="lux-discover-modal-close"
            aria-label="关闭详情"
            onClick={onClose}
          >
            <X size={17} />
          </button>
        </div>

        <div className="lux-discover-modal-body">
          <div className="lux-discover-modal-header">
            <div className="lux-discover-modal-poster">
              {item.posterUrl ? (
                <img src={item.posterUrl} alt={item.title} />
              ) : (
                <div className="lux-discover-card-placeholder">
                  <KindIcon size={22} />
                </div>
              )}
            </div>

            <div className="lux-discover-modal-titles">
              <h2 id="lux-discover-modal-title" className="lux-discover-modal-title">
                {item.title}
              </h2>
              {item.originalTitle ? (
                <div className="lux-discover-modal-orig">{item.originalTitle}</div>
              ) : null}
              <div className="lux-discover-modal-chips">
                <span className="lux-discover-modal-chip">
                  <KindIcon size={12} />
                  {kindLabel}
                </span>
                {item.year ? <span className="lux-discover-modal-chip">{item.year}</span> : null}
                {item.rating != null ? (
                  <span className="lux-discover-modal-chip is-rating">
                    <Star size={12} fill="currentColor" />
                    {item.rating.toFixed(1)}
                  </span>
                ) : null}
                {item.heatLabel ? (
                  <span className="lux-discover-modal-chip">{item.heatLabel}</span>
                ) : null}
                {item.genres.map((genre) => (
                  <span key={genre} className="lux-discover-modal-chip">
                    {genre}
                  </span>
                ))}
                {item.platforms.map((platform) => (
                  <span key={platform} className="lux-discover-modal-chip">
                    {PLATFORM_LABELS[platform] ?? platform}
                  </span>
                ))}
              </div>
            </div>
          </div>

          {item.overview ? (
            <p className="lux-discover-modal-overview">{item.overview}</p>
          ) : (
            <p className="lux-discover-modal-overview">
              暂无剧情简介，可点击下方按钮在媒体库搜索或加入订阅追更。
            </p>
          )}

          {feedback ? (
            <div
              className={
                feedback.tone === "success"
                  ? "lux-discover-modal-feedback is-success"
                  : "lux-discover-modal-feedback is-error"
              }
              role="status"
            >
              {feedback.text}
            </div>
          ) : null}

          <div className="lux-discover-modal-actions">
            {item.localItemId ? (
              <button
                type="button"
                className="lux-discover-hero-btn lux-discover-hero-btn--primary"
                onClick={() => {
                  onClose();
                  navigate(`/items/${encodeURIComponent(item.localItemId!)}`);
                }}
              >
                <Play size={15} fill="currentColor" />
                <span>在媒体库中查看</span>
              </button>
            ) : null}

            {canManageServer ? (
              item.subscribed ? (
                <button
                  type="button"
                  className="lux-discover-hero-btn lux-discover-hero-btn--glass"
                  onClick={() => {
                    onClose();
                    navigate("/admin/discover");
                  }}
                >
                  <Check size={15} />
                  <span>已订阅 · 前往管理</span>
                </button>
              ) : (
                <button
                  type="button"
                  className={
                    item.localItemId
                      ? "lux-discover-hero-btn lux-discover-hero-btn--glass"
                      : "lux-discover-hero-btn lux-discover-hero-btn--primary"
                  }
                  disabled={submitting}
                  onClick={() => void handleQuickSubscribe()}
                >
                  {submitting ? <Loader2 size={15} className="lux-discover-spin" /> : <Plus size={15} />}
                  <span>{submitting ? "正在加入订阅..." : "一键订阅追更"}</span>
                </button>
              )
            ) : null}

            {canManageServer && !item.subscribed && feedback?.tone === "error" ? (
              <button
                type="button"
                className="lux-discover-hero-btn lux-discover-hero-btn--glass"
                onClick={() => {
                  onClose();
                  navigate("/admin/discover");
                }}
              >
                <ExternalLink size={15} />
                <span>前往订阅管理</span>
              </button>
            ) : null}

            <button
              type="button"
              className="lux-discover-hero-btn lux-discover-hero-btn--glass"
              onClick={() => {
                onClose();
                navigate(`/search?q=${encodeURIComponent(item.title)}`);
              }}
            >
              <Search size={15} />
              <span>在 Lux 中搜索</span>
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
