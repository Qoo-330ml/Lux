import { useMutation } from "@tanstack/react-query";
import { ShieldCheck } from "lucide-react";
import { useState, type FormEvent } from "react";
import { LuxButton, LuxTextField } from "../../../components/ui";
import { api } from "../../../lib/api/client";

export function PasswordChangeForm({ usernameNormalized }: { usernameNormalized: string }) {
  const [currentPassword, setCurrentPassword] = useState("");
  const [newPassword, setNewPassword] = useState("");
  const [confirmPassword, setConfirmPassword] = useState("");
  const [passwordNotice, setPasswordNotice] = useState<{ kind: "success" | "error"; message: string } | null>(null);

  const changePassword = useMutation({
    mutationFn: () => api.updatePassword({ currentPassword, newPassword }),
    onSuccess: () => {
      setCurrentPassword("");
      setNewPassword("");
      setConfirmPassword("");
      setPasswordNotice({ kind: "success", message: "密码已修改" });
    },
    onError: (error) => setPasswordNotice({
      kind: "error",
      message: error instanceof Error ? `密码修改失败：${error.message}` : "密码修改失败，请重试。",
    }),
  });

  const submitPasswordChange = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (changePassword.isPending) return;
    setPasswordNotice(null);
    if (!currentPassword || !newPassword || !confirmPassword) {
      setPasswordNotice({ kind: "error", message: "请填写完整的密码" });
      return;
    }
    if (newPassword !== confirmPassword) {
      setPasswordNotice({ kind: "error", message: "两次输入的新密码不一致" });
      return;
    }
    changePassword.mutate();
  };

  return (
    <form className="lux-password-panel" onSubmit={submitPasswordChange}>
      <LuxTextField className="lux-visually-hidden" type="text" value={usernameNormalized} readOnly autoComplete="username" tabIndex={-1} aria-hidden="true" />
      <div className="lux-setting-block-heading">
        <div>
          <strong>修改密码</strong>
          <p>使用一个没有在其他服务重复使用的新密码。</p>
        </div>
        <span className="lux-password-badge" aria-hidden="true"><ShieldCheck size={15} />账户安全</span>
      </div>
      <div className="lux-setting-form-grid lux-password-grid">
        <label className="lux-setting-field"><span>当前密码</span><LuxTextField type="password" value={currentPassword} onChange={(event) => setCurrentPassword(event.target.value)} autoComplete="current-password" placeholder="输入当前密码" maxLength={1024} required /></label>
        <label className="lux-setting-field"><span>新密码</span><LuxTextField type="password" value={newPassword} onChange={(event) => setNewPassword(event.target.value)} autoComplete="new-password" placeholder="输入新密码" maxLength={1024} required /></label>
        <label className="lux-setting-field"><span>确认新密码</span><LuxTextField type="password" value={confirmPassword} onChange={(event) => setConfirmPassword(event.target.value)} autoComplete="new-password" placeholder="再次输入新密码" maxLength={1024} required /></label>
      </div>
      <div className="lux-password-footer">
        {passwordNotice ? (
          <p
            className={passwordNotice.kind === "error" ? "lux-error-copy" : "lux-account-notice"}
            role={passwordNotice.kind === "error" ? "alert" : "status"}
          >
            {passwordNotice.message}
          </p>
        ) : <span />}
        <LuxButton tone="secondary" size="compact" type="submit" disabled={changePassword.isPending}>{changePassword.isPending ? "保存中…" : "修改密码"}</LuxButton>
      </div>
    </form>
  );
}
