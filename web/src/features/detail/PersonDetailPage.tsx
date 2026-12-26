import "./detail.css";
import { ArrowLeft, Heart, LayoutGrid, ListTree, Star, UserRound } from "lucide-react";
import { type CSSProperties, type FormEvent, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate, useParams } from "react-router-dom";
import { useInfiniteQuery, useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { LuxUser, PersonDetail } from "../../lib/api/types";
import {
  cachedPosterTint,
  resolvePosterTintPalette,
  rgbToHex,
  sampleImageElementTint,
  useDocumentTheme,
  type LuxRgb,
} from "../../lib/media/poster-tint";
import { MediaCard, mediaTypeLabel } from "../home/media";
import { LuxButton } from "../../components/ui";
import {
  PersonDossierDialog,
  PersonLoadingSkeleton,
  PersonWorksSkeleton,
  RichText,
} from "./PersonDossierDialog";
import {
  draftFromPerson,
  parseLines,
  parseProviderIdsWithValidation,
  PERSON_YEAR_MAX,
  PERSON_YEAR_MIN,
  PersonEditor,
  type PersonDraft,
} from "./PersonEditor";
import {
  buildBiographyText,
  collectTypeCounts,
  computeWorksAverageRating,
  computeWorksSummary,
  departmentLabel,
  groupWorksByYear,
  shouldClampBiography,
  sortWorks,
  type PersonWorksSort,
  type PersonWorksView,
} from "./person-works";

type PersonDetailPageProps = { user?: LuxUser };

export function PersonDetailPage({ user }: PersonDetailPageProps) {
  const { personId = "" } = useParams();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const person = useQuery({
    queryKey: queryKeys.person(personId),
    queryFn: () => api.person(personId),
    enabled: Boolean(personId),
  });
  const works = useInfiniteQuery({
    queryKey: queryKeys.personItems(personId),
    queryFn: ({ pageParam }) => api.personItems(personId, pageParam),
    initialPageParam: 1,
    enabled: Boolean(personId),
    getNextPageParam: (lastPage) => {
      const page = lastPage.page ?? 1;
      const pageSize = lastPage.pageSize ?? 24;
      const total = lastPage.total ?? 0;
      return page * pageSize < total ? page + 1 : undefined;
    },
  });
  const [imageFailed, setImageFailed] = useState(false);
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState<PersonDraft>();
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string>();
  const [favoriteSaving, setFavoriteSaving] = useState(false);
  const [favoriteError, setFavoriteError] = useState<string>();
  const [bioExpanded, setBioExpanded] = useState(false);
  const [worksFilter, setWorksFilter] = useState<string>("all");
  const [worksView, setWorksView] = useState<PersonWorksView>("grid");
  const [worksSort, setWorksSort] = useState<PersonWorksSort>("year");
  const dossierDialogRef = useRef<HTMLDialogElement>(null);
  const portraitRef = useRef<HTMLImageElement>(null);
  const activePersonIdRef = useRef(personId);
  activePersonIdRef.current = personId;
  const favoriteRequestIdRef = useRef(0);
  const saveRequestIdRef = useRef(0);
  const theme = useDocumentTheme();
  const [tintState, setTintState] = useState<{ personId: string; tint?: LuxRgb }>(() => ({
    personId,
  }));
  const personTint = tintState.personId === personId ? tintState.tint : undefined;
  const personTintStyle = useMemo(() => {
    const palette = resolvePosterTintPalette(personTint, theme);
    return {
      "--lux-hero-tint-top": rgbToHex(palette.top),
      "--lux-hero-tint-bottom": rgbToHex(palette.bottom),
      "--lux-hero-tint-glow": rgbToHex(palette.glow),
    } as CSSProperties;
  }, [personTint, theme]);

  useEffect(() => {
    favoriteRequestIdRef.current += 1;
    saveRequestIdRef.current += 1;
    setImageFailed(false);
    setEditing(false);
    setDraft(undefined);
    setSaving(false);
    setSaveError(undefined);
    setFavoriteSaving(false);
    setFavoriteError(undefined);
    setBioExpanded(false);
    setWorksFilter("all");
    setWorksView("grid");
    setWorksSort("year");
    if (dossierDialogRef.current?.open) {
      dossierDialogRef.current.close();
    }
    return () => {
      favoriteRequestIdRef.current += 1;
      saveRequestIdRef.current += 1;
    };
  }, [personId]);

  const portraitUrl = person.data?.imageUrl;
  useEffect(() => {
    if (!portraitUrl || imageFailed) return;
    const cached = cachedPosterTint(portraitUrl);
    if (cached !== undefined) {
      setTintState({ personId, tint: cached });
      return;
    }
    const element = portraitRef.current;
    if (element && element.complete && element.naturalWidth > 0) {
      setTintState({ personId, tint: sampleImageElementTint(element, portraitUrl) });
    }
  }, [imageFailed, personId, portraitUrl]);

  const workItems = useMemo(
    () => works.data?.pages.flatMap((page) => page.items ?? []) ?? [],
    [works.data],
  );
  const totalWorksCount = works.data?.pages[0]?.total ?? workItems.length;
  const worksSummary = useMemo(
    () => computeWorksSummary(workItems, totalWorksCount),
    [workItems, totalWorksCount],
  );
  const averageRating = useMemo(() => computeWorksAverageRating(workItems), [workItems]);
  const typeCounts = useMemo(() => collectTypeCounts(workItems), [workItems]);
  const activeFilter = worksFilter === "all" || typeCounts.some(([type]) => type === worksFilter)
    ? worksFilter
    : "all";
  const filteredWorks = useMemo(
    () => (activeFilter === "all" ? workItems : workItems.filter((item) => item.itemType === activeFilter)),
    [activeFilter, workItems],
  );
  const sortedGridWorks = useMemo(
    () => sortWorks(filteredWorks, worksSort),
    [filteredWorks, worksSort],
  );
  const yearGroups = useMemo(() => groupWorksByYear(filteredWorks), [filteredWorks]);

  if (person.isPending) {
    return <PersonLoadingSkeleton />;
  }
  if (person.error) {
    return <section className="lux-page-state" role="alert"><h1>人物详情加载失败</h1><p>{person.error.message}</p><LuxButton tone="secondary" type="button" onClick={() => navigate(-1)}>返回</LuxButton></section>;
  }

  const detail = person.data;
  const image = detail.imageUrl && !imageFailed ? (
    <img
      ref={portraitRef}
      key={detail.id}
      className="lux-person-detail-photo"
      src={detail.imageUrl}
      alt={`${detail.name} 照片`}
      onLoad={(event) => {
        const targetPersonId = personId;
        if (detail.imageUrl && activePersonIdRef.current === targetPersonId) {
          setTintState({ personId: targetPersonId, tint: sampleImageElementTint(event.currentTarget, detail.imageUrl) });
        }
      }}
      onError={() => setImageFailed(true)}
    />
  ) : (
    <div className="lux-person-detail-placeholder" role="img" aria-label={`${detail.name} 暂无照片`}><UserRound size={44} strokeWidth={1.35} /></div>
  );
  const providerIds = Object.entries(detail.providerIds ?? {});
  const genres = detail.genres ?? [];
  const tags = detail.tags ?? [];
  const locations = detail.productionLocations ?? [];
  const taglines = detail.taglines ?? [];
  const canEdit = Boolean(user?.canManageServer);
  const biographyText = buildBiographyText(detail);
  const clampableBio = shouldClampBiography(biographyText);
  const hasSecondaryDossier = Boolean(
    detail.birthday
    || detail.deathday
    || detail.knownForDepartment
    || detail.placeOfBirth
    || detail.premiereDate
    || detail.productionYear
    || locations.length
    || providerIds.length
    || genres.length
    || tags.length
    || taglines.length,
  );

  const summaryItems = [
    worksSummary.yearSpan,
    totalWorksCount > 0 ? `${totalWorksCount} 部入库作品` : undefined,
    detail.birthday && detail.placeOfBirth
      ? `${detail.birthday} · ${detail.placeOfBirth}`
      : detail.birthday || detail.placeOfBirth,
    detail.knownForDepartment ? departmentLabel(detail.knownForDepartment) : undefined,
    detail.character ? `饰演：${detail.character}` : undefined,
  ].filter((item): item is string => Boolean(item));

  function startEditing() {
    setDraft(draftFromPerson(detail));
    setSaveError(undefined);
    setEditing(true);
  }

  function cancelEditing() {
    setEditing(false);
    setDraft(undefined);
    setSaveError(undefined);
  }

  async function toggleFavorite() {
    if (favoriteSaving) return;
    const targetPersonId = personId;
    const requestId = ++favoriteRequestIdRef.current;
    const favorite = !Boolean(detail.isFavorite);
    setFavoriteSaving(true);
    setFavoriteError(undefined);
    try {
      await api.setPersonFavorite(targetPersonId, favorite);
      queryClient.setQueryData<PersonDetail>(queryKeys.person(targetPersonId), (current) =>
        current ? { ...current, isFavorite: favorite } : current,
      );
    } catch (cause) {
      if (activePersonIdRef.current === targetPersonId && favoriteRequestIdRef.current === requestId) {
        setFavoriteError(cause instanceof Error ? cause.message : "演员收藏状态保存失败，请重试。");
      }
    } finally {
      if (activePersonIdRef.current === targetPersonId && favoriteRequestIdRef.current === requestId) {
        setFavoriteSaving(false);
      }
    }
  }

  async function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!draft || saving) return;
    const trimmedName = draft.name.trim();
    if (!trimmedName) {
      setSaveError("人物姓名不能为空。");
      return;
    }
    if (trimmedName.length > 128) {
      setSaveError("人物姓名不能超过 128 个字符。");
      return;
    }
    const productionYear = draft.productionYear.trim();
    let parsedYear: number | undefined;
    if (productionYear) {
      if (!/^\d+$/.test(productionYear)) {
        setSaveError(`年份必须是 ${PERSON_YEAR_MIN} 到 ${PERSON_YEAR_MAX} 之间的整数。`);
        return;
      }
      const numericYear = Number(productionYear);
      if (!Number.isInteger(numericYear) || numericYear < PERSON_YEAR_MIN || numericYear > PERSON_YEAR_MAX) {
        setSaveError(`年份必须是 ${PERSON_YEAR_MIN} 到 ${PERSON_YEAR_MAX} 之间的整数。`);
        return;
      }
      parsedYear = numericYear;
    }
    const { providerIds: parsedProviderIds, invalidLines } = parseProviderIdsWithValidation(draft.providerIds);
    if (invalidLines.length > 0) {
      setSaveError(`外部 ID 格式无效，请使用 provider=id 格式：${invalidLines[0]}`);
      return;
    }
    const targetPersonId = personId;
    const requestId = ++saveRequestIdRef.current;
    setSaving(true);
    setSaveError(undefined);
    try {
      const updated = await api.updatePerson(targetPersonId, {
        name: trimmedName,
        biography: draft.biography,
        birthday: draft.birthday,
        deathday: draft.deathday,
        knownForDepartment: draft.knownForDepartment,
        placeOfBirth: draft.placeOfBirth,
        providerIds: parsedProviderIds,
        genres: parseLines(draft.genres),
        tags: parseLines(draft.tags),
        productionLocations: parseLines(draft.productionLocations),
        premiereDate: draft.premiereDate,
        productionYear: parsedYear,
        taglines: parseLines(draft.taglines),
      });
      queryClient.setQueryData<PersonDetail>(queryKeys.person(targetPersonId), (current) => ({
        ...updated,
        isFavorite: updated.isFavorite ?? current?.isFavorite,
      }));
      void queryClient.invalidateQueries({ queryKey: queryKeys.peopleSearchRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.itemRoot });
      if (activePersonIdRef.current === targetPersonId && saveRequestIdRef.current === requestId) {
        setEditing(false);
        setDraft(undefined);
      }
    } catch (cause) {
      if (activePersonIdRef.current === targetPersonId && saveRequestIdRef.current === requestId) {
        setSaveError(cause instanceof Error ? cause.message : "人物资料保存失败，请重试。");
      }
    } finally {
      if (activePersonIdRef.current === targetPersonId && saveRequestIdRef.current === requestId) {
        setSaving(false);
      }
    }
  }

  return (
    <article className="lux-person-detail-page" style={personTintStyle}>
      <div className="lux-person-aura" aria-hidden="true" />
      <button className="lux-person-back" type="button" onClick={() => navigate(-1)}><ArrowLeft size={16} aria-hidden="true" /> 返回</button>

      <header className="lux-person-hero">
        <div className="lux-person-detail-photo-frame">
          {image}
          {detail.knownForDepartment ? <span className="lux-person-portrait-badge">{departmentLabel(detail.knownForDepartment)}</span> : null}
        </div>

        <div className="lux-person-detail-copy">
          <div className="lux-person-title-row">
            <h1>{editing && draft ? (draft.name.trim() || detail.name) : detail.name}</h1>

            <div className="lux-person-hero-actions">
              <button
                type="button"
                className="lux-person-fav-circle"
                aria-label={detail.isFavorite ? "取消收藏演员" : "收藏演员"}
                aria-pressed={Boolean(detail.isFavorite)}
                title={detail.isFavorite ? "取消收藏演员" : "收藏演员"}
                onClick={() => void toggleFavorite()}
                disabled={favoriteSaving}
              >
                <Heart size={18} fill={detail.isFavorite ? "currentColor" : "none"} />
              </button>
              {!editing && hasSecondaryDossier ? (
                <LuxButton
                  tone="secondary"
                  size="compact"
                  type="button"
                  data-open-dossier=""
                  onClick={() => dossierDialogRef.current?.showModal()}
                >
                  完整档案
                </LuxButton>
              ) : null}
              {canEdit && !editing ? (
                <LuxButton
                  tone="secondary"
                  size="compact"
                  className="lux-person-edit-button"
                  type="button"
                  aria-label="编辑人物资料"
                  onClick={startEditing}
                >
                  编辑资料
                </LuxButton>
              ) : null}
              {canEdit && editing ? (
                <div className="lux-person-edit-actions">
                  <LuxButton tone="primary" size="compact" type="submit" form="person-editor" aria-label="保存人物资料" disabled={saving}>
                    {saving ? "保存中…" : "保存"}
                  </LuxButton>
                  <LuxButton tone="secondary" size="compact" type="button" onClick={cancelEditing} disabled={saving}>
                    取消
                  </LuxButton>
                </div>
              ) : null}
            </div>
          </div>

          {favoriteError ? <p className="lux-error-copy" role="alert">{favoriteError}</p> : null}

          {!editing ? (
            <>
              {summaryItems.length > 0 ? (
                <p className="lux-person-summary">
                  {summaryItems.map((entry, index) => (
                    <span key={`${entry}-${index}`}>{entry}</span>
                  ))}
                </p>
              ) : null}
              {totalWorksCount > 0 || worksSummary.yearSpan || averageRating ? (
                <div className="lux-person-stat-pills" aria-label="作品概览">
                  {totalWorksCount > 0 ? <span className="lux-person-stat-pill"><strong>{totalWorksCount} 部</strong><small>入库作品</small></span> : null}
                  {worksSummary.yearSpan ? <span className="lux-person-stat-pill"><strong>{worksSummary.yearSpan}</strong><small>活跃跨度</small></span> : null}
                  {averageRating ? (
                    <span className="lux-person-stat-pill is-rating">
                      <Star size={12} fill="currentColor" aria-hidden="true" />
                      <strong>{averageRating}</strong>
                      <small>均分</small>
                    </span>
                  ) : null}
                </div>
              ) : null}
              <section className="lux-person-overview" aria-label="演员简介">
                <RichText text={biographyText} clamped={clampableBio && !bioExpanded} />
                {clampableBio ? (
                  <div className="lux-person-bio-actions">
                    <button
                      type="button"
                      className="lux-person-bio-toggle"
                      aria-expanded={bioExpanded}
                      onClick={() => setBioExpanded((current) => !current)}
                    >
                      {bioExpanded ? "收起简介" : "展开全部简介"}
                    </button>
                  </div>
                ) : null}
              </section>
            </>
          ) : null}
        </div>
      </header>

      {editing && draft ? (
        <section className="lux-person-editor-panel" aria-label="编辑人物资料">
          <PersonEditor draft={draft} setDraft={setDraft} onSubmit={save} error={saveError} />
        </section>
      ) : null}

      <section className="lux-person-works" aria-labelledby="person-works-heading">
        <div className="lux-person-works-toolbar">
          <div className="lux-section-heading lux-person-works-heading">
            <h2 id="person-works-heading">参演作品</h2>
            <span className="lux-collection-count-pill">{totalWorksCount} 项</span>
          </div>
          {workItems.length > 0 ? (
            <div className="lux-person-works-controls">
              {typeCounts.length > 1 ? (
                <div className="lux-person-filter-chips" role="group" aria-label="按类型筛选作品">
                  <button
                    type="button"
                    className="lux-person-filter-chip"
                    data-works-filter="all"
                    aria-pressed={activeFilter === "all"}
                    onClick={() => setWorksFilter("all")}
                  >
                    全部 ({workItems.length})
                  </button>
                  {typeCounts.map(([type, count]) => (
                    <button
                      key={type}
                      type="button"
                      className="lux-person-filter-chip"
                      data-works-filter={type}
                      aria-pressed={activeFilter === type}
                      onClick={() => setWorksFilter(type)}
                    >
                      {mediaTypeLabel(type)} ({count})
                    </button>
                  ))}
                </div>
              ) : null}

              {worksView === "grid" && filteredWorks.length > 1 ? (
                <div className="lux-person-filter-chips" role="group" aria-label="排序方式">
                  <button
                    type="button"
                    className="lux-person-filter-chip"
                    data-works-sort="year"
                    aria-pressed={worksSort === "year"}
                    onClick={() => setWorksSort("year")}
                  >
                    最新上映
                  </button>
                  <button
                    type="button"
                    className="lux-person-filter-chip"
                    data-works-sort="rating"
                    aria-pressed={worksSort === "rating"}
                    onClick={() => setWorksSort("rating")}
                  >
                    评分最高
                  </button>
                </div>
              ) : null}

              <div className="lux-person-view-toggle" role="group" aria-label="切换展示方式">
                <button
                  type="button"
                  className="lux-person-filter-chip lux-person-view-chip"
                  data-works-view="grid"
                  aria-pressed={worksView === "grid"}
                  onClick={() => setWorksView("grid")}
                >
                  <LayoutGrid size={13} aria-hidden="true" /> 海报墙
                </button>
                <button
                  type="button"
                  className="lux-person-filter-chip lux-person-view-chip"
                  data-works-view="timeline"
                  aria-pressed={worksView === "timeline"}
                  onClick={() => setWorksView("timeline")}
                >
                  <ListTree size={13} aria-hidden="true" /> 时间轴
                </button>
              </div>
            </div>
          ) : null}
        </div>

        {works.isPending ? <PersonWorksSkeleton /> : null}
        {works.error && !works.isFetchNextPageError ? <p className="lux-error-copy" role="alert">参演作品加载失败：{works.error.message}</p> : null}
        {!works.isPending && !works.error && !workItems.length ? <p className="lux-muted-copy">暂无已入库的参演电影或剧集。</p> : null}

        {worksView === "grid" && sortedGridWorks.length > 0 ? (
          <div className="lux-poster-grid lux-person-works-grid">
            {sortedGridWorks.map((item) => <MediaCard item={item} key={item.id} />)}
          </div>
        ) : null}

        {worksView === "timeline" && yearGroups.length > 0 ? (
          <div className="lux-person-timeline">
            {yearGroups.map((group) => (
              <section key={group.key} className="lux-person-timeline-group" aria-label={`${group.label}作品`}>
                <span className="lux-person-timeline-node" aria-hidden="true" />
                <div className="lux-person-timeline-header">
                  <h3 className="lux-person-timeline-year-title">{group.label}</h3>
                  <span className="lux-person-timeline-count">{group.items.length} 部</span>
                  <span className="lux-person-timeline-rule" aria-hidden="true" />
                </div>
                <div className="lux-poster-grid lux-person-works-grid">
                  {group.items.map((item) => <MediaCard item={item} key={item.id} />)}
                </div>
              </section>
            ))}
          </div>
        ) : null}

        {works.hasNextPage || works.isFetchNextPageError ? (
          <div className="lux-person-works-actions">
            {works.isFetchNextPageError ? (
              <p className="lux-error-copy" role="alert">加载更多参演作品失败：{works.error?.message || "请重试"}</p>
            ) : null}
            {works.hasNextPage ? (
              <LuxButton tone="secondary" type="button" onClick={() => void works.fetchNextPage()} disabled={works.isFetchingNextPage}>
                {works.isFetchingNextPage ? "加载中…" : works.isFetchNextPageError ? "重试加载" : "加载更多"}
              </LuxButton>
            ) : null}
          </div>
        ) : null}
      </section>

      <PersonDossierDialog
        dialogRef={dossierDialogRef}
        detail={detail}
        locations={locations}
        providerIds={providerIds}
        genres={genres}
        tags={tags}
        taglines={taglines}
        biographyText={biographyText}
      />
    </article>
  );
}
