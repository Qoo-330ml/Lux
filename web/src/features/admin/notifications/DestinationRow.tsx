import { useMutation } from "@tanstack/react-query";
import { Globe, Lock, MoreHorizontal, Pencil, RotateCcw, Send, Trash2 } from "lucide-react";
import { api } from "../../../lib/api/client";
import type { AdminPlugin, AdminWebhookDestination } from "../../../lib/api/types";
import { LuxButton, LuxIconButton, LuxSwitch, useLuxConfirm } from "../../../components/ui";
import { destinationDisplayUrl, eventLabel, MAX_VISIBLE_EVENT_CHIPS, providerNeedsTargetUrl, providerSecretField, renderProviderIcon } from "./helpers";

export type DestinationRowProps = {
  destination: AdminWebhookDestination;
  providers: AdminPlugin[];
  allProviders?: AdminPlugin[];
  menuOpen: boolean;
  onToggleMenu: () => void;
  onCloseMenu: () => void;
  onEdit: () => void;
  onSecret: (secret: string) => void;
  onChanged: () => void;
};

export function DestinationRow({
  destination, providers, allProviders = providers, menuOpen, onToggleMenu, onCloseMenu, onEdit, onSecret, onChanged,
}: DestinationRowProps) {
  const confirm = useLuxConfirm();
  const provider = providers.find((item) => item.id === destination.providerPluginId)
    ?? allProviders.find((item) => item.id === destination.providerPluginId);
  const secretField = provider ? providerSecretField(provider) : null;
  const needsTargetUrl = providerNeedsTargetUrl(destination.providerPluginId, provider);
  const toggle = useMutation({
    mutationFn: (nextEnabled: boolean) => api.updateAdminWebhookDestination(destination.id, { enabled: nextEnabled }),
    onSuccess: onChanged,
  });
  const test = useMutation({ mutationFn: () => api.testAdminWebhookDestination(destination.id) });
  const rotate = useMutation({
    mutationFn: () => api.rotateAdminWebhookSecret(destination.id, undefined),
    onSuccess: (result) => {
      onSecret(result.secret);
      onChanged();
    },
  });
  const remove = useMutation({
    mutationFn: () => api.deleteAdminWebhookDestination(destination.id),
    onSuccess: onChanged,
  });
  const busy = toggle.isPending || test.isPending || rotate.isPending || remove.isPending;
  const error = toggle.error || test.error || rotate.error || remove.error;
  const displayUrl = destinationDisplayUrl(destination);
  const visibleEvents = destination.eventTypes.slice(0, MAX_VISIBLE_EVENT_CHIPS);
  const extraEvents = destination.eventTypes.slice(MAX_VISIBLE_EVENT_CHIPS);

  return (
    <article className={`lux-notification-destination ${destination.enabled ? "is-enabled" : "is-disabled"}${menuOpen ? " is-menu-open" : ""}`}>
      <div className="lux-notification-destination-summary">
        <span className="lux-notification-destination-icon" aria-hidden="true">
          {renderProviderIcon(destination.providerPluginId, provider?.name)}
          <span className="lux-notification-status-dot" />
        </span>
        <div className="lux-notification-destination-identity">
          <div className="lux-notification-destination-title">
            <h3>{destination.name}</h3>
            <span className="lux-notification-provider-tag">{provider?.name ?? destination.providerPluginId}</span>
          </div>
          <div className="lux-notification-destination-meta">
            <span className="lux-notification-endpoint" title={displayUrl || undefined}>{displayUrl || (needsTargetUrl ? "未配置接收地址" : "由通知器配置目标")}</span>
            {destination.secretConfigured ? (
              <span className="lux-notification-meta-flag"><Lock size={11} aria-hidden="true" />已配置凭据</span>
            ) : null}
            {destination.allowPrivateNetwork ? (
              <span className="lux-notification-meta-flag"><Globe size={11} aria-hidden="true" />内网</span>
            ) : null}
            {!destination.enabled ? <span className="lux-notification-meta-flag">已停用</span> : null}
          </div>
        </div>
      </div>

      <div className="lux-notification-event-chips" aria-label="订阅事件">
        {destination.eventTypes.length === 0 ? (
          <span className="lux-notification-event-chip is-all">全部事件</span>
        ) : (
          <>
            {visibleEvents.map((eventType) => (
              <span key={eventType} className="lux-notification-event-chip">{eventLabel(eventType)}</span>
            ))}
            {extraEvents.length > 0 ? (
              <span className="lux-notification-event-chip is-more" title={extraEvents.map(eventLabel).join("、")}>
                +{extraEvents.length}
              </span>
            ) : null}
          </>
        )}
      </div>

      <div className="lux-notification-destination-actions">
        <LuxSwitch
          checked={destination.enabled}
          onChange={(event) => toggle.mutate(event.target.checked)}
          disabled={busy}
          aria-label={destination.enabled ? `停用 ${destination.name}` : `启用 ${destination.name}`}
        />
        <span className="lux-notification-actions-sep" aria-hidden="true" />
        <LuxButton tone="secondary" size="compact" type="button" onClick={() => test.mutate()} disabled={busy}>
          <Send size={14} aria-hidden="true" />{test.isPending ? "发送中…" : "测试"}
        </LuxButton>
        <LuxButton tone="secondary" size="compact" type="button" onClick={onEdit} disabled={busy}>
          <Pencil size={14} aria-hidden="true" />编辑
        </LuxButton>
        <div className="lux-notification-menu-wrap" data-notification-menu>
          <LuxIconButton
            size="small"
            type="button"
            aria-label={`更多操作：${destination.name}`}
            aria-haspopup="menu"
            aria-expanded={menuOpen}
            onClick={onToggleMenu}
            disabled={busy}
          >
            <MoreHorizontal size={15} aria-hidden="true" />
          </LuxIconButton>
          {menuOpen ? (
            <div className="lux-notification-menu" role="menu">
              <button
                role="menuitem"
                type="button"
                onClick={() => {
                  onCloseMenu();
                  if (secretField) {
                    onEdit();
                  } else {
                    rotate.mutate();
                  }
                }}
              >
                <RotateCcw size={14} aria-hidden="true" />
                {secretField ? "修改凭据…" : "轮换 Secret"}
              </button>
              <div className="lux-notification-menu-divider" role="separator" />
              <button
                role="menuitem"
                type="button"
                className="is-danger"
                onClick={async () => {
                  onCloseMenu();
                  if (await confirm(`确定删除通知“${destination.name}”？`)) remove.mutate();
                }}
              >
                <Trash2 size={14} aria-hidden="true" />
                删除通知
              </button>
            </div>
          ) : null}
        </div>
      </div>

      {test.data || error ? (
        <div className="lux-notification-row-feedback">
          {test.data ? <p className="lux-notification-result" role="status">测试发送成功，HTTP {test.data.status}</p> : null}
          {error ? <p className="lux-error-copy" role="alert">{error.message}</p> : null}
        </div>
      ) : null}
    </article>
  );
}
