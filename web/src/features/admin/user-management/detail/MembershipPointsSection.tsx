import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Coins, Send } from "lucide-react";
import { type FormEvent, useEffect, useMemo, useState } from "react";
import { Link } from "react-router-dom";
import type { AdminUser } from "../../../../lib/api/types";
import { LuxButton, LuxTextField, luxButtonClass } from "../../../../components/ui";
import {
  airdropHexUserPoints,
  fetchHexAdminUsers,
  fetchHexUserGroups,
  fetchHexUserTransactions,
  findHexUserSummary,
  formatHexDateInputValue,
  formatHexDateTime,
  formatHexExpiry,
  formatHexIpThreshold,
  formatHexTxType,
  hexAdminUsersQueryKey,
  hexUserGroupsQueryKey,
  hexUserTransactionsQueryKey,
  syncHexUserGroups,
  updateHexUserExpiry,
  updateHexUserIpThreshold,
} from "../../users/hex-membership";

const TX_PAGE_SIZE = 20;

export function AdminUserMembershipPointsSection({ user }: { user: AdminUser }) {
  const queryClient = useQueryClient();
  const [txPage, setTxPage] = useState(1);
  const [amountInput, setAmountInput] = useState("50");
  const [noteInput, setNoteInput] = useState("管理员手工发放积分");
  const [statusMessage, setStatusMessage] = useState("");
  const [errorMessage, setErrorMessage] = useState("");

  const [expiryDate, setExpiryDate] = useState("");
  const [neverExpires, setNeverExpires] = useState(false);
  const [expiryNotice, setExpiryNotice] = useState("");
  const [expiryError, setExpiryError] = useState("");

  const [ipThresholdInput, setIpThresholdInput] = useState("");
  const [ipNotice, setIpNotice] = useState("");
  const [ipError, setIpError] = useState("");

  const [selectedGroups, setSelectedGroups] = useState<Record<string, boolean>>({});
  const [groupsNotice, setGroupsNotice] = useState("");
  const [groupsError, setGroupsError] = useState("");

  const hexUsersQuery = useQuery({
    queryKey: hexAdminUsersQueryKey,
    queryFn: ({ signal }) => fetchHexAdminUsers(signal),
    retry: false,
    staleTime: 30_000,
  });

  const groupsQuery = useQuery({
    queryKey: hexUserGroupsQueryKey,
    queryFn: ({ signal }) => fetchHexUserGroups(signal),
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
  const groups = useMemo(() => groupsQuery.data ?? [], [groupsQuery.data]);
  const expiry = formatHexExpiry(summary);
  const ipThreshold = formatHexIpThreshold(summary);
  const granules = summary?.granules ?? 0;
  const streak = summary?.checkin_streak ?? 0;
  const effectiveDefaultIp = summary?.effective_ip_threshold || 2;

  const summaryExpiryKey = `${user.id}|${summary?.expires_at ?? ""}|${Boolean(summary?.never_expires)}`;
  useEffect(() => {
    setExpiryDate(formatHexDateInputValue(summary?.expires_at));
    setNeverExpires(Boolean(summary?.never_expires));
  }, [summaryExpiryKey, summary?.expires_at, summary?.never_expires]);

  const summaryIpKey = `${user.id}|${summary?.ip_threshold ?? 0}`;
  useEffect(() => {
    setIpThresholdInput(summary?.ip_threshold && summary.ip_threshold > 0 ? String(summary.ip_threshold) : "");
  }, [summaryIpKey, summary?.ip_threshold]);

  const groupMembershipKey = useMemo(
    () => `${user.id}|${groups.map((group) => `${group.id}:${Boolean(group.members?.includes(user.id))}`).join(",")}`,
    [groups, user.id],
  );
  useEffect(() => {
    setSelectedGroups(
      Object.fromEntries(groups.map((group) => [group.id, Boolean(group.members?.includes(user.id))])),
    );
  }, [groupMembershipKey, groups, user.id]);

  const invalidateMembership = () =>
    Promise.all([
      queryClient.invalidateQueries({ queryKey: hexAdminUsersQueryKey }),
      queryClient.invalidateQueries({ queryKey: hexUserGroupsQueryKey }),
    ]);

  const expiryMutation = useMutation({
    mutationFn: (vars: { expires_at: string; never_expires: boolean; cleared?: boolean }) =>
      updateHexUserExpiry(user.id, { expires_at: vars.expires_at, never_expires: vars.never_expires }),
    onSuccess: async (_data, vars) => {
      setExpiryError("");
      setExpiryNotice(
        vars.cleared
          ? "已清除到期设置。"
          : vars.never_expires
            ? "已设为永不过期。"
            : `到期时间已更新为 ${vars.expires_at}。`,
      );
      if (vars.cleared) {
        setExpiryDate("");
        setNeverExpires(false);
      }
      await invalidateMembership();
    },
    onError: (err) => {
      setExpiryNotice("");
      setExpiryError(err instanceof Error ? err.message : "更新到期时间失败");
    },
  });

  const ipMutation = useMutation({
    mutationFn: (threshold: number) => updateHexUserIpThreshold(user.id, threshold),
    onSuccess: async (_data, threshold) => {
      setIpError("");
      setIpNotice(threshold === 0 ? `已恢复默认并发阈值（${effectiveDefaultIp} IP）。` : `并发 IP 阈值已更新为 ${threshold} IP。`);
      await invalidateMembership();
    },
    onError: (err) => {
      setIpNotice("");
      setIpError(err instanceof Error ? err.message : "更新并发 IP 阈值失败");
    },
  });

  const groupsMutation = useMutation({
    mutationFn: (vars: { add: string[]; remove: string[] }) => syncHexUserGroups(user.id, vars.add, vars.remove),
    onSuccess: async () => {
      setGroupsError("");
      setGroupsNotice("所属用户组已更新。");
      await invalidateMembership();
    },
    onError: (err) => {
      setGroupsNotice("");
      setGroupsError(err instanceof Error ? err.message : "更新所属用户组失败");
    },
  });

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

  function handleExpirySubmit(event: FormEvent) {
    event.preventDefault();
    if (expiryMutation.isPending) return;
    if (!neverExpires && !expiryDate.trim()) {
      setExpiryNotice("");
      setExpiryError("请选择到期日期，或勾选「永不过期」。");
      return;
    }
    setExpiryError("");
    setExpiryNotice("");
    expiryMutation.mutate({
      expires_at: neverExpires ? "" : expiryDate.trim(),
      never_expires: neverExpires,
    });
  }

  function handleClearExpiry() {
    if (expiryMutation.isPending) return;
    setExpiryError("");
    setExpiryNotice("");
    expiryMutation.mutate({ expires_at: "", never_expires: false, cleared: true });
  }

  function handleIpSubmit(event: FormEvent) {
    event.preventDefault();
    if (ipMutation.isPending) return;
    const raw = ipThresholdInput.trim();
    const threshold = raw === "" ? 0 : Number(raw);
    if (!Number.isInteger(threshold) || threshold < 0 || threshold === 1) {
      setIpNotice("");
      setIpError("IP 阈值至少为 2；留空表示使用默认阈值。");
      return;
    }
    setIpError("");
    setIpNotice("");
    ipMutation.mutate(threshold);
  }

  function handleGroupsSubmit(event: FormEvent) {
    event.preventDefault();
    if (groupsMutation.isPending) return;
    const currentIds = new Set(groups.filter((group) => group.members?.includes(user.id)).map((group) => group.id));
    const desiredIds = new Set(groups.filter((group) => selectedGroups[group.id]).map((group) => group.id));
    const add = groups.filter((group) => desiredIds.has(group.id) && !currentIds.has(group.id)).map((group) => group.id);
    const remove = groups.filter((group) => !desiredIds.has(group.id) && currentIds.has(group.id)).map((group) => group.id);
    if (add.length === 0 && remove.length === 0) {
      setGroupsError("");
      setGroupsNotice("所属用户组未发生变化。");
      return;
    }
    setGroupsError("");
    setGroupsNotice("");
    groupsMutation.mutate({ add, remove });
  }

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
            <p>管理该用户的会员到期时间、并发 IP 阈值、所属用户组与积分余额，并支持直接发放积分。</p>
          </div>
          <div className="lux-membership-head-actions">
            <Link className={luxButtonClass({ tone: "secondary", size: "compact" })} to="/admin/users?view=groups">
              管理用户组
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
            </div>
            <div className="lux-membership-metric">
              <span className="lux-membership-metric-label">并发 IP 阈值</span>
              <strong className="lux-membership-metric-value">{ipThreshold.label}</strong>
              {summary?.groups?.length ? (
                <span className="lux-membership-metric-sub">分组：{summary.groups.join("、")}</span>
              ) : (
                <span className="lux-membership-metric-sub">未加入分组</span>
              )}
            </div>
          </div>

          <div className="lux-membership-editors">
            <form className="lux-membership-editor-panel" onSubmit={handleExpirySubmit}>
              <h3 className="lux-membership-editor-title">会员到期设置</h3>
              <div className="lux-membership-editor-controls">
                <LuxTextField
                  type="date"
                  aria-label="会员到期日期"
                  value={expiryDate}
                  disabled={neverExpires || expiryMutation.isPending}
                  onChange={(event) => setExpiryDate(event.target.value)}
                />
                <label className="lux-membership-check">
                  <input
                    type="checkbox"
                    aria-label="永不过期"
                    checked={neverExpires}
                    disabled={expiryMutation.isPending}
                    onChange={(event) => setNeverExpires(event.target.checked)}
                  />
                  <span>永不过期</span>
                </label>
              </div>
              <div className="lux-membership-editor-actions">
                <LuxButton tone="primary" size="compact" type="submit" disabled={expiryMutation.isPending}>
                  {expiryMutation.isPending ? "保存中…" : "保存到期"}
                </LuxButton>
                <LuxButton
                  tone="secondary"
                  size="compact"
                  type="button"
                  disabled={expiryMutation.isPending}
                  onClick={handleClearExpiry}
                >
                  清除到期
                </LuxButton>
              </div>
              {expiryNotice ? <p className="lux-membership-notice is-ok" role="status">{expiryNotice}</p> : null}
              {expiryError ? <p className="lux-error-copy" role="alert">{expiryError}</p> : null}
            </form>

            <form className="lux-membership-editor-panel" onSubmit={handleIpSubmit}>
              <h3 className="lux-membership-editor-title">并发 IP 阈值</h3>
              <div className="lux-membership-editor-controls">
                <LuxTextField
                  type="number"
                  min={2}
                  step={1}
                  aria-label="并发 IP 阈值"
                  placeholder={`默认 ${effectiveDefaultIp} IP`}
                  value={ipThresholdInput}
                  disabled={ipMutation.isPending}
                  onChange={(event) => setIpThresholdInput(event.target.value)}
                />
                <LuxButton tone="secondary" size="compact" type="submit" disabled={ipMutation.isPending}>
                  {ipMutation.isPending ? "保存中…" : "保存阈值"}
                </LuxButton>
              </div>
              <p className="lux-membership-editor-hint">留空则跟随系统默认阈值（{effectiveDefaultIp} IP），自定义值最小为 2。</p>
              {ipNotice ? <p className="lux-membership-notice is-ok" role="status">{ipNotice}</p> : null}
              {ipError ? <p className="lux-error-copy" role="alert">{ipError}</p> : null}
            </form>

            <form className="lux-membership-editor-panel" onSubmit={handleGroupsSubmit}>
              <h3 className="lux-membership-editor-title">所属用户组</h3>
              {groups.length > 0 ? (
                <>
                  <div className="lux-membership-group-list">
                    {groups.map((group) => (
                      <label key={group.id} className="lux-membership-check">
                        <input
                          type="checkbox"
                          checked={Boolean(selectedGroups[group.id])}
                          disabled={groupsMutation.isPending}
                          onChange={(event) =>
                            setSelectedGroups((current) => ({ ...current, [group.id]: event.target.checked }))
                          }
                        />
                        <span>{group.name}</span>
                      </label>
                    ))}
                  </div>
                  <div className="lux-membership-editor-actions">
                    <LuxButton tone="secondary" size="compact" type="submit" disabled={groupsMutation.isPending}>
                      {groupsMutation.isPending ? "保存中…" : "保存分组"}
                    </LuxButton>
                  </div>
                </>
              ) : (
                <p className="lux-membership-editor-hint">
                  暂无用户组，可前往 <Link to="/admin/users?view=groups">用户组</Link> 创建后分配。
                </p>
              )}
              {groupsNotice ? <p className="lux-membership-notice is-ok" role="status">{groupsNotice}</p> : null}
              {groupsError ? <p className="lux-error-copy" role="alert">{groupsError}</p> : null}
            </form>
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
