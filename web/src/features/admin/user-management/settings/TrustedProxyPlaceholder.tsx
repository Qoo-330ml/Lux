import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { FormEvent, useState } from "react";
import { api } from "../../../../lib/api/client";
import { queryKeys } from "../../../../lib/api/query-keys";
import { LuxButton } from "../../../../components/ui";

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

  const savedCidrs = settingsQuery.data?.trustedProxyCidrs ?? [];
  const effectiveDraft = draft ?? savedCidrs.join("\n");

  const saveMutation = useMutation({
    mutationFn: (trustedProxyCidrs: string[]) => api.updateAdminSettings({ trustedProxyCidrs }),
    onSuccess: (data) => {
      const next = data.trustedProxyCidrs ?? [];
      setDraft(null);
      setNotice(next.length > 0 ? `已保存 ${next.length} 条可信代理规则，并已同步到内置 Hexgate。` : "已清空自定义可信代理规则，并已同步到内置 Hexgate。");
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminSettings });
    },
    onError: () => setNotice(""),
  });

  const parsedDraft = parseTrustedProxyCidrs(effectiveDraft);
  const changed = JSON.stringify(parsedDraft) !== JSON.stringify(savedCidrs);

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (saveMutation.isPending || !changed) return;
    setNotice("");
    saveMutation.mutate(parsedDraft);
  }

  return (
    <section className="lux-admin-panel lux-admin-user-profile-panel" aria-labelledby="lux-admin-user-proxy-title">
      <div className="lux-admin-panel-heading">
        <div><h2 id="lux-admin-user-proxy-title">可信代理</h2></div>
        <span className={savedCidrs.length > 0 ? "lux-user-badge is-active" : "lux-user-badge"}>
          {savedCidrs.length > 0 ? `已配置 ${savedCidrs.length} 项` : "仅默认网关"}
        </span>
      </div>
      <p className="lux-admin-muted">
        只有来自可信代理的连接才会采用 X-Forwarded-For 判断来源 IP。Docker 部署会自动信任容器运行时的默认网关，无需手工填写；此处可补充额外的前置反向代理 IP 或 CIDR 网段（如 Nginx / Lucky / Caddy），保存后内置 Hexgate 会自动同步继承。
      </p>
      {settingsQuery.isPending ? (
        <p className="lux-admin-muted" role="status">正在读取可信代理配置…</p>
      ) : settingsQuery.error ? (
        <p className="lux-error-copy" role="alert">读取可信代理配置失败：{settingsQuery.error.message}</p>
      ) : (
        <form className="lux-admin-form lux-admin-user-profile-form" onSubmit={handleSubmit}>
          <label>
            <span>可信代理 IP / CIDR 列表（每行或逗号分隔，最多 100 条）</span>
            <textarea
              aria-label="可信代理 IP 或 CIDR 列表"
              className="lux-admin-textarea"
              rows={4}
              placeholder={"192.168.10.6/32\n10.0.0.0/8"}
              value={effectiveDraft}
              disabled={saveMutation.isPending}
              onChange={(event) => {
                setNotice("");
                saveMutation.reset();
                setDraft(event.target.value);
              }}
            />
          </label>
          {saveMutation.error ? (
            <p className="lux-error-copy" role="alert">{saveMutation.error.message}</p>
          ) : null}
          <div className="lux-admin-user-profile-actions">
            <LuxButton tone="primary" type="submit" disabled={saveMutation.isPending || !changed}>
              {saveMutation.isPending ? "保存中…" : "保存可信代理"}
            </LuxButton>
            {notice ? <span role="status">{notice}</span> : null}
          </div>
        </form>
      )}
    </section>
  );
}
