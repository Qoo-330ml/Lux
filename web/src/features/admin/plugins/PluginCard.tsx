import { CheckCircle2, Download, LayoutPanelTop, RefreshCw, Settings2, ShieldAlert, Terminal, Trash2, X } from "lucide-react";
import { lazy, Suspense, useCallback, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Link } from "react-router-dom";
import type { AdminPlugin } from "../../../lib/api/types";
import { LuxButton, LuxIconButton } from "../../../components/ui";
import { pluginCategoryLabel, pluginEditionBadge } from "./configHelpers";
import { LuxPluginIcon } from "./PluginIcon";
import { adminPluginMountRoute } from "../../plugins/plugin-mount-url";

const EmbyMigrationPluginConfig = lazy(() =>
  import("../EmbyMigrationPluginConfig").then(({ EmbyMigrationPluginConfig }) => ({ default: EmbyMigrationPluginConfig })),
);
const PluginConfigForm = lazy(() =>
  import("./PluginConfigForm").then(({ PluginConfigForm }) => ({ default: PluginConfigForm })),
);
const PluginDiagnosticsDialog = lazy(() =>
  import("./PluginDiagnosticsDialog").then(({ PluginDiagnosticsDialog }) => ({ default: PluginDiagnosticsDialog })),
);
const PluginPermissionApprovalDialog = lazy(() =>
  import("./PluginPermissionApprovalDialog").then(({ PluginPermissionApprovalDialog }) => ({ default: PluginPermissionApprovalDialog })),
);
const PluginWorkbenchDialog = lazy(() =>
  import("./PluginWorkbenchDialog").then(({ PluginWorkbenchDialog }) => ({ default: PluginWorkbenchDialog })),
);

let pluginDialogScrollLockCount = 0;
let savedPluginDialogBodyOverflow: string | null = null;

function lockPluginDialogBodyScroll() {
  if (typeof document === "undefined") return;
  if (pluginDialogScrollLockCount === 0) {
    savedPluginDialogBodyOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
  }
  pluginDialogScrollLockCount += 1;
}

function unlockPluginDialogBodyScroll() {
  if (typeof document === "undefined" || pluginDialogScrollLockCount === 0) return;
  pluginDialogScrollLockCount -= 1;
  if (pluginDialogScrollLockCount === 0) {
    document.body.style.overflow = savedPluginDialogBodyOverflow ?? "";
    savedPluginDialogBodyOverflow = null;
  }
}

export function PluginCard({ plugin, installing, installedManagement, toggling, uninstalling, updating, onInstall, onToggleEnabled, onUninstall, onUpdate, onDismissPermissionError }: {
  plugin: AdminPlugin;
  installing: boolean;
  installedManagement: boolean;
  toggling: boolean;
  uninstalling: boolean;
  updating: boolean;
  onInstall: () => void;
  onToggleEnabled: (enabled: boolean, approveHostApi?: string[]) => Promise<unknown> | void;
  onUninstall: () => void;
  onUpdate: () => void;
  onDismissPermissionError?: () => void;
}) {
  const [open, setOpen] = useState(false);
  const [uninstallDialogOpen, setUninstallDialogOpen] = useState(false);
  const [permissionDialogOpen, setPermissionDialogOpen] = useState(false);
  const [permissionSubmitting, setPermissionSubmitting] = useState(false);
  const [permissionError, setPermissionError] = useState<string | null>(null);
  const [diagnosticsOpen, setDiagnosticsOpen] = useState(false);
  const [workbenchOpen, setWorkbenchOpen] = useState(false);
  const closeRef = useRef<HTMLButtonElement>(null);
  const uninstallCancelRef = useRef<HTMLButtonElement>(null);
  const configTriggerRef = useRef<HTMLButtonElement>(null);
  const uninstallTriggerRef = useRef<HTMLButtonElement>(null);
  const diagnosticsTriggerRef = useRef<HTMLButtonElement>(null);
  const workbenchTriggerRef = useRef<HTMLButtonElement>(null);
  const enableSwitchRef = useRef<HTMLButtonElement>(null);
  const isBuiltin = plugin.builtin === true;
  const isIncompatible = !plugin.installed && (plugin.compatible === false || plugin.unavailableReason === "INCOMPATIBLE_EDITION");
  const editionBadge = pluginEditionBadge(plugin.compatibleEditions);
  const canUninstall = !isBuiltin && plugin.uninstallable !== false;
  const isEmbyMigration = plugin.capabilities?.includes("migration.emby") === true;
  const isNotification = plugin.category.trim().toUpperCase() === "NOTIFICATION" || plugin.capabilities?.includes("notification.send") === true;
  const canConfigure = plugin.installed && plugin.configurable && !isNotification && plugin.configFields.length > 0;
  const hasUiPanel = plugin.hasUiPanel === true || plugin.capabilities?.includes("ui.panel") === true;
  const canOpenWorkbench = plugin.installed && plugin.enabled && hasUiPanel;
  // Plugins that declare an `admin_nav` mount live inside the Lux console itself, so the card
  // links there instead of opening the modal workbench.
  const consoleMount = canOpenWorkbench
    ? plugin.uiMounts?.find((mount) => mount.placement === "admin_nav")
    : undefined;
  const consoleRoute = consoleMount ? adminPluginMountRoute(plugin.id, consoleMount.id) : null;
  const configDialogOpen = open && canConfigure;
  const approvalSubmitting = toggling || permissionSubmitting;
  const toggleBlockedByProvider = plugin.unavailableReason === "OTHER_IP_LOCATION_PLUGIN_INSTALLED";
  const declaredHostApi = plugin.permissions?.hostApi ?? [];
  const needsApproval = Boolean(plugin.requiresPermissionApproval && declaredHostApi.length > 0);
  const closeDialog = useCallback(() => {
    setOpen(false);
    configTriggerRef.current?.focus();
  }, []);
  const closeUninstallDialog = useCallback(() => {
    setUninstallDialogOpen(false);
    uninstallTriggerRef.current?.focus();
  }, []);
  const closePermissionDialog = useCallback(() => {
    if (approvalSubmitting) return;
    setPermissionError(null);
    setPermissionDialogOpen(false);
    onDismissPermissionError?.();
    enableSwitchRef.current?.focus();
  }, [approvalSubmitting, onDismissPermissionError]);
  const closeDiagnosticsDialog = useCallback(() => {
    setDiagnosticsOpen(false);
    diagnosticsTriggerRef.current?.focus();
  }, []);
  const closeWorkbenchDialog = useCallback(() => {
    setWorkbenchOpen(false);
    workbenchTriggerRef.current?.focus();
  }, []);

  useEffect(() => {
    if (!plugin.installed || uninstalling) {
      setOpen(false);
      setDiagnosticsOpen(false);
      setWorkbenchOpen(false);
      setPermissionDialogOpen(false);
      setPermissionSubmitting(false);
      setPermissionError(null);
    }
  }, [plugin.installed, uninstalling]);

  useEffect(() => {
    if (!canOpenWorkbench) {
      setWorkbenchOpen(false);
    }
  }, [canOpenWorkbench]);

  useEffect(() => {
    if (!configDialogOpen) return;
    lockPluginDialogBodyScroll();
    closeRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !event.defaultPrevented) {
        event.preventDefault();
        closeDialog();
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      unlockPluginDialogBodyScroll();
      document.removeEventListener("keydown", closeOnEscape);
    };
  }, [closeDialog, configDialogOpen]);

  useEffect(() => {
    if (!uninstallDialogOpen) return;
    lockPluginDialogBodyScroll();
    uninstallCancelRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !event.defaultPrevented) {
        event.preventDefault();
        closeUninstallDialog();
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      unlockPluginDialogBodyScroll();
      document.removeEventListener("keydown", closeOnEscape);
    };
  }, [closeUninstallDialog, uninstallDialogOpen]);

  useEffect(() => {
    if (!permissionDialogOpen) return;
    lockPluginDialogBodyScroll();
    return () => unlockPluginDialogBodyScroll();
  }, [permissionDialogOpen]);

  useEffect(() => {
    if (!diagnosticsOpen || !plugin.installed) return;
    lockPluginDialogBodyScroll();
    return () => unlockPluginDialogBodyScroll();
  }, [diagnosticsOpen, plugin.installed]);

  useEffect(() => {
    if (!workbenchOpen || !canOpenWorkbench) return;
    lockPluginDialogBodyScroll();
    return () => unlockPluginDialogBodyScroll();
  }, [workbenchOpen, canOpenWorkbench]);

  const portalTarget = typeof document !== "undefined" ? document.body : null;
  const showUpdateAction = plugin.installed && !isBuiltin && plugin.updateAvailable;
  const showSecondaryActions = installedManagement && plugin.installed;
  const showPrimaryActions = showUpdateAction || canConfigure;
  const showFooter = showSecondaryActions || showPrimaryActions;

  return (
    <article className="lux-admin-plugin-card">
      <header className="lux-admin-plugin-header">
        <div className="lux-admin-plugin-identity">
          <LuxPluginIcon plugin={plugin} />
          <div className="lux-admin-plugin-heading-line">
            <h2 title={plugin.name}>{plugin.name}</h2>
            <span className="lux-admin-plugin-version">
              {plugin.version ? `v${plugin.version}` : "版本未知"}
              {!isBuiltin && plugin.latestVersion && plugin.latestVersion !== plugin.version ? ` · 最新 v${plugin.latestVersion}` : ""}
            </span>
          </div>
        </div>
        <div className="lux-admin-plugin-header-control">
          {installedManagement && plugin.installed ? (
            <button
              ref={enableSwitchRef}
              className={`lux-admin-plugin-enable-switch${plugin.enabled ? " is-enabled" : ""}`}
              type="button"
              role="switch"
              aria-checked={plugin.enabled}
              aria-label={toggleBlockedByProvider ? `由其他插件停用 ${plugin.name}` : `${plugin.enabled ? "禁用" : "启用"} ${plugin.name}`}
              disabled={toggling || uninstalling || toggleBlockedByProvider}
              onClick={() => {
                if (!plugin.enabled && needsApproval) {
                  setPermissionError(null);
                  setPermissionDialogOpen(true);
                } else {
                  void onToggleEnabled(!plugin.enabled);
                }
              }}
            >
              <span className="lux-admin-plugin-enable-switch-track" aria-hidden="true"><span /></span>
              <span>{plugin.enabled ? "已启用" : "已禁用"}</span>
            </button>
          ) : plugin.installed ? (
            <span className="lux-admin-plugin-install-status is-installed" role="status" aria-label={isBuiltin ? "插件状态：内置" : "插件状态：已安装"}>
              <CheckCircle2 size={14} /> {isBuiltin ? "内置" : "已安装"}
            </span>
          ) : isIncompatible ? (
            <button
              className="lux-admin-plugin-install-status is-incompatible"
              type="button"
              aria-label={`${plugin.name} 与当前版本不兼容`}
              title={editionBadge.title}
              disabled
            >
              当前版本不适用
            </button>
          ) : (
            <button className="lux-admin-plugin-install-status is-install" type="button" aria-label={`安装 ${plugin.name}`} disabled={installing} onClick={onInstall}>
              <Download size={14} /> {installing ? "安装中…" : "安装"}
            </button>
          )}
        </div>
      </header>

      <div className="lux-admin-plugin-content">
        <p title={plugin.description}>{plugin.description}</p>
        <div className="lux-admin-plugin-meta" aria-label="插件版本和分类">
          <span className="lux-admin-plugin-category">{pluginCategoryLabel(plugin.category)}</span>
          <span className={`lux-admin-plugin-edition-badge is-${editionBadge.tone}`} title={editionBadge.title}>{editionBadge.label}</span>
          {isBuiltin ? <span className="lux-admin-plugin-builtin-badge">内置</span> : null}
          {plugin.apiVersion && plugin.apiVersion >= 2 ? <span className="lux-admin-plugin-api-badge">v{plugin.apiVersion}</span> : null}
          {needsApproval ? <span className="lux-admin-plugin-approval-badge"><ShieldAlert size={11} aria-hidden="true" /> 待确认权限</span> : null}
        </div>
      </div>

      {showFooter ? (
        <footer className="lux-admin-plugin-actions">
          {showSecondaryActions ? (
            <div className="lux-admin-plugin-actions-secondary">
              {canUninstall ? <button ref={uninstallTriggerRef} className="lux-admin-plugin-uninstall-button" type="button" aria-label={`卸载 ${plugin.name}`} disabled={uninstalling} onClick={() => setUninstallDialogOpen(true)}><Trash2 size={14} /> 卸载</button> : null}
              <button ref={diagnosticsTriggerRef} className="lux-admin-plugin-config-button" type="button" aria-label={`查看 ${plugin.name} 日志`} onClick={() => setDiagnosticsOpen(true)}><Terminal size={14} /> 日志</button>
              {consoleRoute ? (
                <Link
                  className="lux-admin-plugin-config-button"
                  to={consoleRoute}
                  aria-label={`在控制台打开 ${plugin.name}`}
                >
                  <LayoutPanelTop size={14} /> 控制台打开
                </Link>
              ) : canOpenWorkbench ? (
                <button
                  ref={workbenchTriggerRef}
                  className="lux-admin-plugin-config-button"
                  type="button"
                  aria-label={`打开 ${plugin.name} 工作台`}
                  onClick={() => setWorkbenchOpen(true)}
                >
                  <LayoutPanelTop size={14} /> 工作台
                </button>
              ) : null}
            </div>
          ) : null}
          {showPrimaryActions ? (
            <div className="lux-admin-plugin-actions-primary">
              {showUpdateAction ? (
                <LuxButton tone="secondary" className="lux-admin-plugin-update-button" type="button" aria-label={`更新插件 ${plugin.name}`} disabled={updating || uninstalling} onClick={onUpdate}>
                  <RefreshCw size={14} /> {updating ? "更新中…" : "更新插件"}
                </LuxButton>
              ) : null}
              {canConfigure ? (
                <button ref={configTriggerRef} className="lux-admin-plugin-config-button is-primary" type="button" aria-label={`配置 ${plugin.name}`} onClick={() => setOpen(true)}>
                  <Settings2 size={14} /> 配置
                </button>
              ) : null}
            </div>
          ) : null}
        </footer>
      ) : null}
      {configDialogOpen && portalTarget ? createPortal(
        <div className="lux-admin-plugin-dialog-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) closeDialog(); }}>
          <section className={`lux-admin-plugin-dialog${isEmbyMigration ? " lux-admin-plugin-migration-dialog" : ""}`} role="dialog" aria-modal="true" aria-labelledby={`plugin-config-title-${plugin.id}`}>
            <div className="lux-admin-plugin-dialog-heading">
              <div><h2 id={`plugin-config-title-${plugin.id}`}>{plugin.name}</h2></div>
              <LuxIconButton className="lux-admin-plugin-dialog-close" ref={closeRef} type="button" aria-label={`关闭 ${plugin.name}配置`} onClick={closeDialog}><X size={17} /></LuxIconButton>
            </div>
            <Suspense fallback={<div className="lux-admin-muted" role="status">正在加载配置…</div>}>
              {isEmbyMigration ? <EmbyMigrationPluginConfig plugin={plugin} /> : <PluginConfigForm key={plugin.id} plugin={plugin} onClose={closeDialog} />}
            </Suspense>
          </section>
        </div>,
        portalTarget,
      ) : null}
      {canUninstall && uninstallDialogOpen && portalTarget ? createPortal(
        <div className="lux-admin-plugin-dialog-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) closeUninstallDialog(); }}>
          <section className="lux-admin-plugin-dialog lux-admin-plugin-uninstall-dialog" role="alertdialog" aria-modal="true" aria-labelledby={`plugin-uninstall-title-${plugin.id}`}>
            <div className="lux-admin-plugin-dialog-heading">
              <div><h2 id={`plugin-uninstall-title-${plugin.id}`}>卸载插件</h2><p className="lux-admin-plugin-dialog-copy">确定要卸载 {plugin.name}吗？这会停止插件并移除已安装的插件包。</p></div>
            </div>
            <div className="lux-admin-plugin-dialog-actions">
              <LuxButton tone="secondary" ref={uninstallCancelRef} type="button" onClick={closeUninstallDialog}>取消</LuxButton>
              <LuxButton tone="danger" className="lux-admin-plugin-uninstall-confirm" type="button" aria-label={`确认卸载 ${plugin.name}`} disabled={uninstalling} onClick={() => { setUninstallDialogOpen(false); setOpen(false); setDiagnosticsOpen(false); setWorkbenchOpen(false); setPermissionDialogOpen(false); setPermissionError(null); onUninstall(); }}>{uninstalling ? "卸载中…" : "确认卸载"}</LuxButton>
            </div>
          </section>
        </div>,
        portalTarget,
      ) : null}
      {permissionDialogOpen && portalTarget ? createPortal(
        <Suspense fallback={null}>
          <PluginPermissionApprovalDialog
            plugin={plugin}
            submitting={approvalSubmitting}
            error={permissionError}
            onCancel={closePermissionDialog}
            onApprove={(approvedHostApi) => {
              if (approvalSubmitting) return;
              setPermissionError(null);
              const result = onToggleEnabled(true, approvedHostApi);
              if (result && typeof (result as Promise<unknown>).then === "function") {
                setPermissionSubmitting(true);
                void (result as Promise<unknown>).then(
                  () => {
                    setPermissionSubmitting(false);
                    setPermissionDialogOpen(false);
                  },
                  (error: unknown) => {
                    setPermissionSubmitting(false);
                    setPermissionError(error instanceof Error ? error.message : "启用插件失败");
                  },
                );
              } else {
                setPermissionDialogOpen(false);
              }
            }}
          />
        </Suspense>,
        portalTarget,
      ) : null}
      {diagnosticsOpen && plugin.installed && portalTarget ? createPortal(
        <Suspense fallback={null}>
          <PluginDiagnosticsDialog
            plugin={plugin}
            onClose={closeDiagnosticsDialog}
          />
        </Suspense>,
        portalTarget,
      ) : null}
      {workbenchOpen && canOpenWorkbench && portalTarget ? createPortal(
        <Suspense fallback={null}>
          <PluginWorkbenchDialog
            plugin={plugin}
            onClose={closeWorkbenchDialog}
          />
        </Suspense>,
        portalTarget,
      ) : null}
    </article>
  );
}
