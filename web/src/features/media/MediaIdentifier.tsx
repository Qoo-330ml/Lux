import { Check, Image as ImageIcon, LoaderCircle, Search, X } from "lucide-react";
import { FormEvent, useCallback, useEffect, useRef, useState } from "react";
import "./MediaIdentifier.css";
import { api } from "../../lib/api/client";
import type { AdminMetadataCandidate, MediaItem } from "../../lib/api/types";
import { mediaTitle } from "../../lib/media/display";
import { LuxButton, LuxTextField } from "../../components/ui";

type MediaIdentifierProps = {
  item: MediaItem;
  onClose: () => void;
  onSaved?: () => void;
};

export function MediaIdentifier({ item, onClose, onSaved }: MediaIdentifierProps) {
  const closeRef = useRef<HTMLButtonElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const requestIdRef = useRef(0);
  const [query, setQuery] = useState(item.title || item.name || "");
  const [year, setYear] = useState(item.productionYear ? String(item.productionYear) : "");
  const [candidates, setCandidates] = useState<AdminMetadataCandidate[]>([]);
  const [loading, setLoading] = useState(true);
  const [searching, setSearching] = useState(false);
  const [selecting, setSelecting] = useState<string>();
  const [error, setError] = useState<string>();
  const isBusy = Boolean(selecting);
  const busyRef = useRef(isBusy);
  busyRef.current = isBusy;

  const handleClose = useCallback(() => {
    if (!busyRef.current) onCloseRef.current();
  }, []);

  useEffect(() => {
    const trigger = document.activeElement instanceof HTMLElement ? document.activeElement : undefined;
    closeRef.current?.focus();
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !busyRef.current) onCloseRef.current();
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      document.removeEventListener("keydown", closeOnEscape);
      document.body.style.overflow = previousOverflow;
      if (trigger?.isConnected) trigger.focus({ preventScroll: true });
    };
  }, []);

  useEffect(() => {
    const requestId = ++requestIdRef.current;
    setQuery(item.title || item.name || "");
    setYear(item.productionYear ? String(item.productionYear) : "");
    setCandidates([]);
    setLoading(true);
    setSearching(false);
    setError(undefined);
    void api.adminItemCandidates(item.id)
      .then((response) => {
        if (requestId !== requestIdRef.current) return;
        setCandidates(response.items ?? []);
      })
      .catch((cause) => {
        if (requestId !== requestIdRef.current) return;
        setError(cause instanceof Error ? cause.message : "候选读取失败，请重试。");
      })
      .finally(() => {
        if (requestId === requestIdRef.current) setLoading(false);
      });
    return () => {
      requestIdRef.current += 1;
    };
  }, [item.id]);

  async function search(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (busyRef.current) return;
    const trimmedQuery = query.trim();
    if (!trimmedQuery) {
      setError("请输入影视名称。");
      return;
    }
    let parsedYear: number | undefined;
    const trimmedYear = year.trim();
    if (trimmedYear) {
      const candidateYear = Number(trimmedYear);
      if (!Number.isInteger(candidateYear) || candidateYear < 1800 || candidateYear > 2200) {
        setError("年份必须是 1800 到 2200 之间的整数。");
        return;
      }
      parsedYear = candidateYear;
    }
    const requestId = ++requestIdRef.current;
    setLoading(false);
    setSearching(true);
    setError(undefined);
    try {
      const response = await api.searchAdminItemCandidates(
        item.id,
        trimmedQuery,
        parsedYear,
      );
      if (requestId !== requestIdRef.current) return;
      setCandidates(response.items ?? []);
    } catch (cause) {
      if (requestId !== requestIdRef.current) return;
      setError(cause instanceof Error ? cause.message : "候选搜索失败，请重试。");
    } finally {
      if (requestId === requestIdRef.current) setSearching(false);
    }
  }

  async function select(candidate: AdminMetadataCandidate, mode: "fillMissing" | "refreshUnlocked") {
    if (selecting) return;
    requestIdRef.current += 1;
    setSearching(false);
    setSelecting(`${candidate.id}:${mode}`);
    setError(undefined);
    try {
      await api.selectAdminMetadata(item.id, candidate.id, mode);
      onSaved?.();
      onCloseRef.current();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "元数据匹配结果应用失败，请重试。");
    } finally {
      setSelecting(undefined);
    }
  }

  const candidatesByProvider = new Map<string, AdminMetadataCandidate[]>();
  for (const candidate of candidates) {
    const provider = candidate.provider || "元数据刮削器";
    const providerCandidates = candidatesByProvider.get(provider) ?? [];
    providerCandidates.push(candidate);
    candidatesByProvider.set(provider, providerCandidates);
  }

  return (
    <div className="lux-media-editor-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) handleClose(); }}>
      <section className="lux-media-editor lux-identifier-editor" role="dialog" aria-modal="true" aria-labelledby="lux-identifier-title">
        <header className="lux-media-editor-header">
          <div>
            <h2 id="lux-identifier-title">匹配元数据</h2>
            <p>{mediaTitle(item)} · 从刮削器候选中选择正确条目</p>
          </div>
          <button ref={closeRef} className="lux-media-editor-close" type="button" aria-label="关闭元数据匹配" disabled={isBusy} onClick={handleClose}><X size={18} /></button>
        </header>
        <form className="lux-identifier-search" onSubmit={search}>
          <label htmlFor="identify-query">名称<LuxTextField id="identify-query" value={query} disabled={isBusy} onChange={(event) => setQuery(event.target.value)} /></label>
          <label htmlFor="identify-year">年份<LuxTextField id="identify-year" type="number" min="1800" max="2200" step="1" value={year} disabled={isBusy} onChange={(event) => setYear(event.target.value)} /></label>
          <LuxButton tone="primary" data-action="identify-search" type="submit" disabled={searching || isBusy}><Search size={16} /> {searching ? "搜索中…" : "搜索候选"}</LuxButton>
        </form>
        {error ? <p className="lux-editor-error" role="alert">{error}</p> : null}
        <div className="lux-identifier-results" aria-busy={loading || searching}>
          <div className="lux-identifier-results-heading"><span className="lux-editor-section-label">候选结果</span><span>{candidates.length} 个</span></div>
          {loading || searching ? <div className="lux-image-result-state"><LoaderCircle className="lux-spin" size={21} /> 正在读取候选…</div> : null}
          {!loading && !searching && !candidates.length ? <div className="lux-image-result-state">没有候选结果，请调整名称或年份后重新搜索。</div> : null}
          <div className="lux-identifier-list">
            {Array.from(candidatesByProvider, ([provider, providerCandidates]) => (
              <section className="lux-identifier-source-group" key={provider}>
                <div className="lux-identifier-source-heading"><span>来源：{provider}</span><small>{providerCandidates.length} 个</small></div>
                <div className="lux-identifier-source-candidates">
                  {providerCandidates.map((candidate) => <CandidateCard key={candidate.id} candidate={candidate} selecting={selecting} onSelect={select} />)}
                </div>
              </section>
            ))}
          </div>
        </div>
      </section>
    </div>
  );
}

function CandidateCard({
  candidate,
  selecting,
  onSelect,
}: {
  candidate: AdminMetadataCandidate;
  selecting?: string;
  onSelect: (candidate: AdminMetadataCandidate, mode: "fillMissing" | "refreshUnlocked") => void;
}) {
  const [failedPosterUrl, setFailedPosterUrl] = useState<string>();
  const title = valueAsString(candidate.candidate.title) || valueAsString(candidate.candidate.originalTitle) || candidate.providerId;
  const originalTitle = valueAsString(candidate.candidate.originalTitle);
  const overview = valueAsString(candidate.candidate.overview);
  const productionYear = valueAsString(candidate.candidate.productionYear) || valueAsString(candidate.candidate.releaseDate).slice(0, 4);
  const posterUrl = safeCandidatePosterUrl(candidate.candidate.posterUrl ?? candidate.candidate.poster_url ?? candidate.candidate.poster);
  return (
    <article className="lux-identifier-card">
      <div className="lux-identifier-poster" role="img" aria-label={`${title} 海报`}>
        {posterUrl && failedPosterUrl !== posterUrl ? <img src={posterUrl} alt="" loading="lazy" referrerPolicy="no-referrer" onError={() => setFailedPosterUrl(posterUrl)} /> : <ImageIcon size={24} aria-hidden="true" />}
      </div>
      <div className="lux-identifier-content">
        <div className="lux-identifier-card-heading">
          <div><strong title={title}>{title}</strong><small title={`${originalTitle ? `${originalTitle} · ` : ""}${productionYear || "年份未知"} · ${candidate.provider} ID ${candidate.providerId}`}>{originalTitle ? `${originalTitle} · ` : ""}{productionYear || "年份未知"} · {candidate.provider} ID {candidate.providerId}</small></div>
          <span className="lux-status-pill">{Math.round(candidate.score)} 分</span>
        </div>
        <div className="lux-identifier-card-details">
          {overview ? <p>{overview}</p> : null}
          {candidate.fieldDiffs.length ? <div className="lux-identifier-diffs">{candidate.fieldDiffs.map((diff) => <div key={diff.field}><span>{diff.field}</span><small>{displayValue(diff.current)} → {displayValue(diff.candidate)}</small></div>)}</div> : <small className="lux-identifier-no-diff">没有字段差异</small>}
        </div>
        <div className="lux-identifier-actions">
          <LuxButton tone="primary" size="compact" data-action="identify-fill" type="button" disabled={Boolean(selecting)} onClick={() => onSelect(candidate, "fillMissing")}><Check size={15} /> {selecting === `${candidate.id}:fillMissing` ? "应用中…" : "仅补缺"}</LuxButton>
          <LuxButton tone="secondary" size="compact" data-action="identify-refresh" type="button" title="会替换当前媒体所有未锁定的元数据及图片" disabled={Boolean(selecting)} onClick={() => onSelect(candidate, "refreshUnlocked")}><Search size={15} /> {selecting === `${candidate.id}:refreshUnlocked` ? "应用中…" : "全量替换"}</LuxButton>
        </div>
      </div>
    </article>
  );
}

function safeCandidatePosterUrl(value: unknown) {
  const posterUrl = valueAsString(value).trim();
  if (!posterUrl) return "";
  try {
    const parsed = new URL(posterUrl);
    return parsed.protocol === "http:" || parsed.protocol === "https:" ? posterUrl : "";
  } catch {
    return "";
  }
}

function valueAsString(value: unknown) {
  return typeof value === "string" || typeof value === "number" ? String(value) : "";
}

function displayValue(value: unknown) {
  return valueAsString(value) || "空";
}
