import type { AdminUserPermissionPresetBatchErrorCode, AdminUserStatusBatchErrorCode } from "../../../lib/api/types";
import { LuxButton } from "../../../components/ui";

export type BatchPresetResultState = {
  presetName: string;
  results: Array<{ userId: string; userName: string; success: boolean; errorCode: AdminUserPermissionPresetBatchErrorCode | null }>;
};

export type BatchStatusResultState = {
  isDisabled: boolean;
  results: Array<{ userId: string; userName: string; success: boolean; errorCode: AdminUserStatusBatchErrorCode | null }>;
};

export type BatchMembershipResultState = {
  title: string;
  results: Array<{ userId: string; userName: string; success: boolean; error?: string }>;
};

export function UserBatchResultsPanel({
  batchResults,
  batchStatusResults,
  batchMembershipResults,
  onClear,
}: {
  batchResults: BatchPresetResultState | null;
  batchStatusResults: BatchStatusResultState | null;
  batchMembershipResults?: BatchMembershipResultState | null;
  onClear: () => void;
}) {
  if (!batchResults && !batchStatusResults && !batchMembershipResults) return null;
  return (
    <section className="lux-users-card" aria-label="批量结果">
      <div className="lux-users-card-heading">
        <div><h2>批量结果</h2><p>结果保留到下一次批量操作或离开当前筛选。</p></div>
        <LuxButton tone="secondary" size="compact" type="button" onClick={onClear}>关闭结果</LuxButton>
      </div>
      <div className="lux-users-card-body" style={{ display: "grid", gap: 12 }}>
        {batchResults ? (
          <div role="status" aria-label="批量应用结果">
            <strong style={{ fontSize: ".8rem" }}>角色预设“{batchResults.presetName}”的应用结果</strong>
            <ul className="lux-users-selection-results" style={{ display: "grid", gap: 4, margin: "8px 0 0", padding: 0, listStyle: "none", fontSize: ".76rem" }}>
              {batchResults.results.map((result) => (
                <li key={result.userId} className={result.success ? "is-success" : "is-failure"}>
                  {result.userName}：{result.success ? "成功" : batchPermissionPresetErrorMessage(result.errorCode)}
                </li>
              ))}
            </ul>
          </div>
        ) : null}
        {batchStatusResults ? (
          <div role="status" aria-label="批量账号状态结果">
            <strong style={{ fontSize: ".8rem" }}>批量{batchStatusResults.isDisabled ? "禁用" : "启用"}结果</strong>
            <ul className="lux-users-selection-results" style={{ display: "grid", gap: 4, margin: "8px 0 0", padding: 0, listStyle: "none", fontSize: ".76rem" }}>
              {batchStatusResults.results.map((result) => (
                <li key={result.userId} className={result.success ? "is-success" : "is-failure"}>
                  {result.userName}：{result.success ? "成功" : batchUserStatusErrorMessage(result.errorCode)}
                </li>
              ))}
            </ul>
          </div>
        ) : null}
        {batchMembershipResults ? (
          <div role="status" aria-label="批量到期与 IP 结果">
            <strong style={{ fontSize: ".8rem" }}>{batchMembershipResults.title}</strong>
            <ul className="lux-users-selection-results" style={{ display: "grid", gap: 4, margin: "8px 0 0", padding: 0, listStyle: "none", fontSize: ".76rem" }}>
              {batchMembershipResults.results.map((result) => (
                <li key={result.userId} className={result.success ? "is-success" : "is-failure"}>
                  {result.userName}：{result.success ? "成功" : result.error || "操作失败"}
                </li>
              ))}
            </ul>
          </div>
        ) : null}
      </div>
    </section>
  );
}

function batchPermissionPresetErrorMessage(errorCode: AdminUserPermissionPresetBatchErrorCode | null) {
  switch (errorCode) {
    case "INVALID_USER_ID": return "用户标识无效";
    case "USER_NOT_FOUND": return "用户不存在或已删除";
    case "LAST_MANAGER": return "最后一个管理员不能失去管理权限";
    case "INVALID_SNAPSHOT": return "预设权限快照无效";
    case "STORAGE_UNAVAILABLE": return "保存失败，请稍后重试";
    default: return "操作失败";
  }
}

function batchUserStatusErrorMessage(errorCode: AdminUserStatusBatchErrorCode | null) {
  switch (errorCode) {
    case "INVALID_USER_ID": return "用户标识无效";
    case "USER_NOT_FOUND": return "用户不存在或已删除";
    case "LAST_MANAGER": return "最后一个管理员不能失去管理权限";
    case "STORAGE_UNAVAILABLE": return "保存失败，请稍后重试";
    default: return "操作失败";
  }
}
