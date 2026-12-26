import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import { api } from "../../../../lib/api/client";
import { queryKeys } from "../../../../lib/api/query-keys";
import type { AdminUser } from "../../../../lib/api/types";
import { LuxButton, LuxCheckbox, LuxRadio, LuxSwitch } from "../../../../components/ui";
import { AdminUserManagementState } from "../AdminUserManagementState";
import { useLibraryAccessForm } from "./useLibraryAccessForm";

export function AdminUserLibraryAccessEditor({ user, resetToken = 0 }: { user: AdminUser; resetToken?: number }) {
  const {
    accessQuery,
    librariesQuery,
    setModeDraft,
    setNotice,
    setError,
    notice,
    error,
    draftMode,
    enabledLibraries,
    enabledDraftIds,
    disabledDraftNames,
    hasChanges,
    update,
    toggleLibrary,
  } = useLibraryAccessForm(user, resetToken);

  const retryAccess = () => void accessQuery.refetch();
  const retryingAccess = accessQuery.isFetching;

  if (accessQuery.isPending || librariesQuery.isPending) {
    return <AdminUserManagementState variant="panel" title="权限" label="正在读取媒体库权限…" />;
  }
  if (accessQuery.error) {
    return (
      <AdminUserManagementState
        variant="panel"
        title="权限"
        label={`读取媒体库权限失败：${accessQuery.error.message}`}
        error
        onRetry={retryAccess}
        retryDisabled={retryingAccess}
      />
    );
  }
  if (librariesQuery.error) {
    return (
      <AdminUserManagementState
        variant="panel"
        title="权限"
        label={`读取媒体库列表失败：${librariesQuery.error.message}`}
        error
        onRetry={() => void librariesQuery.refetch()}
        retryDisabled={librariesQuery.isFetching}
      />
    );
  }
  if (!accessQuery.data) {
    return (
      <AdminUserManagementState
        variant="panel"
        title="权限"
        label="暂时无法读取媒体库权限。"
        error
        onRetry={retryAccess}
        retryDisabled={retryingAccess}
      />
    );
  }

  return (
    <section className="lux-admin-panel lux-admin-user-permissions" aria-labelledby="lux-admin-user-permissions-title">
      <div className="lux-admin-panel-heading"><div><h2 id="lux-admin-user-permissions-title">权限</h2></div></div>
      <RemoteAccessToggle user={user} />
      <DownloadAccessToggle user={user} />
      <form
        className="lux-admin-form lux-admin-user-access-form"
        onSubmit={(event) => {
          event.preventDefault();
          setNotice("");
          setError("");
          update.mutate();
        }}
      >
        <fieldset className="lux-admin-user-access-modes">
          <legend>媒体库访问范围</legend>
          <LuxRadio name={`library-access-${user.id}`} value="ALL" checked={draftMode === "ALL"} disabled={update.isPending} onChange={() => { setModeDraft("ALL"); setNotice(""); setError(""); }} label=<><strong>全部媒体库</strong><small>允许访问所有已启用媒体库，包括之后新增的媒体库。</small></> />
          <LuxRadio name={`library-access-${user.id}`} value="SELECTED" checked={draftMode === "SELECTED"} disabled={update.isPending} onChange={() => { setModeDraft("SELECTED"); setNotice(""); setError(""); }} label=<><strong>指定媒体库</strong><small>仅允许访问下方勾选的媒体库。</small></> />
          <LuxRadio name={`library-access-${user.id}`} value="NONE" checked={draftMode === "NONE"} disabled={update.isPending} onChange={() => { setModeDraft("NONE"); setNotice(""); setError(""); }} label=<><strong>无媒体库权限</strong><small>用户不能浏览、搜索或播放任何媒体库内容。</small></> />
        </fieldset>
        {draftMode === "ALL" ? <p className="lux-admin-muted">可访问所有已启用媒体库，包括之后新增的媒体库。</p> : null}
        {draftMode === "NONE" ? <p className="lux-admin-muted">不能访问任何媒体库。</p> : null}
        {draftMode === "SELECTED" ? (
          <>
            {disabledDraftNames.length ? (
              <p className="lux-admin-muted">已停用媒体库当前不可访问；保存指定范围时会移除：{disabledDraftNames.join("、")}。</p>
            ) : null}
            <p className="lux-admin-muted">
              {enabledLibraries.length
                ? enabledDraftIds.length
                  ? `已选择 ${enabledDraftIds.length} 个媒体库。`
                  : "请至少选择一个媒体库；空选择保存后会设为无媒体库权限。"
                : "当前没有已启用的媒体库；保存空选择后会设为无媒体库权限。"}
            </p>
            {enabledLibraries.length ? (
              <div className="lux-admin-library-access">
                {enabledLibraries.map((library) => (
                  <LuxCheckbox key={library.id} checked={enabledDraftIds.includes(library.id)} disabled={update.isPending} onChange={(event) => toggleLibrary(library.id, event.currentTarget.checked)} label=<>{library.name}</> />
                ))}
              </div>
            ) : null}
          </>
        ) : null}
        <div className="lux-admin-user-profile-actions">
          <LuxButton tone="primary" type="submit" disabled={!hasChanges || update.isPending}>
            {update.isPending ? "保存中…" : "保存媒体库权限"}
          </LuxButton>
          {error ? <span role="alert">保存失败：{error}</span> : null}
          {notice ? <span role="status">{notice}</span> : null}
        </div>
      </form>
    </section>
  );
}

/** 立即切换账号是否允许从本地内网和回环地址以外访问。 */
function RemoteAccessToggle({ user }: { user: AdminUser }) {
  const queryClient = useQueryClient();
  const [notice, setNotice] = useState("");
  const [error, setError] = useState("");

  useEffect(() => {
    setNotice("");
    setError("");
  }, [user.id]);

  const updateRemoteAccess = useMutation({
    mutationFn: (canRemoteAccess: boolean) => api.updateAdminUser(user.id, { canRemoteAccess }),
    onSuccess: ({ user: updated }) => {
      queryClient.setQueryData<{ user: AdminUser }>(queryKeys.adminUser(user.id), (current) => ({
        user: current?.user ? { ...current.user, ...updated } : updated,
      }));
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUsers });
      setError("");
      setNotice(updated.canRemoteAccess ? "已开启远程访问。" : "已关闭远程访问，仅允许本地访问。");
    },
    onError: (cause) => {
      setNotice("");
      setError(cause.message || "远程访问权限更新失败，请重试。");
    },
  });

  return (
    <div className="lux-admin-user-remote-access">
      <LuxSwitch
        aria-label="允许远程访问"
        checked={Boolean(user.canRemoteAccess)}
        disabled={updateRemoteAccess.isPending}
        onChange={(event) => {
          setNotice("");
          setError("");
          updateRemoteAccess.mutate(event.currentTarget.checked);
        }}
        label="允许远程访问"
        description="允许从本地内网和回环地址以外（如公网、Tailscale/CGNAT）访问与播放；关闭后仅限本地网络使用。"
      />
      {error ? <p className="lux-admin-user-remote-access-feedback" role="alert">保存失败：{error}</p> : null}
      {notice ? <p className="lux-admin-user-remote-access-feedback" role="status">{notice}</p> : null}
    </div>
  );
}

/** 立即切换账号是否允许下载原始媒体文件。 */
function DownloadAccessToggle({ user }: { user: AdminUser }) {
  const queryClient = useQueryClient();
  const [notice, setNotice] = useState("");
  const [error, setError] = useState("");

  useEffect(() => {
    setNotice("");
    setError("");
  }, [user.id]);

  const updateDownloadAccess = useMutation({
    mutationFn: (canDownload: boolean) => api.updateAdminUser(user.id, { canDownload }),
    onSuccess: ({ user: updated }) => {
      queryClient.setQueryData<{ user: AdminUser }>(queryKeys.adminUser(user.id), (current) => ({
        user: current?.user ? { ...current.user, ...updated } : updated,
      }));
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUsers });
      setError("");
      setNotice(updated.canDownload ? "已开启下载权限。" : "已关闭下载权限。");
    },
    onError: (cause) => {
      setNotice("");
      setError(cause.message || "下载权限更新失败，请重试。");
    },
  });

  return (
    <div className="lux-admin-user-remote-access">
      <LuxSwitch
        aria-label="允许下载"
        checked={Boolean(user.canDownload)}
        disabled={updateDownloadAccess.isPending}
        onChange={(event) => {
          setNotice("");
          setError("");
          updateDownloadAccess.mutate(event.currentTarget.checked);
        }}
        label="允许下载"
        description="允许在媒体详情页和操作菜单中下载原始媒体文件。"
      />
      {error ? <p className="lux-admin-user-remote-access-feedback" role="alert">保存失败：{error}</p> : null}
      {notice ? <p className="lux-admin-user-remote-access-feedback" role="status">{notice}</p> : null}
    </div>
  );
}
