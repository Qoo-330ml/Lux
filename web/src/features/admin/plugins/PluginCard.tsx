import { CheckCircle2, Download, PackageOpen, RefreshCw, Settings2, ShieldAlert, Terminal, Trash2, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import type { AdminPlugin } from "../../../lib/api/types";
import { LuxButton, LuxIconButton } from "../../../components/ui";
import { EmbyMigrationPluginConfig } from "../EmbyMigrationPluginConfig";
import { pluginCategoryLabel } from "./configHelpers";
import { PluginConfigForm } from "./PluginConfigForm";
import { PluginDiagnosticsDialog } from "./PluginDiagnosticsDialog";
import { PluginPermissionApprovalDialog } from "./PluginPermissionApprovalDialog";

export function PluginCard({ plugin, installing, installedManagement, toggling, uninstalling, updating, onInstall, onToggleEnabled, onUninstall, onUpdate }: {
  plugin: AdminPlugin;
  installing: boolean;
  installedManagement: boolean;
  toggling: boolean;
  uninstalling: boolean;
  updating: boolean;
  onInstall: () => void;
  onToggleEnabled: (enabled: boolean, approveHostApi?: string[]) => void;
  onUninstall: () => void;
  onUpdate: () => void;
}) {
  const [open, setOpen] = useState(false);
  const [uninstallDialogOpen, setUninstallDialogOpen] = useState(false);
  const [permissionDialogOpen, setPermissionDialogOpen] = useState(false);
  const [diagnosticsOpen, setDiagnosticsOpen] = useState(false);
  const closeRef = useRef<HTMLButtonElement>(null);
  const uninstallCancelRef = useRef<HTMLButtonElement>(null);
  const isEmbyMigration = plugin.capabilities?.includes("migration.emby") === true;
  const canConfigure = plugin.installed && plugin.configurable && plugin.configFields.length > 0;
  const toggleBlockedByProvider = plugin.unavailableReason === "OTHER_IP_LOCATION_PLUGIN_INSTALLED";
  const declaredHostApi = plugin.permissions?.hostApi ?? [];
  const needsApproval = Boolean(plugin.requiresPermissionApproval && declaredHostApi.length > 0);
  const closeDialog = useCallback(() => setOpen(false), []);
  const closePermissionDialog = useCallback(() => setPermissionDialogOpen(false), []);
  const closeDiagnosticsDialog = useCallback(() => setDiagnosticsOpen(false), []);

  useEffect(() => {
    if (!open) return;
    closeRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        closeDialog();
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [closeDialog, open]);

  useEffect(() => {
    if (!uninstallDialogOpen) return;
    uninstallCancelRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        setUninstallDialogOpen(false);
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [uninstallDialogOpen]);

  return (
    <article className="lux-admin-plugin-card">
      <div className="lux-admin-plugin-icon" aria-hidden="true"><PackageOpen size={22} /></div>
      <div className="lux-admin-plugin-content">
        <div className="lux-admin-plugin-heading-line">
          <h2>{plugin.name}</h2>
          <div className="lux-admin-plugin-meta" aria-label="插件版本和分类">
            <span className="lux-admin-plugin-version">{plugin.version ? `v${plugin.version}` : "版本未知"}{plugin.latestVersion && plugin.latestVersion !== plugin.version ? ` · 最新 v${plugin.latestVersion}` : ""}</span>
            <span className="lux-admin-plugin-category">{pluginCategoryLabel(plugin.category)}</span>
            {plugin.apiVersion && plugin.apiVersion >= 2 ? <span className="lux-admin-plugin-api-badge">v{plugin.apiVersion}</span> : null}
            {needsApproval ? <span className="lux-admin-plugin-approval-badge"><ShieldAlert size={11} aria-hidden="true" /> 待确认权限</span> : null}
          </div>
        </div>
        <p title={plugin.description}>{plugin.description}</p>
      </div>
      <div className="lux-admin-plugin-actions">
        {installedManagement && plugin.installed ? (
          <>
            {plugin.updateAvailable ? <LuxButton tone="secondary" className="lux-admin-plugin-update-button" type="button" aria-label={`更新插件 ${plugin.name}`} disabled={updating || uninstalling} onClick={onUpdate}><RefreshCw size={14} /> {updating ? "更新中…" : "更新插件"}</LuxButton> : null}
            <button
              className={`lux-admin-plugin-enable-switch${plugin.enabled ? " is-enabled" : ""}`}
              type="button"
              role="switch"
              aria-checked={plugin.enabled}
              aria-label={toggleBlockedByProvider ? `由其他插件停用 ${plugin.name}` : `${plugin.enabled ? "禁用" : "启用"} ${plugin.name}`}
              disabled={toggling || uninstalling || toggleBlockedByProvider}
              onClick={() => {
                if (!plugin.enabled && needsApproval) {
                  setPermissionDialogOpen(true);
                } else {
                  onToggleEnabled(!plugin.enabled);
                }
              }}
            >
              <span className="lux-admin-plugin-enable-switch-track" aria-hidden="true"><span /></span>
              <span>{plugin.enabled ? "已启用" : "已禁用"}</span>
            </button>
            <button className="lux-admin-plugin-config-button" type="button" aria-label={`查看 ${plugin.name} 日志`} onClick={() => setDiagnosticsOpen(true)}><Terminal size={14} /> 日志</button>
            <button className="lux-admin-plugin-uninstall-button" type="button" aria-label={`卸载 ${plugin.name}`} disabled={uninstalling} onClick={() => setUninstallDialogOpen(true)}><Trash2 size={14} /> 卸载</button>
          </>
        ) : plugin.installed ? (
          <>{plugin.updateAvailable ? <LuxButton tone="secondary" className="lux-admin-plugin-update-button" type="button" aria-label={`更新插件 ${plugin.name}`} disabled={updating} onClick={onUpdate}><RefreshCw size={14} /> {updating ? "更新中…" : "更新插件"}</LuxButton> : <span className="lux-admin-plugin-install-status is-installed" role="status" aria-label="插件状态：已安装"><CheckCircle2 size={15} /> 已安装</span>}</>
        ) : (
          <button className="lux-admin-plugin-install-status is-install" type="button" aria-label={`安装 ${plugin.name}`} disabled={installing} onClick={onInstall}><Download size={15} /> {installing ? "安装中…" : "安装"}</button>
        )}
        {canConfigure ? <button className="lux-admin-plugin-config-button" type="button" aria-label={`配置 ${plugin.name}`} onClick={() => setOpen(true)}><Settings2 size={15} /> 配置</button> : null}
      </div>
      {open && canConfigure ? (
        <div className="lux-admin-plugin-dialog-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) closeDialog(); }}>
          <section className={`lux-admin-plugin-dialog${isEmbyMigration ? " lux-admin-plugin-migration-dialog" : ""}`} role="dialog" aria-modal="true" aria-labelledby={`plugin-config-title-${plugin.id}`}>
            <div className="lux-admin-plugin-dialog-heading">
              <div><h2 id={`plugin-config-title-${plugin.id}`}>{plugin.name}</h2></div>
              <LuxIconButton className="lux-admin-plugin-dialog-close" ref={closeRef} type="button" aria-label={`关闭 ${plugin.name}配置`} onClick={closeDialog}><X size={17} /></LuxIconButton>
            </div>
            {isEmbyMigration ? <EmbyMigrationPluginConfig plugin={plugin} /> : <PluginConfigForm key={plugin.id} plugin={plugin} onClose={closeDialog} />}
          </section>
        </div>
      ) : null}
      {uninstallDialogOpen ? (
        <div className="lux-admin-plugin-dialog-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) setUninstallDialogOpen(false); }}>
          <section className="lux-admin-plugin-dialog lux-admin-plugin-uninstall-dialog" role="alertdialog" aria-modal="true" aria-labelledby={`plugin-uninstall-title-${plugin.id}`}>
            <div className="lux-admin-plugin-dialog-heading">
              <div><h2 id={`plugin-uninstall-title-${plugin.id}`}>卸载插件</h2><p className="lux-admin-plugin-dialog-copy">确定要卸载 {plugin.name}吗？这会停止插件并移除已安装的插件包。</p></div>
            </div>
            <div className="lux-admin-plugin-dialog-actions">
              <LuxButton tone="secondary" ref={uninstallCancelRef} type="button" onClick={() => setUninstallDialogOpen(false)}>取消</LuxButton>
              <LuxButton tone="primary" className="lux-admin-plugin-uninstall-confirm" type="button" aria-label={`确认卸载 ${plugin.name}`} disabled={uninstalling} onClick={() => { setUninstallDialogOpen(false); onUninstall(); }}>{uninstalling ? "卸载中…" : "确认卸载"}</LuxButton>
            </div>
          </section>
        </div>
      ) : null}
      {permissionDialogOpen ? (
        <PluginPermissionApprovalDialog
          plugin={plugin}
          submitting={toggling}
          onCancel={closePermissionDialog}
          onApprove={(approvedHostApi) => {
            setPermissionDialogOpen(false);
            onToggleEnabled(true, approvedHostApi);
          }}
        />
      ) : null}
      {diagnosticsOpen && plugin.installed ? (
        <PluginDiagnosticsDialog
          plugin={plugin}
          onClose={closeDiagnosticsDialog}
        />
      ) : null}
    </article>
  );
}
