import { useMutation } from "@tanstack/react-query";
import { X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { api } from "../../../lib/api/client";
import type { AdminPlugin, AdminWebhookDestination } from "../../../lib/api/types";
import { LuxButton, LuxCheckbox, LuxIconButton, LuxSelectField, LuxSwitch, LuxTextField } from "../../../components/ui";
import { NotificationConfigFields } from "./NotificationConfigFields";
import { defaultProviderConfig, EVENT_OPTIONS, initialProviderConfig, providerSecretField, toggleEvent } from "./helpers";

export function DestinationEditDialog({
  destination, providers, onClose, onSaved,
}: {
  destination: AdminWebhookDestination;
  providers: AdminPlugin[];
  onClose: () => void;
  onSaved: () => void;
}) {
  const closeButtonRef = useRef<HTMLButtonElement>(null);
  const [name, setName] = useState(destination.name);
  const [url, setUrl] = useState(destination.url);
  const [enabled, setEnabled] = useState(destination.enabled);
  const [allowPrivateNetwork, setAllowPrivateNetwork] = useState(destination.allowPrivateNetwork);
  const [eventTypes, setEventTypes] = useState(destination.eventTypes);
  const [providerPluginId, setProviderPluginId] = useState(destination.providerPluginId);
  const [providerConfig, setProviderConfig] = useState(initialProviderConfig(destination, providers));
  const [secretDraft, setSecretDraft] = useState("");
  const editingProvider = providers.find((item) => item.id === providerPluginId);
  const editingSecretField = editingProvider ? providerSecretField(editingProvider) : null;
  const providerChanged = providerPluginId !== destination.providerPluginId;

  const update = useMutation({
    mutationFn: () => api.updateAdminWebhookDestination(destination.id, {
      name: name.trim(),
      url: providerPluginId === "builtin.webhook" ? url.trim() : "",
      enabled,
      allowPrivateNetwork,
      eventTypes,
      providerPluginId,
      providerConfig,
      ...(editingSecretField && secretDraft.trim() ? { secret: secretDraft.trim() } : {}),
    }),
    onSuccess: () => {
      setSecretDraft("");
      onSaved();
    },
  });

  useEffect(() => {
    closeButtonRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        onClose();
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [onClose]);

  return (
    <div
      className="lux-notification-dialog-backdrop"
      role="presentation"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <section className="lux-notification-dialog" role="dialog" aria-modal="true" aria-labelledby="notification-edit-title">
        <div className="lux-notification-dialog-heading">
          <div>
            <span className="lux-eyebrow">编辑通知</span>
            <h2 id="notification-edit-title">{destination.name}</h2>
            <p>修改通知触发事件、通知器配置及网络/启用状态。</p>
          </div>
          <LuxIconButton className="lux-notification-dialog-close" ref={closeButtonRef} type="button" aria-label="关闭编辑通知" onClick={onClose}>
            <X size={17} />
          </LuxIconButton>
        </div>
        <form
          className="lux-notification-edit-form"
          onSubmit={(event) => {
            event.preventDefault();
            update.mutate();
          }}
        >
          <fieldset className="lux-notification-section">
            <legend>基本信息</legend>
            <div className="lux-notification-target-grid">
              <label>
                名称
                <LuxTextField value={name} onChange={(event) => setName(event.target.value)} maxLength={128} required />
              </label>
              {providerPluginId === "builtin.webhook" ? (
                <label>
                  接收地址
                  <LuxTextField type="url" value={url} onChange={(event) => setUrl(event.target.value)} maxLength={2048} required={Boolean(url)} />
                </label>
              ) : null}
              <label htmlFor="notification-edit-provider">
                通知器
                <LuxSelectField
                  id="notification-edit-provider"
                  name="notification-edit-provider"
                  aria-label="编辑通知器"
                  value={providerPluginId}
                  onChange={(event) => {
                    const next = providers.find((item) => item.id === event.target.value);
                    setProviderPluginId(event.target.value);
                    setProviderConfig(next ? defaultProviderConfig(next) : {});
                    setSecretDraft("");
                  }}
                >
                  {providers.map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
                </LuxSelectField>
              </label>
              {editingSecretField ? (
                <label>
                  {providerChanged ? "新凭据（必填）" : "新凭据"}
                  <LuxTextField
                    type="password"
                    value={secretDraft}
                    onChange={(event) => setSecretDraft(event.target.value)}
                    autoComplete="new-password"
                    required={providerChanged}
                    placeholder={providerChanged ? "更换通知器后必须重新填写" : destination.secretConfigured ? "留空表示不修改" : "尚未配置凭据"}
                  />
                  <small>{providerChanged ? "更换通知器后旧凭据不会被沿用。" : "只保存为这条通知的 Secret，不写入通知器配置。"}</small>
                </label>
              ) : null}
            </div>
          </fieldset>

          {editingProvider ? (
            <NotificationConfigFields plugin={editingProvider} values={providerConfig} onChange={setProviderConfig} />
          ) : null}

          <fieldset className="lux-notification-section">
            <legend>通知内容</legend>
            <div className="lux-notification-event-grid">
              {EVENT_OPTIONS.map(([value, label]) => (
                <LuxCheckbox
                  key={value}
                  checked={eventTypes.includes(value)}
                  onChange={() => setEventTypes(toggleEvent(eventTypes, value))}
                  label={<>{label}</>}
                />
              ))}
            </div>
            <small>不勾选表示接收全部事件。</small>
          </fieldset>

          <div className="lux-notification-edit-toggles">
            <LuxSwitch
              className="lux-admin-toggle"
              checked={allowPrivateNetwork}
              onChange={(event) => setAllowPrivateNetwork(event.target.checked)}
              label="允许私有网络地址"
            />
            <LuxSwitch
              className="lux-admin-toggle"
              checked={enabled}
              onChange={(event) => setEnabled(event.target.checked)}
              label="启用通知"
            />
          </div>

          <div className="lux-notification-edit-footer">
            <LuxButton tone="secondary" type="button" onClick={onClose} disabled={update.isPending}>取消</LuxButton>
            <LuxButton
              tone="primary"
              type="submit"
              disabled={update.isPending || Boolean(providerChanged && editingSecretField && secretDraft.trim() === "")}
            >
              {update.isPending ? "保存中…" : "保存修改"}
            </LuxButton>
          </div>
          {update.error ? <p className="lux-error-copy" role="alert">{update.error.message}</p> : null}
        </form>
      </section>
    </div>
  );
}
