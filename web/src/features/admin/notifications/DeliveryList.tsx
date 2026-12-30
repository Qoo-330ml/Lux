import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Check, Copy, RefreshCw, RotateCcw, X } from "lucide-react";
import { useState } from "react";
import { api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";
import { copyTextToClipboard } from "../../../lib/clipboard";
import type { AdminWebhookDelivery, AdminWebhookDestination } from "../../../lib/api/types";
import { LuxButton, LuxIconButton, LuxSelectField } from "../../../components/ui";
import { useAdminRealtimeConnectionState } from "../useAdminEvents";
import { DELIVERY_STATUS_FILTERS, deliveryStatusLabel, eventLabel, formatDeliveryTime } from "./helpers";

export type DeliveryListProps = {
  deliveries: AdminWebhookDelivery[];
  total: number;
  page: number;
  pageSize: number;
  status: string;
  destinationId: string;
  destinations: AdminWebhookDestination[];
  loading: boolean;
  refreshing?: boolean;
  error?: string;
  onPage: (page: number) => void;
  onStatus: (status: string) => void;
  onDestination: (id: string) => void;
  onRefresh?: () => void;
  onRetry: () => void;
};

export function DeliveryList({ deliveries, total, page, pageSize, status, destinationId, destinations, loading, refreshing = false, error, onPage, onStatus, onDestination, onRefresh, onRetry }: DeliveryListProps) {
  const queryClient = useQueryClient();
  useAdminRealtimeConnectionState();
  const retry = useMutation({ mutationFn: (deliveryId: string) => api.retryAdminWebhookDelivery(deliveryId), onSuccess: onRetry });
  const pageCount = Math.max(1, Math.ceil(total / pageSize));
  const handleRefresh = onRefresh ?? (() => void queryClient.invalidateQueries({ queryKey: queryKeys.adminWebhookDeliveries }));
  return (
    <section className="lux-admin-panel lux-notification-deliveries" aria-labelledby="notification-deliveries-title">
      <div className="lux-admin-panel-heading">
        <div>
          <span className="lux-eyebrow">投递记录</span>
          <h2 id="notification-deliveries-title">最近发送</h2>
          <p>失败发送会按退避策略自动重试；确认通知器恢复后可手动重试。</p>
        </div>
        <div className="lux-notifications-panel-actions">
          <span className="lux-status-pill">共 {total} 条</span>
          <LuxButton
            tone="secondary"
            size="compact"
            type="button"
            aria-label="刷新投递记录"
            disabled={loading || refreshing}
            onClick={handleRefresh}
          >
            <RefreshCw size={14} className={refreshing ? "lux-spin" : undefined} aria-hidden="true" />
            {refreshing ? "刷新中…" : "刷新"}
          </LuxButton>
        </div>
      </div>
      <div className="lux-notification-delivery-toolbar">
        <div className="lux-notification-status-filter" role="group" aria-label="按状态筛选">
          {DELIVERY_STATUS_FILTERS.map(([value, label]) => (
            <button
              key={value || "all"}
              type="button"
              data-status={value}
              aria-pressed={status === value}
              className={status === value ? "is-active" : ""}
              onClick={() => onStatus(value)}
            >
              {label}
            </button>
          ))}
        </div>
        <LuxSelectField
          id="notification-delivery-destination"
          name="notification-delivery-destination"
          aria-label="按通知目标筛选"
          value={destinationId}
          onChange={(event) => onDestination(event.target.value)}
        >
          <option value="">全部目标</option>
          {destinations.map((destination) => <option key={destination.id} value={destination.id}>{destination.name}</option>)}
        </LuxSelectField>
      </div>
      {loading ? (
        <p className="lux-admin-muted" role="status">正在读取最近发送…</p>
      ) : error ? (
        <p className="lux-error-copy" role="alert">最近发送加载失败：{error}</p>
      ) : deliveries.length === 0 ? (
        <p className="lux-admin-muted">暂无投递记录。</p>
      ) : (
        <div className="lux-notification-table-wrap">
          <table className="lux-notification-delivery-table">
            <thead>
              <tr>
                <th scope="col">状态</th>
                <th scope="col">时间</th>
                <th scope="col">事件</th>
                <th scope="col">内容</th>
                <th scope="col">目标</th>
                <th scope="col"><span className="lux-visually-hidden">操作</span></th>
              </tr>
            </thead>
            <tbody>
              {deliveries.map((delivery) => (
                <tr key={delivery.id} className={`is-${delivery.status.toLowerCase()}`}>
                  <td className="lux-notification-delivery-status">
                    <span className={delivery.status === "DELIVERED" ? "lux-user-badge is-ok" : delivery.status === "FAILED" ? "lux-user-badge is-warn" : "lux-user-badge"}>
                      {deliveryStatusLabel(delivery.status)}
                    </span>
                  </td>
                  <td className="lux-notification-delivery-time">
                    <time dateTime={new Date(delivery.createdAt * 1000).toISOString()}>{formatDeliveryTime(delivery.createdAt)}</time>
                  </td>
                  <td className="lux-notification-delivery-event">{eventLabel(delivery.eventType)}</td>
                  <td className="lux-notification-delivery-cell" title={delivery.content || undefined}>
                    <strong>{delivery.title || eventLabel(delivery.eventType)}</strong>
                    {delivery.content ? <span>{delivery.content.replace(/\s+/g, " ")}</span> : null}
                    {delivery.status !== "DELIVERED" ? <small>{delivery.lastError || `尝试 ${delivery.attemptCount} 次`}</small> : null}
                  </td>
                  <td className="lux-notification-delivery-dest">{delivery.destinationName}</td>
                  <td className="lux-notification-delivery-action">
                    {delivery.status === "FAILED" ? (
                      <LuxIconButton
                        className="lux-icon-button-small"
                        type="button"
                        aria-label={`重试投递 ${delivery.id}`}
                        title="重试发送"
                        onClick={() => retry.mutate(delivery.id)}
                        disabled={retry.isPending}
                      >
                        <RotateCcw size={15} />
                      </LuxIconButton>
                    ) : null}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {retry.error ? <p className="lux-error-copy" role="alert">{retry.error.message}</p> : null}
      <nav className="lux-notification-pagination" aria-label="投递记录分页">
        <span>第 {page} / {pageCount} 页 · 共 {total} 条</span>
        <div>
          <LuxButton tone="secondary" type="button" aria-label="上一页" disabled={page <= 1} onClick={() => onPage(page - 1)}>上一页</LuxButton>
          <LuxButton tone="secondary" type="button" aria-label="下一页" disabled={page >= pageCount} onClick={() => onPage(page + 1)}>下一页</LuxButton>
        </div>
      </nav>
    </section>
  );
}

export function SecretNotice({ secret, onClose }: { secret: string; onClose: () => void }) {
  const [copied, setCopied] = useState(false);
  const [copyError, setCopyError] = useState<string | null>(null);
  const copy = async () => {
    const ok = await copyTextToClipboard(secret);
    setCopied(ok);
    setCopyError(ok ? null : "自动复制失败，请手动选中上方 Secret 复制。");
  };
  return (
    <div className="lux-notification-secret-backdrop" role="presentation">
      <section className="lux-notification-secret" role="dialog" aria-modal="true" aria-labelledby="notification-secret-title">
        <div className="lux-admin-panel-heading">
          <div>
            <h2 id="notification-secret-title">请立即保存 Secret</h2>
            <p>关闭后 Lux 不会再次显示这串 Secret；接收方需要用它校验 HMAC 签名。</p>
          </div>
          <LuxIconButton className="lux-icon-button-small" type="button" aria-label="关闭 Secret 提示" onClick={onClose}>
            <X size={16} />
          </LuxIconButton>
        </div>
        <code>{secret}</code>
        {copyError ? <p className="lux-error-copy" role="alert">{copyError}</p> : null}
        <div className="lux-notification-secret-actions">
          <LuxButton tone="secondary" type="button" onClick={() => void copy()}>
            {copied ? <Check size={15} /> : <Copy size={15} />}{copied ? "已复制" : "复制 Secret"}
          </LuxButton>
          <LuxButton tone="primary" type="button" onClick={onClose}>我已保存</LuxButton>
        </div>
      </section>
    </div>
  );
}
