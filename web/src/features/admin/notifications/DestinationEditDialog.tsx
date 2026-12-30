import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Check, Copy, RefreshCw, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";
import type { AdminPlugin, AdminWebhookDestination } from "../../../lib/api/types";
import { LuxButton, LuxCheckbox, LuxIconButton, LuxSelectField, LuxSwitch, LuxTextField } from "../../../components/ui";
import { NotificationConfigFields } from "./NotificationConfigFields";
import {
  cleanProviderConfig,
  defaultProviderConfig,
  EVENT_GROUPS,
  initialProviderConfig,
  providerNeedsTargetUrl,
  providerSecretField,
  toggleEvent,
  WECOM_APP_PROVIDER_ID,
} from "./helpers";

export function DestinationEditDialog({
  destination, providers, allProviders = providers, onClose, onSaved,
}: {
  destination: AdminWebhookDestination;
  providers: AdminPlugin[];
  allProviders?: AdminPlugin[];
  onClose: () => void;
  onSaved: (notice?: string) => void;
}) {
  const queryClient = useQueryClient();
  const closeButtonRef = useRef<HTMLButtonElement>(null);
  const [name, setName] = useState(destination.name);
  const [url, setUrl] = useState(destination.url);
  const [enabled, setEnabled] = useState(destination.enabled);
  const [allowPrivateNetwork, setAllowPrivateNetwork] = useState(destination.allowPrivateNetwork);
  const [eventTypes, setEventTypes] = useState(destination.eventTypes);
  const [providerPluginId, setProviderPluginId] = useState(destination.providerPluginId);
  const [providerConfig, setProviderConfig] = useState(() => initialProviderConfig(destination, allProviders));
  const [secretDraft, setSecretDraft] = useState("");
  const [wecomEnabledDraft, setWecomEnabledDraft] = useState<boolean | null>(null);
  const [wecomTokenDraft, setWecomTokenDraft] = useState("");
  const [wecomAesKeyDraft, setWecomAesKeyDraft] = useState("");
  const [wecomAdminUsersDraft, setWecomAdminUsersDraft] = useState<string | null>(null);
  const [copiedCallbackUrl, setCopiedCallbackUrl] = useState(false);

  const isWecomApp = providerPluginId === WECOM_APP_PROVIDER_ID;
  const wecomCallbackQuery = useQuery({
    queryKey: queryKeys.adminWecomCallback(destination.id),
    queryFn: () => api.adminWecomCallback(destination.id),
    enabled: isWecomApp,
  });
  const callbackConfig = wecomCallbackQuery.data?.wecomCallback ?? null;
  const wecomEnabled = wecomEnabledDraft ?? callbackConfig?.enabled ?? false;
  const wecomAdminUsers = wecomAdminUsersDraft ?? callbackConfig?.adminUsers ?? "";
  const wecomChanged =
    wecomEnabledDraft !== null
    || wecomAdminUsersDraft !== null
    || wecomTokenDraft.trim() !== ""
    || wecomAesKeyDraft.trim() !== "";
  const resolvedCallbackUrl = callbackConfig?.callbackUrl
    || (callbackConfig?.callbackPath
      ? `${typeof window !== "undefined" ? window.location.origin : ""}${callbackConfig.callbackPath}`
      : "");

  const editingProvider = providers.find((item) => item.id === providerPluginId)
    ?? allProviders.find((item) => item.id === providerPluginId);
  const editingSecretField = editingProvider ? providerSecretField(editingProvider) : null;
  const editingNeedsTargetUrl = providerNeedsTargetUrl(providerPluginId, editingProvider);
  const providerChanged = providerPluginId !== destination.providerPluginId;
  const providerOptions = providers.some((item) => item.id === providerPluginId)
    ? providers
    : [
      ...(editingProvider
        ? [{ ...editingProvider, name: `${editingProvider.name}（不可用）` }]
        : [{ id: providerPluginId, name: providerPluginId === "builtin.webhook" ? "内置 Webhook" : `${providerPluginId}（不可用）` }]),
      ...providers,
    ];

  const update = useMutation({
    mutationFn: async () => {
      await api.updateAdminWebhookDestination(destination.id, {
        name: name.trim(),
        url: editingNeedsTargetUrl ? url.trim() : "",
        enabled,
        allowPrivateNetwork,
        eventTypes,
        providerPluginId,
        providerConfig: cleanProviderConfig(editingProvider, providerConfig),
        ...(editingSecretField && secretDraft.trim() ? { secret: secretDraft.trim() } : {}),
      });
      if (isWecomApp && wecomChanged) {
        const callbackResult = await api.updateAdminWecomCallback(destination.id, {
          enabled: wecomEnabled,
          ...(wecomTokenDraft.trim() ? { token: wecomTokenDraft.trim() } : {}),
          ...(wecomAesKeyDraft.trim() ? { encodingAesKey: wecomAesKeyDraft.trim() } : {}),
          adminUsers: wecomAdminUsers.trim(),
        });
        return callbackResult;
      }
      return null;
    },
    onSuccess: (callbackResult) => {
      setSecretDraft("");
      setWecomTokenDraft("");
      setWecomAesKeyDraft("");
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminWecomCallback(destination.id) });
      if (callbackResult?.menuSyncError) {
        onSaved(`通知已保存，但企微自定义菜单同步失败：${callbackResult.menuSyncError}`);
      } else if (callbackResult?.menuSynced) {
        onSaved("通知已保存，企业微信自定义菜单已同步。");
      } else {
        onSaved();
      }
    },
  });

  const syncMenu = useMutation({
    mutationFn: () => api.syncAdminWecomMenu(destination.id),
  });

  const copyCallbackUrl = async () => {
    if (!resolvedCallbackUrl) return;
    try {
      await navigator.clipboard?.writeText(resolvedCallbackUrl);
      setCopiedCallbackUrl(true);
      window.setTimeout(() => setCopiedCallbackUrl(false), 1800);
    } catch {
      setCopiedCallbackUrl(false);
    }
  };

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

  const missingWecomSecrets =
    isWecomApp
    && wecomEnabled
    && !wecomCallbackQuery.isPending
    && (
      (!callbackConfig?.tokenConfigured && wecomTokenDraft.trim() === "")
      || (!callbackConfig?.encodingAesKeyConfigured && wecomAesKeyDraft.trim() === "")
    );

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
              {editingNeedsTargetUrl ? (
                <label>
                  接收地址
                  <LuxTextField
                    name="notification-edit-url"
                    type="url"
                    value={url}
                    onChange={(event) => setUrl(event.target.value)}
                    placeholder="https://example.com/lux-hook"
                    maxLength={2048}
                    required
                  />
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
                    const next = providers.find((item) => item.id === event.target.value)
                      ?? allProviders.find((item) => item.id === event.target.value);
                    setProviderPluginId(event.target.value);
                    setProviderConfig(next ? defaultProviderConfig(next) : {});
                    setSecretDraft("");
                  }}
                >
                  {providerOptions.map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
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

          {isWecomApp ? (
            <fieldset className="lux-notification-section lux-notification-wecom-callback">
              <legend>企业微信双向回调与自定义菜单</legend>
              <p className="lux-notification-provider-description">
                开启后可直接在企业微信自建应用内通过自定义菜单或消息进行搜片、转存与订阅交互。
              </p>
              {wecomCallbackQuery.isPending ? (
                <p className="lux-admin-muted" role="status">正在读取企微回调配置…</p>
              ) : wecomCallbackQuery.error ? (
                <p className="lux-error-copy" role="alert">读取企微回调配置失败：{wecomCallbackQuery.error.message}</p>
              ) : (
                <>
                  <LuxSwitch
                    className="lux-admin-toggle"
                    checked={wecomEnabled}
                    onChange={(event) => setWecomEnabledDraft(event.target.checked)}
                    label="启用双向回调与自定义菜单"
                  />
                  {resolvedCallbackUrl ? (
                    <div className="lux-notification-wecom-url-block">
                      <span className="lux-notification-wecom-url-label">企业微信接收消息回调 URL</span>
                      <div className="lux-notification-wecom-url-row">
                        <code className="lux-notification-wecom-url" title={resolvedCallbackUrl}>{resolvedCallbackUrl}</code>
                        <LuxButton tone="secondary" size="compact" type="button" onClick={() => void copyCallbackUrl()}>
                          {copiedCallbackUrl ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}
                          {copiedCallbackUrl ? "已复制" : "复制"}
                        </LuxButton>
                      </div>
                      <small>
                        请将该 URL 填入企业微信后台「应用管理 → 接收消息 → 设置 API 接收」。
                        {callbackConfig && !callbackConfig.callbackUrl ? " 建议在服务器设置中配置公网访问地址（Public Base URL）以自动拼接外网域名。" : ""}
                      </small>
                    </div>
                  ) : null}
                  {wecomEnabled ? (
                    <div className="lux-notification-target-grid">
                      <label htmlFor="wecom-callback-token">
                        回调 Token
                        <LuxTextField
                          id="wecom-callback-token"
                          name="wecom-callback-token"
                          type="password"
                          value={wecomTokenDraft}
                          onChange={(event) => setWecomTokenDraft(event.target.value)}
                          autoComplete="new-password"
                          placeholder={callbackConfig?.tokenConfigured ? "已配置，留空保持不变" : "填入企微后台接收消息 Token"}
                          required={!callbackConfig?.tokenConfigured}
                        />
                      </label>
                      <label htmlFor="wecom-callback-aes-key">
                        EncodingAESKey
                        <LuxTextField
                          id="wecom-callback-aes-key"
                          name="wecom-callback-aes-key"
                          type="password"
                          value={wecomAesKeyDraft}
                          onChange={(event) => setWecomAesKeyDraft(event.target.value)}
                          autoComplete="new-password"
                          placeholder={callbackConfig?.encodingAesKeyConfigured ? "已配置，留空保持不变" : "43 位字母数字密钥"}
                          required={!callbackConfig?.encodingAesKeyConfigured}
                        />
                      </label>
                      <label htmlFor="wecom-callback-admins" className="lux-notification-wecom-admins-field">
                        允许交互的管理员 UserID
                        <LuxTextField
                          id="wecom-callback-admins"
                          name="wecom-callback-admins"
                          value={wecomAdminUsers}
                          onChange={(event) => setWecomAdminUsersDraft(event.target.value)}
                          placeholder="例如：ZhangSan,LiSi（多个用逗号或 | 分隔）"
                          maxLength={512}
                        />
                        <small>仅列表内的企微成员可触发菜单/指令；留空时仅在推送目标不是 @all 的情况下回退至推送目标成员。</small>
                      </label>
                    </div>
                  ) : null}
                  <div className="lux-notification-wecom-actions">
                    <LuxButton
                      tone="secondary"
                      size="compact"
                      type="button"
                      disabled={!wecomEnabled || wecomChanged || syncMenu.isPending || update.isPending}
                      onClick={() => syncMenu.mutate()}
                    >
                      <RefreshCw size={14} aria-hidden="true" />
                      {syncMenu.isPending ? "同步中…" : "同步自定义菜单"}
                    </LuxButton>
                    {wecomEnabled && wecomChanged ? (
                      <small>保存修改时将自动同步企微自定义菜单。</small>
                    ) : null}
                    {syncMenu.data ? (
                      <span className="lux-notification-result" role="status">{syncMenu.data.message || "企微自定义菜单已同步"}</span>
                    ) : null}
                    {syncMenu.error ? (
                      <span className="lux-error-copy" role="alert">{syncMenu.error.message}</span>
                    ) : null}
                  </div>
                </>
              )}
            </fieldset>
          ) : null}

          <fieldset className="lux-notification-section">
            <legend>通知内容</legend>
            <div className="lux-notification-event-groups">
              {EVENT_GROUPS.map((group) => (
                <div key={group.id} className="lux-notification-event-group">
                  <span className="lux-notification-event-group-title">{group.title}</span>
                  <div className="lux-notification-event-grid">
                    {group.options.map(([value, label]) => (
                      <LuxCheckbox
                        key={value}
                        checked={eventTypes.includes(value)}
                        onChange={() => setEventTypes(toggleEvent(eventTypes, value))}
                        label={<>{label}</>}
                      />
                    ))}
                  </div>
                </div>
              ))}
            </div>
            <small>不勾选表示接收全部媒体、播放、云盘与订阅事件。</small>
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
              disabled={
                update.isPending
                || Boolean(providerChanged && editingSecretField && secretDraft.trim() === "")
                || missingWecomSecrets
              }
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
