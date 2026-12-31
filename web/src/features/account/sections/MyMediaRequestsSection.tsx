import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Film, RefreshCw, Tv, Undo2 } from "lucide-react";
import { useState } from "react";
import { LuxButton } from "../../../components/ui";
import { readCsrfToken } from "../../../lib/api/transport";

export interface PortalMediaRequestItem {
  id: number;
  kind: string;
  tmdb_id: number;
  title: string;
  original_title?: string;
  year: number;
  poster_path?: string;
  requested_seasons: number[];
  status: string;
  requester_count?: number;
  review_note?: string;
  fulfilled_lux_item_id?: string;
  fulfilled_at?: string;
  charge_receipt_id?: string;
  charge_status?: string;
  can_withdraw: boolean;
  created_at: string;
  updated_at?: string;
}

const myMediaRequestsQueryKey = (userId: string) => ["portal", "media-requests", userId] as const;

async function fetchMyMediaRequests(): Promise<PortalMediaRequestItem[]> {
  const res = await fetch("/api/hex/portal/media-requests", {
    credentials: "same-origin",
    headers: { Accept: "application/json" },
  });
  if (res.status === 404) return [];
  const data = (await res.json().catch(() => null)) as { items?: PortalMediaRequestItem[]; error?: string } | null;
  if (!res.ok) {
    throw new Error(data?.error || `求片记录加载失败 (${res.status})`);
  }
  return Array.isArray(data?.items) ? data.items : [];
}

async function withdrawMyMediaRequest(requestId: number): Promise<{ refund_receipt_id?: string }> {
  const headers: Record<string, string> = { Accept: "application/json" };
  const csrf = readCsrfToken();
  if (csrf) headers["X-CSRF-Token"] = csrf;
  const res = await fetch(`/api/hex/portal/media-requests/${requestId}`, {
    method: "DELETE",
    credentials: "same-origin",
    headers,
  });
  const data = (await res.json().catch(() => null)) as { refund_receipt_id?: string; error?: string } | null;
  if (!res.ok) {
    throw new Error(data?.error || `撤回求片失败 (${res.status})`);
  }
  return data ?? {};
}

function statusLabel(status: string): string {
  switch (status) {
    case "pending":
      return "待审核";
    case "approved":
    case "subscribed":
      return "追更入库中";
    case "fulfilled":
      return "已入库";
    case "rejected":
      return "未通过";
    case "cancelled":
      return "已撤回";
    default:
      return status;
  }
}

function chargeLabel(status?: string): string | null {
  switch (status) {
    case "reserved":
      return "已预扣配额";
    case "committed":
      return "已扣减配额";
    case "refunded":
      return "已退还配额";
    default:
      return null;
  }
}

function formatDateTime(value?: string): string {
  if (!value) return "—";
  const parsed = new Date(value);
  if (Number.isNaN(parsed.getTime())) return value;
  return parsed.toLocaleString("zh-CN", { hour12: false });
}

export function MyMediaRequestsSection({ userId }: { userId: string }) {
  const queryClient = useQueryClient();
  const [notice, setNotice] = useState<string | null>(null);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);

  const requestsQuery = useQuery({
    queryKey: myMediaRequestsQueryKey(userId),
    queryFn: () => fetchMyMediaRequests(),
    retry: false,
    staleTime: 30_000,
  });

  const withdrawMutation = useMutation({
    mutationFn: (item: PortalMediaRequestItem) => withdrawMyMediaRequest(item.id),
    onSuccess: (data, item) => {
      setErrorMessage(null);
      setNotice(
        data.refund_receipt_id
          ? `已撤回《${item.title}》的求片申请，配额已自动退还。`
          : `已撤回《${item.title}》的求片申请。`,
      );
      void queryClient.invalidateQueries({ queryKey: myMediaRequestsQueryKey(userId) });
    },
    onError: (err) => {
      setNotice(null);
      setErrorMessage(err instanceof Error ? err.message : "撤回求片失败");
    },
  });

  const items = requestsQuery.data ?? [];

  return (
    <div className="lux-setting-block">
      <div className="lux-setting-block-heading">
        <div>
          <strong>我的求片记录</strong>
          <p>在搜索结果中收藏未入库影视提交的求片进度会集中展示在这里，待审期间支持随时撤回。</p>
        </div>
        <LuxButton
          tone="secondary"
          size="compact"
          type="button"
          onClick={() => void requestsQuery.refetch()}
          disabled={requestsQuery.isFetching}
        >
          <RefreshCw size={14} aria-hidden="true" />
          {requestsQuery.isFetching ? "刷新中…" : "刷新"}
        </LuxButton>
      </div>

      {notice ? <p className="lux-account-notice" role="status">{notice}</p> : null}
      {errorMessage ? <p className="lux-error-copy" role="alert">{errorMessage}</p> : null}

      {requestsQuery.isPending ? (
        <div className="lux-account-empty" aria-busy="true">正在读取求片记录…</div>
      ) : requestsQuery.error ? (
        <p className="lux-error-copy">
          {requestsQuery.error instanceof Error ? requestsQuery.error.message : "求片记录加载失败"}
        </p>
      ) : items.length === 0 ? (
        <div className="lux-account-empty">
          你还没有提交过求片记录。在 Lux 或第三方播放器中搜索未入库影视并点收藏即可发起求片。
        </div>
      ) : (
        <div className="lux-account-library-list" role="list" aria-label="我的求片列表">
          {items.map((item) => {
            const charge = chargeLabel(item.charge_status);
            const seasons = item.requested_seasons.length > 0
              ? ` · ${item.requested_seasons.map((s) => `S${s}`).join(", ")}`
              : "";
            const noteText = item.review_note?.trim()
              || (item.status === "fulfilled" ? "已自动迁移至你的收藏列表" : "");
            return (
              <div className="lux-account-library-row" key={item.id} role="listitem">
                <div aria-hidden="true">
                  {item.kind === "tv" ? <Tv size={16} /> : <Film size={16} />}
                </div>
                <div className="lux-account-library-copy">
                  <strong>
                    {item.title}
                    {item.year > 0 ? ` (${item.year})` : ""}
                  </strong>
                  <span>
                    {statusLabel(item.status)}
                    {seasons}
                    {charge ? ` · ${charge}` : ""}
                    {` · ${formatDateTime(item.created_at)}`}
                    {noteText ? ` · ${noteText}` : ""}
                  </span>
                </div>
                <div className="lux-account-library-actions">
                  {item.can_withdraw ? (
                    <LuxButton
                      tone="secondary"
                      size="compact"
                      type="button"
                      disabled={withdrawMutation.isPending && withdrawMutation.variables?.id === item.id}
                      onClick={() => withdrawMutation.mutate(item)}
                    >
                      <Undo2 size={14} aria-hidden="true" />
                      {withdrawMutation.isPending && withdrawMutation.variables?.id === item.id ? "撤回中…" : "撤回"}
                    </LuxButton>
                  ) : null}
                </div>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
