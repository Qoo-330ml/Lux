import "./admin-api-key-panel.css";
import { Copy, Eye, EyeOff, KeyRound, Pencil, Plus, RefreshCw, Trash2 } from "lucide-react";
import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "../../lib/api/client";
import { copyTextToClipboard } from "../../lib/clipboard";
import { queryKeys } from "../../lib/api/query-keys";
import type { AdminApiToken, ApiTokenScope } from "../../lib/api/types";
import { LuxButton, LuxCheckbox, LuxDialog, LuxTextField, useLuxConfirm } from "../../components/ui";

type ScopeMeta = {
  id: ApiTokenScope;
  label: string;
  description: string;
  highPrivilege?: boolean;
};

const SCOPE_OPTIONS: ScopeMeta[] = [
  {
    id: "admin",
    label: "服务器管理（含 Emby API）",
    description: "可调用 Lux /api/v1、Emby 兼容接口、后台管理接口及 302 播放兜底。持有此权限等同于服务器管理员，切勿填入不受信任的回调 URL。",
    highPrivilege: true,
  },
  {
    id: "share_transfer",
    label: "分享转存",
    description: "仅允许调用外部分享链接转存入口（/api/hex/share-transfer），适合快捷指令或自动化转存脚本。",
  },
  {
    id: "webhook",
    label: "外部回调",
    description: "仅允许企业微信应用回调与外部 Emby Webhook 入口（/api/hex/wechatwork/callback、/api/hex/emby/event）。",
  },
];

const SCOPE_LABELS: Record<ApiTokenScope, string> = {
  admin: "服务器管理",
  share_transfer: "分享转存",
  webhook: "外部回调",
};

function maskToken(token: string): string {
  if (token.length <= 14) return "••••••••••••";
  return `${token.slice(0, 8)}••••••••••••${token.slice(-4)}`;
}

function formatCreatedAt(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;
  return date.toLocaleString("zh-CN", {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

type EditorState =
  | { mode: "create"; name: string; scopes: ApiTokenScope[] }
  | { mode: "edit"; token: AdminApiToken; name: string; scopes: ApiTokenScope[] };

export function AdminApiKeyPanel() {
  const confirm = useLuxConfirm();
  const queryClient = useQueryClient();
  const [notice, setNotice] = useState<string | null>(null);
  const [revealedIds, setRevealedIds] = useState<Record<string, boolean>>({});
  const [editor, setEditor] = useState<EditorState | null>(null);
  const [editorError, setEditorError] = useState<string | null>(null);

  const tokensQuery = useQuery({
    queryKey: queryKeys.adminApiTokens,
    queryFn: () => api.adminApiTokens(),
  });

  const invalidateTokens = () => {
    void queryClient.invalidateQueries({ queryKey: queryKeys.adminApiTokens });
    void queryClient.invalidateQueries({ queryKey: queryKeys.adminApiKey });
  };

  const createToken = useMutation({
    mutationFn: (input: { name: string; scopes: ApiTokenScope[] }) => api.createAdminApiToken(input),
    onSuccess: (data) => {
      invalidateTokens();
      setRevealedIds((prev) => ({ ...prev, [data.token.id]: true }));
      setEditor(null);
      setEditorError(null);
      setNotice(`已创建令牌「${data.token.name}」，可随时在此查看或复制。`);
    },
    onError: (error) => {
      setEditorError(error instanceof Error ? error.message : "创建令牌失败，请重试。");
    },
  });

  const updateToken = useMutation({
    mutationFn: (input: { id: string; name: string; scopes: ApiTokenScope[] }) =>
      api.updateAdminApiToken(input.id, { name: input.name, scopes: input.scopes }),
    onSuccess: (data) => {
      invalidateTokens();
      setEditor(null);
      setEditorError(null);
      setNotice(`已更新令牌「${data.token.name}」的名称与权限。`);
    },
    onError: (error) => {
      setEditorError(error instanceof Error ? error.message : "更新令牌失败，请重试。");
    },
  });

  const rotateToken = useMutation({
    mutationFn: (id: string) => api.rotateAdminApiToken(id),
    onSuccess: (data) => {
      invalidateTokens();
      setRevealedIds((prev) => ({ ...prev, [data.token.id]: true }));
      setNotice(`令牌「${data.token.name}」已轮换，旧密钥已立即失效。`);
    },
    onError: (error) => {
      setNotice(error instanceof Error ? error.message : "令牌轮换失败，请重试。");
    },
  });

  const deleteToken = useMutation({
    mutationFn: (id: string) => api.deleteAdminApiToken(id),
    onSuccess: (_data, id) => {
      invalidateTokens();
      setRevealedIds((prev) => {
        if (!prev[id]) return prev;
        const next = { ...prev };
        delete next[id];
        return next;
      });
      setNotice("令牌已撤销并立即失效。");
    },
    onError: (error) => {
      setNotice(error instanceof Error ? error.message : "令牌撤销失败，请重试。");
    },
  });

  const tokens = tokensQuery.data?.tokens ?? [];
  const busy =
    tokensQuery.isPending
    || createToken.isPending
    || updateToken.isPending
    || rotateToken.isPending
    || deleteToken.isPending;

  const openCreateDialog = () => {
    setEditorError(null);
    setEditor({ mode: "create", name: "", scopes: ["admin"] });
  };

  const openEditDialog = (item: AdminApiToken) => {
    setEditorError(null);
    setEditor({
      mode: "edit",
      token: item,
      name: item.name,
      scopes: [...item.scopes],
    });
  };

  const toggleScope = (scope: ApiTokenScope) => {
    setEditor((prev) => {
      if (!prev) return prev;
      const exists = prev.scopes.includes(scope);
      const nextScopes = exists
        ? prev.scopes.filter((item) => item !== scope)
        : [...prev.scopes, scope];
      return { ...prev, scopes: nextScopes };
    });
    setEditorError(null);
  };

  const submitEditor = () => {
    if (!editor) return;
    const trimmedName = editor.name.trim();
    if (!trimmedName) {
      setEditorError("请填写令牌名称，便于区分用途。");
      return;
    }
    if (editor.scopes.length === 0) {
      setEditorError("请至少勾选一个权限范围。");
      return;
    }
    setEditorError(null);
    if (editor.mode === "create") {
      createToken.mutate({ name: trimmedName, scopes: editor.scopes });
    } else {
      updateToken.mutate({ id: editor.token.id, name: trimmedName, scopes: editor.scopes });
    }
  };

  const copyToken = async (item: AdminApiToken) => {
    const copied = await copyTextToClipboard(item.token);
    setNotice(copied ? `已复制令牌「${item.name}」。` : "复制失败，请点击显示明文后手动复制。");
  };

  const handleRotate = async (item: AdminApiToken) => {
    if (await confirm(`轮换「${item.name}」后，所有使用旧密钥的脚本或回调都会立即失效，继续吗？`)) {
      setNotice(null);
      rotateToken.mutate(item.id);
    }
  };

  const handleDelete = async (item: AdminApiToken) => {
    if (await confirm({
      title: `撤销令牌「${item.name}」？`,
      description: "撤销后该令牌会立即失效，且无法恢复。使用该令牌的脚本、企微回调或分享转存将停止工作。",
      confirmLabel: "确认撤销",
      tone: "danger",
    })) {
      setNotice(null);
      deleteToken.mutate(item.id);
    }
  };

  return (
    <div className="lux-account-api-key-panel" aria-labelledby="admin-api-key-heading">
      <div className="lux-setting-block-heading">
        <div>
          <strong id="admin-api-key-heading"><KeyRound size={16} aria-hidden="true" />API 令牌</strong>
          <p>统一管理 Lux、Emby 与分享转存/企业微信回调令牌。按用途分别创建并勾选最小权限，企业微信回调与分享转存页会自动选用对应权限的令牌生成地址。</p>
        </div>
        <LuxButton tone="primary" size="compact" type="button" onClick={openCreateDialog} disabled={busy}>
          <Plus size={15} />新建令牌
        </LuxButton>
      </div>

      <div className="lux-account-api-key-warning" role="note">
        请按最小权限原则拆分令牌：勾选「服务器管理」的令牌等同于管理员权限，切勿直接用于公开回调 URL 或聊天记录。
      </div>

      {tokensQuery.isPending ? <p className="lux-account-api-key-status" role="status">正在读取 API 令牌…</p> : null}
      {tokensQuery.error ? <p className="lux-error-copy" role="alert">API 令牌暂时无法读取：{tokensQuery.error.message}</p> : null}

      {!tokensQuery.isPending && !tokensQuery.error ? (
        tokens.length === 0 ? (
          <div className="lux-api-token-empty">
            <p>尚未创建任何 API 令牌。点击右上角「新建令牌」按用途勾选权限即可生成。</p>
          </div>
        ) : (
          <ul className="lux-api-token-list" aria-label="已配置的 API 令牌">
            {tokens.map((item) => {
              const revealed = Boolean(revealedIds[item.id]);
              return (
                <li key={item.id} className="lux-api-token-card">
                  <div className="lux-api-token-head">
                    <div className="lux-api-token-title-row">
                      <strong>{item.name}</strong>
                      <span className="lux-api-token-meta">创建于 {formatCreatedAt(item.createdAt)}</span>
                    </div>
                    <div className="lux-api-token-scopes" aria-label="令牌权限">
                      {item.scopes.map((scope) => (
                        <span
                          key={scope}
                          className={`lux-api-token-scope-badge ${scope === "admin" ? "is-high" : ""}`}
                        >
                          {SCOPE_LABELS[scope]}
                        </span>
                      ))}
                    </div>
                  </div>

                  <div className="lux-api-token-secret-row">
                    <code aria-label={`${item.name} 令牌值`}>{revealed ? item.token : maskToken(item.token)}</code>
                    <div className="lux-account-api-key-actions">
                      <LuxButton
                        tone="secondary"
                        size="compact"
                        type="button"
                        onClick={() => setRevealedIds((prev) => ({ ...prev, [item.id]: !prev[item.id] }))}
                      >
                        {revealed ? <EyeOff size={14} /> : <Eye size={14} />}
                        {revealed ? "隐藏" : "显示"}
                      </LuxButton>
                      <LuxButton tone="secondary" size="compact" type="button" onClick={() => void copyToken(item)} disabled={busy}>
                        <Copy size={14} />复制
                      </LuxButton>
                      <LuxButton tone="secondary" size="compact" type="button" onClick={() => openEditDialog(item)} disabled={busy}>
                        <Pencil size={14} />编辑
                      </LuxButton>
                      <LuxButton tone="secondary" size="compact" type="button" onClick={() => void handleRotate(item)} disabled={busy}>
                        <RefreshCw size={14} />轮换
                      </LuxButton>
                      <LuxButton tone="danger" size="compact" type="button" onClick={() => void handleDelete(item)} disabled={busy}>
                        <Trash2 size={14} />撤销
                      </LuxButton>
                    </div>
                  </div>
                </li>
              );
            })}
          </ul>
        )
      ) : null}

      {notice ? <p className="lux-account-notice" role="status">{notice}</p> : null}

      {editor ? (
        <LuxDialog
          title={editor.mode === "create" ? "新建 API 令牌" : `编辑令牌：${editor.token.name}`}
          description="为不同脚本或外部回调分别创建令牌，仅勾选该用途所需的权限范围。"
          onClose={() => {
            if (!createToken.isPending && !updateToken.isPending) {
              setEditor(null);
              setEditorError(null);
            }
          }}
          footer={(
            <>
              <LuxButton
                tone="secondary"
                type="button"
                disabled={createToken.isPending || updateToken.isPending}
                onClick={() => {
                  setEditor(null);
                  setEditorError(null);
                }}
              >
                取消
              </LuxButton>
              <LuxButton
                tone="primary"
                type="button"
                disabled={createToken.isPending || updateToken.isPending}
                onClick={submitEditor}
              >
                {editor.mode === "create"
                  ? (createToken.isPending ? "创建中…" : "创建令牌")
                  : (updateToken.isPending ? "保存中…" : "保存修改")}
              </LuxButton>
            </>
          )}
        >
          <div className="lux-api-token-editor">
            <label className="lux-api-token-field">
              <span>令牌名称</span>
              <LuxTextField
                type="text"
                autoComplete="off"
                maxLength={64}
                placeholder="例如：Emby 同步脚本、iOS 分享转存、企业微信回调"
                value={editor.name}
                onChange={(event) => {
                  setEditor((prev) => (prev ? { ...prev, name: event.target.value } : prev));
                  setEditorError(null);
                }}
              />
            </label>

            <fieldset className="lux-api-token-scope-group">
              <legend>勾选权限范围（可多选）</legend>
              <div className="lux-api-token-scope-options">
                {SCOPE_OPTIONS.map((scope) => (
                  <LuxCheckbox
                    key={scope.id}
                    checked={editor.scopes.includes(scope.id)}
                    onChange={() => toggleScope(scope.id)}
                    label={scope.label}
                    description={scope.description}
                    className={scope.highPrivilege ? "lux-api-token-scope-option is-high" : "lux-api-token-scope-option"}
                  />
                ))}
              </div>
            </fieldset>

            {editorError ? <p className="lux-error-copy" role="alert">{editorError}</p> : null}
          </div>
        </LuxDialog>
      ) : null}
    </div>
  );
}
