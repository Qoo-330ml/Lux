import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { BellRing, Link2, Plus, Search, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import type { AdminWebhookDestination } from "../../lib/api/types";
import "./notifications.css";
import { LuxButton, LuxCheckbox, LuxIconButton, LuxSelectField, LuxSwitch, LuxTextField } from "../../components/ui";
import { useAdminRealtimeConnectionState } from "./useAdminEvents";
import { DeliveryList, SecretNotice } from "./notifications/DeliveryList";
import { DestinationEditDialog } from "./notifications/DestinationEditDialog";
import { DestinationRow } from "./notifications/DestinationRow";
import {
  cleanProviderConfig,
  defaultProviderConfig,
  DELIVERY_PAGE_SIZE,
  destinationDisplayUrl,
  EMPTY_FORM,
  EVENT_GROUPS,
  invalidateNotificationQueries,
  providerNeedsTargetUrl,
  providerSecretField,
  toggleEvent,
  WECOM_APP_PROVIDER_ID,
  type DestinationStatusFilter,
  type NotificationForm,
} from "./notifications/helpers";
import { NotificationConfigFields } from "./notifications/NotificationConfigFields";

export function AdminNotificationsPage() {
  const queryClient = useQueryClient();
  const [searchParams, setSearchParams] = useSearchParams();
  const adminRealtimeState = useAdminRealtimeConnectionState();
  const providers = useQuery({ queryKey: queryKeys.adminNotificationProviders, queryFn: () => api.adminNotificationProviders() });
  const destinations = useQuery({ queryKey: queryKeys.adminWebhookDestinations, queryFn: () => api.adminWebhookDestinations() });
  const [tab, setTab] = useState<"destinations" | "deliveries">(() =>
    searchParams.get("tab") === "deliveries" ? "deliveries" : "destinations",
  );
  const switchTab = (next: "destinations" | "deliveries") => {
    setTab(next);
    const nextParams = new URLSearchParams(searchParams);
    if (next === "deliveries") nextParams.set("tab", "deliveries");
    else nextParams.delete("tab");
    setSearchParams(nextParams, { replace: true });
  };
  const [saveNotice, setSaveNotice] = useState<string | null>(null);
  const [statusFilter, setStatusFilter] = useState<DestinationStatusFilter>("all");
  const [searchQuery, setSearchQuery] = useState("");
  const [openMenuId, setOpenMenuId] = useState<string | null>(null);
  const [editingDestination, setEditingDestination] = useState<AdminWebhookDestination | null>(null);
  const [deliveryPage, setDeliveryPage] = useState(1);
  const [deliveryStatus, setDeliveryStatus] = useState("");
  const [deliveryDestination, setDeliveryDestination] = useState("");
  const deliveryParams = {
    page: deliveryPage,
    pageSize: DELIVERY_PAGE_SIZE,
    ...(deliveryStatus ? { status: deliveryStatus } : {}),
    ...(deliveryDestination ? { destinationId: deliveryDestination } : {}),
  };
  const deliveries = useQuery({
    queryKey: [...queryKeys.adminWebhookDeliveries, deliveryParams],
    queryFn: () => api.adminWebhookDeliveries(deliveryParams),
    placeholderData: keepPreviousData,
    enabled: tab === "deliveries",
    refetchInterval: tab === "deliveries" && adminRealtimeState !== "connected"
      ? queryRefreshIntervals.adminJobs
      : false,
  });
  const [form, setForm] = useState<NotificationForm>(EMPTY_FORM);
  const [createOpen, setCreateOpen] = useState(false);
  const createDialogCloseRef = useRef<HTMLButtonElement>(null);
  const [secretNotice, setSecretNotice] = useState<string | null>(null);
  const allProviderItems = useMemo(() => providers.data?.plugins ?? [], [providers.data?.plugins]);
  const providerItems = useMemo(
    () => allProviderItems.filter((plugin) => plugin.installed && plugin.enabled && plugin.available),
    [allProviderItems],
  );
  const selectedProvider = providerItems.find((plugin) => plugin.id === form.providerPluginId) ?? null;
  const createSecretField = selectedProvider ? providerSecretField(selectedProvider) : null;
  const createNeedsTargetUrl = providerNeedsTargetUrl(form.providerPluginId, selectedProvider);
  const defaultCreateForm = useCallback((): NotificationForm => {
    const provider = providerItems[0] ?? null;
    return {
      ...EMPTY_FORM,
      providerPluginId: provider?.id ?? "",
      providerConfig: provider ? defaultProviderConfig(provider) : {},
    };
  }, [providerItems]);

  useEffect(() => {
    if (providerItems.length === 0) {
      if (form.providerPluginId !== "") {
        setForm((current) => ({
          ...current,
          providerPluginId: "",
          providerConfig: {},
          secret: "",
          url: "",
        }));
      }
      return;
    }
    if (providerItems.some((plugin) => plugin.id === form.providerPluginId)) return;
    const provider = providerItems[0];
    setForm((current) => ({
      ...current,
      providerPluginId: provider.id,
      providerConfig: defaultProviderConfig(provider),
      secret: "",
      url: "",
    }));
  }, [form.providerPluginId, providerItems]);

  const create = useMutation({
    mutationFn: () => api.createAdminWebhookDestination({
      name: form.name.trim(),
      url: createNeedsTargetUrl ? form.url.trim() : "",
      enabled: form.enabled,
      allowPrivateNetwork: form.allowPrivateNetwork,
      eventTypes: form.eventTypes,
      payloadFormat: "LUX",
      providerPluginId: form.providerPluginId,
      providerConfig: cleanProviderConfig(selectedProvider, form.providerConfig),
      ...(createSecretField && form.secret.trim() ? { secret: form.secret.trim() } : {}),
    }),
    onSuccess: (result) => {
      setCreateOpen(false);
      setForm({ ...EMPTY_FORM, providerPluginId: selectedProvider?.id ?? "", providerConfig: selectedProvider ? defaultProviderConfig(selectedProvider) : {} });
      if (!createSecretField && result.secret) setSecretNotice(result.secret);
      if (result.destination.providerPluginId === WECOM_APP_PROVIDER_ID) {
        setSaveNotice(`已创建“${result.destination.name}”，点击「编辑」可开启企业微信双向回调并一键同步自定义菜单。`);
      }
      void invalidateNotificationQueries(queryClient);
    },
  });
  const resetCreateMutation = create.reset;
  const closeCreateDialog = useCallback(() => {
    setCreateOpen(false);
    setForm(defaultCreateForm());
    resetCreateMutation();
  }, [defaultCreateForm, resetCreateMutation]);

  useEffect(() => {
    if (!createOpen) return;
    createDialogCloseRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        closeCreateDialog();
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [closeCreateDialog, createOpen]);

  useEffect(() => {
    if (!openMenuId) return;
    const closeOnPointerDown = (event: PointerEvent) => {
      const target = event.target as HTMLElement | null;
      if (target?.closest("[data-notification-menu]")) return;
      setOpenMenuId(null);
    };
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpenMenuId(null);
    };
    document.addEventListener("pointerdown", closeOnPointerDown);
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      document.removeEventListener("pointerdown", closeOnPointerDown);
      document.removeEventListener("keydown", closeOnEscape);
    };
  }, [openMenuId]);

  const destinationItems = destinations.data?.destinations ?? [];
  const deliveryPageCount = Math.max(1, Math.ceil((deliveries.data?.total ?? 0) / DELIVERY_PAGE_SIZE));

  useEffect(() => {
    if (deliveries.data && !deliveries.isPlaceholderData && deliveryPage > deliveryPageCount) {
      setDeliveryPage(deliveryPageCount);
    }
  }, [deliveries.data, deliveries.isPlaceholderData, deliveryPage, deliveryPageCount]);

  useEffect(() => {
    if (!destinations.data || !deliveryDestination) return;
    if (!(destinations.data.destinations ?? []).some((item) => item.id === deliveryDestination)) {
      setDeliveryDestination("");
      setDeliveryPage(1);
    }
  }, [deliveryDestination, destinations.data]);
  const enabledCount = useMemo(() => destinationItems.filter((item) => item.enabled).length, [destinationItems]);
  const disabledCount = destinationItems.length - enabledCount;
  const filteredDestinations = useMemo(() => {
    const keyword = searchQuery.trim().toLowerCase();
    return destinationItems.filter((item) => {
      if (statusFilter === "enabled" && !item.enabled) return false;
      if (statusFilter === "disabled" && item.enabled) return false;
      if (!keyword) return true;
      const providerName = allProviderItems.find((p) => p.id === item.providerPluginId)?.name ?? item.providerPluginId;
      const targetUrl = destinationDisplayUrl(item);
      return `${item.name} ${providerName} ${item.providerPluginId} ${targetUrl}`.toLowerCase().includes(keyword);
    });
  }, [allProviderItems, destinationItems, searchQuery, statusFilter]);

  if (destinations.error && !destinations.data) return <AdminNotificationsState label={destinations.error.message || "通知目标加载失败"} error />;
  if (destinations.isPending) return <AdminNotificationsState label="正在读取通知目标…" />;

  const deliveryItems = deliveries.data?.deliveries ?? [];

  return (
    <div className="lux-admin-page lux-notifications-page">
      <header className="lux-admin-page-heading lux-notifications-heading">
        <div>
          <h1>通知</h1>
          <p>统一管理媒体、播放、云盘、订阅与风控通知通道及投递记录。</p>
        </div>
        <BellRing size={20} className="lux-admin-panel-icon" />
      </header>

      {saveNotice ? (
        <div className="lux-notification-save-banner" role="status">
          <span>{saveNotice}</span>
          <LuxIconButton size="small" type="button" aria-label="关闭提示" onClick={() => setSaveNotice(null)}>
            <X size={14} />
          </LuxIconButton>
        </div>
      ) : null}
      {providers.isPending ? <p className="lux-admin-muted" role="status">通知目标已加载，正在读取通知器插件…</p> : null}
      {providers.error ? <p className="lux-error-copy" role="alert">通知器插件加载失败：{providers.error.message}</p> : null}

      {createOpen ? (
        <div
          className="lux-notification-dialog-backdrop"
          role="presentation"
          onMouseDown={(event) => {
            if (event.target === event.currentTarget) closeCreateDialog();
          }}
        >
          <section className="lux-notification-dialog" role="dialog" aria-modal="true" aria-labelledby="notification-create-title">
            <div className="lux-notification-dialog-heading">
              <div>
                <span className="lux-eyebrow">新建通知</span>
                <h2 id="notification-create-title">配置通知</h2>
                <p>通知内容由 Lux 管理，实际发送方式由通知器插件提供。</p>
              </div>
              <LuxIconButton className="lux-notification-dialog-close" ref={createDialogCloseRef} type="button" aria-label="关闭新建通知" onClick={closeCreateDialog}>
                <X size={17} />
              </LuxIconButton>
            </div>
            <form
              className="lux-admin-form lux-notification-form"
              onSubmit={(event) => {
                event.preventDefault();
                if (form.providerPluginId) create.mutate();
              }}
            >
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
                            id={`event-${value}`}
                            name={`event-${value}`}
                            checked={form.eventTypes.includes(value)}
                            onChange={() => setForm((current) => ({ ...current, eventTypes: toggleEvent(current.eventTypes, value) }))}
                            label={<>{label}</>}
                          />
                        ))}
                      </div>
                    </div>
                  ))}
                </div>
                <small>不勾选表示接收全部媒体、播放、云盘与订阅事件。</small>
              </fieldset>
              <fieldset className="lux-notification-section">
                <legend>通知器</legend>
                {providers.isPending ? (
                  <p className="lux-admin-muted" role="status">正在读取可用通知器…</p>
                ) : providers.error ? (
                  <p className="lux-error-copy" role="alert">通知器暂时不可用。</p>
                ) : providerItems.length === 0 ? (
                  <div className="lux-notification-provider-empty">
                    <p>还没有可用的通知器插件。</p>
                    <Link to="/admin/plugins">前往插件库安装通知器</Link>
                  </div>
                ) : (
                  <label htmlFor="notification-provider">
                    选择通知器
                    <LuxSelectField
                      id="notification-provider"
                      name="notification-provider"
                      value={form.providerPluginId}
                      onChange={(event) => {
                        const provider = providerItems.find((item) => item.id === event.target.value);
                        setForm((current) => ({
                          ...current,
                          providerPluginId: event.target.value,
                          providerConfig: provider ? defaultProviderConfig(provider) : {},
                          secret: "",
                          url: "",
                        }));
                      }}
                    >
                      {providerItems.map((provider) => (
                        <option key={provider.id} value={provider.id}>{provider.name}</option>
                      ))}
                    </LuxSelectField>
                  </label>
                )}
                {selectedProvider ? <p className="lux-notification-provider-description">{selectedProvider.description || selectedProvider.id}</p> : null}
                {form.providerPluginId === WECOM_APP_PROVIDER_ID ? (
                  <p className="lux-notification-wecom-create-hint">
                    支持企微自建应用双向回调与自定义菜单（搜片、转存、订阅）；保存后点击「编辑」即可获取专属回调 URL 并一键同步菜单。
                  </p>
                ) : null}
              </fieldset>
              {selectedProvider ? (
                <NotificationConfigFields
                  plugin={selectedProvider}
                  values={form.providerConfig}
                  onChange={(providerConfig) => setForm((current) => ({ ...current, providerConfig }))}
                />
              ) : null}
              <fieldset className="lux-notification-section">
                <legend>通知目标</legend>
                <div className="lux-notification-target-grid">
                  <label htmlFor="notification-name">
                    名称
                    <LuxTextField id="notification-name" value={form.name} onChange={(event) => setForm((current) => ({ ...current, name: event.target.value }))} maxLength={128} required />
                  </label>
                  {createNeedsTargetUrl ? (
                    <label htmlFor="notification-url">
                      接收地址
                      <LuxTextField
                        id="notification-url"
                        name="notification-url"
                        type="url"
                        value={form.url}
                        onChange={(event) => setForm((current) => ({ ...current, url: event.target.value }))}
                        placeholder="https://example.com/lux-hook"
                        maxLength={2048}
                        required
                      />
                    </label>
                  ) : null}
                  {createSecretField ? (
                    <label htmlFor="notification-secret">
                      {createSecretField.label}
                      <LuxTextField
                        id="notification-secret"
                        name="notification-secret"
                        type="password"
                        value={form.secret}
                        onChange={(event) => setForm((current) => ({ ...current, secret: event.target.value }))}
                        autoComplete="new-password"
                        required
                      />
                      <small>{createSecretField.description || "由通知器提供；只保存为这条通知的 Secret，不写入通知器配置，也不会出现在响应或日志中。"}</small>
                    </label>
                  ) : null}
                </div>
                <LuxSwitch
                  className="lux-admin-toggle"
                  checked={form.allowPrivateNetwork}
                  onChange={(event) => setForm((current) => ({ ...current, allowPrivateNetwork: event.target.checked }))}
                  label="允许私有网络地址（仅限可信本地接收器）"
                />
                <LuxSwitch
                  className="lux-admin-toggle"
                  checked={form.enabled}
                  onChange={(event) => setForm((current) => ({ ...current, enabled: event.target.checked }))}
                  label="创建后立即启用"
                />
              </fieldset>
              <LuxButton
                tone="primary"
                type="submit"
                disabled={create.isPending || providerItems.length === 0 || (createSecretField !== null && form.secret.trim() === "")}
              >
                {create.isPending ? "创建中…" : "保存通知"}
              </LuxButton>
            </form>
            {create.error ? <p className="lux-error-copy" role="alert">{create.error.message}</p> : null}
          </section>
        </div>
      ) : null}

      <div className="lux-notification-tabs" role="tablist" aria-label="通知视图">
        <button
          type="button"
          role="tab"
          id="notification-tab-destinations"
          data-tab="destinations"
          aria-selected={tab === "destinations"}
          aria-controls="notification-tabpanel"
          className={tab === "destinations" ? "is-active" : ""}
          onClick={() => switchTab("destinations")}
        >
          通知目标<span className="lux-status-pill">{destinationItems.length}</span>
        </button>
        <button
          type="button"
          role="tab"
          id="notification-tab-deliveries"
          data-tab="deliveries"
          aria-selected={tab === "deliveries"}
          aria-controls="notification-tabpanel"
          className={tab === "deliveries" ? "is-active" : ""}
          onClick={() => switchTab("deliveries")}
        >
          投递记录
        </button>
      </div>

      <div id="notification-tabpanel" role="tabpanel" aria-labelledby={`notification-tab-${tab}`} className="lux-notification-tabpanel">
        {tab === "destinations" ? (
          <section className="lux-admin-panel lux-notifications-panel" aria-labelledby="notification-destinations-title">
            <h2 id="notification-destinations-title" className="lux-visually-hidden">已配置的通知目标</h2>
            <div className="lux-notification-stats" aria-label="通知概览">
              <div className="lux-notification-stat">
                <span>已配置通知</span>
                <strong>{destinationItems.length}</strong>
              </div>
              <div className="lux-notification-stat">
                <span>运行中渠道</span>
                <strong className={enabledCount > 0 ? "is-ok" : undefined}>{enabledCount} / {destinationItems.length}</strong>
              </div>
              <div className="lux-notification-stat">
                <span>可用通知器</span>
                <strong>{providerItems.length}</strong>
              </div>
            </div>

            <div className="lux-notification-toolbar">
              <div className="lux-notification-filter-pills" role="group" aria-label="按状态筛选通知目标">
                <button
                  type="button"
                  data-filter="all"
                  aria-pressed={statusFilter === "all"}
                  className={statusFilter === "all" ? "is-active" : ""}
                  onClick={() => setStatusFilter("all")}
                >
                  全部 {destinationItems.length}
                </button>
                <button
                  type="button"
                  data-filter="enabled"
                  aria-pressed={statusFilter === "enabled"}
                  className={statusFilter === "enabled" ? "is-active" : ""}
                  onClick={() => setStatusFilter("enabled")}
                >
                  已启用 {enabledCount}
                </button>
                <button
                  type="button"
                  data-filter="disabled"
                  aria-pressed={statusFilter === "disabled"}
                  className={statusFilter === "disabled" ? "is-active" : ""}
                  onClick={() => setStatusFilter("disabled")}
                >
                  已停用 {disabledCount}
                </button>
              </div>
              <div className="lux-notifications-panel-actions">
                <label className="lux-notification-search">
                  <Search size={14} aria-hidden="true" />
                  <input
                    type="search"
                    aria-label="筛选通知目标"
                    placeholder="筛选名称、通知器或地址…"
                    value={searchQuery}
                    onChange={(event) => setSearchQuery(event.target.value)}
                  />
                </label>
                <LuxButton
                  tone="primary"
                  size="compact"
                  type="button"
                  aria-haspopup="dialog"
                  aria-expanded={createOpen}
                  aria-label="新建通知"
                  onClick={() => setCreateOpen(true)}
                >
                  <Plus size={15} aria-hidden="true" /> 新建通知
                </LuxButton>
              </div>
            </div>

            {destinationItems.length === 0 ? (
              <div className="lux-admin-empty">
                <Link2 size={24} />
                <h2>还没有通知</h2>
                <p>配置一个通知后，媒体和后台任务变化才会发送出去。</p>
              </div>
            ) : filteredDestinations.length === 0 ? (
              <div className="lux-notification-empty-filter">
                <p>没有找到匹配的通知目标。</p>
                <LuxButton
                  tone="secondary"
                  size="compact"
                  type="button"
                  onClick={() => {
                    setStatusFilter("all");
                    setSearchQuery("");
                  }}
                >
                  清除筛选
                </LuxButton>
              </div>
            ) : (
              <div className="lux-notification-destination-list">
                {filteredDestinations.map((destination) => (
                  <DestinationRow
                    key={destination.id}
                    destination={destination}
                    providers={providerItems}
                    allProviders={allProviderItems}
                    menuOpen={openMenuId === destination.id}
                    onToggleMenu={() => setOpenMenuId((current) => (current === destination.id ? null : destination.id))}
                    onCloseMenu={() => setOpenMenuId(null)}
                    onEdit={() => {
                      setOpenMenuId(null);
                      setEditingDestination(destination);
                    }}
                    onSecret={setSecretNotice}
                    onChanged={() => void invalidateNotificationQueries(queryClient)}
                  />
                ))}
              </div>
            )}
          </section>
        ) : (
          <DeliveryList
            deliveries={deliveryItems}
            total={deliveries.data?.total ?? deliveryItems.length}
            page={deliveryPage}
            pageSize={DELIVERY_PAGE_SIZE}
            status={deliveryStatus}
            destinationId={deliveryDestination}
            destinations={destinationItems}
            loading={deliveries.isPending}
            refreshing={deliveries.isFetching}
            error={deliveries.error?.message}
            onPage={setDeliveryPage}
            onStatus={(value) => {
              setDeliveryStatus(value);
              setDeliveryPage(1);
            }}
            onDestination={(value) => {
              setDeliveryDestination(value);
              setDeliveryPage(1);
            }}
            onRefresh={() => void deliveries.refetch()}
            onRetry={() => void invalidateNotificationQueries(queryClient)}
          />
        )}
      </div>

      {editingDestination ? (
        <DestinationEditDialog
          key={editingDestination.id}
          destination={editingDestination}
          providers={providerItems}
          allProviders={allProviderItems}
          onClose={() => setEditingDestination(null)}
          onSaved={(notice) => {
            setEditingDestination(null);
            if (notice) setSaveNotice(notice);
            void invalidateNotificationQueries(queryClient);
          }}
        />
      ) : null}

      {secretNotice ? <SecretNotice secret={secretNotice} onClose={() => setSecretNotice(null)} /> : null}
    </div>
  );
}

function AdminNotificationsState({ label, error = false }: { label: string; error?: boolean }) {
  return <div className="lux-admin-state" role={error ? "alert" : "status"}><BellRing size={20} /><p>{label}</p></div>;
}
