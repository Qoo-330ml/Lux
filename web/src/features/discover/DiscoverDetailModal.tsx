import { Check, ExternalLink, Film, Loader2, Play, Plus, Search, Star, Tv, X } from "lucide-react";
import { useEffect, useState } from "react";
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
  onSubscribed: (tmdbId: number, kind: DiscoverChartItem["kind"], subscriptionId?: number) => void;
};

export function DiscoverDetailModal({
  item,
  canManageServer,
  onClose,
  onSubscribed,
}: DiscoverDetailModalProps) {
  const navigate = useNavigate();
  const [submitting, setSubmitting] = useState(false);
  const [feedback, setFeedback] = useState<{ tone: "success" | "error"; text: string } | null>(null);

  useEffect(() => {
    setSubmitting(false);
    setFeedback(null);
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
    if (!item.tmdbId || submitting) return;
    setSubmitting(true);
    setFeedback(null);
    try {
      const hexKind: "movie" | "tv" = item.kind === "movie" ? "movie" : "tv";
      const prepared = await api.prepareHexSubscription(hexKind, item.tmdbId);
      if (prepared.existing_subscription?.id) {
        onSubscribed(item.tmdbId, item.kind, prepared.existing_subscription.id);
        setFeedback({ tone: "success", text: `《${item.title}》已在订阅列表中。` });
        return;
      }
      const seasons = hexKind === "tv"
        ? (prepared.available_seasons ?? [])
          .map((season) => season.season_number)
          .filter((n) => n > 0)
        : [];
      const created = await api.createHexSubscription({
        kind: hexKind,
        tmdb_id: item.tmdbId,
        selection_mode: prepared.default_selection_mode || "smart",
        rule_set_id: prepared.default_rule_set_id ?? null,
        seasons,
        follow_future: hexKind === "tv",
        target_storage_id: prepared.default_target_storage_id || "",
        source_ids: prepared.default_source_ids ?? [],
        upgrade_enabled: false,
        search_immediately: true,
      });
      onSubscribed(item.tmdbId, item.kind, created.subscription?.id);
      setFeedback({
        tone: "success",
        text: created.reused
          ? `已关联现有订阅《${item.title}》，后台正在搜源。`
          : `已加入订阅追更《${item.title}》，后台正在搜源。`,
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : "订阅失败，请前往订阅管理查看配置";
      setFeedback({ tone: "error", text: message });
    } finally {
      setSubmitting(false);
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

            {canManageServer && item.tmdbId ? (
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
            ) : canManageServer ? (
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
