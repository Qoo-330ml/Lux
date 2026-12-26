import { Link } from "react-router-dom";
import { LuxButton, luxButtonClass } from "../../../components/ui";

export type AdminUserManagementStateProps = {
  label: string;
  error?: boolean;
  variant?: "page" | "panel";
  title?: string;
  onRetry?: () => void;
  retryDisabled?: boolean;
  retryLabel?: string;
};

export function AdminUserManagementState({
  label,
  error = false,
  variant = "page",
  title,
  onRetry,
  retryDisabled = false,
  retryLabel = "重试",
}: AdminUserManagementStateProps) {
  if (variant === "panel") {
    const heading = title ?? (error ? "暂时无法加载" : "正在加载");
    return (
      <section className="lux-admin-panel lux-admin-user-panel-state" role={error ? "alert" : "status"} aria-busy={!error}>
        <h3>{heading}</h3>
        <p className={error ? "lux-error-copy" : "lux-admin-muted"}>{label}</p>
        {error && onRetry ? (
          <div className="lux-admin-user-panel-state-actions">
            <LuxButton tone="secondary" size="compact" type="button" onClick={onRetry} disabled={retryDisabled}>
              {retryDisabled ? "正在重试…" : retryLabel}
            </LuxButton>
          </div>
        ) : null}
      </section>
    );
  }

  const heading = title ?? (error ? "无法打开用户详情" : "正在加载用户详情");
  return (
    <section className="lux-admin-page-state" role={error ? "alert" : "status"} aria-busy={!error}>
      <h1>{heading}</h1>
      <p>{label}</p>
      <div className="lux-admin-user-page-state-actions">
        {error && onRetry ? (
          <LuxButton tone="secondary" type="button" onClick={onRetry} disabled={retryDisabled}>
            {retryDisabled ? "正在重试…" : retryLabel}
          </LuxButton>
        ) : null}
        <Link className={luxButtonClass({ tone: "secondary" })} to="/admin/users">返回用户列表</Link>
      </div>
    </section>
  );
}
