import { CheckCircle2, Compass, Download, HardDrive, PackageOpen, RefreshCw, Settings2, Trash2 } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import type { AdminHexPluginPackage } from "../../../lib/api/types";
import { LuxButton } from "../../../components/ui";
import { pluginEditionBadge } from "./configHelpers";

export function hexPluginCategoryLabel(category: string): string {
  const normalized = category.trim().toLowerCase();
  if (normalized === "storage") return "网盘存储";
  if (normalized === "source") return "资源源";
  if (normalized === "downloader") return "下载器";
  return category || "扩展";
}

export function hexPluginConfigRoute(pkg: Pick<AdminHexPluginPackage, "id" | "category">): string {
  const id = pkg.id.trim().toLowerCase();
  const category = pkg.category.trim().toLowerCase();
  if (id === "115") return "/admin/cloud?tab=115";
  if (category === "storage") return "/admin/cloud?tab=storages";
  if (category === "source") return "/admin/sources?tab=sources";
  if (category === "downloader") return "/admin/cloud?tab=downloaders&dlTab=config";
  return "/admin/cloud";
}

function HexCategoryIcon({ category }: { category: string }) {
  const normalized = category.trim().toLowerCase();
  if (normalized === "storage") return <HardDrive size={22} />;
  if (normalized === "source") return <Compass size={22} />;
  if (normalized === "downloader") return <Download size={22} />;
  return <PackageOpen size={22} />;
}

export function HexPluginCard({
  pkg,
  installedManagement,
  installing,
  toggling,
  uninstalling,
  upgrading,
  updateInfo,
  onInstall,
  onToggleEnabled,
  onConfigure,
  onUninstall,
  onUpgrade,
}: {
  pkg: AdminHexPluginPackage;
  installedManagement: boolean;
  installing: boolean;
  toggling: boolean;
  uninstalling: boolean;
  upgrading: boolean;
  updateInfo?: { latestVersion: string; hasUpdate: boolean };
  onInstall: () => void;
  onToggleEnabled: (enabled: boolean) => void;
  onConfigure: (route: string) => void;
  onUninstall: (options: { deleteInstances: boolean; deleteState: boolean }) => void;
  onUpgrade: () => void;
}) {
  const [uninstallDialogOpen, setUninstallDialogOpen] = useState(false);
  const [deleteInstances, setDeleteInstances] = useState(false);
  const [deleteState, setDeleteState] = useState(false);
  const uninstallCancelRef = useRef<HTMLButtonElement>(null);
  const uninstallTriggerRef = useRef<HTMLButtonElement>(null);

  const displayName = pkg.display_name || pkg.name || pkg.id;
  const isBuiltin = pkg.builtin === true;
  const isExternal = pkg.source === "external" || pkg.source === "override";
  const editionBadge = pluginEditionBadge(pkg.compatible_editions?.length ? pkg.compatible_editions : ["lux-hexgate"]);
  const canUninstall = pkg.removable === true && (!isBuiltin || pkg.source === "override");
  const currentVersion = (pkg.version || "").trim();
  const latestVersion = (updateInfo?.latestVersion || "").trim();
  const hasAvailableUpdate = Boolean(
    pkg.can_upgrade &&
      updateInfo?.hasUpdate &&
      (!latestVersion || !currentVersion || latestVersion !== currentVersion),
  );
  const configRoute = hexPluginConfigRoute(pkg);

  const closeUninstallDialog = useCallback(() => {
    setUninstallDialogOpen(false);
    setDeleteInstances(false);
    setDeleteState(false);
    uninstallTriggerRef.current?.focus();
  }, []);

  useEffect(() => {
    if (!pkg.installed || uninstalling) {
      setUninstallDialogOpen(false);
    }
  }, [pkg.installed, uninstalling]);

  useEffect(() => {
    if (!uninstallDialogOpen) return;
    uninstallCancelRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !event.defaultPrevented) {
        event.preventDefault();
        closeUninstallDialog();
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [closeUninstallDialog, uninstallDialogOpen]);

  const portalTarget = typeof document !== "undefined" ? document.body : null;
  const switchLabel = !pkg.configured
    ? "待配置"
    : pkg.enabled
      ? "已启用"
      : "已禁用";
  const showUpdateAction = pkg.installed && (hasAvailableUpdate || upgrading);
  const showUninstallAction = installedManagement && pkg.installed && canUninstall;
  const showFooter = pkg.installed;

  return (
    <article className="lux-admin-plugin-card" data-plugin-origin="hex" data-plugin-id={pkg.id}>
      <header className="lux-admin-plugin-header">
        <div className="lux-admin-plugin-identity">
          <div className="lux-admin-plugin-icon" aria-hidden="true">
            <HexCategoryIcon category={pkg.category} />
          </div>
          <div className="lux-admin-plugin-heading-line">
            <h2 title={displayName}>{displayName}</h2>
            <span className="lux-admin-plugin-version">
              {pkg.version ? `v${pkg.version}` : "版本未知"}
              {updateInfo?.hasUpdate && updateInfo.latestVersion && updateInfo.latestVersion !== pkg.version
                ? ` · 最新 v${updateInfo.latestVersion}`
                : ""}
            </span>
          </div>
        </div>
        <div className="lux-admin-plugin-header-control">
          {installedManagement && pkg.installed ? (
            <button
              className={`lux-admin-plugin-enable-switch${pkg.enabled ? " is-enabled" : ""}`}
              type="button"
              role="switch"
              aria-checked={pkg.enabled}
              aria-label={
                !pkg.configured
                  ? `${displayName} 需先配置后再启用`
                  : `${pkg.enabled ? "禁用" : "启用"} ${displayName}`
              }
              title={!pkg.configured ? "请先点击「配置」添加有效实例，保存后自动启用" : undefined}
              disabled={toggling || uninstalling || !pkg.configured}
              onClick={() => onToggleEnabled(!pkg.enabled)}
            >
              <span className="lux-admin-plugin-enable-switch-track" aria-hidden="true"><span /></span>
              <span>{switchLabel}</span>
            </button>
          ) : pkg.installed ? (
            <span
              className="lux-admin-plugin-install-status is-installed"
              role="status"
              aria-label={isBuiltin ? "插件状态：内置" : "插件状态：已安装"}
            >
              <CheckCircle2 size={14} /> {isBuiltin ? "内置" : "已安装"}
            </span>
          ) : (
            <button
              className="lux-admin-plugin-install-status is-install"
              type="button"
              aria-label={`安装 ${displayName}`}
              disabled={installing}
              onClick={onInstall}
            >
              <Download size={14} /> {installing ? "安装中…" : "安装"}
            </button>
          )}
        </div>
      </header>

      <div className="lux-admin-plugin-content">
        <p title={pkg.description}>{pkg.description || `管理 ${displayName} 连接与实例配置。`}</p>
        <div className="lux-admin-plugin-meta" aria-label="插件版本和分类">
          <span className="lux-admin-plugin-category">{hexPluginCategoryLabel(pkg.category)}</span>
          <span className={`lux-admin-plugin-edition-badge is-${editionBadge.tone}`} title={editionBadge.title}>
            {editionBadge.label}
          </span>
          {isBuiltin ? <span className="lux-admin-plugin-builtin-badge">内置</span> : null}
          {isExternal ? (
            <span className="lux-admin-plugin-api-badge">
              {pkg.source === "override" ? "外置覆盖" : "外置"}
            </span>
          ) : null}
          {pkg.installed && !pkg.configured ? (
            <span className="lux-admin-plugin-pending-badge">待配置</span>
          ) : null}
          {pkg.installed && pkg.configured ? (
            <span className="lux-admin-plugin-config-count">已配置 {pkg.instance_count} 项</span>
          ) : null}
        </div>
      </div>

      {showFooter ? (
        <footer className="lux-admin-plugin-actions">
          {showUninstallAction ? (
            <div className="lux-admin-plugin-actions-secondary">
              <button
                ref={uninstallTriggerRef}
                className="lux-admin-plugin-uninstall-button"
                type="button"
                aria-label={`卸载 ${displayName}`}
                disabled={uninstalling}
                onClick={() => setUninstallDialogOpen(true)}
              >
                <Trash2 size={14} /> {pkg.has_builtin_fallback ? "回退" : "卸载"}
              </button>
            </div>
          ) : null}
          <div className="lux-admin-plugin-actions-primary">
            {showUpdateAction ? (
              <LuxButton
                tone="secondary"
                className="lux-admin-plugin-update-button"
                type="button"
                aria-label={`更新插件 ${displayName}`}
                disabled={upgrading || uninstalling}
                onClick={onUpgrade}
              >
                <RefreshCw size={14} />{" "}
                {upgrading
                  ? "更新中…"
                  : updateInfo?.latestVersion
                    ? `更新至 v${updateInfo.latestVersion}`
                    : "更新插件"}
              </LuxButton>
            ) : null}
            <button
              className="lux-admin-plugin-config-button is-primary"
              type="button"
              aria-label={`配置 ${displayName}`}
              onClick={() => onConfigure(configRoute)}
            >
              <Settings2 size={14} /> 配置
            </button>
          </div>
        </footer>
      ) : null}

      {canUninstall && uninstallDialogOpen && portalTarget ? createPortal(
        <div
          className="lux-admin-plugin-dialog-backdrop"
          role="presentation"
          onMouseDown={(event) => {
            if (event.target === event.currentTarget) closeUninstallDialog();
          }}
        >
          <section
            className="lux-admin-plugin-dialog lux-admin-plugin-uninstall-dialog"
            role="alertdialog"
            aria-modal="true"
            aria-labelledby={`hex-plugin-uninstall-title-${pkg.id}`}
          >
            <div className="lux-admin-plugin-dialog-heading">
              <div>
                <h2 id={`hex-plugin-uninstall-title-${pkg.id}`}>
                  {pkg.has_builtin_fallback ? "移除外置覆盖并回退内置" : "卸载插件"}
                </h2>
                <p className="lux-admin-plugin-dialog-copy">
                  {pkg.has_builtin_fallback
                    ? `确定移除「${displayName}」的外置安装包并切回内置版本吗？`
                    : `确定要卸载「${displayName}」吗？卸载后将停止其运行时实例并移回插件商店，随时可重新安装。`}
                </p>
              </div>
            </div>
            <div className="lux-admin-plugin-uninstall-options">
              {pkg.instance_count > 0 ? (
                <label className="lux-admin-plugin-checkbox-row">
                  <input
                    type="checkbox"
                    checked={deleteInstances}
                    onChange={(event) => setDeleteInstances(event.target.checked)}
                  />
                  <span>同时删除关联的 {pkg.instance_count} 个实例配置</span>
                </label>
              ) : null}
              {isExternal ? (
                <label className="lux-admin-plugin-checkbox-row">
                  <input
                    type="checkbox"
                    checked={deleteState}
                    onChange={(event) => setDeleteState(event.target.checked)}
                  />
                  <span>同时清理插件运行状态与本地缓存</span>
                </label>
              ) : null}
            </div>
            <div className="lux-admin-plugin-dialog-actions">
              <LuxButton tone="secondary" ref={uninstallCancelRef} type="button" onClick={closeUninstallDialog}>
                取消
              </LuxButton>
              <LuxButton
                tone="danger"
                className="lux-admin-plugin-uninstall-confirm"
                type="button"
                aria-label={`确认卸载 ${displayName}`}
                disabled={uninstalling}
                onClick={() => {
                  setUninstallDialogOpen(false);
                  onUninstall({ deleteInstances, deleteState });
                }}
              >
                {uninstalling ? "卸载中…" : pkg.has_builtin_fallback ? "确认回退" : "确认卸载"}
              </LuxButton>
            </div>
          </section>
        </div>,
        portalTarget,
      ) : null}
    </article>
  );
}
