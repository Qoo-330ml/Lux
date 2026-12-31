import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { FormEvent, useState } from "react";
import { api } from "../../../../lib/api/client";
import { queryKeys } from "../../../../lib/api/query-keys";
import { LuxButton, LuxSwitch } from "../../../../components/ui";

function parseTrustedProxyCidrs(raw: string): string[] {
  const seen = new Set<string>();
  const cidrs: string[] = [];
  for (const token of raw.split(/[\s,;]+/)) {
    const trimmed = token.trim();
    if (!trimmed) continue;
    const key = trimmed.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    cidrs.push(trimmed);
  }
  return cidrs;
}

export function TrustedProxyPlaceholder() {
  const queryClient = useQueryClient();
  const settingsQuery = useQuery({
    queryKey: queryKeys.adminSettings,
    queryFn: () => api.adminSettings(),
    retry: false,
  });
  const [draft, setDraft] = useState<string | null>(null);
  const [notice, setNotice] = useState("");

  const savedTrustPrivate = settingsQuery.data?.trustPrivateProxies ?? true;
  const savedCidrs = settingsQuery.data?.trustedProxyCidrs ?? [];
  const effectiveDraft = draft ?? savedCidrs.join("\n");

  const saveCidrsMutation = useMutation({
    mutationFn: (trustedProxyCidrs: string[]) => api.updateAdminSettings({ trustedProxyCidrs }),
    onSuccess: (data) => {
      const next = data.trustedProxyCidrs ?? [];
      queryClient.setQueryData(queryKeys.adminSettings, (prev: Record<string, unknown> | undefined) => (
        prev ? { ...prev, ...data, trustedProxyCidrs: next } : prev
      ));
      setDraft(null);
      setNotice(next.length > 0 ? `已保存 ${next.length} 条可信代理规则，并已全局生效。` : "已清空自定义可信代理规则，并已全局生效。");
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminSettings });
    },
    onError: () => setNotice(""),
  });

  const togglePrivateMutation = useMutation({
    mutationFn: (trustPrivateProxies: boolean) => api.updateAdminSettings({ trustPrivateProxies }),
    onSuccess: (data, submitted) => {
      const enabled = data.trustPrivateProxies ?? submitted;
      queryClient.setQueryData(queryKeys.adminSettings, (prev: Record<string, unknown> | undefined) => (
        prev ? { ...prev, ...data, trustPrivateProxies: enabled } : prev
      ));
      setNotice(
        enabled
          ? "已开启信任私网前置反代，局域网与本机反代将自动生效。"
          : "已关闭信任私网前置反代，仅信任下方显式规则与容器默认网关。",
      );
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminSettings });
    },
    onError: () => setNotice(""),
  });

  const parsedDraft = parseTrustedProxyCidrs(effectiveDraft);
  const changed = JSON.stringify(parsedDraft) !== JSON.stringify(savedCidrs);
  const pending = saveCidrsMutation.isPending || togglePrivateMutation.isPending;
  const saveError = saveCidrsMutation.error ?? togglePrivateMutation.error;
  const badgeText = savedTrustPrivate
    ? savedCidrs.length > 0
      ? `私网 + ${savedCidrs.length} 项`
      : "已启用私网信任"
    : savedCidrs.length > 0
      ? `已配置 ${savedCidrs.length} 项`
      : "仅默认网关";

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending || !changed) return;
    setNotice("");
    togglePrivateMutation.reset();
    saveCidrsMutation.mutate(parsedDraft);
  }

  function handleTogglePrivate(enabled: boolean) {
    if (pending) return;
    setNotice("");
    saveCidrsMutation.reset();
    togglePrivateMutation.mutate(enabled);
  }

  return (
    <section className="lux-admin-panel lux-admin-user-policy-card" aria-labelledby="lux-admin-user-proxy-title">
      <div className="lux-admin-panel-heading">
        <div>
          <h2 id="lux-admin-user-proxy-title">可信代理</h2>
          <p className="lux-admin-muted">
            只有来自可信代理的连接才会采用 X-Forwarded-For 判断来源 IP。Docker 部署会自动信任容器运行时的默认网关；开启下方开关后，局域网内的 Lucky / Nginx / Caddy 等私网反代无需手动填写 IP，保存后全站与 302 播放链路会自动同步继承。
          </p>
        </div>
        <span className={savedTrustPrivate || savedCidrs.length > 0 ? "lux-status-pill is-ready" : "lux-status-pill is-idle"}>
          {badgeText}
        </span>
      </div>
      {settingsQuery.isPending ? (
        <p className="lux-admin-muted">正在读取可信代理配置…</p>
      ) : settingsQuery.error ? (
        <p className="lux-error-copy" role="alert">读取可信代理配置失败：{settingsQuery.error.message}</p>
      ) : (
        <form className="lux-admin-form lux-users-policy-form" aria-labelledby="lux-admin-user-proxy-title" onSubmit={handleSubmit}>
          <LuxSwitch
            className="lux-admin-toggle"
            aria-label="信任私网前置反代"
            checked={savedTrustPrivate}
            disabled={pending}
            onChange={(event) => handleTogglePrivate(event.currentTarget.checked)}
            label="信任私网前置反代（默认开启）"
            description="自动信任 127.0.0.0/8、10.0.0.0/8、172.16.0.0/12、192.168.0.0/16、::1/128、fc00::/7。如运行在多租户或不可信局域网，可关闭此开关并在下方仅填精确反代 IP。"
          />
          <label>
            <span>额外可信代理 IP / CIDR 列表（每行或逗号分隔，最多 100 条）</span>
            <textarea
              aria-label="可信代理 IP 或 CIDR 列表"
              className="lux-admin-textarea"
              rows={4}
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
              placeholder={"192.168.10.6/32\n10.0.0.0/8"}
              value={effectiveDraft}
              disabled={pending}
              onChange={(event) => {
                setNotice("");
                saveCidrsMutation.reset();
                setDraft(event.target.value);
              }}
            />
          </label>
          {saveError ? (
            <p className="lux-error-copy" role="alert">{saveError.message}</p>
          ) : null}
          <div className="lux-admin-user-profile-actions">
            <LuxButton tone="primary" type="submit" disabled={pending || !changed}>
              {saveCidrsMutation.isPending ? "保存中…" : "保存可信代理"}
            </LuxButton>
            {notice ? <span role="status">{notice}</span> : null}
          </div>
        </form>
      )}
    </section>
  );
}
