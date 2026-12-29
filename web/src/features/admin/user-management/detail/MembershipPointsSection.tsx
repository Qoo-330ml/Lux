import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Coins, Send } from "lucide-react";
import { type FormEvent, useState } from "react";
import { Link } from "react-router-dom";
import type { AdminUser } from "../../../../lib/api/types";
import { LuxButton, LuxTextField, luxButtonClass } from "../../../../components/ui";
import {
  airdropHexUserPoints,
  fetchHexAdminUsers,
  fetchHexUserTransactions,
  findHexUserSummary,
  formatHexDateTime,
  formatHexExpiry,
  formatHexTxType,
  hexAdminUsersQueryKey,
  hexUserTransactionsQueryKey,
} from "../../users/hex-membership";

const TX_PAGE_SIZE = 20;

export function AdminUserMembershipPointsSection({ user }: { user: AdminUser }) {
  const queryClient = useQueryClient();
  const [txPage, setTxPage] = useState(1);
  const [amountInput, setAmountInput] = useState("50");
  const [noteInput, setNoteInput] = useState("管理员手工发放积分");
  const [statusMessage, setStatusMessage] = useState("");
  const [errorMessage, setErrorMessage] = useState("");

  const hexUsersQuery = useQuery({
    queryKey: hexAdminUsersQueryKey,
    queryFn: ({ signal }) => fetchHexAdminUsers(signal),
    retry: false,
    staleTime: 30_000,
  });

  const transactionsQuery = useQuery({
    queryKey: hexUserTransactionsQueryKey(user.id, txPage),
    queryFn: ({ signal }) => fetchHexUserTransactions(user.id, txPage, TX_PAGE_SIZE, signal),
    retry: false,
    staleTime: 10_000,
  });

  const summary = findHexUserSummary(hexUsersQuery.data, user.id, user.usernameNormalized);
  const expiry = formatHexExpiry(summary);
  const granules = summary?.granules ?? 0;
  const streak = summary?.checkin_streak ?? 0;
  const ipThresholdLabel = summary
    ? summary.ip_threshold
      ? `${summary.ip_threshold} IP`
      : `默认 ${summary.effective_ip_threshold || 2} IP`
    : "—";

  const airdropMutation = useMutation({
    mutationFn: (vars: { amount: number; note: string }) =>
      airdropHexUserPoints({
        emby_user_id: user.id,
        emby_user_name: user.usernameNormalized,
        amount: vars.amount,
        note: vars.note,
      }),
    onSuccess: async (result) => {
      setErrorMessage("");
      setStatusMessage(`已向 ${user.displayName || user.usernameNormalized} 发放 ${result.total_granules} 积分。`);
      setTxPage(1);
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: hexAdminUsersQueryKey }),
        queryClient.invalidateQueries({ queryKey: ["admin", "hex-user-transactions", user.id] }),
      ]);
    },
    onError: (err) => {
      setStatusMessage("");
      setErrorMessage(err instanceof Error ? err.message : "发放积分失败");
    },
  });

  function handleAirdropSubmit(event: FormEvent) {
    event.preventDefault();
    if (airdropMutation.isPending) return;
    const amount = Math.floor(Number(amountInput));
    if (!Number.isFinite(amount) || amount <= 0) {
      setStatusMessage("");
      setErrorMessage("请输入大于 0 的发放积分数。");
      return;
    }
    setErrorMessage("");
    setStatusMessage("");
    airdropMutation.mutate({
      amount,
      note: noteInput.trim() || "管理员手工发放积分",
    });
  }

  const txItems = transactionsQuery.data?.data ?? [];
  const txTotal = transactionsQuery.data?.total ?? 0;
  const txTotalPages = Math.max(1, Math.ceil(txTotal / TX_PAGE_SIZE));

  return (
    <>
      <section className="lux-users-card" aria-labelledby="lux-user-membership-heading">
        <div className="lux-users-card-heading">
          <div>
            <h2 id="lux-user-membership-heading">会员与积分</h2>
            <p>查看该用户的积分余额、签到连签、到期有效期与分组，并支持直接发放积分。</p>
          </div>
          <div className="lux-membership-head-actions">
            <Link className={luxButtonClass({ tone: "secondary", size: "compact" })} to="/admin/users?view=groups">
              编辑到期与分组
            </Link>
            <Link className={luxButtonClass({ tone: "secondary", size: "compact" })} to="/admin/payments?tab=points">
              积分运营后台
            </Link>
          </div>
        </div>
        <div className="lux-users-card-body lux-membership-body">
          <div className="lux-membership-grid">
            <div className="lux-membership-metric">
              <span className="lux-membership-metric-label">当前积分余额</span>
              <strong className="lux-membership-metric-value">
                <Coins size={16} aria-hidden="true" />
                {granules.toLocaleString("zh-CN")}
              </strong>
            </div>
            <div className="lux-membership-metric">
              <span className="lux-membership-metric-label">连续签到</span>
              <strong className="lux-membership-metric-value">
                {streak > 0 ? `${streak} 天` : "未签到"}
              </strong>
              {summary?.last_checkin_date ? (
                <span className="lux-membership-metric-sub">最近：{summary.last_checkin_date}</span>
              ) : null}
            </div>
            <div className="lux-membership-metric">
              <span className="lux-membership-metric-label">会员到期</span>
              <strong className={`lux-membership-metric-value is-${expiry.tone}`}>{expiry.label}</strong>
              {summary?.banned ? (
                <span className="lux-membership-metric-sub is-warn">
                  封禁中{summary.ban_reason ? `：${summary.ban_reason}` : ""}
                </span>
              ) : null}
            </div>
            <div className="lux-membership-metric">
              <span className="lux-membership-metric-label">并发 IP 阈值</span>
              <strong className="lux-membership-metric-value">{ipThresholdLabel}</strong>
              {summary?.groups?.length ? (
                <span className="lux-membership-metric-sub">分组：{summary.groups.join("、")}</span>
              ) : (
                <span className="lux-membership-metric-sub">未加入分组</span>
              )}
            </div>
          </div>

          <form className="lux-membership-airdrop-form" onSubmit={handleAirdropSubmit}>
            <div className="lux-membership-airdrop-fields">
              <label className="lux-membership-field">
                <span>发放积分数</span>
                <LuxTextField
                  type="number"
                  min={1}
                  step={1}
                  aria-label="发放积分数"
                  value={amountInput}
                  onChange={(event) => setAmountInput(event.target.value)}
                  required
                />
              </label>
              <label className="lux-membership-field is-grow">
                <span>流水备注</span>
                <LuxTextField
                  type="text"
                  aria-label="发放积分备注"
                  placeholder="例如：活动奖励、客服补偿"
                  value={noteInput}
                  onChange={(event) => setNoteInput(event.target.value)}
                />
              </label>
              <div className="lux-membership-field-submit">
                <LuxButton tone="primary" size="compact" type="submit" disabled={airdropMutation.isPending}>
                  <Send size={14} aria-hidden="true" />
                  {airdropMutation.isPending ? "发放中…" : "发放积分"}
                </LuxButton>
              </div>
            </div>
            {statusMessage ? <p className="lux-membership-notice is-ok" role="status">{statusMessage}</p> : null}
            {errorMessage ? <p className="lux-error-copy" role="alert">{errorMessage}</p> : null}
          </form>
        </div>
      </section>

      <section className="lux-users-card" aria-labelledby="lux-user-points-tx-heading">
        <div className="lux-users-card-heading">
          <div>
            <h2 id="lux-user-points-tx-heading">积分流水</h2>
            <p>记录该用户的签到、消费返利、商城兑换、空投发放与到期宽限扣分明细。</p>
          </div>
          <span className="lux-users-tag">共 {txTotal} 条</span>
        </div>
        <div className="lux-users-card-body">
          {transactionsQuery.isPending ? (
            <p className="lux-admin-muted" role="status">正在加载积分流水…</p>
          ) : transactionsQuery.isError ? (
            <div className="lux-membership-tx-state" role="alert">
              <span>{transactionsQuery.error instanceof Error ? transactionsQuery.error.message : "积分流水加载失败"}</span>
              <LuxButton tone="secondary" size="compact" type="button" onClick={() => void transactionsQuery.refetch()}>
                重试
              </LuxButton>
            </div>
          ) : txItems.length === 0 ? (
            <p className="lux-admin-muted">该用户暂无积分变动记录。</p>
          ) : (
            <>
              <div className="lux-users-table-scroll">
                <table className="lux-users-table" aria-label="用户积分流水">
                  <thead>
                    <tr>
                      <th scope="col">变动类型</th>
                      <th scope="col">积分变动</th>
                      <th scope="col">变动后余额</th>
                      <th scope="col">备注与操作人</th>
                      <th scope="col">时间</th>
                    </tr>
                  </thead>
                  <tbody>
                    {txItems.map((tx) => (
                      <tr key={tx.id}>
                        <td>{formatHexTxType(tx.type)}</td>
                        <td>
                          <span className={`lux-membership-tx-delta ${tx.amount_granules >= 0 ? "is-positive" : "is-negative"}`}>
                            {tx.amount_granules > 0 ? `+${tx.amount_granules}` : tx.amount_granules}
                          </span>
                        </td>
                        <td className="lux-membership-mono">{tx.balance_after.toLocaleString("zh-CN")}</td>
                        <td>
                          <span>{tx.note || "—"}</span>
                          {tx.operator ? <span className="lux-membership-operator"> · {tx.operator}</span> : null}
                        </td>
                        <td className="lux-membership-mono">{formatHexDateTime(tx.created_at)}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
              {txTotal > TX_PAGE_SIZE ? (
                <div className="lux-membership-tx-pager">
                  <span>第 {txPage} / {txTotalPages} 页</span>
                  <div className="lux-users-pager-actions">
                    <LuxButton
                      tone="secondary"
                      size="compact"
                      type="button"
                      disabled={txPage <= 1 || transactionsQuery.isFetching}
                      onClick={() => setTxPage((current) => Math.max(1, current - 1))}
                    >
                      上一页
                    </LuxButton>
                    <LuxButton
                      tone="secondary"
                      size="compact"
                      type="button"
                      disabled={txPage >= txTotalPages || transactionsQuery.isFetching}
                      onClick={() => setTxPage((current) => Math.min(txTotalPages, current + 1))}
                    >
                      下一页
                    </LuxButton>
                  </div>
                </div>
              ) : null}
            </>
          )}
        </div>
      </section>
    </>
  );
}
