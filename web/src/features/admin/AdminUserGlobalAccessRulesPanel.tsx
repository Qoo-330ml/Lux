import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { FormEvent } from "react";
import { useEffect, useState } from "react";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { AdminUserAccessBlacklistRule, AdminUserAccessBlacklistRuleType } from "../../lib/api/types";
import { LuxButton, LuxSelectField, LuxSwitch, LuxTextField, useLuxConfirm } from "../../components/ui";
import {
  accessBlacklistErrorMessage,
  normalizeClientName,
  ruleEffectConfirmation,
  ruleTypeLabel,
  validateRuleValue,
} from "./access-rules/validation";

const PAGE_SIZE = 20;
const globalRulesQueryKey = queryKeys.adminGlobalAccessBlacklistRoot;

type RuleFormNotice = { kind: "success" | "error"; message: string };

export function AdminUserGlobalAccessRulesPanel() {
  const confirm = useLuxConfirm();
  const queryClient = useQueryClient();
  const [page, setPage] = useState(1);
  const [ruleType, setRuleType] = useState<AdminUserAccessBlacklistRuleType>("DEVICE");
  const [matchValue, setMatchValue] = useState("");
  const [createEnabled, setCreateEnabled] = useState(true);
  const [validationError, setValidationError] = useState("");
  const [notice, setNotice] = useState<RuleFormNotice | null>(null);
  const rules = useQuery({
    queryKey: queryKeys.adminGlobalAccessBlacklist(page),
    queryFn: () => api.adminGlobalAccessBlacklistRules(page, PAGE_SIZE),
    retry: false,
  });

  const totalPages = Math.max(1, Math.ceil((rules.data?.totalCount ?? 0) / PAGE_SIZE));

  useEffect(() => {
    if (rules.data && page > totalPages) setPage(totalPages);
  }, [page, rules.data, totalPages]);

  const createRule = useMutation({
    mutationFn: (input: { ruleType: AdminUserAccessBlacklistRuleType; matchValue: string; isEnabled: boolean }) =>
      api.createAdminGlobalAccessBlacklistRule(input),
    onSuccess: (created) => {
      setMatchValue("");
      setRuleType("DEVICE");
      setCreateEnabled(true);
      setValidationError("");
      setNotice({ kind: "success", message: `规则已创建，服务器匹配值：${created.matchValue}` });
      setPage(1);
      void queryClient.invalidateQueries({ queryKey: globalRulesQueryKey });
    },
    onError: (error) => setNotice({
      kind: "error",
      message: accessBlacklistErrorMessage(error, "规则创建失败，请核对输入或稍后重试。", { allowDuplicate: true }),
    }),
  });

  const setRuleEnabled = useMutation({
    mutationFn: ({ ruleId, isEnabled }: { ruleId: string; isEnabled: boolean }) =>
      api.setAdminGlobalAccessBlacklistRuleEnabled(ruleId, isEnabled),
    onSuccess: ({ isEnabled }) => {
      setNotice({ kind: "success", message: isEnabled ? "规则已启用。" : "规则已停用。" });
      void queryClient.invalidateQueries({ queryKey: globalRulesQueryKey });
    },
    onError: (error) => setNotice({
      kind: "error",
      message: accessBlacklistErrorMessage(error, "规则状态更新失败，请重试。"),
    }),
  });

  const deleteRule = useMutation({
    mutationFn: (ruleId: string) => api.deleteAdminGlobalAccessBlacklistRule(ruleId),
    onSuccess: () => {
      setNotice({ kind: "success", message: "规则已删除。" });
      const remaining = Math.max(0, (rules.data?.totalCount ?? 1) - 1);
      const lastPage = Math.max(1, Math.ceil(remaining / PAGE_SIZE));
      if (page > lastPage) setPage(lastPage);
      void queryClient.invalidateQueries({ queryKey: globalRulesQueryKey });
    },
    onError: (error) => setNotice({
      kind: "error",
      message: accessBlacklistErrorMessage(error, "规则删除失败，请重试。"),
    }),
  });

  const mutationPending = createRule.isPending || setRuleEnabled.isPending || deleteRule.isPending;

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (mutationPending) return;
    const validation = validateRuleValue(ruleType, matchValue);
    if (validation) {
      setValidationError(validation);
      setNotice(null);
      return;
    }
    if (createEnabled && !(await confirm(ruleEffectConfirmation(ruleType, "global")))) return;

    setValidationError("");
    setNotice(null);
    const value = ruleType === "CLIENT" ? normalizeClientName(matchValue) : ruleType === "IP_CIDR" ? matchValue.trim() : matchValue;
    createRule.mutate({ ruleType, matchValue: value, isEnabled: createEnabled });
  }

  async function toggleRule(rule: AdminUserAccessBlacklistRule) {
    if (mutationPending) return;
    const isEnabled = !rule.isEnabled;
    if (isEnabled && !(await confirm(ruleEffectConfirmation(rule.ruleType, "global")))) return;
    setNotice(null);
    setRuleEnabled.mutate({ ruleId: rule.id, isEnabled });
  }

  async function confirmDelete(rule: AdminUserAccessBlacklistRule) {
    if (mutationPending) return;
    if (!(await confirm(`确认删除这条${ruleTypeLabel(rule.ruleType)}规则？删除后该匹配值不再阻止登录、已有会话或播放授权。`))) return;
    setNotice(null);
    deleteRule.mutate(rule.id);
  }

  return (
    <section className="lux-admin-panel lux-admin-user-policy-card lux-admin-global-access-rules" aria-labelledby="lux-admin-global-access-rules-title" aria-busy={mutationPending}>
      <div className="lux-admin-panel-heading">
        <div>
          <h2 id="lux-admin-global-access-rules-title">全站黑名单</h2>
          <p className="lux-admin-muted">规则命中时会阻止登录、撤销或拒绝已有会话，并阻止播放授权；全站规则适用于所有用户。</p>
        </div>
        {rules.data ? (
          <span className={rules.data.totalCount > 0 ? "lux-status-pill is-ready" : "lux-status-pill is-idle"}>
            {rules.data.totalCount} 条规则
          </span>
        ) : null}
      </div>
      <p className="lux-admin-muted">IP/CIDR 只依据连接 peer 或已配置的可信代理链判定，不直接信任客户端提交的转发头。保存的地址和网段由服务器校验并规范化。</p>

      <form className="lux-admin-form lux-users-policy-form lux-admin-global-access-form" aria-labelledby="lux-admin-global-access-rules-title" onSubmit={submit} aria-busy={mutationPending}>
        <div className="lux-users-form-grid-2">
          <label>规则类型
            <LuxSelectField aria-label="规则类型" value={ruleType} disabled={mutationPending} onChange={(event) => { setRuleType(event.target.value as AdminUserAccessBlacklistRuleType); setValidationError(""); setNotice(null); }}>
              <option value="DEVICE">设备 ID</option>
              <option value="CLIENT">客户端名称</option>
              <option value="IP_CIDR">IP/CIDR</option>
            </LuxSelectField>
          </label>
          <label>匹配值
            <LuxTextField aria-label="匹配值" value={matchValue} maxLength={256} autoCorrect="off" autoCapitalize="none" spellCheck={false} disabled={mutationPending} onChange={(event) => { setMatchValue(event.target.value); setValidationError(""); setNotice(null); }} placeholder={ruleType === "DEVICE" ? "输入设备 ID" : ruleType === "CLIENT" ? "输入客户端名称" : "例如 192.0.2.0/24 或 2001:db8::/32"} />
          </label>
        </div>
        <LuxSwitch className="lux-admin-toggle" checked={createEnabled} disabled={mutationPending} onChange={(event) => setCreateEnabled(event.target.checked)} label="创建后立即启用" />
        <div className="lux-admin-user-profile-actions">
          <LuxButton tone="primary" type="submit" disabled={mutationPending}>{createRule.isPending ? "正在保存…" : "添加全站规则"}</LuxButton>
        </div>
        <p className="lux-admin-muted">设备 ID 精确匹配；客户端名称忽略大小写并折叠连续空白；IP/CIDR 由服务器转换为规范的网络地址。</p>
        {validationError ? <p className="lux-error-copy" role="alert">{validationError}</p> : null}
      </form>

      {notice ? <p className={notice.kind === "error" ? "lux-error-copy" : "lux-admin-user-access-notice"} role={notice.kind === "error" ? "alert" : "status"}>{notice.message}</p> : null}

      {rules.isPending ? <p className="lux-admin-muted">正在读取全站规则…</p> : null}
      {rules.isError ? (
        <div className="lux-admin-access-block" role="alert">
          <p>读取全站规则失败，请重试。</p>
          <LuxButton tone="secondary" type="button" onClick={() => void rules.refetch()} disabled={rules.isFetching}>重新加载</LuxButton>
        </div>
      ) : null}
      {rules.data && rules.data.rules.length === 0 ? <p className="lux-admin-muted">当前没有全站规则。</p> : null}
      {rules.data && rules.data.rules.length > 0 ? (
        <>
          <div className="lux-admin-user-session-table-wrap">
            <table className="lux-admin-user-session-table lux-admin-global-access-rule-table">
              <thead><tr><th scope="col">类型</th><th scope="col">匹配值</th><th scope="col">状态</th><th scope="col">创建时间</th><th scope="col">操作</th></tr></thead>
              <tbody>
                {rules.data.rules.map((rule) => (
                  <tr key={rule.id}>
                    <th scope="row">{ruleTypeLabel(rule.ruleType)}</th>
                    <td><code>{rule.matchValue}</code></td>
                    <td><span className={rule.isEnabled ? "lux-admin-device-login-status is-active" : "lux-admin-device-login-status is-inactive"}>{rule.isEnabled ? "已启用" : "已停用"}</span></td>
                    <td><time dateTime={new Date(rule.createdAt * 1000).toISOString()}>{new Date(rule.createdAt * 1000).toLocaleString()}</time></td>
                    <td>
                      <div className="lux-admin-user-profile-actions">
                        <LuxButton tone="secondary" type="button" aria-label={`${rule.isEnabled ? "停用" : "启用"}规则 ${rule.id}`} onClick={() => toggleRule(rule)} disabled={mutationPending}>{rule.isEnabled ? "停用" : "启用"}</LuxButton>
                        <LuxButton tone="secondary" type="button" aria-label={`删除规则 ${rule.id}`} onClick={() => confirmDelete(rule)} disabled={mutationPending}>删除</LuxButton>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          <div className="lux-admin-pagination">
            <span>第 {page} / {totalPages} 页 · {rules.data.totalCount} 条全站规则（每页最多 {PAGE_SIZE} 条）</span>
            <div>
              <LuxButton tone="secondary" type="button" onClick={() => setPage((current) => Math.max(1, current - 1))} disabled={page <= 1}>上一页</LuxButton>
              <LuxButton tone="secondary" type="button" onClick={() => setPage((current) => Math.min(totalPages, current + 1))} disabled={page >= totalPages}>下一页</LuxButton>
            </div>
          </div>
        </>
      ) : null}
    </section>
  );
}
