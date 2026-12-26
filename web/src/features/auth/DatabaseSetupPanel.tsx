import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { DatabaseSetupInput, SetupDatabaseBackend } from "../../lib/api/types";
import { LuxLogo } from "../../components/LuxLogo";
import { LuxSelect } from "../../components/ui";
import { LuxButton, LuxRadio, LuxTextField } from "../../components/ui";

type DatabaseSetupPanelProps = {
  onSelected: (restartRequired: boolean) => void;
};

const sslModes = [
  ["prefer", "优先使用 SSL"],
  ["require", "必须使用 SSL"],
  ["disable", "禁用 SSL"],
  ["verify-ca", "验证 CA"],
  ["verify-full", "验证证书和主机名"],
] as const;

export function DatabaseSetupPanel({ onSelected }: DatabaseSetupPanelProps) {
  const queryClient = useQueryClient();
  const [backend, setBackend] = useState<SetupDatabaseBackend>("SQLITE");
  const [postgres, setPostgres] = useState({
    host: "127.0.0.1",
    port: "5432",
    database: "lux",
    username: "lux",
    password: "",
    sslMode: "prefer" as (typeof sslModes)[number][0],
  });
  const [tested, setTested] = useState(false);
  const [validationError, setValidationError] = useState("");

  function buildValidatedInput(): DatabaseSetupInput | null {
    if (backend === "SQLITE") {
      return { backend: "SQLITE" };
    }
    const host = postgres.host.trim();
    const database = postgres.database.trim();
    const username = postgres.username.trim();
    const portText = postgres.port.trim();
    const port = Number(portText);
    if (!host) {
      setValidationError("请填写 PostgreSQL 主机地址。");
      return null;
    }
    if (!portText || !Number.isInteger(port) || port < 1 || port > 65535) {
      setValidationError("端口必须为 1–65535 之间的整数。");
      return null;
    }
    if (!database) {
      setValidationError("请填写数据库名。");
      return null;
    }
    if (!username) {
      setValidationError("请填写数据库用户名。");
      return null;
    }
    setValidationError("");
    return {
      backend: "POSTGRESQL",
      host,
      port,
      database,
      username,
      password: postgres.password,
      sslMode: postgres.sslMode,
    };
  }

  const test = useMutation({
    mutationFn: (payload: DatabaseSetupInput) => api.testDatabase(payload),
    onSuccess: () => setTested(true),
    onError: () => setTested(false),
  });
  const select = useMutation({
    mutationFn: (payload: DatabaseSetupInput) => api.selectDatabase(payload),
    onSuccess: (result) => {
      queryClient.setQueryData(queryKeys.setupDatabase, {
        configured: true,
        backend: result.backend,
        currentBackend: "SQLITE",
        restartRequired: result.restartRequired,
      });
      onSelected(result.restartRequired);
    },
  });

  function switchBackend(next: SetupDatabaseBackend) {
    setBackend(next);
    setTested(false);
    setValidationError("");
    test.reset();
    select.reset();
  }

  function updatePostgres(field: keyof typeof postgres, value: string) {
    setTested(false);
    setValidationError("");
    test.reset();
    select.reset();
    setPostgres((current) => ({ ...current, [field]: value }));
  }

  function handleTest() {
    const payload = buildValidatedInput();
    if (!payload) return;
    test.mutate(payload);
  }

  function handleSelect() {
    const payload = buildValidatedInput();
    if (!payload) return;
    select.mutate(payload);
  }

  return (
    <section className="lux-auth-card lux-setup-card">
      <div className="lux-auth-brand"><LuxLogo className="lux-brand-logo" /><strong>Lux</strong></div>
      <h1>选择数据库</h1>
      <p>选择 Lux 保存用户、媒体索引、播放进度和后台任务的位置。安装后不能直接切换数据库。</p>
      <fieldset className="lux-setup-database-options">
        <legend>数据库后端</legend>
        <LuxRadio name="database-backend" checked={backend === "SQLITE"} onChange={() => switchBackend("SQLITE")} label="内置 SQLite" description="适合单个 NAS 实例，无需额外服务。" />
        <LuxRadio name="database-backend" checked={backend === "POSTGRESQL"} onChange={() => switchBackend("POSTGRESQL")} label="外部 PostgreSQL" description="需要提前准备可访问的 PostgreSQL 数据库。" />
      </fieldset>
      {backend === "POSTGRESQL" ? <div className="lux-setup-optional lux-setup-postgres-fields">
        <label htmlFor="setup-pg-host">主机<LuxTextField id="setup-pg-host" value={postgres.host} onChange={(event) => updatePostgres("host", event.target.value)} required /></label>
        <label htmlFor="setup-pg-port">端口<LuxTextField id="setup-pg-port" value={postgres.port} onChange={(event) => updatePostgres("port", event.target.value)} inputMode="numeric" required /></label>
        <label htmlFor="setup-pg-database">数据库名<LuxTextField id="setup-pg-database" value={postgres.database} onChange={(event) => updatePostgres("database", event.target.value)} required /></label>
        <label htmlFor="setup-pg-username">用户名<LuxTextField id="setup-pg-username" value={postgres.username} onChange={(event) => updatePostgres("username", event.target.value)} required /></label>
        <label htmlFor="setup-pg-password">密码<LuxTextField id="setup-pg-password" value={postgres.password} onChange={(event) => updatePostgres("password", event.target.value)} type="password" autoComplete="new-password" /></label>
        <label htmlFor="setup-pg-ssl">SSL 模式<LuxSelect id="setup-pg-ssl" value={postgres.sslMode} options={sslModes.map(([value, label]) => ({ value, label }))} onChange={(value) => updatePostgres("sslMode", value as typeof postgres.sslMode)} aria-label="SSL 模式" /></label>
      </div> : null}
      <div className="lux-setup-database-actions">
        <LuxButton tone="secondary" type="button" onClick={handleTest} disabled={test.isPending || select.isPending}>{test.isPending ? "正在测试…" : "测试连接"}</LuxButton>
        <LuxButton tone="primary" type="button" onClick={handleSelect} disabled={!tested || select.isPending}>{select.isPending ? "正在保存…" : "使用此数据库"}</LuxButton>
      </div>
      {validationError ? <p className="lux-error-copy" role="alert">{validationError}</p> : null}
      {test.isSuccess ? <p className="lux-success-copy" role="status">连接测试成功，可以继续。</p> : null}
      {test.error ? <p className="lux-error-copy" role="alert">{test.error.message}</p> : null}
      {select.error ? <p className="lux-error-copy" role="alert">{select.error.message}</p> : null}
    </section>
  );
}
