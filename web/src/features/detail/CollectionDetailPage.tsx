import "./detail.css";
import { useInfiniteQuery, useMutation, useQueryClient } from "@tanstack/react-query";
import { ArrowLeft, Check, ChevronRight, Layers, Play, Sparkles, Star, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, type CSSProperties } from "react";
import { Link, useNavigate, useParams } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID, type CollectionMember, type CollectionSourceCopy, type CollectionSourceVersion } from "../../lib/api/types";
import { mediaTitle, MediaPlaceholder } from "../../lib/media/display";
import {
  resolvePosterTintPalette,
  rgbToHex,
  useDocumentTheme,
  type LuxRgb,
} from "../../lib/media/poster-tint";
import { MediaCardCopy, MediaCardVisual } from "../home/media-card-visual";
import { MediaDetailArtwork } from "./MediaDetailHero";
import { LuxButton } from "../../components/ui";

const COLLECTION_PAGE_SIZE = 24;
const MAX_DESC_AUTO_PAGES = 20;

type CollectionSourceChoice = {
  value: string;
  source: CollectionSourceCopy;
  version?: CollectionSourceVersion;
};

type CollectionOrder = "asc" | "desc";

export function CollectionDetailPage() {
  const { collectionId = "" } = useParams();
  const [choosingMemberId, setChoosingMemberId] = useState<string>();
  const [order, setOrder] = useState<CollectionOrder>("asc");
  const theme = useDocumentTheme();
  const [tintState, setTintState] = useState<{ collectionId: string; tint?: LuxRgb }>(() => ({
    collectionId,
  }));
  const collectionTint = tintState.collectionId === collectionId ? tintState.tint : undefined;
  const handleCollectionTintChange = useCallback(
    (tint: LuxRgb | undefined) => {
      setTintState({ collectionId, tint });
    },
    [collectionId],
  );
  const collectionTintStyle = useMemo(() => {
    const palette = resolvePosterTintPalette(collectionTint, theme);
    return {
      "--lux-hero-tint-top": rgbToHex(palette.top),
      "--lux-hero-tint-bottom": rgbToHex(palette.bottom),
      "--lux-hero-tint-glow": rgbToHex(palette.glow),
    } as CSSProperties;
  }, [collectionTint, theme]);
  const collectionQuery = useInfiniteQuery({
    queryKey: queryKeys.collection(collectionId),
    queryFn: ({ pageParam }) => api.collection(collectionId, pageParam, COLLECTION_PAGE_SIZE),
    initialPageParam: 1,
    enabled: Boolean(collectionId),
    getNextPageParam: (lastPage) => {
      const page = lastPage.page ?? 1;
      const pageSize = lastPage.pageSize ?? COLLECTION_PAGE_SIZE;
      const itemsLength = lastPage.items?.length ?? 0;
      return itemsLength > 0 && page * pageSize < lastPage.total ? page + 1 : undefined;
    },
  });

  useEffect(() => {
    setOrder("asc");
    setChoosingMemberId(undefined);
  }, [collectionId]);

  const loadedPageCount = collectionQuery.data?.pages.length ?? 0;

  useEffect(() => {
    if (
      order !== "desc"
      || !collectionQuery.hasNextPage
      || collectionQuery.isFetchingNextPage
      || collectionQuery.isFetchNextPageError
      || loadedPageCount >= MAX_DESC_AUTO_PAGES
    ) {
      return;
    }
    void collectionQuery.fetchNextPage();
  }, [
    collectionQuery.fetchNextPage,
    collectionQuery.hasNextPage,
    collectionQuery.isFetchingNextPage,
    collectionQuery.isFetchNextPageError,
    loadedPageCount,
    order,
  ]);

  const firstPage = collectionQuery.data?.pages[0];
  const members = useMemo(() => {
    const seen = new Set<string>();
    const list: CollectionMember[] = [];
    for (const page of collectionQuery.data?.pages ?? []) {
      for (const item of page.items ?? []) {
        if (seen.has(item.id)) continue;
        seen.add(item.id);
        list.push(item);
      }
    }
    return list;
  }, [collectionQuery.data]);
  const indexedMembers = useMemo(
    () => members.map((member, index) => ({ member, orderNumber: index + 1 })),
    [members],
  );
  const displayedMembers = useMemo(
    () => (order === "desc" ? [...indexedMembers].reverse() : indexedMembers),
    [indexedMembers, order],
  );

  if (collectionQuery.isPending) {
    return <CollectionLoadingSkeleton />;
  }
  if (collectionQuery.error && !collectionQuery.data) {
    return <section className="lux-page-state" role="alert"><h1>合集加载失败</h1><p>{collectionQuery.error.message}</p><Link to={`/libraries/${GLOBAL_COLLECTION_LIBRARY_ID}`}>返回合集库</Link></section>;
  }
  if (!firstPage) return null;

  const collection = firstPage.collection;
  const title = mediaTitle(collection);
  const originalTitle = collection.originalTitle?.trim();
  const choosingMember = members.find((member) => member.id === choosingMemberId);

  const yearSpan = computeCollectionYearSpan(members, collection.productionYear);
  const averageRating = computeAverageRating(members);
  const watchedCount = members.filter((member) => Boolean(member.userData?.isPlayed)).length;
  const progressTotal = Math.max(firstPage.total, members.length);
  const progressPercent = progressTotal > 0 ? Math.min(100, Math.round((watchedCount / progressTotal) * 100)) : 0;

  const playableMembers = members.filter((member) => (member.sources ?? []).length > 0);
  const nextMember = playableMembers.find((member) => !member.userData?.isPlayed) ?? playableMembers[0];
  const nextSelected = nextMember ? preferredSourceChoice(nextMember) : undefined;
  const nextHref = nextMember && nextSelected ? collectionMovieHref(collectionId, nextSelected) : undefined;
  const nextLabel = nextMember
    ? (watchedCount > 0 && !nextMember.userData?.isPlayed ? `继续观看 · ${mediaTitle(nextMember)}` : `开始观看 · ${mediaTitle(nextMember)}`)
    : undefined;
  const hasBackdrop = Boolean(collection.imageTags?.fanart);

  return (
    <main className="lux-detail-page lux-collection-detail" style={collectionTintStyle}>
      <div className="lux-detail-tint-bg" aria-hidden="true" />
      {hasBackdrop
        ? <MediaDetailArtwork media={collection} placement="backdrop" onTintChange={handleCollectionTintChange} />
        : <div className="lux-collection-ambient-glow" aria-hidden="true" />}
      <div className="lux-detail-content">
        <Link className="lux-detail-collection-return lux-collection-back" to={`/libraries/${GLOBAL_COLLECTION_LIBRARY_ID}`}>
          <ArrowLeft size={15} aria-hidden="true" /> 返回合集库
        </Link>
        <header className="lux-detail-grid lux-collection-hero">
          <MediaDetailArtwork media={collection} placement="poster" onTintChange={handleCollectionTintChange} />
          <div className="lux-detail-copy">
            <span className="lux-collection-hero-eyebrow">
              <Sparkles size={12} aria-hidden="true" /> THE COMPLETE COLLECTION
            </span>
            <div className="lux-detail-title-row">
              <div className="lux-detail-title-names">
                <h1>{title}</h1>
                {originalTitle && originalTitle !== title ? <span className="lux-detail-original-title">{originalTitle}</span> : null}
              </div>
            </div>
            <div className="lux-detail-meta">
              <span>系列合集</span>
              {yearSpan ? <span>{yearSpan}</span> : null}
              <span>共 {firstPage.total} 部影片</span>
              {averageRating ? (
                <span className="lux-detail-meta-rating">
                  <Star className="lux-rating-star" size={13} fill="currentColor" aria-hidden="true" />
                  {averageRating} 均分
                </span>
              ) : null}
            </div>
            <p className="lux-detail-overview lux-collection-overview">{collection.overview?.trim() || "暂无简介。"}</p>

            {nextMember || watchedCount > 0 ? (
              <div className="lux-collection-actions-bar">
                {nextMember && nextLabel ? (
                  (nextMember.sources ?? []).length > 1 ? (
                    <button
                      type="button"
                      className="lux-button lux-button-primary lux-collection-play-cta"
                      onClick={() => setChoosingMemberId(nextMember.id)}
                    >
                      <Play size={15} fill="currentColor" aria-hidden="true" />
                      <span>{nextLabel}</span>
                    </button>
                  ) : nextHref ? (
                    <Link className="lux-button lux-button-primary lux-collection-play-cta" to={nextHref}>
                      <Play size={15} fill="currentColor" aria-hidden="true" />
                      <span>{nextLabel}</span>
                    </Link>
                  ) : null
                ) : null}
                {watchedCount > 0 ? (
                  <div className="lux-collection-progress-pill" aria-label={`系列观看进度 ${watchedCount} / ${progressTotal}`}>
                    <span>系列进度 {watchedCount} / {progressTotal}</span>
                    <span className="lux-collection-progress-track" aria-hidden="true">
                      <span className="lux-collection-progress-fill" style={{ width: `${progressPercent}%` }} />
                    </span>
                  </div>
                ) : null}
              </div>
            ) : null}
          </div>
        </header>

        <section className="lux-section lux-collection-members" aria-labelledby="collection-members-heading">
          <div className="lux-collection-members-head">
            <div className="lux-collection-members-title">
              <h2 id="collection-members-heading">合集影片</h2>
              <span className="lux-collection-count-pill">{firstPage.total} 部</span>
            </div>
            {members.length > 1 ? (
              <div className="lux-collection-order-toggle" role="group" aria-label="合集排序">
                <button
                  type="button"
                  className="lux-detail-pill-chip"
                  data-collection-order="asc"
                  aria-pressed={order === "asc"}
                  onClick={() => setOrder("asc")}
                >
                  上映正序
                </button>
                <button
                  type="button"
                  className="lux-detail-pill-chip"
                  data-collection-order="desc"
                  aria-pressed={order === "desc"}
                  onClick={() => setOrder("desc")}
                >
                  最新优先
                </button>
              </div>
            ) : null}
          </div>
          {order === "desc" && collectionQuery.hasNextPage ? (
            <p className="lux-muted-copy" role="status">
              {collectionQuery.isFetchingNextPage
                ? `正在加载剩余影片以按最新优先排序（已加载 ${members.length} / ${firstPage.total} 部）…`
                : `当前仅对已加载的 ${members.length} / ${firstPage.total} 部影片倒序，点击“加载更多影片”补全最新条目。`}
            </p>
          ) : null}
          {displayedMembers.length ? (
            <ol className="lux-poster-grid lux-collection-work-grid" aria-label={`${title} 影片列表`}>
              {displayedMembers.map(({ member, orderNumber }) => (
                <CollectionWorkCard
                  key={member.id}
                  collectionId={collectionId}
                  member={member}
                  orderNumber={orderNumber}
                  onChooseSource={() => setChoosingMemberId(member.id)}
                />
              ))}
            </ol>
          ) : (
            <div className="lux-empty-card" role="status">
              <span>这个系列目前没有可见影片。</span>
              <Link to={`/libraries/${GLOBAL_COLLECTION_LIBRARY_ID}`}>返回合集库</Link>
            </div>
          )}

          {collectionQuery.hasNextPage ? (
            <LuxButton tone="secondary" className="lux-collection-load-more" type="button" disabled={collectionQuery.isFetchingNextPage} onClick={() => void collectionQuery.fetchNextPage()}>
              {collectionQuery.isFetchingNextPage ? "正在加载…" : "加载更多影片"}
            </LuxButton>
          ) : null}
          {collectionQuery.isFetchNextPageError ? <p className="lux-error-copy" role="alert">加载更多影片失败，请稍后重试。</p> : null}
        </section>
      </div>
      {choosingMember ? <CollectionSourceDialog collectionId={collectionId} member={choosingMember} onClose={() => setChoosingMemberId(undefined)} /> : null}
    </main>
  );
}

function CollectionLoadingSkeleton() {
  return (
    <main className="lux-detail-page lux-collection-skeleton" aria-busy="true" aria-label="正在加载合集影片">
      <div className="lux-detail-content">
        <div className="lux-detail-skel lux-detail-skel-pill" />
        <div className="lux-detail-grid lux-collection-hero">
          <div className="lux-detail-skel lux-detail-skel-poster" />
          <div className="lux-detail-skel-copy">
            <div className="lux-detail-skel lux-detail-skel-eyebrow" />
            <div className="lux-detail-skel lux-detail-skel-title" />
            <div className="lux-detail-skel lux-detail-skel-meta" />
            <div className="lux-detail-skel lux-detail-skel-overview" />
            <div className="lux-detail-skel lux-detail-skel-cta" />
          </div>
        </div>
        <div className="lux-collection-members">
          <div className="lux-detail-skel lux-detail-skel-heading" />
          <div className="lux-poster-grid lux-collection-work-grid">
            {Array.from({ length: 6 }, (_, index) => (
              <div key={index} className="lux-detail-skel-card">
                <div className="lux-detail-skel lux-detail-skel-card-art" />
                <div className="lux-detail-skel lux-detail-skel-card-line" />
                <div className="lux-detail-skel lux-detail-skel-card-sub" />
              </div>
            ))}
          </div>
        </div>
      </div>
    </main>
  );
}

function CollectionWorkCard({
  collectionId,
  member,
  orderNumber,
  onChooseSource,
}: {
  collectionId: string;
  member: CollectionMember;
  orderNumber: number;
  onChooseSource: () => void;
}) {
  const sources = member.sources ?? [];
  const selected = preferredSourceChoice(member);
  const sourceItem = selected ? {
    ...member,
    id: selected.source.itemId,
    libraryId: selected.source.libraryId,
    posterItemId: undefined,
    imageTags: { poster: selected.source.posterImageTag ?? undefined },
  } : undefined;
  const detailHref = selected ? collectionMovieHref(collectionId, selected) : undefined;
  const onActivate = sources.length > 1 ? onChooseSource : undefined;
  const isWatched = Boolean(member.userData?.isPlayed);

  return (
    <li className="lux-media-card lux-collection-work">
      {sourceItem && detailHref ? <>
        <div className="lux-collection-work-art-wrap">
          <MediaCardVisual item={sourceItem} landscape={false} href={detailHref} onActivate={onActivate} />
          <span className="lux-collection-order-badge" aria-hidden="true">#{String(orderNumber).padStart(2, "0")}</span>
          {isWatched ? (
            <span className="lux-collection-watched-badge">
              <Check size={11} strokeWidth={2.6} aria-hidden="true" /> 已看
            </span>
          ) : null}
          {sources.length > 1 ? (
            <span className="lux-collection-source-pill">
              <Layers size={11} aria-hidden="true" /> {sources.length} 来源
            </span>
          ) : null}
        </div>
        <MediaCardCopy item={sourceItem} metadataAttention={false} href={detailHref} onActivate={onActivate} />
      </> : <>
        <div className="lux-collection-work-art-wrap">
          <div className="lux-media-art"><MediaPlaceholder item={member} /></div>
          <span className="lux-collection-order-badge" aria-hidden="true">#{String(orderNumber).padStart(2, "0")}</span>
        </div>
        <div className="lux-media-copy"><strong>{mediaTitle(member)}</strong></div>
        <p className="lux-muted-copy" role="status">该影片目前没有可访问的播放副本。</p>
      </>}
    </li>
  );
}

function CollectionSourceDialog({ collectionId, member, onClose }: { collectionId: string; member: CollectionMember; onClose: () => void }) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const activeRef = useRef(false);
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const preference = useMutation({
    mutationFn: (choice: CollectionSourceChoice) => api.setCollectionSourcePreference(collectionId, member.id, {
      sourceItemId: choice.source.itemId,
      ...(choice.version ? { mediaSourceId: choice.version.id } : {}),
    }),
    onSuccess: (_result, choice) => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.collection(collectionId) });
      if (activeRef.current) navigate(collectionMovieHref(collectionId, choice));
    },
  });

  useEffect(() => {
    const dialog = dialogRef.current;
    if (!dialog) return;
    const trigger = document.activeElement instanceof HTMLElement ? document.activeElement : undefined;
    activeRef.current = true;
    dialog.showModal();
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    return () => {
      activeRef.current = false;
      dialog.close();
      document.body.style.overflow = previousOverflow;
      if (trigger?.isConnected) trigger.focus({ preventScroll: true });
    };
  }, []);

  const choices = sourceChoices(member.sources ?? []);

  return (
    <dialog ref={dialogRef} className="lux-collection-source-dialog" aria-labelledby="collection-source-heading" aria-describedby="collection-source-description" onCancel={onClose} onClick={(event) => {
      if (event.target !== event.currentTarget) return;
      const bounds = event.currentTarget.getBoundingClientRect();
      if (event.clientX < bounds.left || event.clientX > bounds.right || event.clientY < bounds.top || event.clientY > bounds.bottom) onClose();
    }}>
      <header className="lux-detail-overview-dialog-header">
        <div>
          <h2 id="collection-source-heading">选择影片来源</h2>
          <p id="collection-source-description">{mediaTitle(member)} · 共 {choices.length} 个可用来源</p>
        </div>
        <button className="lux-detail-overview-dialog-close" type="button" aria-label="关闭来源选择" onClick={onClose} autoFocus><X size={19} aria-hidden="true" /></button>
      </header>
      <div className="lux-collection-source-body" aria-busy={preference.isPending}>
        <ul className="lux-collection-source-options">
          {choices.map((choice) => {
            const isPreferred = choice.source.itemId === member.preferredSourceItemId
              && (!member.preferredMediaSourceId || choice.version?.id === member.preferredMediaSourceId);
            const badges = sourceVersionBadges(choice.version);
            return (
              <li key={choice.value}>
                <button
                  className={`lux-collection-source-option${isPreferred ? " is-preferred" : ""}`}
                  type="button"
                  disabled={preference.isPending}
                  onClick={() => preference.mutate(choice)}
                >
                  <span className="lux-collection-source-option-main">
                    <span className="lux-collection-source-option-head">
                      <strong>{choice.source.libraryName}</strong>
                      {isPreferred ? <span className="lux-collection-source-preferred">默认偏好</span> : null}
                    </span>
                    <small>{choice.source.title}</small>
                    {badges.length > 0 ? (
                      <span className="lux-collection-source-badges">
                        {badges.map((badge, index) => <span key={`${badge}-${index}`} className="lux-collection-source-badge">{badge}</span>)}
                      </span>
                    ) : null}
                  </span>
                  <ChevronRight size={18} aria-hidden="true" />
                </button>
              </li>
            );
          })}
        </ul>
        {preference.isPending ? <p className="lux-muted-copy" role="status">正在打开影片…</p> : null}
        {preference.error ? <p className="lux-error-copy" role="alert">来源保存失败：{preference.error.message}，请选择来源重试。</p> : null}
      </div>
    </dialog>
  );
}

function preferredSourceChoice(member: CollectionMember): CollectionSourceChoice | undefined {
  const choices = sourceChoices(member.sources ?? []);
  const preferred = choices.find((choice) =>
    choice.source.itemId === member.preferredSourceItemId
    && (!member.preferredMediaSourceId || choice.version?.id === member.preferredMediaSourceId),
  );
  return preferred ?? choices[0];
}

function computeCollectionYearSpan(members: CollectionMember[], fallbackYear?: number | null): string | undefined {
  const years = members
    .map((member) => member.productionYear)
    .filter((year): year is number => typeof year === "number" && Number.isInteger(year) && year >= 1800 && year <= 2999);
  if (years.length === 0) return fallbackYear ? String(fallbackYear) : undefined;
  const minYear = Math.min(...years);
  const maxYear = Math.max(...years);
  return minYear === maxYear ? String(minYear) : `${minYear} – ${maxYear}`;
}

function computeAverageRating(members: CollectionMember[]): string | undefined {
  const ratings = members
    .map((member) => member.rating)
    .filter((rating): rating is number => typeof rating === "number" && Number.isFinite(rating) && rating > 0);
  if (ratings.length === 0) return undefined;
  const avg = ratings.reduce((sum, value) => sum + value, 0) / ratings.length;
  return avg.toFixed(1);
}

function collectionMovieHref(collectionId: string, choice: CollectionSourceChoice) {
  const query = new URLSearchParams({ collectionId });
  if (choice.version) query.set("sourceId", choice.version.id);
  return `/items/${encodeURIComponent(choice.source.itemId)}?${query.toString()}`;
}

function sourceChoices(sources: CollectionSourceCopy[] | null | undefined): CollectionSourceChoice[] {
  return (sources ?? []).flatMap((source) => {
    const rawVersions = source.versions ?? [];
    const versions = rawVersions.length ? rawVersions : [undefined];
    return versions.map((version) => ({
      value: JSON.stringify([source.itemId, version?.id ?? null]),
      source,
      version,
    }));
  });
}

function sourceVersionBadges(version?: CollectionSourceVersion): string[] {
  return [version?.editionName, version?.qualityLabel, version?.container?.toUpperCase()]
    .filter((value): value is string => Boolean(value?.trim()));
}
