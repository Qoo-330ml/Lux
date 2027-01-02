import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Globe2, PackageOpen, RefreshCw, Upload, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useInRouterContext, useNavigate, useSearchParams } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { AdminHexPluginPackage, AdminPlugin } from "../../lib/api/types";
import "./plugin-library.css";
import { LuxButton, LuxIconButton, LuxTextField } from "../../components/ui";
import { MAX_PLUGIN_STORE_SOURCES, validPluginStoreSource } from "./plugins/configHelpers";
import { HexPackageInstallDialog } from "./plugins/HexPackageInstallDialog";
import { HexPluginCard } from "./plugins/HexPluginCard";
import { PluginCard } from "./plugins/PluginCard";

export { pluginCategoryLabel } from "./plugins/configHelpers";

type UnifiedCategoryFilter = "all" | "media" | "storage" | "source" | "downloader" | "other";

const UNIFIED_CATEGORY_TABS: Array<{ id: UnifiedCategoryFilter; label: string }> = [
  { id: "all", label: "全部" },
  { id: "media", label: "刮削与媒体" },
  { id: "storage", label: "网盘存储" },
  { id: "source", label: "资源源" },
  { id: "downloader", label: "下载器" },
  { id: "other", label: "通知与工具" },
];

function classifyLuxPlugin(plugin: AdminPlugin): Exclude<UnifiedCategoryFilter, "all"> {
  const cat = plugin.category.trim().toUpperCase();
  if (cat === "SCRAPER" || cat === "MEDIA" || cat === "PLAYBACK") return "media";
  return "other";
}

function classifyHexPackage(pkg: AdminHexPluginPackage): Exclude<UnifiedCategoryFilter, "all"> {
  const cat = pkg.category.trim().toLowerCase();
  if (cat === "storage") return "storage";
  if (cat === "source") return "source";
  if (cat === "downloader") return "downloader";
  return "other";
}

export function AdminPluginsPage() {
  const inRouter = useInRouterContext();
  return inRouter ? <AdminPluginsPageWithRouter /> : <AdminPluginsPageStandalone />;
}

function AdminPluginsPageWithRouter() {
  const [searchParams] = useSearchParams();
  const navigate = useNavigate();
  const initialMode: "store" | "installed" = searchParams.get("tab") === "hex" ? "installed" : "store";
  return <AdminPluginsPageInner initialMode={initialMode} onNavigate={(path) => navigate(path)} />;
}

function AdminPluginsPageStandalone() {
  return (
    <AdminPluginsPageInner
      initialMode="store"
      onNavigate={(path) => {
        if (typeof window !== "undefined") window.location.assign(path);
      }}
    />
  );
}

function AdminPluginsPageInner({
  initialMode,
  onNavigate,
}: {
  initialMode: "store" | "installed";
  onNavigate: (path: string) => void;
}) {
  const queryClient = useQueryClient();
  const [mode, setMode] = useState<"store" | "installed">(initialMode);
  const [categoryFilter, setCategoryFilter] = useState<UnifiedCategoryFilter>("all");
  const plugins = useQuery({ queryKey: queryKeys.adminPlugins, queryFn: () => api.adminPlugins() });
  const installedPlugins = useQuery({ queryKey: queryKeys.adminInstalledPlugins, queryFn: () => api.adminInstalledPlugins() });
  const hexPackages = useQuery({
    queryKey: queryKeys.adminHexPluginPackages,
    queryFn: async () => {
      try {
        return await api.adminHexPluginPackages();
      } catch {
        return { packages: [], supports_external_install: false, host: null };
      }
    },
    retry: false,
  });
  const store = useQuery({ queryKey: queryKeys.adminPluginStore, queryFn: () => api.adminPluginStore() });
  const [storeUrls, setStoreUrls] = useState<string[]>([]);
  const [storeUrlsDirty, setStoreUrlsDirty] = useState(false);
  const [storeUrlDraft, setStoreUrlDraft] = useState("");
  const [storeUrlError, setStoreUrlError] = useState("");
  const [storeDialogOpen, setStoreDialogOpen] = useState(false);
  const [hexInstallDialogOpen, setHexInstallDialogOpen] = useState(false);
  const [hexUpdateMap, setHexUpdateMap] = useState<Record<string, { latestVersion: string; hasUpdate: boolean }>>({});
  const [pageNotice, setPageNotice] = useState<string | null>(null);
  const storeDialogCloseRef = useRef<HTMLButtonElement>(null);
  const autoCheckedHexKeysRef = useRef<Set<string>>(new Set());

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
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminHexPluginPackages });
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
    setStoreUrls((current) => (current.includes(source) ? current : [...current, source]));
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
    void queryClient.invalidateQueries({ queryKey: queryKeys.adminPluginUiMounts });
    void queryClient.invalidateQueries({ queryKey: queryKeys.userPluginUiMounts });
    void queryClient.invalidateQueries({ queryKey: queryKeys.publicPluginUiMounts });
    void queryClient.invalidateQueries({ queryKey: queryKeys.adminHexPluginPackages });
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

  const installHex = useMutation({
    mutationFn: (pluginId: string) => api.installAdminHexPlugin(pluginId),
    onSuccess: invalidatePluginDependents,
  });
  const toggleHexEnabled = useMutation({
    mutationFn: ({ pluginId, enabled }: { pluginId: string; enabled: boolean }) =>
      api.updateAdminHexPluginEnabled(pluginId, enabled),
    onSuccess: invalidatePluginDependents,
  });
  const uninstallHex = useMutation({
    mutationFn: ({ pluginId, deleteInstances, deleteState }: { pluginId: string; deleteInstances: boolean; deleteState: boolean }) =>
      api.uninstallAdminHexPlugin(pluginId, { deleteInstances, deleteState }),
    onSuccess: invalidatePluginDependents,
  });
  const upgradeHex = useMutation({
    mutationFn: (pluginId: string) => api.upgradeAdminHexPlugin(pluginId),
    onMutate: () => {
      setPageNotice(null);
    },
    onSuccess: (data, pluginId) => {
      const targetPkg = (hexPackages.data?.packages ?? []).find((pkg) => pkg.id === pluginId);
      const displayName =
        data?.package?.manifest?.display_name || targetPkg?.display_name || targetPkg?.name || pluginId;
      const nextVersion = (
        data?.package?.install_meta?.version ||
        data?.package?.manifest?.version ||
        ""
      ).trim();
      const prevVersion = (data?.previous_version || targetPkg?.version || "").trim();
      if (nextVersion) {
        autoCheckedHexKeysRef.current.add(`${pluginId}@${nextVersion}`);
      }
      setHexUpdateMap((current) => ({
        ...current,
        [pluginId]: {
          latestVersion: nextVersion || current[pluginId]?.latestVersion || "",
          hasUpdate: false,
        },
      }));
      if (nextVersion && prevVersion && nextVersion !== prevVersion) {
        setPageNotice(`已将「${displayName}」从 v${prevVersion} 更新至 v${nextVersion}。`);
      } else if (nextVersion) {
        setPageNotice(`「${displayName}」已更新并确认处于最新版本 v${nextVersion}。`);
      } else {
        setPageNotice(`已更新「${displayName}」。`);
      }
      invalidatePluginDependents();
    },
  });

  const checkUpdates = useMutation({
    mutationFn: async () => {
      const [luxStoreRes, luxInstalledRes, hexRes] = await Promise.all([
        plugins.refetch(),
        installedPlugins.refetch(),
        hexPackages.refetch(),
      ]);
      const upgradableHex = (hexRes.data?.packages ?? []).filter((pkg) => pkg.installed && pkg.can_upgrade);
      const hexCheckResults = await Promise.allSettled(
        upgradableHex.map((pkg) => api.checkAdminHexPluginUpdate(pkg.id)),
      );
      const nextHexUpdates: Record<string, { latestVersion: string; hasUpdate: boolean }> = {};
      let hexUpdateCount = 0;
      let hexFailedCount = 0;
      for (let index = 0; index < hexCheckResults.length; index += 1) {
        const pkg = upgradableHex[index];
        const settled = hexCheckResults[index];
        if (!pkg || !settled) continue;
        if (settled.status === "fulfilled") {
          const hasUpdate = Boolean(settled.value.has_update);
          if (hasUpdate) hexUpdateCount += 1;
          autoCheckedHexKeysRef.current.add(`${pkg.id}@${(pkg.version || "").trim()}`);
          nextHexUpdates[pkg.id] = {
            latestVersion: (settled.value.latest_version || "").trim(),
            hasUpdate,
          };
        } else {
          hexFailedCount += 1;
        }
      }
      const luxPlugins = luxInstalledRes.data?.plugins ?? luxStoreRes.data?.plugins ?? [];
      const luxUpdateCount = luxPlugins.filter((plugin) => !plugin.builtin && plugin.updateAvailable).length;
      return {
        nextHexUpdates,
        totalUpdates: luxUpdateCount + hexUpdateCount,
        hexFailedCount,
      };
    },
    onMutate: () => {
      setPageNotice(null);
    },
    onSuccess: ({ nextHexUpdates, totalUpdates, hexFailedCount }) => {
      setHexUpdateMap(nextHexUpdates);
      if (totalUpdates > 0) {
        setPageNotice(`检查完成，发现 ${totalUpdates} 个可更新插件。`);
      } else if (hexFailedCount > 0) {
        setPageNotice(`检查完成，有 ${hexFailedCount} 个外部扩展包检查更新失败，请检查代理或来源链接。`);
      } else {
        setPageNotice("检查完成，所有已安装插件均为最新版本。");
      }
    },
  });

  useEffect(() => {
    const packages = hexPackages.data?.packages ?? [];
    const pending = packages.filter((pkg) => {
      if (!pkg.installed || !pkg.can_upgrade) return false;
      const key = `${pkg.id}@${(pkg.version || "").trim()}`;
      return !autoCheckedHexKeysRef.current.has(key);
    });
    if (pending.length === 0) return;
    for (const pkg of pending) {
      autoCheckedHexKeysRef.current.add(`${pkg.id}@${(pkg.version || "").trim()}`);
    }
    let cancelled = false;
    void Promise.allSettled(pending.map((pkg) => api.checkAdminHexPluginUpdate(pkg.id))).then((results) => {
      if (cancelled) return;
      const updates: Record<string, { latestVersion: string; hasUpdate: boolean }> = {};
      let hasAny = false;
      for (let index = 0; index < results.length; index += 1) {
        const pkg = pending[index];
        const settled = results[index];
        if (!pkg || !settled) continue;
        if (settled.status === "fulfilled") {
          hasAny = true;
          updates[pkg.id] = {
            latestVersion: (settled.value.latest_version || "").trim(),
            hasUpdate: Boolean(settled.value.has_update),
          };
        } else {
          autoCheckedHexKeysRef.current.delete(`${pkg.id}@${(pkg.version || "").trim()}`);
        }
      }
      if (hasAny) {
        setHexUpdateMap((current) => ({ ...current, ...updates }));
      }
    });
    return () => {
      cancelled = true;
    };
  }, [hexPackages.data]);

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
  const allHexList = useMemo(() => hexPackages.data?.packages ?? [], [hexPackages.data?.packages]);
  const installedHexList = useMemo(
    () => allHexList.filter((pkg) => pkg.installed),
    [allHexList],
  );
  const activeHexList = mode === "store" ? allHexList : installedHexList;
  const activeLuxList = useMemo(
    () => activePlugins.data?.plugins ?? [],
    [activePlugins.data?.plugins],
  );

  const availableCategoryCounts = useMemo(() => {
    const counts: Record<UnifiedCategoryFilter, number> = {
      all: activeLuxList.length + activeHexList.length,
      media: 0,
      storage: 0,
      source: 0,
      downloader: 0,
      other: 0,
    };
    for (const plugin of activeLuxList) {
      counts[classifyLuxPlugin(plugin)] += 1;
    }
    for (const pkg of activeHexList) {
      counts[classifyHexPackage(pkg)] += 1;
    }
    return counts;
  }, [activeLuxList, activeHexList]);

  const visibleCategoryTabs = useMemo(
    () => UNIFIED_CATEGORY_TABS.filter((tab) => tab.id === "all" || availableCategoryCounts[tab.id] > 0),
    [availableCategoryCounts],
  );

  const effectiveCategory: UnifiedCategoryFilter =
    categoryFilter !== "all" && availableCategoryCounts[categoryFilter] === 0 ? "all" : categoryFilter;

  const filteredLuxItems = useMemo(
    () => (effectiveCategory === "all" ? activeLuxList : activeLuxList.filter((plugin) => classifyLuxPlugin(plugin) === effectiveCategory)),
    [activeLuxList, effectiveCategory],
  );
  const filteredHexItems = useMemo(
    () => (effectiveCategory === "all" ? activeHexList : activeHexList.filter((pkg) => classifyHexPackage(pkg) === effectiveCategory)),
    [activeHexList, effectiveCategory],
  );

  if (activePlugins.error && !activePlugins.data) {
    return <AdminPluginsState label={activePlugins.error.message || "插件列表加载失败"} error />;
  }
  if (activePlugins.isPending) {
    return <AdminPluginsState label={mode === "store" ? "正在读取插件商店…" : "正在读取已安装插件…"} />;
  }

  const storeTotal = (plugins.data?.total ?? plugins.data?.plugins?.length ?? 0) + allHexList.length;
  const installedTotal = (installedPlugins.data?.total ?? installedPlugins.data?.plugins?.length ?? 0) + installedHexList.length;
  const auxiliaryLoading = (mode === "store" ? installedPlugins.isPending : plugins.isPending) || store.isPending;
  const auxiliaryError = (mode === "store" ? installedPlugins.error : plugins.error) || store.error;
  const pageToggleError = toggleEnabled.variables?.approveHostApi === undefined ? toggleEnabled.error : null;
  const pageActionError =
    install.error ||
    uninstall.error ||
    pageToggleError ||
    update.error ||
    installHex.error ||
    toggleHexEnabled.error ||
    uninstallHex.error ||
    upgradeHex.error ||
    checkUpdates.error;
  const supportsExternalInstall = Boolean(hexPackages.data?.supports_external_install);
  const hasVisibleCards = filteredLuxItems.length > 0 || filteredHexItems.length > 0;

  return (
    <div className="lux-admin-page">
      <header className="lux-admin-page-heading">
        <div>
          <h1>插件库</h1>
          <p>统一管理媒体刮削、通知、网盘存储、资源源与下载器插件。</p>
        </div>
        <div className="lux-admin-plugin-heading-actions">
          <LuxButton tone="secondary" size="compact" type="button" aria-label="检查插件更新" onClick={() => checkUpdates.mutate()} disabled={checkUpdates.isPending}>
            <RefreshCw size={15} /> {checkUpdates.isPending ? "检查中…" : "检查更新"}
          </LuxButton>
          {supportsExternalInstall ? (
            <LuxButton tone="secondary" size="compact" type="button" aria-label="安装外部扩展包" aria-haspopup="dialog" aria-expanded={hexInstallDialogOpen} onClick={() => setHexInstallDialogOpen(true)}>
              <Upload size={15} /> 安装扩展包
            </LuxButton>
          ) : null}
          <LuxButton tone="secondary" size="compact" className="lux-admin-plugin-store-trigger" type="button" aria-label="设置插件商店来源" aria-haspopup="dialog" aria-expanded={storeDialogOpen} onClick={openStoreDialog}>
            <Globe2 size={15} /> 插件商店来源
          </LuxButton>
        </div>
      </header>

      {auxiliaryLoading ? <p className="lux-admin-muted" role="status">当前列表已加载，正在读取其他插件数据…</p> : null}
      {auxiliaryError ? <p className="lux-error-copy" role="alert">部分插件数据加载失败：{auxiliaryError.message}</p> : null}
      {pageNotice && !pageActionError ? (
        <p className="lux-admin-plugin-feedback" role="status" aria-live="polite">
          {pageNotice}
        </p>
      ) : null}

      {storeDialogOpen ? (
        <div
          className="lux-admin-plugin-dialog-backdrop"
          role="presentation"
          onMouseDown={(event) => {
            if (event.target === event.currentTarget) closeStoreDialog();
          }}
        >
          <section
            className="lux-admin-plugin-dialog lux-admin-plugin-store-dialog"
            role="dialog"
            aria-modal="true"
            aria-labelledby="plugin-store-source-dialog-title"
          >
            <div className="lux-admin-plugin-dialog-heading">
              <div>
                <h2 id="plugin-store-source-dialog-title">插件商店来源</h2>
                <p className="lux-admin-plugin-dialog-copy">可添加多个插件目录地址；GitHub 仓库地址会自动读取其 main/index.json。</p>
              </div>
              <LuxIconButton
                className="lux-admin-plugin-dialog-close"
                ref={storeDialogCloseRef}
                type="button"
                aria-label="关闭插件商店来源设置"
                onClick={closeStoreDialog}
              >
                <X size={17} />
              </LuxIconButton>
            </div>
            <form
              className="lux-admin-plugin-dialog-form"
              onSubmit={(event) => {
                event.preventDefault();
                submitStoreSources();
              }}
            >
              {store.isPending ? <p className="lux-admin-muted" role="status">正在读取插件商店来源…</p> : null}
              {store.error ? <p className="lux-error-copy" role="alert">插件商店来源加载失败：{store.error.message}</p> : null}
              <div className="lux-admin-plugin-store-source-field">
                <label htmlFor="lux-plugin-store-url">目录地址</label>
                <div className="lux-admin-plugin-store-source-input">
                  <LuxTextField
                    id="lux-plugin-store-url"
                    type="url"
                    value={storeUrlDraft}
                    onChange={(event) => {
                      setStoreUrlDraft(event.target.value);
                      setStoreUrlError("");
                      updateStore.reset();
                    }}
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
                  {storeUrls.length === 0 ? (
                    <span className="lux-admin-plugin-store-source-placeholder">尚未添加来源，保存后将使用默认来源。</span>
                  ) : (
                    storeUrls.map((url, index) => (
                      <span className="lux-admin-plugin-store-source-tag" key={url} title={url}>
                        <span>{url}</span>
                        <button
                          type="button"
                          aria-label={`移除插件商店来源 ${url}`}
                          onClick={() => {
                            setStoreUrlError("");
                            setStoreUrlsDirty(true);
                            updateStore.reset();
                            setStoreUrls((current) => current.filter((_, itemIndex) => itemIndex !== index));
                          }}
                        >
                          <X size={12} aria-hidden="true" />
                        </button>
                      </span>
                    ))
                  )}
                </div>
                <small>{storeUrls.length}/{MAX_PLUGIN_STORE_SOURCES} 个来源。回车可直接添加；同一插件 ID 以更高版本为准。</small>
              </div>
              {storeUrlError ? <p className="lux-error-copy" role="alert">{storeUrlError}</p> : null}
              <div className="lux-admin-plugin-dialog-actions">
                <LuxButton tone="secondary" type="button" onClick={closeStoreDialog}>取消</LuxButton>
                <LuxButton tone="primary" type="submit" disabled={updateStore.isPending || store.isPending}>
                  {updateStore.isPending ? "保存中…" : "保存来源"}
                </LuxButton>
              </div>
              {updateStore.error ? <span className="lux-error-copy" role="alert">{updateStore.error.message}</span> : null}
            </form>
          </section>
        </div>
      ) : null}

      <HexPackageInstallDialog
        open={hexInstallDialogOpen}
        platform={hexPackages.data?.host?.platform}
        onClose={() => setHexInstallDialogOpen(false)}
        onInstalled={invalidatePluginDependents}
      />

      <div className="lux-admin-plugin-toolbar">
        <nav className="lux-admin-plugin-tabs" aria-label="插件库视图">
          <button
            className={mode === "store" ? "is-active" : ""}
            type="button"
            aria-pressed={mode === "store"}
            onClick={() => setMode("store")}
          >
            插件商店<span>{storeTotal}</span>
          </button>
          <button
            className={mode === "installed" ? "is-active" : ""}
            type="button"
            aria-pressed={mode === "installed"}
            onClick={() => setMode("installed")}
          >
            已安装管理<span>{installedTotal}</span>
          </button>
        </nav>

        {visibleCategoryTabs.length > 2 ? (
          <div className="lux-admin-plugin-categories" role="tablist" aria-label="插件分类筛选">
            {visibleCategoryTabs.map((tab) => (
              <button
                key={tab.id}
                type="button"
                role="tab"
                aria-selected={effectiveCategory === tab.id}
                className={effectiveCategory === tab.id ? "is-active" : ""}
                onClick={() => setCategoryFilter(tab.id)}
              >
                <span>{tab.label}</span>
                <small>{availableCategoryCounts[tab.id]}</small>
              </button>
            ))}
          </div>
        ) : null}
      </div>

      <section className="lux-admin-plugin-grid" aria-label="可用插件">
        {!hasVisibleCards ? (
          <div className="lux-admin-empty">
            <PackageOpen size={24} />
            <h2>{mode === "store" ? "暂无可用插件" : "还没有已安装插件"}</h2>
            <p>
              {mode === "store"
                ? "当前分类下暂无插件，可切换分类或稍后重试。"
                : "从插件商店安装插件后，会在这里统一配置和管理。"}
            </p>
          </div>
        ) : (
          <>
            {filteredLuxItems.map((plugin) => (
              <PluginCard
                key={plugin.id}
                plugin={plugin}
                installing={install.isPending && install.variables === plugin.id}
                installedManagement={mode === "installed"}
                toggling={toggleEnabled.isPending && toggleEnabled.variables?.pluginId === plugin.id}
                uninstalling={uninstall.isPending && uninstall.variables === plugin.id}
                updating={update.isPending && update.variables === plugin.id}
                onInstall={() => install.mutate(plugin.id)}
                onToggleEnabled={(enabled, approveHostApi) => {
                  if (approveHostApi !== undefined) {
                    return toggleEnabled.mutateAsync({ pluginId: plugin.id, enabled, approveHostApi });
                  }
                  toggleEnabled.mutate({ pluginId: plugin.id, enabled });
                  return undefined;
                }}
                onDismissPermissionError={() => {
                  if (toggleEnabled.variables?.approveHostApi !== undefined) toggleEnabled.reset();
                }}
                onUninstall={() => uninstall.mutate(plugin.id)}
                onUpdate={() => update.mutate(plugin.id)}
              />
            ))}
            {filteredHexItems.map((pkg) => (
              <HexPluginCard
                key={`hex:${pkg.id}`}
                pkg={pkg}
                installedManagement={mode === "installed"}
                installing={installHex.isPending && installHex.variables === pkg.id}
                toggling={toggleHexEnabled.isPending && toggleHexEnabled.variables?.pluginId === pkg.id}
                uninstalling={uninstallHex.isPending && uninstallHex.variables?.pluginId === pkg.id}
                upgrading={upgradeHex.isPending && upgradeHex.variables === pkg.id}
                updateInfo={hexUpdateMap[pkg.id]}
                onInstall={() => installHex.mutate(pkg.id)}
                onToggleEnabled={(enabled) => toggleHexEnabled.mutate({ pluginId: pkg.id, enabled })}
                onConfigure={onNavigate}
                onUninstall={({ deleteInstances, deleteState }) =>
                  uninstallHex.mutate({ pluginId: pkg.id, deleteInstances, deleteState })
                }
                onUpgrade={() => upgradeHex.mutate(pkg.id)}
              />
            ))}
          </>
        )}
      </section>
      {pageActionError ? <p className="lux-error-copy" role="alert">{pageActionError.message}</p> : null}
    </div>
  );
}

function AdminPluginsState({ label, error = false }: { label: string; error?: boolean }) {
  return (
    <section className="lux-admin-page-state" role={error ? "alert" : "status"}>
      <h1>{error ? "插件库加载失败" : "正在加载插件库"}</h1>
      <p>{label}</p>
    </section>
  );
}
