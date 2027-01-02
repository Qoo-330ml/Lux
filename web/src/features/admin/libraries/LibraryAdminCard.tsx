import { useMutation, useQueryClient } from "@tanstack/react-query";
import {
  Database,
  Folder,
  Image,
  ListPlus,
  LoaderCircle,
  MinusCircle,
  MoreHorizontal,
  Pencil,
  Plus,
  RefreshCw,
  Save,
  Settings2,
  Trash2,
  Upload,
  X,
} from "lucide-react";
import type { LucideIcon } from "lucide-react";
import { useCallback, useEffect, useRef, useState, type ChangeEvent, type CSSProperties, type FormEvent, type RefObject } from "react";
import { createPortal } from "react-dom";
import { LuxButton, LuxRadio, LuxSelect, LuxSelectField, LuxSwitch, LuxTextField } from "../../../components/ui";
import { api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";
import { positionPopoverForTrigger, usePopoverPosition } from "../../media/usePopoverPosition";
import type {
  AdminLibrary,
  AdminLibraryDeletionJob,
  AdminLibraryDeletionJobsPage,
  AdminLibraryScraper,
  AdminPlugin,
  ChapterSource,
  LibraryKind,
  MediaStrategySettings,
  MetadataRefreshMode,
} from "../../../lib/api/types";
import { DirectoryPicker } from "../DirectoryPicker";
import { ImageLevelPolicyEditor } from "../ImageLevelPolicyEditor";
import { flatCountOptions } from "../image-policy-presets";
import {
  MetadataWriteTargetControl,
  metadataWriteTargetLabel,
  resolveMetadataWriteTarget,
  StrategySelect,
  StrategyToggle,
  ThumbnailScrapingModeControl,
  withMetadataWriteTarget,
} from "./GlobalStrategyPanel";
import {
  ChapterSourceSelect,
  libraryKindLabel,
  libraryKindOptions,
  normalizeLibraryScrapers,
  ScraperListEditor,
  supportsChapterSource,
} from "./ScraperListEditor";

export function LibraryAdminCard({
  library,
  plugins,
  chapterSources,
  globalStrategy,
  onDeleteAccepted,
}: {
  library: AdminLibrary;
  plugins: AdminPlugin[];
  chapterSources: ChapterSource[];
  globalStrategy?: MediaStrategySettings;
  onDeleteAccepted: (libraryName: string) => void;
}) {
  const queryClient = useQueryClient();
  const menuTriggerRef = useRef<HTMLButtonElement>(null);
  const dialogCloseRef = useRef<HTMLButtonElement>(null);
  const editReturnFocusRef = useRef<HTMLElement | null>(null);
  const directoryPickerOpenRef = useRef(false);
  const deleteDialogRef = useRef<HTMLElement>(null);
  const deleteCancelRef = useRef<HTMLButtonElement>(null);
  const coverInputRef = useRef<HTMLInputElement>(null);
  const [rootPath, setRootPath] = useState("");
  const [rootError, setRootError] = useState("");
  const [directoryPickerOpen, setDirectoryPickerOpen] = useState(false);
  directoryPickerOpenRef.current = directoryPickerOpen;
  const [scrapers, setScrapers] = useState(() => normalizeLibraryScrapers(library));
  const [scrapersDirty, setScrapersDirty] = useState(false);
  const [chapterSourceId, setChapterSourceId] = useState(library.chapterSourceId ?? "");
  const [menuOpen, setMenuOpen] = useState(false);
  const [editOpen, setEditOpen] = useState(false);
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [editName, setEditName] = useState(library.name);
  const [editKind, setEditKind] = useState(library.kind);
  const [editError, setEditError] = useState("");
  const [coverError, setCoverError] = useState("");
  const [removeError, setRemoveError] = useState("");
  const closeEditDialog = useCallback(() => {
    setDirectoryPickerOpen(false);
    setEditOpen(false);
    editReturnFocusRef.current?.focus();
  }, []);
  const update = useMutation({
    mutationFn: ({ values }: { values: Record<string, unknown>; close?: boolean; onRollback?: () => void }) =>
      api.updateAdminLibrary(library.id, values),
    onSuccess: (_data, variables) => {
      if (variables.close) {
        setScrapersDirty(false);
        closeEditDialog();
      }
      setEditError("");
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
    },
    onError: (_error, variables) => {
      variables.onRollback?.();
    },
  });
  const updateStrategy = useMutation({
    mutationFn: (mediaStrategy: MediaStrategySettings | null) =>
      api.updateAdminLibrary(library.id, { mediaStrategy }),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
    },
  });
  const uploadCover = useMutation({
    mutationFn: (file: File) => api.updateAdminLibraryCover(library.id, file),
    onSuccess: () => {
      setCoverError("");
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
    },
    onError: (error) => setCoverError(error.message),
  });
  const addRoot = useMutation({ mutationFn: (path: string) => api.addAdminLibraryRoot(library.id, path.trim()), onSuccess: () => { setRootPath(""); setRootError(""); setDirectoryPickerOpen(false); void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraries }); }, onError: (error) => setRootError(error.message) });
  const removeRoot = useMutation({ mutationFn: (rootId: string) => api.deleteAdminLibraryRoot(library.id, rootId), onSuccess: () => void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraries }) });
  const scan = useMutation({
    mutationFn: () => api.startAdminScan(library.id),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminHealth });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminTaskActivity });
    },
  });
  const refreshMode: MetadataRefreshMode = library.mediaStrategy?.metadataRefreshMode ?? globalStrategy?.metadataRefreshMode ?? "FILL_MISSING";
  const refresh = useMutation({
    mutationFn: () => api.startLibraryMetadataRefresh(library.id, refreshMode),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminMetadataJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminTaskActivity });
    },
  });
  const remove = useMutation({
    mutationFn: () => api.deleteAdminLibrary(library.id),
    onSuccess: ({ job }) => {
      setRemoveError("");
      setDeleteOpen(false);
      onDeleteAccepted(job.libraryName);
      queryClient.setQueryData<AdminLibraryDeletionJobsPage>(queryKeys.adminLibraryDeletionJobs("OPEN", 1), (data) => {
        const alreadyListed = data?.jobs.some((item: AdminLibraryDeletionJob) => item.id === job.id) ?? false;
        return {
          jobs: [job, ...(data?.jobs ?? []).filter((item: AdminLibraryDeletionJob) => item.id !== job.id)].slice(0, 20),
          page: data?.page ?? 1,
          pageSize: data?.pageSize ?? 20,
          total: (data?.total ?? 0) + (alreadyListed ? 0 : 1),
        };
      });
      queryClient.setQueryData<{ libraries?: AdminLibrary[] }>(queryKeys.adminLibraries, (data) => data
        ? { ...data, libraries: (data.libraries ?? []).filter((item) => item.id !== library.id) }
        : data);
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraryDeletionJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTaskPlansRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminTaskActivity });
    },
    onError: (error) => setRemoveError(error.message || "删除媒体库失败，请重试"),
  });

  const { menuRef, position: menuPosition } = usePopoverPosition({
    open: menuOpen,
    onClose: (reason) => {
      setMenuOpen(false);
      if (reason === "escape") {
        menuTriggerRef.current?.focus();
      }
    },
    isInside: (target) => Boolean(menuTriggerRef.current?.contains(target)),
    closeOnResize: true,
    closeOnContextMenu: true,
    fallbackMenuSize: { width: 226, height: 360 },
    getPosition: (menu, viewport) => {
      const triggerRect = menuTriggerRef.current?.getBoundingClientRect();
      return triggerRect
        ? positionPopoverForTrigger(triggerRect, menu, viewport)
        : { left: 12, top: 12 };
    },
  });

  useEffect(() => {
    if (!editOpen) return undefined;
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    dialogCloseRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      event.preventDefault();
      if (directoryPickerOpenRef.current) {
        setDirectoryPickerOpen(false);
        return;
      }
      closeEditDialog();
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      document.body.style.overflow = previousOverflow;
      document.removeEventListener("keydown", closeOnEscape);
    };
  }, [closeEditDialog, editOpen]);

  function closeDeleteDialog() {
    if (remove.isPending) return;
    setDeleteOpen(false);
    menuTriggerRef.current?.focus();
  }

  useEffect(() => {
    if (!deleteOpen) return undefined;
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    if (remove.isPending) deleteDialogRef.current?.focus();
    else deleteCancelRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !remove.isPending) {
        event.preventDefault();
        closeDeleteDialog();
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      document.body.style.overflow = previousOverflow;
      document.removeEventListener("keydown", closeOnEscape);
    };
  }, [deleteOpen, remove.isPending]);

  const openEdit = () => {
    editReturnFocusRef.current = menuOpen
      ? menuTriggerRef.current
      : (document.activeElement instanceof HTMLElement ? document.activeElement : null);
    setMenuOpen(false);
    setEditOpen(true);
    setEditName(library.name);
    setEditKind(library.kind);
    setEditError("");
    setRootError("");
    setCoverError("");
    setRootPath("");
    setDirectoryPickerOpen(false);
    setScrapers(normalizeLibraryScrapers(library));
    setScrapersDirty(false);
    setChapterSourceId(library.chapterSourceId ?? "");
    update.reset();
    updateStrategy.reset();
    addRoot.reset();
    removeRoot.reset();
    uploadCover.reset();
  };
  const submitRootPath = () => {
    const trimmed = rootPath.trim();
    if (!trimmed || addRoot.isPending) return;
    setRootError("");
    addRoot.mutate(trimmed);
  };
  const updateScrapers = (value: AdminLibraryScraper[]) => {
    const previous = scrapers;
    setScrapers(value);
    if (editKind !== library.kind) {
      setScrapersDirty(true);
      return;
    }
    update.mutate({
      values: { scrapers: value.map(({ scraperId, role }) => ({ scraperId, role })) },
      onRollback: () => setScrapers(previous),
    });
  };
  const updateChapterSource = (value: string) => {
    const previous = chapterSourceId;
    setChapterSourceId(value);
    if (editKind !== library.kind) return;
    update.mutate({
      values: { chapterSourceId: value || null },
      onRollback: () => setChapterSourceId(previous),
    });
  };
  const saveDetails = (event: FormEvent) => {
    event.preventDefault();
    const nextName = editName.trim();
    if (!nextName) {
      setEditError("请输入媒体库名称");
      return;
    }
    setEditError("");
    update.mutate({
      values: {
        name: nextName,
        kind: editKind,
        chapterSourceId: supportsChapterSource(editKind) ? chapterSourceId || null : null,
        ...(editKind === "HOMEVIDEOS"
          ? { scrapers: [], realtimeMetadataAutoMatchEnabled: false }
          : scrapersDirty
            ? { scrapers: scrapers.map(({ scraperId, role }) => ({ scraperId, role })) }
            : {}),
      },
      close: true,
    });
  };
  const selectCover = (event: ChangeEvent<HTMLInputElement>) => {
    const file = event.target.files?.[0];
    event.target.value = "";
    if (file) uploadCover.mutate(file);
  };
  const deleteLibrary = () => {
    setMenuOpen(false);
    setRemoveError("");
    setDeleteOpen(true);
  };

  const cardError = (removeError && !deleteOpen ? removeError : "") || scan.error?.message || refresh.error?.message || "";
  const folderError = rootError || removeRoot.error?.message || "";
  const settingsError = editError || update.error?.message || "";
  const portalTarget = typeof document !== "undefined" ? document.body : null;

  return (
    <article className="lux-admin-library-card">
      <div className="lux-admin-library-cover-wrap">
        <button className="lux-admin-library-cover-trigger" type="button" aria-label={`编辑 ${library.name} 媒体库`} onClick={openEdit}>
          {library.coverImageUrl ? <img className="lux-admin-library-cover" src={library.coverImageUrl} alt="" /> : <span className="lux-admin-library-cover-placeholder"><Image size={30} aria-hidden="true" /></span>}
        </button>
        <button ref={menuTriggerRef} className="lux-admin-library-overflow" type="button" aria-label={`打开 ${library.name} 操作菜单`} aria-haspopup="menu" aria-expanded={menuOpen} onClick={() => setMenuOpen((open) => !open)}><MoreHorizontal size={20} /></button>
      </div>
      <div className="lux-admin-library-copy"><strong>{library.name}</strong><span>{libraryKindLabel(library.kind)}</span><small>{library.roots.length > 1 ? `${library.roots.length}个文件夹` : library.roots[0]?.displayPath ?? "尚未配置根路径"}</small></div>
      {cardError ? <p className="lux-error-copy" role="alert">{cardError}</p> : null}
      {menuOpen && portalTarget ? createPortal(
        <LibraryActionMenu
          menuRef={menuRef}
          position={menuPosition}
          library={library}
          onEdit={openEdit}
          onRefresh={() => { setMenuOpen(false); refresh.mutate(); }}
          refreshMode={refreshMode}
          refreshing={refresh.isPending}
          onScan={() => { setMenuOpen(false); scan.mutate(); }}
          onRemove={deleteLibrary}
        />,
        portalTarget,
      ) : null}
      {editOpen && portalTarget ? createPortal(<div className="lux-library-dialog-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) closeEditDialog(); }}>
        <div className="lux-library-dialog" role="dialog" aria-modal="true" aria-labelledby={`edit-library-title-${library.id}`}>
          <div className="lux-library-dialog-header"><div><h2 id={`edit-library-title-${library.id}`}>{library.name}</h2></div><button ref={dialogCloseRef} className="lux-library-dialog-close" type="button" aria-label={`关闭 ${library.name} 编辑弹窗`} onClick={closeEditDialog}><X size={20} /></button></div>
          <div className="lux-library-dialog-scroll">
            <p className="lux-library-warning">如果更改了元数据或媒体图片下载的设置，只适用于之后添加到媒体库的新内容。要将更改应用于现有项目，您需要手动刷新其元数据。</p>
            <section className="lux-library-dialog-section"><div className="lux-library-dialog-section-heading"><h3>文件夹</h3><button className="lux-library-toolbar-button" type="button" disabled={addRoot.isPending} onClick={() => { if (rootPath.trim()) submitRootPath(); else document.getElementById(`library-root-path-${library.id}`)?.focus(); }}><Plus size={16} /> 添加</button></div>{library.roots.length === 0 ? <p className="lux-admin-muted">尚未配置根路径。</p> : <div className="lux-library-dialog-root-list">{library.roots.map((root) => <div className="lux-library-dialog-root-row" key={root.id}><span title={root.displayPath}>{root.displayPath}</span><button className="lux-library-dialog-icon" type="button" aria-label={`编辑路径 ${root.displayPath}`} disabled><Pencil size={17} /></button><button className="lux-library-dialog-icon" type="button" aria-label={`删除路径 ${root.displayPath}`} onClick={() => removeRoot.mutate(root.id)} disabled={removeRoot.isPending}><MinusCircle size={18} /></button></div>)}</div>}<div className="lux-library-root-form"><LuxTextField id={`library-root-path-${library.id}`} value={rootPath} onChange={(event) => { setRootPath(event.target.value); setRootError(""); }} onKeyDown={(event) => { if (event.key === "Enter") { event.preventDefault(); submitRootPath(); } }} placeholder="输入 Docker 内的媒体路径" aria-label={`${library.name} 新根路径`} /><button className="lux-library-toolbar-button lux-library-root-browser-button" type="button" aria-label="浏览服务器目录" title="浏览服务器目录" onClick={() => setDirectoryPickerOpen(true)}><Folder size={17} /></button></div>{directoryPickerOpen ? <DirectoryPicker initialPath={rootPath.trim()} isSubmitting={addRoot.isPending} onClose={() => setDirectoryPickerOpen(false)} onSelect={(path) => { setRootPath(path); setRootError(""); addRoot.mutate(path); }} /> : null}{folderError ? <p className="lux-error-copy" role="alert">{folderError}</p> : null}</section>
            <form className="lux-library-dialog-section lux-library-settings-form" onSubmit={saveDetails}>
              <h3>媒体库设置</h3>
              <label htmlFor={`library-name-${library.id}`}>
                媒体库名称
                <LuxTextField id={`library-name-${library.id}`} aria-label={`${library.name} 媒体库名称`} value={editName} onChange={(event) => setEditName(event.target.value)} />
              </label>
              <label htmlFor={`library-kind-${library.id}`}>
                媒体库类型
                <LuxSelect id={`library-kind-${library.id}`} value={editKind} options={libraryKindOptions} onChange={(value) => setEditKind(value as LibraryKind)} aria-label={`${library.name} 媒体库类型`} />
              </label>
              <LuxSwitch className="lux-admin-toggle" checked={library.isEnabled} onChange={(event) => update.mutate({ values: { isEnabled: event.target.checked } })} label="启用媒体库" />
              <LuxSwitch className="lux-admin-toggle" aria-label={`${library.name} 启用实时文件监控`} checked={library.realtimeWatchEnabled} onChange={(event) => update.mutate({ values: { realtimeWatchEnabled: event.target.checked } })} label="启用实时文件监控" />
              {editKind === "HOMEVIDEOS" ? null : <>
                <LuxSwitch className="lux-admin-toggle" aria-label={`${library.name} 新增/变化资源自动刮削`} checked={library.realtimeMetadataAutoMatchEnabled} onChange={(event) => update.mutate({ values: { realtimeMetadataAutoMatchEnabled: event.target.checked } })} label="新增/变化资源自动刮削" />
                <ScraperListEditor value={scrapers} plugins={plugins} onChange={updateScrapers} />
              </>}
              <ChapterSourceSelect id={`library-chapter-source-${library.id}`} kind={editKind} value={chapterSourceId} sources={chapterSources} onChange={updateChapterSource} />
              {settingsError ? <p className="lux-error-copy" role="alert">{settingsError}</p> : null}
              <div className="lux-library-dialog-actions">
                <button className="lux-library-toolbar-button is-primary" type="submit" disabled={update.isPending}><Save size={15} /> 保存修改</button>
                <button className="lux-library-toolbar-button" type="button" onClick={closeEditDialog}>取消</button>
              </div>
            </form>
            {globalStrategy ? <LibraryStrategyOverride library={library} globalStrategy={globalStrategy} saving={updateStrategy.isPending} onSave={(value) => updateStrategy.mutateAsync(value)} /> : null}
            <section className="lux-library-dialog-section"><div className="lux-library-dialog-section-heading"><h3>媒体库图像</h3><span>JPEG、PNG、WebP，最大 5 MiB</span></div><div className="lux-library-cover-editor"><div className="lux-library-cover-preview">{library.coverImageUrl ? <img src={library.coverImageUrl} alt="" /> : <Image size={24} aria-hidden="true" />}</div><input ref={coverInputRef} className="lux-visually-hidden" type="file" accept="image/jpeg,image/png,image/webp" aria-label={`${library.name} 封面图片`} onChange={selectCover} /><button className="lux-library-toolbar-button" type="button" onClick={() => coverInputRef.current?.click()} disabled={uploadCover.isPending}><Upload size={15} /> {uploadCover.isPending ? "上传中…" : library.coverImageUrl ? "替换封面" : "上传封面"}</button>{coverError ? <p className="lux-error-copy">{coverError}</p> : null}</div></section>
          </div>
        </div>
      </div>, portalTarget) : null}
      {deleteOpen && portalTarget ? createPortal(<div className="lux-library-delete-backdrop" role="presentation" onMouseDown={(event) => { if (!remove.isPending && event.target === event.currentTarget) closeDeleteDialog(); }}>
        <section
          ref={deleteDialogRef}
          className="lux-library-delete-dialog"
          role="alertdialog"
          aria-modal="true"
          aria-busy={remove.isPending}
          aria-labelledby={`delete-library-title-${library.id}`}
          aria-describedby={`delete-library-description-${library.id}`}
          tabIndex={-1}
          onKeyDown={(event) => {
            if (event.key === "Tab") {
              const buttons = event.currentTarget.querySelectorAll<HTMLButtonElement>("button:not(:disabled)");
              if (buttons.length === 0) {
                event.preventDefault();
                event.currentTarget.focus();
                return;
              }
              const first = buttons.item(0);
              const last = buttons.item(buttons.length - 1);
              if (event.shiftKey && document.activeElement === first) {
                event.preventDefault();
                last?.focus();
              } else if (!event.shiftKey && document.activeElement === last) {
                event.preventDefault();
                first?.focus();
              }
            }
          }}
        >
          <header className="lux-library-delete-heading">
            <span className="lux-library-delete-icon" aria-hidden="true"><Trash2 size={21} /></span>
            <h2 id={`delete-library-title-${library.id}`}>删除媒体库</h2>
          </header>
          <div className="lux-library-delete-body">
            <p id={`delete-library-description-${library.id}`}>确定删除媒体库“<strong>{library.name}</strong>”？</p>
            <p className="lux-admin-muted">提交后会立即从可用媒体库中移除，并在后台分批清理数据库内容；原媒体文件会保留。</p>
            {removeError ? <p className="lux-error-copy" role="alert">{removeError}</p> : null}
            <div className="lux-library-delete-actions">
              <LuxButton tone="secondary" ref={deleteCancelRef} data-action="delete-cancel" type="button" disabled={remove.isPending} onClick={closeDeleteDialog}>取消</LuxButton>
              <LuxButton tone="danger" data-action="delete-confirm" type="button" disabled={remove.isPending} onClick={() => remove.mutate()}>
                {remove.isPending ? <LoaderCircle className="lux-spin" size={16} /> : <Trash2 size={16} />}
                {remove.isPending ? "删除中…" : "确认删除"}
              </LuxButton>
            </div>
          </div>
        </section>
      </div>, portalTarget) : null}
    </article>
  );
}

function LibraryStrategyOverride({ library, globalStrategy, saving, onSave }: { library: AdminLibrary; globalStrategy: MediaStrategySettings; saving: boolean; onSave: (strategy: MediaStrategySettings | null) => Promise<unknown> }) {
  const [mode, setMode] = useState<"inherit" | "custom">(library.mediaStrategy ? "custom" : "inherit");
  const [draft, setDraft] = useState<MediaStrategySettings>(() => cloneStrategy(library.mediaStrategy ?? { ...globalStrategy, scraperId: null }));
  const [saved, setSaved] = useState(false);
  const [error, setError] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const submittingRef = useRef(false);
  const isSaving = saving || submitting;
  const updateImages = (key: keyof MediaStrategySettings["images"], value: boolean | number | string) => {
    setSaved(false);
    setError("");
    setDraft((current) => ({ ...current, images: { ...current.images, [key]: value } }));
  };
  const save = async () => {
    if (isSaving || submittingRef.current) return;
    submittingRef.current = true;
    setSubmitting(true);
    setError("");
    try {
      await onSave(mode === "custom" ? draft : null);
      setSaved(true);
    } catch (saveError) {
      setSaved(false);
      setError(saveError instanceof Error ? saveError.message : "保存失败");
    } finally {
      submittingRef.current = false;
      setSubmitting(false);
    }
  };
  return <section className="lux-library-dialog-section lux-library-override-section">
    <div className="lux-library-dialog-section-heading"><div><h3>媒体库策略</h3><span>{mode === "custom" ? "此库使用自定义覆盖" : "此库继承全局策略"}</span></div><Settings2 size={18} aria-hidden="true" /></div>
    <div className="lux-library-override-modes" role="radiogroup" aria-label={`${library.name} 媒体库策略来源`}>
      <LuxRadio name={`strategy-mode-${library.id}`} checked={mode === "inherit"} onChange={() => { setMode("inherit"); setSaved(false); setError(""); }} label=<><strong>继承全局</strong><small>跟随全局策略的语言、图片和字幕默认值。</small></> />
      <LuxRadio name={`strategy-mode-${library.id}`} checked={mode === "custom"} onChange={() => { setMode("custom"); setSaved(false); setError(""); }} label=<><strong>自定义覆盖</strong><small>只对这个媒体库使用独立的内容策略。</small></> />
    </div>
    {mode === "custom" ? <>
      <div className="lux-library-override-toggles">
        <StrategyToggle label="背景图" checked={draft.images.backdrop !== false} onChange={(checked) => updateImages("backdrop", checked)} />
        <StrategyToggle label="艺术图 Art" checked={draft.images.artwork} onChange={(checked) => updateImages("artwork", checked)} />
        <StrategyToggle label="横幅图" checked={draft.images.banner} onChange={(checked) => updateImages("banner", checked)} />
        <StrategyToggle label="徽标" checked={draft.images.logo} onChange={(checked) => updateImages("logo", checked)} />
        <StrategyToggle label="光盘封面" checked={draft.images.disc} onChange={(checked) => updateImages("disc", checked)} />
        <StrategyToggle label="壁纸" checked={draft.images.wallpaper} onChange={(checked) => updateImages("wallpaper", checked)} />
      </div>
      <MetadataWriteTargetControl
        name={`metadata-write-target-${library.id}`}
        value={resolveMetadataWriteTarget(draft)}
        onChange={(target) => {
          setSaved(false);
          setError("");
          setDraft((current) => withMetadataWriteTarget(current, target));
        }}
      />
      <ThumbnailScrapingModeControl
        value={draft.images.thumbnailScrapingMode ?? "SCRAPER_FIRST"}
        onChange={(thumbnailScrapingMode) => updateImages("thumbnailScrapingMode", thumbnailScrapingMode)}
      />
      <div className="lux-library-override-fields">
        <StrategySelect label="元数据语言" value={draft.metadataLanguage} options={[["zh-CN", "简体中文"], ["en-US", "English"], ["ja-JP", "日本語"]]} onChange={(value) => { setSaved(false); setError(""); setDraft((current) => ({ ...current, metadataLanguage: value })); }} />
        <label>最大背景图数量<LuxSelectField aria-label="媒体库最大背景图数量" value={String(draft.images.maxBackdropCount)} onChange={(event) => updateImages("maxBackdropCount", Number(event.target.value))}>{flatCountOptions(draft.images.maxBackdropCount).map((option) => <option key={option.value} value={option.value}>{option.label}</option>)}</LuxSelectField></label>
      </div>
      <ImageLevelPolicyEditor
        images={draft.images}
        inheritLabel="跟随本库"
        emptySummary="全部跟随本库"
        onChange={(images) => { setSaved(false); setError(""); setDraft((current) => ({ ...current, images })); }}
      />
    </> : <p className="lux-admin-muted lux-library-override-inherit-copy">当前使用全局默认：{globalStrategy.metadataLanguage} · {globalStrategy.images.maxBackdropCount} 张背景图 · {metadataWriteTargetLabel(resolveMetadataWriteTarget(globalStrategy))}。</p>}
    {error ? <p className="lux-error-copy lux-library-override-error" role="alert">{error}</p> : null}
    <div className="lux-library-override-actions"><span>{saved ? "策略覆盖已保存" : "覆盖只影响当前媒体库"}</span><button className="lux-library-toolbar-button" type="button" onClick={() => void save()} disabled={isSaving || (saved && mode === "inherit")}><Save size={14} /> {isSaving ? "保存中…" : saved ? "已保存" : "保存策略"}</button></div>
  </section>;
}

function cloneStrategy(strategy: MediaStrategySettings): MediaStrategySettings {
  return { ...strategy, images: { ...strategy.images }, subtitles: { ...strategy.subtitles, languages: [...strategy.subtitles.languages] } };
}

function LibraryActionMenu({ menuRef, position, library, onEdit, onRefresh, refreshMode, refreshing, onScan, onRemove }: { menuRef: RefObject<HTMLDivElement | null>; position: { left: number; top: number }; library: AdminLibrary; onEdit: () => void; onRefresh: () => void; refreshMode: MetadataRefreshMode; refreshing: boolean; onScan: () => void; onRemove: () => void }) {
  const actions: Array<{ label: string; icon: LucideIcon; onClick?: () => void; disabled?: boolean; title?: string }> = [
    { label: "添加到“合集”", icon: ListPlus, disabled: true, title: "合集功能将在后续版本提供" },
    { label: "更改内容类型", icon: Folder, onClick: onEdit },
    { label: "编辑", icon: Pencil, onClick: onEdit },
    { label: "编辑图像", icon: Image, onClick: onEdit },
    { label: refreshMode === "FULL_REFRESH" ? "全量刷新元数据" : "补全缺失元数据", icon: RefreshCw, onClick: onRefresh, disabled: refreshing, title: refreshing ? "元数据刷新任务提交中" : refreshMode === "FULL_REFRESH" ? "重新获取并覆盖未锁定的元数据和图片" : "只补全缺失的元数据和图片" },
    { label: "扫描媒体库文件", icon: RefreshCw, onClick: onScan },
    { label: "移除", icon: MinusCircle, onClick: onRemove },
    { label: "重命名", icon: Pencil, onClick: onEdit },
  ];
  return (
    <div
      ref={menuRef}
      className="lux-library-action-menu is-context"
      role="menu"
      aria-label={`${library.name} 操作`}
      onContextMenu={(event) => event.preventDefault()}
      style={{
        "--lux-menu-left": `${position.left}px`,
        "--lux-menu-top": `${position.top}px`,
      } as CSSProperties}
    >
      <div className="lux-library-action-menu-heading">{library.coverImageUrl ? <img src={library.coverImageUrl} alt="" /> : <span><Database size={16} /></span>}<strong>{library.name}</strong></div>
      {actions.map(({ label, icon: Icon, onClick, disabled, title }, index) => <span key={label}>{index === 6 ? <i className="lux-library-action-divider" aria-hidden="true" /> : null}<button type="button" role="menuitem" onClick={onClick} disabled={disabled} title={title}><Icon size={18} /><span>{label}</span></button></span>)}
    </div>
  );
}
