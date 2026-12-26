import { Download, LoaderCircle, Save, Search, Subtitles, X } from "lucide-react";
import { FormEvent, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api } from "../../lib/api/client";
import type {
  ItemSubtitlePluginSummary,
  ItemSubtitleSearchCandidate,
  MediaItem,
  MediaSource,
  MediaStream,
} from "../../lib/api/types";
import { mediaTitle } from "../../lib/media/display";
import "./MediaSubtitleEditor.css";
import { LuxButton, LuxCheckbox, LuxSelectField, LuxTextField } from "../../components/ui";

type MediaSubtitleEditorProps = {
  item: MediaItem;
  sourceId?: string;
  sourcesLoading?: boolean;
  sourcesError?: string;
  onRetrySources?: () => void;
  onClose: () => void;
  onSaved?: () => void;
};

type SubtitleDraft = {
  title: string;
  language: string;
  isDefault: boolean;
  isForced: boolean;
};

type EditorTab = "manage" | "search";

export function MediaSubtitleEditor({
  item,
  sourceId,
  sourcesLoading = false,
  sourcesError,
  onRetrySources,
  onClose,
  onSaved,
}: MediaSubtitleEditorProps) {
  const closeRef = useRef<HTMLButtonElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const sourceLoadIdRef = useRef(0);
  const [fetchedSources, setFetchedSources] = useState<MediaSource[] | undefined>();
  const [selfLoadingSources, setSelfLoadingSources] = useState(false);
  const [selfSourcesError, setSelfSourcesError] = useState<string>();

  const loadItemSources = useCallback(() => {
    const requestId = ++sourceLoadIdRef.current;
    setSelfLoadingSources(true);
    setSelfSourcesError(undefined);
    void api.item(item.id)
      .then((loaded) => {
        if (requestId !== sourceLoadIdRef.current) return;
        setFetchedSources(loaded.mediaSources ?? []);
      })
      .catch((cause) => {
        if (requestId !== sourceLoadIdRef.current) return;
        setSelfSourcesError(cause instanceof Error ? cause.message : "读取媒体版本与外挂字幕信息失败，请重试。");
      })
      .finally(() => {
        if (requestId === sourceLoadIdRef.current) setSelfLoadingSources(false);
      });
  }, [item.id]);

  useEffect(() => {
    setFetchedSources(undefined);
    setSelfSourcesError(undefined);
  }, [item.id]);

  useEffect(() => {
    if (item.mediaSources !== undefined || sourcesLoading || sourcesError) {
      return;
    }
    loadItemSources();
    return () => {
      sourceLoadIdRef.current += 1;
    };
  }, [item.mediaSources, loadItemSources, sourcesError, sourcesLoading]);

  const resolvedSources = item.mediaSources ?? fetchedSources;
  const isLoadingSources = sourcesLoading || selfLoadingSources;
  const effectiveSourcesError = sourcesError ?? selfSourcesError;
  const retrySources = onRetrySources ?? loadItemSources;
  const source = useMemo(() => findSource(resolvedSources, sourceId), [resolvedSources, sourceId]);
  const subtitles = useMemo(() => source?.streams?.filter(isExternalSubtitle) ?? [], [source]);
  const [tab, setTab] = useState<EditorTab>("manage");
  const [selectedIndex, setSelectedIndex] = useState<number>();
  const [draft, setDraft] = useState<SubtitleDraft>();
  const dirtyRef = useRef(false);
  const syncedIndexRef = useRef<number | undefined>(undefined);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string>();

  const [pluginsLoaded, setPluginsLoaded] = useState(false);
  const [pluginsLoading, setPluginsLoading] = useState(false);
  const [pluginsError, setPluginsError] = useState<string>();
  const [subtitlePlugins, setSubtitlePlugins] = useState<ItemSubtitlePluginSummary[]>([]);
  const [selectedPluginId, setSelectedPluginId] = useState("");
  const [searchQuery, setSearchQuery] = useState(() => mediaTitle(item));
  const [searchLanguages, setSearchLanguages] = useState("zh-CN, en");
  const [searching, setSearching] = useState(false);
  const [hasSearched, setHasSearched] = useState(false);
  const [candidates, setCandidates] = useState<ItemSubtitleSearchCandidate[]>([]);
  const [candidatesPluginId, setCandidatesPluginId] = useState("");
  const [searchError, setSearchError] = useState<string>();
  const [overwriteExisting, setOverwriteExisting] = useState(false);
  const [downloadingId, setDownloadingId] = useState<string | null>(null);
  const [downloadNotice, setDownloadNotice] = useState<string>();
  const pluginsRequestIdRef = useRef(0);
  const searchRequestIdRef = useRef(0);
  const isBusy = saving || downloadingId !== null;
  const busyRef = useRef(isBusy);
  busyRef.current = isBusy;

  const handleClose = useCallback(() => {
    if (!busyRef.current) onCloseRef.current();
  }, []);

  useEffect(() => {
    pluginsRequestIdRef.current += 1;
    searchRequestIdRef.current += 1;
    setPluginsLoaded(false);
    setPluginsLoading(false);
    setPluginsError(undefined);
    setSubtitlePlugins([]);
    setSelectedPluginId("");
    setSearchQuery(mediaTitle(item));
    setSearching(false);
    setHasSearched(false);
    setCandidates([]);
    setCandidatesPluginId("");
    setSearchError(undefined);
    setDownloadNotice(undefined);
    return () => {
      pluginsRequestIdRef.current += 1;
      searchRequestIdRef.current += 1;
    };
  }, [item.id]);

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
    const nextIndex = subtitles.some((stream) => stream.index === selectedIndex)
      ? selectedIndex
      : subtitles[0]?.index;
    const indexChanged = syncedIndexRef.current !== nextIndex;
    if (nextIndex !== selectedIndex) {
      setSelectedIndex(nextIndex);
    }
    if (!indexChanged && dirtyRef.current) {
      return;
    }
    syncedIndexRef.current = nextIndex;
    dirtyRef.current = false;
    const stream = subtitles.find((candidate) => candidate.index === nextIndex);
    setDraft(stream ? draftFromStream(stream) : undefined);
  }, [selectedIndex, subtitles]);

  const loadSubtitlePlugins = useCallback(async () => {
    const requestId = ++pluginsRequestIdRef.current;
    setPluginsLoading(true);
    setPluginsError(undefined);
    try {
      const response = await api.itemSubtitlePlugins(item.id);
      if (requestId !== pluginsRequestIdRef.current) return;
      const list = response.plugins ?? [];
      setSubtitlePlugins(list);
      setSelectedPluginId((current) =>
        list.some((plugin) => plugin.id === current) ? current : (list[0]?.id ?? ""),
      );
      setPluginsLoaded(true);
    } catch (cause) {
      if (requestId !== pluginsRequestIdRef.current) return;
      setPluginsError(cause instanceof Error ? cause.message : "加载字幕插件列表失败，请重试。");
    } finally {
      if (requestId === pluginsRequestIdRef.current) setPluginsLoading(false);
    }
  }, [item.id]);

  useEffect(() => {
    if (tab === "search" && !pluginsLoaded && !pluginsLoading) {
      void loadSubtitlePlugins();
    }
  }, [loadSubtitlePlugins, pluginsLoaded, pluginsLoading, tab]);

  const activeStream = subtitles.find((stream) => stream.index === selectedIndex);

  function updateDraft(field: keyof SubtitleDraft, value: string | boolean) {
    dirtyRef.current = true;
    setDraft((current) => current ? { ...current, [field]: value } : current);
  }

  async function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!source || !activeStream || !draft || saving || downloadingId) return;
    setSaving(true);
    setError(undefined);
    try {
      await api.updateItemSubtitle(item.id, activeStream.index, {
        sourceId: source.id,
        title: draft.title.trim() || undefined,
        language: draft.language.trim() || undefined,
        isDefault: draft.isDefault,
        isForced: draft.isForced,
      });
      dirtyRef.current = false;
      onSaved?.();
      onCloseRef.current();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "字幕属性保存失败，请重试。");
    } finally {
      setSaving(false);
    }
  }

  async function runSubtitleSearch(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!selectedPluginId || downloadingId) return;
    const requestId = ++searchRequestIdRef.current;
    const requestedPluginId = selectedPluginId;
    setSearching(true);
    setSearchError(undefined);
    setDownloadNotice(undefined);
    try {
      const languages = searchLanguages
        .split(/[,，]/)
        .map((lang) => lang.trim())
        .filter(Boolean)
        .slice(0, 8);
      const response = await api.searchItemSubtitles(item.id, {
        pluginId: requestedPluginId,
        query: searchQuery.trim() || undefined,
        languages,
      });
      if (requestId !== searchRequestIdRef.current) return;
      setCandidates(response.candidates ?? []);
      setCandidatesPluginId(response.pluginId || requestedPluginId);
      setHasSearched(true);
    } catch (cause) {
      if (requestId !== searchRequestIdRef.current) return;
      setSearchError(cause instanceof Error ? cause.message : "搜索在线字幕失败，请重试。");
    } finally {
      if (requestId === searchRequestIdRef.current) setSearching(false);
    }
  }

  async function downloadCandidate(candidate: ItemSubtitleSearchCandidate) {
    const targetPluginId = candidatesPluginId || selectedPluginId;
    if (!targetPluginId || downloadingId || saving) return;
    setDownloadingId(candidate.id);
    setSearchError(undefined);
    setDownloadNotice(undefined);
    try {
      const result = await api.downloadItemSubtitle(item.id, {
        pluginId: targetPluginId,
        candidateId: candidate.id,
        sourceId: source?.id,
        language: candidate.language,
        format: candidate.format,
        title: candidate.title,
        isForced: candidate.forced,
        overwrite: overwriteExisting,
      });
      setDownloadNotice(
        `已保存外挂字幕（${result.language} · ${result.format.toUpperCase()}），已写入媒体目录并完成索引。`,
      );
      onSaved?.();
    } catch (cause) {
      setSearchError(cause instanceof Error ? cause.message : "字幕下载保存失败，请重试。");
    } finally {
      setDownloadingId(null);
    }
  }

  return (
    <div className="lux-media-editor-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) handleClose(); }}>
      <section className="lux-media-editor lux-subtitle-editor" role="dialog" aria-modal="true" aria-labelledby="lux-subtitle-editor-title">
        <header className="lux-media-editor-header">
          <div>
            <h2 id="lux-subtitle-editor-title">编辑字幕</h2>
            <p>{mediaTitle(item)} · 管理外挂字幕属性或通过字幕插件在线下载</p>
          </div>
          <div className="lux-subtitle-editor-header-actions">
            {saving || searching || downloadingId ? (
              <span className="lux-subtitle-editor-busy" role="status" aria-label="正在处理字幕请求">
                <LoaderCircle className="lux-spin" size={16} aria-hidden="true" />
              </span>
            ) : null}
            <button ref={closeRef} className="lux-media-editor-close" type="button" aria-label="关闭字幕编辑" disabled={isBusy} onClick={handleClose}><X size={18} /></button>
          </div>
        </header>
        <div className="lux-subtitle-editor-tabs" role="tablist" aria-label="字幕管理视图">
          <button
            className={tab === "manage" ? "lux-subtitle-tab is-active" : "lux-subtitle-tab"}
            type="button"
            role="tab"
            aria-selected={tab === "manage"}
            disabled={isBusy}
            onClick={() => setTab("manage")}
          >
            <Subtitles size={15} /> 已索引字幕 ({subtitles.length})
          </button>
          <button
            className={tab === "search" ? "lux-subtitle-tab is-active" : "lux-subtitle-tab"}
            type="button"
            role="tab"
            aria-selected={tab === "search"}
            disabled={isBusy}
            onClick={() => setTab("search")}
          >
            <Search size={15} /> 在线搜索字幕
          </button>
        </div>
        <div className="lux-subtitle-editor-body">
          {source ? <p className="lux-muted-copy">当前版本：{sourceLabel(source)}</p> : null}
          {tab === "manage" ? (
            <>
              {isLoadingSources ? (
                <div className="lux-image-result-state" role="status">正在读取当前版本的字幕列表…</div>
              ) : effectiveSourcesError ? (
                <div className="lux-subtitle-search-error-box" role="alert">
                  <p className="lux-editor-error">{effectiveSourcesError}</p>
                  <LuxButton tone="secondary" size="touch" type="button" onClick={retrySources}>重试</LuxButton>
                </div>
              ) : subtitles.length ? (
                <div className="lux-subtitle-list" role="list" aria-label="外挂字幕列表">
                  {subtitles.map((stream) => (
                    <button
                      className={stream.index === selectedIndex ? "lux-subtitle-option is-active" : "lux-subtitle-option"}
                      data-subtitle-index={stream.index}
                      key={stream.index}
                      type="button"
                      onClick={() => {
                        dirtyRef.current = false;
                        setSelectedIndex(stream.index);
                      }}
                    >
                      <Subtitles size={16} />
                      <span>{subtitleLabel(stream)}</span>
                      {stream.isDefault ? <small>默认</small> : null}
                      {stream.isForced ? <small>强制</small> : null}
                    </button>
                  ))}
                </div>
              ) : <div className="lux-image-result-state">当前版本没有可编辑的外挂字幕。</div>}
              {activeStream && draft ? (
                <form id="subtitle-editor-form" className="lux-subtitle-form" onSubmit={save}>
                  <label htmlFor="subtitle-title">字幕标题<LuxTextField id="subtitle-title" value={draft.title} onChange={(event) => updateDraft("title", event.target.value)} /></label>
                  <label htmlFor="subtitle-language">语言代码<LuxTextField id="subtitle-language" value={draft.language} onChange={(event) => updateDraft("language", event.target.value)} placeholder="例如 zho、eng" /></label>
                  <div className="lux-subtitle-checks">
                    <LuxCheckbox id="subtitle-default" checked={draft.isDefault} onChange={(event) => updateDraft("isDefault", event.target.checked)} label="默认字幕" />
                    <LuxCheckbox id="subtitle-forced" checked={draft.isForced} onChange={(event) => updateDraft("isForced", event.target.checked)} label="强制字幕" />
                  </div>
                  <p className="lux-muted-copy">字幕文件内容保持不变，只更新播放时使用的属性。</p>
                  {error ? <p className="lux-editor-error" role="alert">{error}</p> : null}
                  <footer className="lux-media-editor-footer">
                    <span>{saving ? "正在保存…" : "外挂字幕来自媒体文件同目录"}</span>
                    <div>
                      <LuxButton tone="secondary" size="touch" type="button" disabled={isBusy} onClick={handleClose}>取消</LuxButton>
                      <LuxButton tone="primary" size="touch" type="submit" disabled={saving}><Save size={16} /> {saving ? "保存中…" : "保存"}</LuxButton>
                    </div>
                  </footer>
                </form>
              ) : null}
            </>
          ) : (
            <div className="lux-subtitle-search-panel">
              {pluginsLoading ? (
                <div className="lux-image-result-state" role="status">正在加载已启用的字幕插件…</div>
              ) : pluginsError ? (
                <div className="lux-subtitle-search-error-box" role="alert">
                  <p className="lux-editor-error">{pluginsError}</p>
                  <LuxButton tone="secondary" size="touch" type="button" onClick={() => void loadSubtitlePlugins()}>重试</LuxButton>
                </div>
              ) : subtitlePlugins.length === 0 ? (
                <div className="lux-image-result-state" role="status">
                  当前没有已启用的字幕插件，请先在「插件管理」中安装并启用支持 subtitle 能力的插件。
                </div>
              ) : (
                <>
                  <form id="subtitle-search-form" className="lux-subtitle-form" onSubmit={runSubtitleSearch}>
                    {subtitlePlugins.length > 1 ? (
                      <label htmlFor="subtitle-plugin-select">
                        字幕插件
                        <LuxSelectField
                          id="subtitle-plugin-select"
                          value={selectedPluginId}
                          disabled={isBusy}
                          onChange={(event) => {
                            searchRequestIdRef.current += 1;
                            setSearching(false);
                            setSelectedPluginId(event.target.value);
                            setCandidates([]);
                            setCandidatesPluginId("");
                            setHasSearched(false);
                            setSearchError(undefined);
                            setDownloadNotice(undefined);
                          }}
                        >
                          {subtitlePlugins.map((plugin) => (
                            <option key={plugin.id} value={plugin.id}>{plugin.name} ({plugin.version})</option>
                          ))}
                        </LuxSelectField>
                      </label>
                    ) : (
                      <p className="lux-muted-copy">
                        使用字幕插件：{subtitlePlugins[0].name} ({subtitlePlugins[0].version})
                      </p>
                    )}
                    <div className="lux-subtitle-search-row">
                      <label htmlFor="subtitle-search-query">
                        搜索关键词
                        <LuxTextField
                          id="subtitle-search-query"
                          value={searchQuery}
                          onChange={(event) => setSearchQuery(event.target.value)}
                          placeholder="输入片名或剧集名称"
                        />
                      </label>
                      <label htmlFor="subtitle-search-languages">
                        语言（逗号分隔）
                        <LuxTextField
                          id="subtitle-search-languages"
                          value={searchLanguages}
                          onChange={(event) => setSearchLanguages(event.target.value)}
                          placeholder="zh-CN, en"
                        />
                      </label>
                    </div>
                    <div className="lux-subtitle-search-actions">
                      <LuxCheckbox
                        id="subtitle-download-overwrite"
                        checked={overwriteExisting}
                        onChange={(event) => setOverwriteExisting(event.target.checked)}
                        label="覆盖同语言已有外挂字幕"
                      />
                      <LuxButton tone="primary" size="touch" type="submit" disabled={searching || !selectedPluginId}>
                        <Search size={15} /> {searching ? "搜索中…" : "搜索字幕"}
                      </LuxButton>
                    </div>
                  </form>
                  {downloadNotice ? <p className="lux-subtitle-download-notice" role="status">{downloadNotice}</p> : null}
                  {searchError ? <p className="lux-editor-error" role="alert">{searchError}</p> : null}
                  {candidates.length > 0 ? (
                    <div className="lux-subtitle-candidate-list" role="list" aria-label="在线字幕候选列表">
                      {candidates.map((candidate) => (
                        <div className="lux-subtitle-candidate" role="listitem" key={candidate.id}>
                          <div className="lux-subtitle-candidate-meta">
                            <strong>{candidate.title}</strong>
                            <div className="lux-subtitle-candidate-tags">
                              <span>{candidate.language}</span>
                              <span>{candidate.format.toUpperCase()}</span>
                              {candidate.provider ? <span>{candidate.provider}</span> : null}
                              {candidate.forced ? <span>强制</span> : null}
                              {candidate.hearingImpaired ? <span>HI</span> : null}
                              {typeof candidate.score === "number" ? <span>匹配度 {Math.round(candidate.score * 100)}%</span> : null}
                            </div>
                          </div>
                          <LuxButton
                            tone="secondary"
                            size="touch"
                            type="button"
                            disabled={downloadingId !== null}
                            onClick={() => void downloadCandidate(candidate)}
                          >
                            <Download size={14} /> {downloadingId === candidate.id ? "下载中…" : "下载并保存"}
                          </LuxButton>
                        </div>
                      ))}
                    </div>
                  ) : hasSearched && !searching ? (
                    <div className="lux-image-result-state" role="status">未找到匹配的在线字幕，可调整关键词或语言后重试。</div>
                  ) : null}
                </>
              )}
            </div>
          )}
        </div>
      </section>
    </div>
  );
}

function findSource(sources: MediaSource[] | undefined, sourceId?: string) {
  return sources?.find((source) => source.id === sourceId)
    ?? sources?.find((source) => source.isDefault)
    ?? sources?.[0];
}

function isExternalSubtitle(stream: MediaStream) {
  return stream.type?.toUpperCase() === "SUBTITLE" && stream.isExternal === true;
}

function draftFromStream(stream: MediaStream): SubtitleDraft {
  return {
    title: stream.title || "",
    language: stream.language || "",
    isDefault: stream.isDefault === true,
    isForced: stream.isForced === true,
  };
}

function subtitleLabel(stream: MediaStream) {
  return stream.title || stream.language || `字幕轨道 ${stream.index + 1}`;
}

function sourceLabel(source: MediaSource) {
  return source.qualityLabel || source.editionName || source.container?.toUpperCase() || "默认版本";
}
