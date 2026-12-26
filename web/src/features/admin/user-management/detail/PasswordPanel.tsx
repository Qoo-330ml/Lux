import { useMutation, useQueryClient } from "@tanstack/react-query";
import { FormEvent, useState } from "react";
import { api } from "../../../../lib/api/client";
import { queryKeys } from "../../../../lib/api/query-keys";
import type { AdminUser } from "../../../../lib/api/types";
import { LuxButton, LuxTextField, useLuxConfirm } from "../../../../components/ui";
import { DetailDisclosure } from "../../users/DetailDisclosure";
import { useCurrentUserId } from "../../users/useCurrentUserId";

export function AdminUserPasswordPanel({ user }: { user: AdminUser }) {
  const confirm = useLuxConfirm();
  const queryClient = useQueryClient();
  const currentUserId = useCurrentUserId();
  const isCurrentUser = Boolean(currentUserId && currentUserId === user.id);
  const [password, setPassword] = useState("");
  const [notice, setNotice] = useState("");
  const update = useMutation({
    mutationFn: () => api.updateAdminUser(user.id, { password }),
    onSuccess: () => {
      setPassword("");
      setNotice(isCurrentUser ? "密码已更新，当前会话将失效并需重新登录。" : "密码已更新。");
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUser(user.id) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUserWebSessionsRoot(user.id) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUserEmbySessionsRoot(user.id) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUserPlaybackSessionsRoot(user.id) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUserDevicesRoot(user.id) });
      if (isCurrentUser) {
        void queryClient.invalidateQueries({ queryKey: queryKeys.me });
      }
    },
    onError: (error) => setNotice(`密码更新失败：${error.message}`),
  });
  const readOnly = user.deletedAt != null;

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!password || update.isPending) return;
    if (isCurrentUser) {
      const accepted = await confirm("重置当前登录管理员自身密码后，当前会话及所有已登录设备都会立即失效并需要重新登录。确定继续吗？");
      if (!accepted) return;
    }
    setNotice("");
    update.mutate();
  }

  return (
    <section className="lux-admin-panel lux-admin-user-profile-panel lux-admin-user-password-panel" aria-labelledby="lux-admin-user-password-title">
      <div className="lux-admin-panel-heading"><div><h2 id="lux-admin-user-password-title">密码</h2></div></div>
      {readOnly ? (
        <p className="lux-admin-muted">回收站中的账号不可修改密码；恢复账号后可继续重置。</p>
      ) : (
        <DetailDisclosure
          id={`user-password-${user.id}`}
          openLabel="修改密码"
          closeLabel="收起"
          hint={isCurrentUser
            ? "修改当前登录管理员自身密码后，当前会话与所有设备都会立即失效并需要重新登录。"
            : "修改后该用户所有已登录设备都需要重新登录。"}
        >
          <form className="lux-admin-form lux-admin-user-profile-form" onSubmit={(event) => { void submit(event); }}>
            <label>
              设置新密码
              <LuxTextField type="password" value={password} onChange={(event) => setPassword(event.target.value)} autoComplete="new-password" placeholder="留空不修改" />
            </label>
            <div className="lux-admin-user-profile-actions">
              <LuxButton tone="primary" type="submit" disabled={!password || update.isPending}>{update.isPending ? "保存中…" : "保存新密码"}</LuxButton>
              {notice ? <span role={update.isError ? "alert" : "status"}>{notice}</span> : null}
            </div>
          </form>
        </DetailDisclosure>
      )}
    </section>
  );
}
