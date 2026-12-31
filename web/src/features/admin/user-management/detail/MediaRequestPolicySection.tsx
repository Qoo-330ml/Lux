import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useEffect, useState } from "react";
import { Link } from "react-router-dom";
import { LuxButton, LuxSelectField, LuxTextField } from "../../../../components/ui";
import type { AdminUser } from "../../../../lib/api/types";
import {
  fetchHexUserMediaRequestPolicy,
  HEX_MEDIA_REQUEST_POLICY_MODE_LABELS,
  type HexMediaRequestPolicy,
  hexUserMediaRequestPolicyQueryKey,
  resetHexUserMediaRequestPolicy,
  saveHexUserMediaRequestPolicy,
} from "../../users/hex-membership";

const INHERIT_MODE = "__inherit__";

type PolicyDraft = {
  mode: string;
  max_pending_requests: number;
  max_requests_per_day: number;
  max_requests_per_week: number;
  granules_cost_movie: number;
  granules_cost_series: number;
  default_rule_set_id: number | null;
};

function draftFromPolicy(policy: HexMediaRequestPolicy, isOverride: boolean): PolicyDraft {
  return {
    mode: isOverride ? policy.mode : INHERIT_MODE,
    max_pending_requests: policy.max_pending_requests,
    max_requests_per_day: policy.max_requests_per_day,
    max_requests_per_week: policy.max_requests_per_week,
    granules_cost_movie: policy.granules_cost_movie,
    granules_cost_series: policy.granules_cost_series,
    default_rule_set_id: policy.default_rule_set_id ?? null,
  };
}

function sourceLabel(source: "user_override" | "group" | "default"): string {
  if (source === "user_override") return "单用户单独设置";
  if (source === "group") return "继承所属用户组";
  return "继承默认策略";
}

export function AdminUserMediaRequestPolicySection({ user }: { user: AdminUser }) {
  if (user.deletedAt != null) {
    return (
      <section className="lux-admin-panel lux-admin-user-profile-panel" aria-labelledby="lux-admin-user-media-request-title">
        <div className="lux-admin-panel-heading">
          <div>
            <h2 id="lux-admin-user-media-request-title">求片与虚拟目录权限</h2>
          </div>
        </div>
        <p className="lux-admin-muted">回收站中的账号求片权限为只读，恢复后可修改。</p>
      </section>
    );
  }

  if (user.canManageServer) {
    return (
      <section className="lux-admin-panel lux-admin-user-profile-panel" aria-labelledby="lux-admin-user-media-request-title">
        <div className="lux-admin-panel-heading">
          <div>
            <h2 id="lux-admin-user-media-request-title">求片与虚拟目录权限</h2>
          </div>
        </div>
        <p className="lux-admin-muted">
          该账号为 Lux 管理员，虚拟目录收藏固定为「直接订阅（免审核、不限配额与积分）」。可在{" "}
          <Link to="/admin/sources?tab=virtual">订阅引擎 → 虚拟目录</Link> 管理全局总开关。
        </p>
      </section>
    );
  }

  return <AdminUserMediaRequestPolicyEditor user={user} />;
}

function AdminUserMediaRequestPolicyEditor({ user }: { user: AdminUser }) {
  const queryClient = useQueryClient();
  const [draft, setDraft] = useState<PolicyDraft | null>(null);
  const [notice, setNotice] = useState("");
  const [error, setError] = useState("");

  const policyQuery = useQuery({
    queryKey: hexUserMediaRequestPolicyQueryKey(user.id),
    queryFn: ({ signal }) => fetchHexUserMediaRequestPolicy(user.id, signal),
    retry: false,
    staleTime: 15_000,
  });

  const serverData = policyQuery.data;
  const serverSignature = serverData
    ? `${serverData.source}|${JSON.stringify(serverData.user_override ?? serverData.effective_policy)}`
    : "";

  useEffect(() => {
    if (!serverData) return;
    const base = serverData.user_override ?? serverData.effective_policy;
    setDraft(draftFromPolicy(base, Boolean(serverData.user_override)));
  }, [serverSignature, serverData]);

  const saveMutation = useMutation({
    mutationFn: async (next: PolicyDraft) => {
      if (next.mode === INHERIT_MODE) {
        await resetHexUserMediaRequestPolicy(user.id);
        return "inherited";
      }
      await saveHexUserMediaRequestPolicy(user.id, {
        mode: next.mode,
        max_pending_requests: Math.max(0, next.max_pending_requests),
        max_requests_per_day: Math.max(0, next.max_requests_per_day),
        max_requests_per_week: Math.max(0, next.max_requests_per_week),
        granules_cost_movie: Math.max(0, next.granules_cost_movie),
        granules_cost_series: Math.max(0, next.granules_cost_series),
        default_rule_set_id: next.default_rule_set_id,
      });
      return "saved";
    },
    onSuccess: (result) => {
      setError("");
      setNotice(result === "inherited" ? "已恢复跟随用户组 / 默认策略。" : "已保存该用户的求片权限设置。");
      void queryClient.invalidateQueries({ queryKey: hexUserMediaRequestPolicyQueryKey(user.id) });
    },
    onError: (cause) => {
      setNotice("");
      setError(cause instanceof Error ? cause.message : "保存求片权限失败");
    },
  });

  const handleSubmit = (event: FormEvent) => {
    event.preventDefault();
    if (!draft || saveMutation.isPending) return;
    setNotice("");
    setError("");
    saveMutation.mutate(draft);
  };

  if (policyQuery.isPending) {
    return (
      <section className="lux-admin-panel lux-admin-user-profile-panel" aria-labelledby="lux-admin-user-media-request-title">
        <div className="lux-admin-panel-heading">
          <div>
            <h2 id="lux-admin-user-media-request-title">求片与虚拟目录权限</h2>
          </div>
        </div>
        <p className="lux-admin-muted">正在读取求片权限…</p>
      </section>
    );
  }

  if (policyQuery.error || !serverData || !draft) {
    return (
      <section className="lux-admin-panel lux-admin-user-profile-panel" aria-labelledby="lux-admin-user-media-request-title">
        <div className="lux-admin-panel-heading">
          <div>
            <h2 id="lux-admin-user-media-request-title">求片与虚拟目录权限</h2>
          </div>
        </div>
        <p className="lux-admin-muted">
          暂时无法读取该用户的求片权限配置。可先在{" "}
          <Link to="/admin/users?view=groups">用户与权限 → 用户组</Link> 管理用户组默认策略。
        </p>
      </section>
    );
  }

  const effectiveModeLabel =
    HEX_MEDIA_REQUEST_POLICY_MODE_LABELS[serverData.effective_policy.mode] ??
    serverData.effective_policy.mode;
  const isCustom = draft.mode !== INHERIT_MODE;
  const baseDraft = draftFromPolicy(
    serverData.user_override ?? serverData.effective_policy,
    Boolean(serverData.user_override),
  );
  const hasChanges = JSON.stringify(draft) !== JSON.stringify(baseDraft);

  return (
    <section className="lux-admin-panel lux-admin-user-profile-panel" aria-labelledby="lux-admin-user-media-request-title">
      <div className="lux-admin-panel-heading">
        <div>
          <h2 id="lux-admin-user-media-request-title">求片与虚拟目录权限</h2>
          <p className="lux-admin-muted">
            当前生效：{effectiveModeLabel}（{sourceLabel(serverData.source)}）。优先级：单用户设置 &gt; 所属用户组 &gt;{" "}
            <Link to="/admin/users?view=groups">默认策略</Link>。
          </p>
        </div>
      </div>

      <form className="lux-admin-form" onSubmit={handleSubmit}>
        <label className="lux-admin-field">
          <span>权限策略</span>
          <LuxSelectField
            aria-label="单用户求片权限模式"
            value={draft.mode}
            onChange={(event) => {
              setNotice("");
              setError("");
              setDraft({ ...draft, mode: event.target.value });
            }}
          >
            <option value={INHERIT_MODE}>跟随所属用户组 / 默认策略</option>
            <option value="disabled">{HEX_MEDIA_REQUEST_POLICY_MODE_LABELS.disabled}</option>
            <option value="view_only">{HEX_MEDIA_REQUEST_POLICY_MODE_LABELS.view_only}</option>
            <option value="request_review">{HEX_MEDIA_REQUEST_POLICY_MODE_LABELS.request_review}</option>
            <option value="auto_approve">{HEX_MEDIA_REQUEST_POLICY_MODE_LABELS.auto_approve}</option>
          </LuxSelectField>
        </label>

        {isCustom ? (
          <div className="lux-admin-form-grid" style={{ display: "grid", gridTemplateColumns: "repeat(auto-fit, minmax(130px, 1fr))", gap: "12px" }}>
            <label className="lux-admin-field">
              <span>待审上限</span>
              <LuxTextField
                type="number"
                min={0}
                max={500}
                value={String(draft.max_pending_requests)}
                onChange={(event) =>
                  setDraft({ ...draft, max_pending_requests: Number.parseInt(event.target.value, 10) || 0 })
                }
              />
            </label>
            <label className="lux-admin-field">
              <span>每日上限</span>
              <LuxTextField
                type="number"
                min={0}
                max={500}
                value={String(draft.max_requests_per_day)}
                onChange={(event) =>
                  setDraft({ ...draft, max_requests_per_day: Number.parseInt(event.target.value, 10) || 0 })
                }
              />
            </label>
            <label className="lux-admin-field">
              <span>每周上限</span>
              <LuxTextField
                type="number"
                min={0}
                max={2000}
                value={String(draft.max_requests_per_week)}
                onChange={(event) =>
                  setDraft({ ...draft, max_requests_per_week: Number.parseInt(event.target.value, 10) || 0 })
                }
              />
            </label>
            <label className="lux-admin-field">
              <span>电影消耗积分</span>
              <LuxTextField
                type="number"
                min={0}
                value={String(draft.granules_cost_movie)}
                onChange={(event) =>
                  setDraft({ ...draft, granules_cost_movie: Number.parseInt(event.target.value, 10) || 0 })
                }
              />
            </label>
            <label className="lux-admin-field">
              <span>剧集消耗积分</span>
              <LuxTextField
                type="number"
                min={0}
                value={String(draft.granules_cost_series)}
                onChange={(event) =>
                  setDraft({ ...draft, granules_cost_series: Number.parseInt(event.target.value, 10) || 0 })
                }
              />
            </label>
          </div>
        ) : (
          <p className="lux-admin-muted">
            配额（待审 / 日 / 周）：{serverData.effective_policy.max_pending_requests} /{" "}
            {serverData.effective_policy.max_requests_per_day} / {serverData.effective_policy.max_requests_per_week}
            {" · "}积分消耗（影 / 剧）：{serverData.effective_policy.granules_cost_movie} /{" "}
            {serverData.effective_policy.granules_cost_series}
          </p>
        )}

        <div className="lux-admin-user-profile-actions">
          <LuxButton tone="primary" type="submit" disabled={!hasChanges || saveMutation.isPending}>
            {saveMutation.isPending ? "保存中…" : "保存求片权限"}
          </LuxButton>
          {error ? <span role="alert">{error}</span> : null}
          {notice ? <span role="status">{notice}</span> : null}
        </div>
      </form>
    </section>
  );
}
