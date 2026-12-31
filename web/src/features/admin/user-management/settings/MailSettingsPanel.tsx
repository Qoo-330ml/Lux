import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { FormEvent, useEffect, useState } from "react";
import { api } from "../../../../lib/api/client";
import { queryKeys } from "../../../../lib/api/query-keys";
import type { AdminMailSettingsResponse, MailSettings, SmtpTlsMode } from "../../../../lib/api/types";
import { LuxButton, LuxSelectField, LuxTextField, useLuxConfirm } from "../../../../components/ui";

const adminMailSettingsQueryKey = queryKeys.adminMailSettings;

type MailSettingsDraft = Omit<MailSettings, "port"> & { port: string };

function emptyMailSettingsDraft(): MailSettingsDraft {
  return { host: "", port: "465", tlsMode: "SMTPS", senderName: "Lux", senderEmail: "", siteUrl: "" };
}

function mailSettingsDraft(settings: MailSettings | null): MailSettingsDraft {
  return settings ? { ...settings, port: String(settings.port) } : emptyMailSettingsDraft();
}

function mailSettingsInput(draft: MailSettingsDraft): MailSettings {
  return {
    ...draft,
    host: draft.host.trim(),
    port: Number(draft.port.trim()),
    senderName: draft.senderName.trim(),
    senderEmail: draft.senderEmail.trim(),
    siteUrl: draft.siteUrl.trim(),
  };
}

function mailSettingsValidationError(draft: MailSettingsDraft): string | null {
  const host = draft.host.trim();
  if (!host || host.length > 253 || /\s/.test(host)) {
    return "请填写有效的 SMTP 主机（不超过 253 个字符，且不能包含空格）。";
  }
  const portText = draft.port.trim();
  const port = Number(portText);
  if (!portText || !Number.isInteger(port) || port < 1 || port > 65_535) {
    return "SMTP 端口必须为 1–65535 之间的整数。";
  }
  const senderName = draft.senderName.trim();
  if (!senderName || senderName.length > 128 || /[\x00-\x1f\x7f]/.test(senderName)) {
    return "请填写有效的发件人名称（不超过 128 个字符，不含控制字符）。";
  }
  const senderEmail = draft.senderEmail.trim();
  const atIndex = senderEmail.indexOf("@");
  if (
    !senderEmail
    || senderEmail.length > 320
    || /\s/.test(senderEmail)
    || atIndex <= 0
    || atIndex !== senderEmail.lastIndexOf("@")
    || atIndex === senderEmail.length - 1
  ) {
    return "请填写有效的发件人邮箱地址。";
  }
  const trimmedSiteUrl = draft.siteUrl.trim();
  if (!trimmedSiteUrl) {
    return "请填写以 http:// 或 https:// 开头的站点访问地址。";
  }
  if (trimmedSiteUrl.length > 2_048) {
    return "站点访问地址不能超过 2048 个字符。";
  }
  let siteUrl: URL;
  try {
    siteUrl = new URL(trimmedSiteUrl);
  } catch {
    return "站点访问地址必须是有效的 http:// 或 https:// 网址。";
  }
  if ((siteUrl.protocol !== "http:" && siteUrl.protocol !== "https:") || !siteUrl.hostname) {
    return "站点访问地址仅支持 http:// 或 https:// 协议。";
  }
  if (siteUrl.username || siteUrl.password) {
    return "站点访问地址不能包含用户名或密码。";
  }
  if (trimmedSiteUrl.includes("?") || trimmedSiteUrl.includes("#") || siteUrl.search || siteUrl.hash) {
    return "站点访问地址不能包含查询参数（?）或锚点（#）。";
  }
  return null;
}

export function AdminUserMailSettings() {
  const confirm = useLuxConfirm();
  const queryClient = useQueryClient();
  const settingsQuery = useQuery({
    queryKey: adminMailSettingsQueryKey,
    queryFn: () => api.adminMailSettings(),
  });
  const [draft, setDraft] = useState<MailSettingsDraft>(emptyMailSettingsDraft);
  const [settingsTouched, setSettingsTouched] = useState(false);
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [savingCredentials, setSavingCredentials] = useState(false);
  const [settingsNotice, setSettingsNotice] = useState("");
  const [credentialsNotice, setCredentialsNotice] = useState("");
  const [credentialsError, setCredentialsError] = useState(false);
  const [connectionNotice, setConnectionNotice] = useState("");
  const mailSettings = settingsQuery.data?.settings ?? null;
  const settingsInput = mailSettingsInput(draft);
  const settingsChanged = JSON.stringify(settingsInput) !== JSON.stringify(mailSettings);
  const validationError = mailSettingsValidationError(draft);
  const validSettings = validationError === null;
  const hasCredentialInput = Boolean(username || password);
  const validCredentialPair = username.trim().length > 0 && password.length > 0;

  useEffect(() => {
    setDraft(mailSettingsDraft(mailSettings));
    setSettingsTouched(false);
  }, [settingsQuery.data?.settings]);

  const saveSettings = useMutation({
    mutationFn: (input: MailSettings) => api.updateAdminMailSettings(input),
    onSuccess: (_result, input) => {
      queryClient.setQueryData<AdminMailSettingsResponse>(adminMailSettingsQueryKey, (current) => ({
        configured: true,
        credentialsConfigured: current?.credentialsConfigured ?? false,
        settings: input,
      }));
      setDraft(mailSettingsDraft(input));
      setSettingsTouched(false);
      setSettingsNotice("SMTP 设置已保存。");
      setConnectionNotice("");
      testConnection.reset();
    },
    onError: (error) => setSettingsNotice(error.message || "SMTP 设置保存失败，请重试。"),
  });
  const deleteCredentials = useMutation({
    mutationFn: () => api.deleteAdminMailCredentials(),
    onSuccess: () => {
      queryClient.setQueryData<AdminMailSettingsResponse>(adminMailSettingsQueryKey, (current) => current ? ({ ...current, credentialsConfigured: false }) : current);
      setCredentialsNotice("SMTP 凭据已删除。");
      setConnectionNotice("");
      testConnection.reset();
    },
    onError: (error) => setCredentialsNotice(error.message || "SMTP 凭据删除失败，请重试。"),
  });
  const testConnection = useMutation({
    mutationFn: () => api.testAdminMailConnection(),
    onSuccess: () => setConnectionNotice("SMTP 连接成功。"),
    onError: (error) => setConnectionNotice(error.message || "SMTP 连接失败，请检查设置后重试。"),
  });

  if (settingsQuery.isPending) {
    return (
      <section className="lux-admin-panel lux-admin-user-policy-card" aria-labelledby="lux-admin-mail-settings-title">
        <div className="lux-admin-panel-heading"><div><h2 id="lux-admin-mail-settings-title">账号邮件服务（SMTP）</h2></div></div>
        <p className="lux-admin-muted" role="status">正在读取 SMTP 设置…</p>
      </section>
    );
  }
  if (settingsQuery.error || !settingsQuery.data) {
    return (
      <section className="lux-admin-panel lux-admin-user-policy-card" aria-labelledby="lux-admin-mail-settings-title">
        <div className="lux-admin-panel-heading"><div><h2 id="lux-admin-mail-settings-title">账号邮件服务（SMTP）</h2></div></div>
        <div role="alert" className="lux-error-copy">
          读取 SMTP 设置失败：{settingsQuery.error?.message || "没有收到设置数据"}
          <LuxButton tone="secondary" type="button" onClick={() => void settingsQuery.refetch()}>重试</LuxButton>
        </div>
      </section>
    );
  }

  function updateDraft(patch: Partial<MailSettingsDraft>) {
    setSettingsTouched(true);
    setDraft((current) => ({ ...current, ...patch }));
    setSettingsNotice("");
    saveSettings.reset();
    setConnectionNotice("");
    testConnection.reset();
  }

  function saveMailSettings(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    setSettingsTouched(true);
    if (!validSettings || !settingsChanged || saveSettings.isPending) return;
    setSettingsNotice("");
    saveSettings.mutate(settingsInput);
  }

  async function submitCredentials(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!validCredentialPair || savingCredentials) return;
    setCredentialsNotice("");
    setCredentialsError(false);
    deleteCredentials.reset();
    setSavingCredentials(true);
    try {
      await api.updateAdminMailCredentials({ username: username.trim(), password });
      queryClient.setQueryData<AdminMailSettingsResponse>(adminMailSettingsQueryKey, (current) => current ? ({ ...current, credentialsConfigured: true }) : current);
      setUsername("");
      setCredentialsNotice("SMTP 凭据已保存；出于安全原因，密码不会回显。");
      setConnectionNotice("");
      testConnection.reset();
    } catch (error) {
      setCredentialsError(true);
      setCredentialsNotice(error instanceof Error ? error.message : "SMTP 凭据保存失败，请重试。");
    } finally {
      setPassword("");
      setSavingCredentials(false);
    }
  }

  async function removeCredentials() {
    if (!(await confirm("删除已保存的 SMTP 用户名和密码？"))) return;
    setCredentialsNotice("");
    setCredentialsError(false);
    deleteCredentials.reset();
    deleteCredentials.mutate();
  }

  const saving = saveSettings.isPending;
  const credentialBusy = savingCredentials || deleteCredentials.isPending;
  const connectionBusy = testConnection.isPending;
  const credentialsConfigured = settingsQuery.data.credentialsConfigured;

  return (
    <section className="lux-admin-panel lux-admin-user-policy-card lux-admin-mail-card" aria-labelledby="lux-admin-mail-settings-title">
      <div className="lux-admin-panel-heading">
        <div>
          <h2 id="lux-admin-mail-settings-title">账号邮件服务（SMTP）</h2>
          <p className="lux-admin-muted">仅用于邀请注册与邮箱验证链接；媒体、订阅等业务推送请在「通知」页配置。</p>
        </div>
        <div className="lux-users-policy-badges">
          <span className={settingsQuery.data.configured ? "lux-status-pill is-ready" : "lux-status-pill is-idle"}>
            {settingsQuery.data.configured ? "已配置" : "未配置"}
          </span>
          {credentialsConfigured ? <span className="lux-status-pill is-ready">已设凭据</span> : null}
        </div>
      </div>

      <form className="lux-admin-form lux-users-policy-form" aria-labelledby="lux-admin-mail-settings-title" onSubmit={saveMailSettings}>
        <div className="lux-users-form-grid-smtp">
          <label>SMTP 主机<LuxTextField aria-label="SMTP 主机" value={draft.host} onChange={(event) => updateDraft({ host: event.target.value })} autoComplete="off" autoCorrect="off" autoCapitalize="none" spellCheck={false} maxLength={253} required disabled={saving} /></label>
          <label>SMTP 端口<LuxTextField aria-label="SMTP 端口" type="number" min={1} max={65_535} step={1} value={draft.port} onChange={(event) => updateDraft({ port: event.target.value })} required disabled={saving} /></label>
          <label>传输加密<LuxSelectField aria-label="SMTP TLS 模式" value={draft.tlsMode} onChange={(event) => updateDraft({ tlsMode: event.target.value as SmtpTlsMode })} disabled={saving}><option value="SMTPS">隐式 TLS（SMTPS）</option><option value="STARTTLS">强制 STARTTLS</option></LuxSelectField></label>
        </div>
        <div className="lux-users-form-grid-2">
          <label>发件人名称<LuxTextField aria-label="SMTP 发件人名称" value={draft.senderName} onChange={(event) => updateDraft({ senderName: event.target.value })} maxLength={128} required disabled={saving} /></label>
          <label>发件人邮箱<LuxTextField aria-label="SMTP 发件人邮箱" type="email" value={draft.senderEmail} onChange={(event) => updateDraft({ senderEmail: event.target.value })} maxLength={320} autoComplete="email" autoCorrect="off" autoCapitalize="none" spellCheck={false} required disabled={saving} /></label>
        </div>
        <label>站点访问地址<LuxTextField aria-label="SMTP 站点访问地址" type="url" value={draft.siteUrl} onChange={(event) => updateDraft({ siteUrl: event.target.value })} placeholder="https://lux.example.com" autoCorrect="off" autoCapitalize="none" spellCheck={false} required disabled={saving} /></label>
        <p className="lux-admin-muted">仅支持 SMTPS 或强制 STARTTLS。此地址用于后续邮件中的验证链接。</p>
        {validationError ? (
          settingsTouched || settingsQuery.data.configured
            ? <p className="lux-error-copy" role="alert">{validationError}</p>
            : <p className="lux-admin-muted">{validationError}</p>
        ) : null}
        <div className="lux-admin-user-profile-actions">
          <LuxButton tone="primary" type="submit" disabled={!validSettings || !settingsChanged || saving}>{saving ? "保存中…" : "保存 SMTP 设置"}</LuxButton>
          {settingsNotice ? <span role={saveSettings.isError ? "alert" : "status"}>{saveSettings.error?.message || settingsNotice}</span> : null}
        </div>
      </form>

      <div className="lux-admin-settings-divider" role="separator" />

      <div className="lux-users-policy-subblock">
        <div className="lux-users-policy-subhead">
          <h3 id="lux-admin-mail-credentials-title">SMTP 身份验证</h3>
        </div>
        <p className="lux-admin-muted" role="status">{credentialsConfigured ? "SMTP 凭据已配置；当前用户名和密码不会显示。" : "SMTP 凭据未配置；如邮件服务器需要认证，请输入用户名和密码。"}</p>
        <form className="lux-admin-form lux-users-policy-form" aria-labelledby="lux-admin-mail-credentials-title" onSubmit={submitCredentials}>
          <div className="lux-users-form-grid-2">
            <label>SMTP 用户名<LuxTextField aria-label="SMTP 用户名" value={username} onChange={(event) => { setUsername(event.target.value); setCredentialsNotice(""); setCredentialsError(false); setConnectionNotice(""); testConnection.reset(); }} autoComplete="username" autoCorrect="off" autoCapitalize="none" spellCheck={false} maxLength={320} disabled={credentialBusy} /></label>
            <label>SMTP 密码<LuxTextField aria-label="SMTP 密码" type="password" value={password} onChange={(event) => { setPassword(event.target.value); setCredentialsNotice(""); setCredentialsError(false); setConnectionNotice(""); testConnection.reset(); }} autoComplete="new-password" maxLength={4_096} disabled={credentialBusy} /></label>
          </div>
          {hasCredentialInput && !validCredentialPair ? <p className="lux-error-copy" role="alert">请同时填写 SMTP 用户名和密码。</p> : null}
          <div className="lux-admin-user-profile-actions">
            <LuxButton tone="primary" type="submit" disabled={!validCredentialPair || credentialBusy}>{savingCredentials ? "保存中…" : "保存 SMTP 凭据"}</LuxButton>
            {credentialsConfigured ? <LuxButton tone="secondary" type="button" onClick={removeCredentials} disabled={credentialBusy}>{deleteCredentials.isPending ? "删除中…" : "删除 SMTP 凭据"}</LuxButton> : null}
            {credentialsNotice ? <span role={credentialsError || deleteCredentials.isError ? "alert" : "status"}>{deleteCredentials.error?.message || credentialsNotice}</span> : null}
          </div>
        </form>
      </div>

      <div className="lux-admin-settings-divider" role="separator" />

      <div className="lux-users-policy-subblock">
        <div className="lux-users-policy-subhead">
          <h3 id="lux-admin-mail-connection-title">连接检查</h3>
        </div>
        <p className="lux-admin-muted">连接检查使用最近一次保存的配置，通过 TLS 执行 SMTP NOOP，不会发送测试邮件；单次检查最多等待 8 秒。</p>
        {!settingsQuery.data.configured ? (
          <p className="lux-admin-muted">请先保存 SMTP 设置后再检查连接。</p>
        ) : settingsChanged ? (
          <p className="lux-admin-muted">当前有未保存的 SMTP 设置修改，请先保存后再检查连接。</p>
        ) : null}
        <div className="lux-admin-user-profile-actions">
          <LuxButton tone="secondary" type="button" onClick={() => { setConnectionNotice(""); testConnection.mutate(); }} disabled={!settingsQuery.data.configured || settingsChanged || connectionBusy}>{connectionBusy ? "检查中…" : "检查 SMTP 连接"}</LuxButton>
          {connectionNotice ? <span role={testConnection.isError ? "alert" : "status"}>{connectionNotice}</span> : null}
        </div>
      </div>
    </section>
  );
}
