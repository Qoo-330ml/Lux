import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Database,
  Folder,
  MinusCircle,
  Plus,
  RefreshCw,
  X,
} from "lucide-react";
import { FormEvent, useCallback, useEffect, useRef, useState } from "react";
import { LuxSelect, LuxSwitch, LuxTextField } from "../../components/ui";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { AdminLibraryScraper, LibraryKind, MediaStrategySettings, MetadataRefreshMode } from "../../lib/api/types";
import { orderLibraries } from "../account/account-settings";
import { DirectoryPicker } from "./DirectoryPicker";
import { AdminLibraryDeletionPanel } from "./AdminLibraryDeletionPanel";
import { GlobalStrategyPanel } from "./libraries/GlobalStrategyPanel";
import { LibraryAdminCard } from "./libraries/LibraryAdminCard";
import {
  ChapterSourceSelect,
  libraryKindOptions,
  ScraperListEditor,
  supportsChapterSource,
} from "./libraries/ScraperListEditor";

export function AdminLibrariesPage() {
  const queryClient = useQueryClient();
  const libraries = useQuery({ queryKey: queryKeys.adminLibraries, queryFn: () => api.adminLibraries() });
  const libraryOrder = useQuery({ queryKey: queryKeys.libraryOrder, queryFn: () => api.libraryOrder() });
  const plugins = useQuery({ queryKey: queryKeys.adminPlugins, queryFn: () => api.adminPlugins() });
  const chapterSources = useQuery({ queryKey: queryKeys.adminChapterSources, queryFn: () => api.adminChapterSources() });
  const settings = useQuery({ queryKey: queryKeys.adminSettings, queryFn: () => api.adminSettings() });
  const [createOpen, setCreateOpen] = useState(false);
  const hexgateStrmDirs = useQuery({
    queryKey: ["admin", "hexgate", "strm-dirs"],
    enabled: createOpen,
    queryFn: async () => {
      const response = await fetch("/api/hex/config", { credentials: "same-origin" });
      if (!response.ok) return [] as Array<{ name: string; path: string }>;
      const payload = await response.clone().json() as {
        data?: { strm?: { output_dir?: string; tasks?: Array<{ name?: string; output_dir?: string }> } };
      };
      if (!payload?.data?.strm) return [] as Array<{ name: string; path: string }>;
      const defaultOut = (payload?.data?.strm?.output_dir || "/strm").trim().replace(/\/+$/, "");
      const tasks = Array.isArray(payload?.data?.strm?.tasks) ? payload.data.strm.tasks : [];
      const seen = new Set<string>();
      const out: Array<{ name: string; path: string }> = [];
      for (const task of tasks) {
        const taskName = (task.name || "").trim();
        const dir = (task.output_dir || "").trim() || (taskName ? `${defaultOut}/${taskName}` : defaultOut);
        if (dir && !seen.has(dir)) {
          seen.add(dir);
          out.push({ name: taskName || dir, path: dir });
        }
      }
      if (defaultOut && !seen.has(defaultOut)) {
        out.push({ name: "默认 STRM 根目录", path: defaultOut });
      }
      return out;
    },
    staleTime: 30_000,
    retry: false,
  });
  const [activeView, setActiveView] = useState<"libraries" | "advanced">("libraries");
  const [strategy, setStrategy] = useState<MediaStrategySettings | null>(null);
  const [strategySaved, setStrategySaved] = useState(false);
  const [name, setName] = useState("");
  const [kind, setKind] = useState<LibraryKind>("MOVIE");
  const [scrapers, setScrapers] = useState<AdminLibraryScraper[]>([]);
  const [chapterSourceId, setChapterSourceId] = useState("");
  const [createRealtimeWatchEnabled, setCreateRealtimeWatchEnabled] = useState(true);
  const [createRealtimeMetadataAutoMatch, setCreateRealtimeMetadataAutoMatch] = useState(true);
  const [createRootPath, setCreateRootPath] = useState("");
  const [createRootPaths, setCreateRootPaths] = useState<string[]>([]);
  const [createDirectoryPickerOpen, setCreateDirectoryPickerOpen] = useState(false);
  const createDirectoryPickerOpenRef = useRef(false);
  createDirectoryPickerOpenRef.current = createDirectoryPickerOpen;
  const createTriggerRef = useRef<HTMLButtonElement>(null);
  const createDialogCloseRef = useRef<HTMLButtonElement>(null);
  const [formError, setFormError] = useState("");
  const [createNotice, setCreateNotice] = useState("");
  const [deletionNotice, setDeletionNotice] = useState("");
  const closeCreate = useCallback(() => {
    setCreateDirectoryPickerOpen(false);
    setCreateOpen(false);
    createTriggerRef.current?.focus();
  }, []);
  useEffect(() => {
    if (!createOpen) return undefined;
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    createDialogCloseRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      event.preventDefault();
      if (createDirectoryPickerOpenRef.current) {
        setCreateDirectoryPickerOpen(false);
        return;
      }
      closeCreate();
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      document.body.style.overflow = previousOverflow;
      document.removeEventListener("keydown", closeOnEscape);
    };
  }, [closeCreate, createOpen]);
  const saveStrategy = useMutation({
    mutationFn: (next: MediaStrategySettings) => api.updateAdminSettings({ mediaStrategy: next }),
    onSuccess: (data) => {
      setStrategy(data.mediaStrategy);
      setStrategySaved(true);
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminSettings });
      void queryClient.invalidateQueries({ queryKey: queryKeys.me });
    },
    onError: () => setStrategySaved(false),
  });
  useEffect(() => {
    if (settings.data?.mediaStrategy && strategy === null) setStrategy(settings.data.mediaStrategy);
  }, [settings.data?.mediaStrategy, strategy]);
  const itemsForScan = libraries.data?.libraries ?? [];
  const scanAll = useMutation({
    mutationFn: async () => {
      for (const library of itemsForScan) await api.startAdminScan(library.id);
    },
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminHealth });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminTaskActivity });
    },
  });
  const refreshAll = useMutation({
    mutationFn: async (mode: MetadataRefreshMode) => {
      for (const library of itemsForScan) await api.startLibraryMetadataRefresh(library.id, mode);
    },
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminMetadataJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminTaskActivity });
    },
  });
  function addCreateRootPath(path: string) {
    const normalizedPath = path.trim();
    if (!normalizedPath) return;
    if (createRootPaths.includes(normalizedPath)) {
      setFormError("该文件夹已经添加");
      return;
    }
    setCreateRootPaths((current) => [...current, normalizedPath]);
    setCreateRootPath("");
    setFormError("");
    setCreateDirectoryPickerOpen(false);
  }
  function removeCreateRootPath(path: string) {
    setCreateRootPaths((current) => current.filter((item) => item !== path));
  }
  const create = useMutation({
      mutationFn: async (values: { name: string; kind: LibraryKind; scrapers: AdminLibraryScraper[]; chapterSourceId: string | null; rootPaths: string[]; realtimeWatchEnabled: boolean; realtimeMetadataAutoMatchEnabled: boolean }) => {
      const scraperInput = values.kind === "HOMEVIDEOS"
        ? { scrapers: [] }
        : values.scrapers.length > 0
          ? { scrapers: values.scrapers.map(({ scraperId, role }) => ({ scraperId, role })) }
          : { scraperId: null };
      const response = await api.createAdminLibrary({
        name: values.name,
        kind: values.kind,
        ...scraperInput,
        ...(values.chapterSourceId ? { chapterSourceId: values.chapterSourceId } : {}),
        realtimeWatchEnabled: values.realtimeWatchEnabled,
        realtimeMetadataAutoMatchEnabled: values.realtimeMetadataAutoMatchEnabled,
      });
      const rootErrors: string[] = [];
      for (const rootPath of values.rootPaths) {
        try {
          await api.addAdminLibraryRoot(response.library.id, rootPath);
        } catch (error) {
          rootErrors.push(`${rootPath}：${error instanceof Error ? error.message : "文件夹添加失败"}`);
        }
      }
      return { ...response, rootErrors };
    },
    onSuccess: ({ rootErrors }) => {
      setName("");
      setScrapers([]);
      setChapterSourceId("");
      setCreateRealtimeWatchEnabled(true);
      setCreateRealtimeMetadataAutoMatch(true);
      setCreateRootPath("");
      setCreateRootPaths([]);
      setCreateDirectoryPickerOpen(false);
      setFormError("");
      setCreateNotice(rootErrors.length > 0 ? `媒体库已创建，但以下文件夹添加未完成：${rootErrors.join("；")}。请在“编辑”中检查并添加文件夹。` : "");
      closeCreate();
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTaskPlansRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminTaskActivity });
    },
    onError: (error) => setFormError(error.message),
  });

  function openCreate() {
    setName("");
    setKind("MOVIE");
    setScrapers([]);
    setChapterSourceId("");
    setCreateRealtimeWatchEnabled(true);
    setCreateRealtimeMetadataAutoMatch(true);
    setCreateRootPath("");
    setCreateRootPaths([]);
    setCreateDirectoryPickerOpen(false);
    setFormError("");
    setCreateNotice("");
    setCreateOpen(true);
  }

  if ((libraries.error && !libraries.data) || (libraryOrder.error && !libraryOrder.data)) {
    return <AdminLibraryState label={libraries.error?.message || libraryOrder.error?.message || "媒体库数据加载失败"} error />;
  }
  if (libraries.isPending || libraryOrder.isPending) {
    const label = libraries.isPending
      ? libraryOrder.isPending ? "正在读取媒体库及已保存的媒体库顺序…" : "正在读取媒体库…"
      : "正在读取已保存的媒体库顺序…";
    return <AdminLibraryState label={label} />;
  }

  const items = orderLibraries(libraries.data.libraries ?? [], libraryOrder.data?.libraryOrder ?? []);
  const pluginItems = plugins.data?.plugins ?? [];
  const chapterSourceItems = chapterSources.data?.sources ?? [];
  const auxiliaryLoading = plugins.isPending || chapterSources.isPending || settings.isPending;
  const auxiliaryError = plugins.error || chapterSources.error || settings.error;
  function submit(event: FormEvent) {
    event.preventDefault();
    if (!name.trim()) {
      setFormError("请输入媒体库名称");
      return;
    }
    const pendingRootPath = createRootPath.trim();
    const rootPaths = pendingRootPath && !createRootPaths.includes(pendingRootPath)
      ? [...createRootPaths, pendingRootPath]
      : createRootPaths;
    create.mutate({
      name: name.trim(),
      kind,
      scrapers,
      chapterSourceId: supportsChapterSource(kind) ? chapterSourceId || null : null,
      rootPaths,
      realtimeWatchEnabled: createRealtimeWatchEnabled,
      realtimeMetadataAutoMatchEnabled: kind === "HOMEVIDEOS" ? false : createRealtimeMetadataAutoMatch,
    });
  }

  return (
    <div className="lux-admin-page lux-admin-library-page">
      <header className="lux-library-management-header">
        <h1>媒体库</h1>
        <div className="lux-library-tabs" role="tablist" aria-label="媒体库视图">
          <button className={activeView === "libraries" ? "is-active" : ""} type="button" role="tab" aria-selected={activeView === "libraries"} onClick={() => setActiveView("libraries")}>媒体库</button>
          <button className={activeView === "advanced" ? "is-active" : ""} type="button" role="tab" aria-selected={activeView === "advanced"} onClick={() => setActiveView("advanced")}>高级</button>
        </div>
      </header>

      {activeView === "libraries" ? (
        <>
          {auxiliaryLoading ? <p className="lux-admin-muted" role="status">媒体库已加载，正在读取插件、章节源和全局策略…</p> : null}
          {auxiliaryError ? <p className="lux-error-copy" role="alert">部分编辑配置加载失败：{auxiliaryError.message}</p> : null}
          <div className="lux-library-management-toolbar">
            <span>共 {items.length} 个媒体库</span>
            <div>
              <button ref={createTriggerRef} className="lux-library-toolbar-button" type="button" onClick={openCreate}><Plus size={16} /> 新增媒体库</button>
              <button className="lux-library-toolbar-button" type="button" onClick={() => scanAll.mutate()} disabled={scanAll.isPending}><RefreshCw size={16} /> {scanAll.isPending ? "扫描中…" : "扫描媒体库文件"}</button>
            </div>
          </div>
          {scanAll.error ? <p className="lux-error-copy" role="alert">{scanAll.error.message}</p> : null}
          {createNotice ? <p className="lux-error-copy" role="status">{createNotice}</p> : null}
          {deletionNotice ? <p className="lux-admin-muted" role="status">{deletionNotice}</p> : null}
          <AdminLibraryDeletionPanel />
          {items.length === 0 ? <div className="lux-admin-empty"><Database size={24} /><h2>还没有媒体库</h2><p>创建第一个媒体库后，Lux 才能开始索引内容。</p></div> : <div className="lux-admin-library-grid">{items.map((library) => <LibraryAdminCard key={library.id} library={library} plugins={pluginItems} chapterSources={chapterSourceItems} globalStrategy={strategy ?? undefined} onDeleteAccepted={(libraryName) => setDeletionNotice(`“${libraryName}”已从可用媒体库移除，正在后台清理。进度和重试显示在下方。`)} />)}</div>}
        </>
      ) : (
        settings.isPending ? <AdminLibraryState title="正在加载高级配置" label="正在读取全局策略…" /> : settings.error ? <AdminLibraryState title="高级配置加载失败" label={settings.error.message} error /> : strategy ? <GlobalStrategyPanel strategy={strategy} plugins={pluginItems} saved={strategySaved} saving={saveStrategy.isPending} refreshing={refreshAll.isPending} error={saveStrategy.error?.message || refreshAll.error?.message} onChange={(next) => { setStrategySaved(false); setStrategy(next); }} onSave={(next) => saveStrategy.mutate(next)} onRefresh={(mode) => refreshAll.mutate(mode)} onBack={() => setActiveView("libraries")} /> : <AdminLibraryState title="高级配置不可用" label="全局策略为空，请稍后重试。" error />
      )}

      {createOpen ? <div className="lux-library-dialog-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) closeCreate(); }}>
        <div className="lux-library-dialog lux-library-create-dialog" role="dialog" aria-modal="true" aria-labelledby="new-library-title">
          <div className="lux-library-dialog-header"><div><h2 id="new-library-title">新增媒体库</h2></div><button ref={createDialogCloseRef} className="lux-library-dialog-close" type="button" aria-label="关闭新增媒体库弹窗" onClick={closeCreate}><X size={20} /></button></div>
          <form className="lux-admin-form lux-library-dialog-form" onSubmit={submit}>
            <label htmlFor="new-library-name">名称<LuxTextField id="new-library-name" value={name} onChange={(event) => setName(event.target.value)} placeholder="例如：电影" /></label>
            <label htmlFor="new-library-kind">类型<LuxSelect id="new-library-kind" value={kind} options={libraryKindOptions} onChange={(value) => setKind(value as LibraryKind)} aria-label="媒体库类型" /></label>
            {kind === "HOMEVIDEOS" ? null : <ScraperListEditor value={scrapers} plugins={pluginItems} onChange={setScrapers} />}
            <ChapterSourceSelect id="new-library-chapter-source" kind={kind} value={chapterSourceId} sources={chapterSourceItems} onChange={setChapterSourceId} />
            <LuxSwitch className="lux-admin-toggle" aria-label="新媒体库启用实时文件监控" checked={createRealtimeWatchEnabled} onChange={(event) => setCreateRealtimeWatchEnabled(event.target.checked)} label="启用实时文件监控" />
            {kind === "HOMEVIDEOS" ? null : <LuxSwitch className="lux-admin-toggle" aria-label="新媒体库新增/变化资源自动刮削" checked={createRealtimeMetadataAutoMatch} onChange={(event) => setCreateRealtimeMetadataAutoMatch(event.target.checked)} label="新增/变化资源自动刮削" />}
            <section className="lux-library-dialog-section lux-library-create-root-section">
              <div className="lux-library-dialog-section-heading"><div><h3>文件夹</h3><span>创建后自动开始扫描</span></div><Folder size={18} aria-hidden="true" /></div>
              {createRootPaths.length > 0 ? <div className="lux-library-dialog-root-list">{createRootPaths.map((path) => <div className="lux-library-dialog-root-row" key={path}><span title={path}>{path}</span><button className="lux-library-dialog-icon" type="button" aria-label={`移除新媒体库路径 ${path}`} onClick={() => removeCreateRootPath(path)} disabled={create.isPending}><MinusCircle size={18} /></button></div>)}</div> : null}
              <div className="lux-library-root-form"><LuxTextField id="new-library-root-path" value={createRootPath} onChange={(event) => { setCreateRootPath(event.target.value); setFormError(""); }} onKeyDown={(event) => { if (event.key === "Enter" && createRootPath.trim()) { event.preventDefault(); addCreateRootPath(createRootPath); } }} placeholder="输入 Docker 内的媒体路径" aria-label="新媒体库根路径" /><button className="lux-library-toolbar-button lux-library-root-browser-button" type="button" aria-label="浏览服务器目录" title="浏览服务器目录" onClick={() => setCreateDirectoryPickerOpen(true)} disabled={create.isPending}><Folder size={17} /></button></div>
              {hexgateStrmDirs.data && hexgateStrmDirs.data.length > 0 ? (
                <div style={{ display: "flex", flexWrap: "wrap", gap: "6px", marginTop: "8px", alignItems: "center" }}>
                  <span style={{ fontSize: "12px", opacity: 0.72 }}>快速关联 STRM 目录：</span>
                  {hexgateStrmDirs.data.map((entry) => {
                    const alreadyAdded = createRootPaths.includes(entry.path);
                    return (
                      <button
                        key={entry.path}
                        type="button"
                        className="lux-library-toolbar-button"
                        style={{ padding: "2px 10px", fontSize: "12px" }}
                        disabled={create.isPending || alreadyAdded}
                        onClick={() => addCreateRootPath(entry.path)}
                        title={entry.path}
                      >
                        <Plus size={12} /> {entry.name}
                      </button>
                    );
                  })}
                </div>
              ) : null}
              <p className="lux-library-create-root-help">可选。选择或输入路径，创建时会一起保存；可通过文件夹按钮继续添加多个文件夹。</p>
              {createDirectoryPickerOpen ? <DirectoryPicker initialPath={createRootPath.trim()} isSubmitting={create.isPending} onClose={() => setCreateDirectoryPickerOpen(false)} onSelect={addCreateRootPath} /> : null}
            </section>
            {formError ? <p className="lux-error-copy">{formError}</p> : null}
            <div className="lux-library-dialog-actions"><button className="lux-library-toolbar-button" type="button" onClick={closeCreate}>取消</button><button className="lux-library-toolbar-button is-primary" type="submit" disabled={create.isPending}><Plus size={16} /> {create.isPending ? "创建中…" : "创建媒体库"}</button></div>
          </form>
        </div>
      </div> : null}
    </div>
  );
}

function AdminLibraryState({ title, label, error = false }: { title?: string; label: string; error?: boolean }) {
  return <section className="lux-admin-page-state" role={error ? "alert" : "status"}><h1>{title ?? (error ? "媒体库加载失败" : "正在加载媒体库")}</h1><p>{label}</p></section>;
}
