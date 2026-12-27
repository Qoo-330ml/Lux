import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Cloud, Globe2, PackageOpen, RefreshCw, Server, X } from "lucide-react";
import { lazy, Suspense, useCallback, useEffect, useRef, useState } from "react";
import { useInRouterContext, useSearchParams } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import "./plugin-library.css";
import { LuxButton, LuxIconButton, LuxTextField } from "../../components/ui";
import { MAX_PLUGIN_STORE_SOURCES, validPluginStoreSource } from "./plugins/configHelpers";
import { PluginCard } from "./plugins/PluginCard";

const AdminHexPluginsPanel = lazy(() =>
  import("../hex/AdminHexPluginsPanel").then(({ AdminHexPluginsPanel }) => ({ default: AdminHexPluginsPanel })),
);

export { pluginCategoryLabel } from "./plugins/configHelpers";

export function AdminPluginsPage() {
  const inRouter = useInRouterContext();
  return inRouter ? <AdminPluginsPageWithRouter /> : <AdminPluginsPageStandalone />;
}

function AdminPluginsPageWithRouter() {
  const [searchParams, setSearchParams] = useSearchParams();
  const scope: "media" | "hex" = searchParams.get("tab") === "hex" ? "hex" : "media";
  const setScope = useCallback((next: "media" | "hex") => {
    const nextParams = new URLSearchParams(searchParams);
    if (next === "media") nextParams.delete("tab");
    else nextParams.set("tab", "hex");
    setSearchParams(nextParams, { replace: true });
  }, [searchParams, setSearchParams]);
  return <AdminPluginsPageInner scope={scope} setScope={setScope} />;
}

function AdminPluginsPageStandalone() {
  const [scope, setScope] = useState<"media" | "hex">("media");
  return <AdminPluginsPageInner scope={scope} setScope={setScope} />;
}

function AdminPluginsPageInner({
  scope,
  setScope,
}: {
  scope: "media" | "hex";
  setScope: (next: "media" | "hex") => void;
}) {
  const queryClient = useQueryClient();
  const [mode, setMode] = useState<"store" | "installed">("store");
  const plugins = useQuery({ queryKey: queryKeys.adminPlugins, queryFn: () => api.adminPlugins() });
  const installedPlugins = useQuery({ queryKey: queryKeys.adminInstalledPlugins, queryFn: () => api.adminInstalledPlugins() });
  const store = useQuery({ queryKey: queryKeys.adminPluginStore, queryFn: () => api.adminPluginStore() });
  const [storeUrls, setStoreUrls] = useState<string[]>([]);
  const [storeUrlsDirty, setStoreUrlsDirty] = useState(false);
  const [storeUrlDraft, setStoreUrlDraft] = useState("");
  const [storeUrlError, setStoreUrlError] = useState("");
  const [storeDialogOpen, setStoreDialogOpen] = useState(false);
  const storeDialogCloseRef = useRef<HTMLButtonElement>(null);
  const closeStoreDialog = useCallback(() => {
    setStoreDialogOpen(false);
    setStoreUrlsDirty(false);
  }, []);
  const updateStore = useMutation({
    mutationFn: (urls: string[]) => api.updateAdminPluginStore(urls),
    onSuccess: (data) => {
      setStoreUrls(data.urls);
      closeStoreDialog();
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminPluginStore });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminPlugins });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminInstalledPlugins });
    },
  });
  const openStoreDialog = useCallback(() => {
    setStoreUrls(store.data?.urls ?? []);
    setStoreUrlsDirty(false);
    setStoreUrlDraft("");
    setStoreUrlError("");
    updateStore.reset();
    setStoreDialogOpen(true);
  }, [store.data?.urls, updateStore]);
  const addStoreUrl = useCallback(() => {
    const source = validPluginStoreSource(storeUrlDraft);
    if (!source) {
      setStoreUrlError("请输入以 https:// 开头的有效地址，且不要包含账号、密码或片段。");
      return;
    }
    if (!storeUrls.includes(source) && storeUrls.length >= MAX_PLUGIN_STORE_SOURCES) {
      setStoreUrlError(`最多可保存 ${MAX_PLUGIN_STORE_SOURCES} 个插件商店地址。`);
      return;
    }
    setStoreUrls((current) => current.includes(source) ? current : [...current, source]);
    setStoreUrlsDirty(true);
    setStoreUrlDraft("");
    setStoreUrlError("");
    updateStore.reset();
  }, [storeUrlDraft, storeUrls, updateStore]);
  const submitStoreSources = useCallback(() => {
    if (store.isPending) return;
    let sources = storeUrls;
    const draft = storeUrlDraft.trim();
    if (draft) {
      const source = validPluginStoreSource(draft);
      if (!source) {
        setStoreUrlError("请输入以 https:// 开头的有效地址，且不要包含账号、密码或片段。");
        return;
      }
      if (!sources.includes(source)) {
        if (sources.length >= MAX_PLUGIN_STORE_SOURCES) {
          setStoreUrlError(`最多可保存 ${MAX_PLUGIN_STORE_SOURCES} 个插件商店地址。`);
          return;
        }
        sources = [...sources, source];
        setStoreUrls(sources);
        setStoreUrlsDirty(true);
        setStoreUrlDraft("");
      }
    }
    updateStore.mutate(sources);
  }, [store.isPending, storeUrlDraft, storeUrls, updateStore]);
  const invalidatePluginDependents = useCallback(() => {
    void queryClient.invalidateQueries({ queryKey: queryKeys.adminPlugins });
    void queryClient.invalidateQueries({ queryKey: queryKeys.adminInstalledPlugins });
    void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraries });
    void queryClient.invalidateQueries({ queryKey: queryKeys.adminNotificationProviders });
    void queryClient.invalidateQueries({ queryKey: queryKeys.adminChapterSources });
    void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTaskPlansRoot });
    void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTasksRoot });
  }, [queryClient]);
  const install = useMutation({
    mutationFn: (pluginId: string) => api.installAdminPlugin(pluginId),
    onSuccess: invalidatePluginDependents,
  });
  const uninstall = useMutation({
    mutationFn: (pluginId: string) => api.uninstallAdminPlugin(pluginId),
    onSuccess: invalidatePluginDependents,
  });
  const toggleEnabled = useMutation({
    mutationFn: ({ pluginId, enabled, approveHostApi }: { pluginId: string; enabled: boolean; approveHostApi?: string[] }) =>
      approveHostApi !== undefined
        ? api.updateAdminPluginEnabled(pluginId, enabled, approveHostApi)
        : api.updateAdminPluginEnabled(pluginId, enabled),
    onSuccess: invalidatePluginDependents,
  });
  const update = useMutation({
    mutationFn: (pluginId: string) => api.updateAdminPlugin(pluginId),
    onSuccess: invalidatePluginDependents,
  });
  const checkUpdates = useMutation({
    mutationFn: async () => {
      await Promise.all([plugins.refetch(), installedPlugins.refetch()]);
    },
  });

  useEffect(() => {
    if (store.data?.urls && (!storeDialogOpen || !storeUrlsDirty)) setStoreUrls(store.data.urls);
  }, [store.data, storeDialogOpen, storeUrlsDirty]);

  useEffect(() => {
    if (!storeDialogOpen) return;
    storeDialogCloseRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        closeStoreDialog();
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [closeStoreDialog, storeDialogOpen]);

  const activePlugins = mode === "store" ? plugins : installedPlugins;
  if (scope === "media") {
    if (activePlugins.error && !activePlugins.data) return <AdminPluginsState label={activePlugins.error.message || "插件列表加载失败"} error />;
    if (activePlugins.isPending) return <AdminPluginsState label={mode === "store" ? "正在读取插件商店…" : "正在读取已安装插件…"} />;
  }

  const items = activePlugins.data?.plugins ?? [];
  const auxiliaryLoading = (mode === "store" ? installedPlugins.isPending : plugins.isPending) || store.isPending;
  const auxiliaryError = (mode === "store" ? installedPlugins.error : plugins.error) || store.error;
  const pageToggleError = toggleEnabled.variables?.approveHostApi === undefined ? toggleEnabled.error : null;
  const pageActionError = install.error || uninstall.error || pageToggleError || update.error || checkUpdates.error;
  return (
    <div className="lux-admin-page">
      <header className="lux-admin-page-heading">
        <div><h1>插件库</h1><p>统一管理媒体刮削/通知插件，以及网盘驱动与资源源扩展包。</p></div>
        {scope === "media" ? (
          <div className="lux-admin-plugin-heading-actions">
            <LuxButton tone="secondary" size="compact" type="button" aria-label="检查插件更新" onClick={() => checkUpdates.mutate()} disabled={checkUpdates.isPending}><RefreshCw size={15} /> {checkUpdates.isPending ? "检查中…" : "检查更新"}</LuxButton>
            <LuxButton tone="secondary" size="compact" className="lux-admin-plugin-store-trigger" type="button" aria-label="设置插件商店来源" aria-haspopup="dialog" aria-expanded={storeDialogOpen} onClick={openStoreDialog}><Globe2 size={15} /> 插件商店来源</LuxButton>
          </div>
        ) : null}
      </header>
      <div className="lux-admin-hex-switch" role="tablist" aria-label="插件库分类">
        <button
          type="button"
          role="tab"
          aria-selected={scope === "media"}
          className={scope === "media" ? "lux-admin-hex-switch-btn is-active" : "lux-admin-hex-switch-btn"}
          onClick={() => setScope("media")}
        >
          <Server size={14} aria-hidden="true" />
          <span>媒体插件</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={scope === "hex"}
          className={scope === "hex" ? "lux-admin-hex-switch-btn is-active" : "lux-admin-hex-switch-btn"}
          onClick={() => setScope("hex")}
        >
          <Cloud size={14} aria-hidden="true" />
          <span>云盘与源扩展</span>
        </button>
      </div>
      {scope === "hex" ? (
        <Suspense fallback={<AdminPluginsState label="正在读取云盘与源扩展包…" />}>
          <AdminHexPluginsPanel />
        </Suspense>
      ) : (
        <>
      {auxiliaryLoading ? <p className="lux-admin-muted" role="status">当前列表已加载，正在读取其他插件数据…</p> : null}
      {auxiliaryError ? <p className="lux-error-copy" role="alert">部分插件数据加载失败：{auxiliaryError.message}</p> : null}
      {storeDialogOpen ? (
        <div className="lux-admin-plugin-dialog-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) closeStoreDialog(); }}>
          <section className="lux-admin-plugin-dialog lux-admin-plugin-store-dialog" role="dialog" aria-modal="true" aria-labelledby="plugin-store-source-dialog-title">
            <div className="lux-admin-plugin-dialog-heading">
              <div><h2 id="plugin-store-source-dialog-title">插件商店来源</h2><p className="lux-admin-plugin-dialog-copy">可添加多个插件目录地址；GitHub 仓库地址会自动读取其 main/index.json。</p></div>
              <LuxIconButton className="lux-admin-plugin-dialog-close" ref={storeDialogCloseRef} type="button" aria-label="关闭插件商店来源设置" onClick={closeStoreDialog}><X size={17} /></LuxIconButton>
            </div>
            <form className="lux-admin-plugin-dialog-form" onSubmit={(event) => { event.preventDefault(); submitStoreSources(); }}>
              {store.isPending ? <p className="lux-admin-muted" role="status">正在读取插件商店来源…</p> : null}
              {store.error ? <p className="lux-error-copy" role="alert">插件商店来源加载失败：{store.error.message}</p> : null}
              <div className="lux-admin-plugin-store-source-field">
                <label htmlFor="lux-plugin-store-url">目录地址</label>
                <div className="lux-admin-plugin-store-source-input">
                  <LuxTextField
                    id="lux-plugin-store-url"
                    type="url"
                    value={storeUrlDraft}
                    onChange={(event) => { setStoreUrlDraft(event.target.value); setStoreUrlError(""); updateStore.reset(); }}
                    onKeyDown={(event) => {
                      if (event.key === "Enter") {
                        event.preventDefault();
                        addStoreUrl();
                      }
                    }}
                    placeholder={store.data?.defaultUrl}
                  />
                  <LuxButton tone="secondary" type="button" aria-label="添加插件商店来源" onClick={addStoreUrl}>添加</LuxButton>
                </div>
                <div className="lux-admin-plugin-store-source-tags" aria-live="polite" aria-label="已添加的插件商店地址">
                  {storeUrls.length === 0 ? <span className="lux-admin-plugin-store-source-placeholder">尚未添加来源，保存后将使用默认来源。</span> : storeUrls.map((url, index) => (
                    <span className="lux-admin-plugin-store-source-tag" key={url} title={url}>
                      <span>{url}</span>
                      <button type="button" aria-label={`移除插件商店来源 ${url}`} onClick={() => {
                        setStoreUrlError("");
                        setStoreUrlsDirty(true);
                        updateStore.reset();
                        setStoreUrls((current) => current.filter((_, itemIndex) => itemIndex !== index));
                      }}>
                        <X size={12} aria-hidden="true" />
                      </button>
                    </span>
                  ))}
                </div>
                <small>{storeUrls.length}/{MAX_PLUGIN_STORE_SOURCES} 个来源。回车可直接添加；同一插件 ID 以更高版本为准。</small>
              </div>
              {storeUrlError ? <p className="lux-error-copy" role="alert">{storeUrlError}</p> : null}
              <div className="lux-admin-plugin-dialog-actions">
                <LuxButton tone="secondary" type="button" onClick={closeStoreDialog}>取消</LuxButton>
                <LuxButton tone="primary" type="submit" disabled={updateStore.isPending || store.isPending}>{updateStore.isPending ? "保存中…" : "保存来源"}</LuxButton>
              </div>
              {updateStore.error ? <span className="lux-error-copy" role="alert">{updateStore.error.message}</span> : null}
            </form>
          </section>
        </div>
      ) : null}
      <nav className="lux-admin-plugin-tabs" aria-label="插件库视图">
        <button className={mode === "store" ? "is-active" : ""} type="button" aria-pressed={mode === "store"} onClick={() => setMode("store")}>插件商店<span>{plugins.data?.total ?? plugins.data?.plugins?.length ?? 0}</span></button>
        <button className={mode === "installed" ? "is-active" : ""} type="button" aria-pressed={mode === "installed"} onClick={() => setMode("installed")}>已安装管理<span>{installedPlugins.data?.total ?? installedPlugins.data?.plugins?.length ?? 0}</span></button>
      </nav>
      <section className="lux-admin-plugin-grid" aria-label="可用插件">
        {items.length === 0 ? <div className="lux-admin-empty"><PackageOpen size={24} /><h2>{mode === "store" ? "暂无可用插件" : "还没有已安装插件"}</h2><p>{mode === "store" ? "插件目录为空，请稍后重试。" : "从插件商店安装插件后，会在这里统一配置和管理。"}</p></div> : items.map((plugin) => <PluginCard key={plugin.id} plugin={plugin} installing={install.isPending && install.variables === plugin.id} installedManagement={mode === "installed"} toggling={toggleEnabled.isPending && toggleEnabled.variables?.pluginId === plugin.id} uninstalling={uninstall.isPending && uninstall.variables === plugin.id} updating={update.isPending && update.variables === plugin.id} onInstall={() => install.mutate(plugin.id)} onToggleEnabled={(enabled, approveHostApi) => {
          if (approveHostApi !== undefined) return toggleEnabled.mutateAsync({ pluginId: plugin.id, enabled, approveHostApi });
          toggleEnabled.mutate({ pluginId: plugin.id, enabled });
          return undefined;
        }} onDismissPermissionError={() => {
          if (toggleEnabled.variables?.approveHostApi !== undefined) toggleEnabled.reset();
        }} onUninstall={() => uninstall.mutate(plugin.id)} onUpdate={() => update.mutate(plugin.id)} />)}
      </section>
      {pageActionError ? <p className="lux-error-copy" role="alert">{pageActionError.message}</p> : null}
        </>
      )}
    </div>
  );
}

function AdminPluginsState({ label, error = false }: { label: string; error?: boolean }) {
  return <section className="lux-admin-page-state" role={error ? "alert" : "status"}><h1>{error ? "插件库加载失败" : "正在加载插件库"}</h1><p>{label}</p></section>;
}
