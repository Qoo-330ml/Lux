import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { FormEvent, useEffect, useState } from "react";
import { api } from "../../../../lib/api/client";
import { queryKeys } from "../../../../lib/api/query-keys";
import { LuxButton, LuxTextField } from "../../../../components/ui";
import { AdminUserManagementState } from "../AdminUserManagementState";

export function AdminUserRetentionSettings() {
  const queryClient = useQueryClient();
  const settings = useQuery({ queryKey: queryKeys.adminSettings, queryFn: () => api.adminSettings() });
  const [graceDays, setGraceDays] = useState("7");
  const [graceNotice, setGraceNotice] = useState("");
  const [retentionDays, setRetentionDays] = useState("7");
  const [activityNotice, setActivityNotice] = useState("");

  const updateGrace = useMutation({
    mutationFn: (days: number) => api.updateAdminSettings({ userDeletionGraceDays: days }),
    onSuccess: (updated, days) => {
      const savedDays = updated.userDeletionGraceDays ?? days;
      queryClient.setQueryData(queryKeys.adminSettings, { ...updated, userDeletionGraceDays: savedDays });
      setGraceDays(String(savedDays));
      setGraceNotice("删除宽限期已保存。");
    },
    onError: (error) => setGraceNotice(error.message || "保存失败，请重试。"),
  });

  const updateActivity = useMutation({
    mutationFn: (days: number) => api.updateAdminSettings({ userActivityRetentionDays: days }),
    onSuccess: (updated, days) => {
      const savedDays = updated.userActivityRetentionDays ?? days;
      queryClient.setQueryData(queryKeys.adminSettings, { ...updated, userActivityRetentionDays: savedDays });
      setRetentionDays(String(savedDays));
      setActivityNotice("活动记录保留期限已保存。");
    },
    onError: (error) => setActivityNotice(error.message || "保存失败，请重试。"),
  });

  useEffect(() => {
    setGraceDays(String(settings.data?.userDeletionGraceDays ?? 7));
  }, [settings.data?.userDeletionGraceDays]);

  useEffect(() => {
    setRetentionDays(String(settings.data?.userActivityRetentionDays ?? 7));
  }, [settings.data?.userActivityRetentionDays]);

  if (settings.isPending) return <AdminUserManagementState variant="panel" title="数据保留策略" label="正在读取保留策略设置…" />;
  if (settings.error && !settings.data) {
    return (
      <AdminUserManagementState
        variant="panel"
        title="数据保留策略"
        label={`读取保留策略设置失败：${settings.error.message}`}
        error
        onRetry={() => void settings.refetch()}
        retryDisabled={settings.isFetching}
      />
    );
  }

  const trimmedGrace = graceDays.trim();
  const parsedGrace = Number(trimmedGrace);
  const validGrace = trimmedGrace !== "" && Number.isInteger(parsedGrace) && parsedGrace >= 1 && parsedGrace <= 3_650;
  const hasGraceChanges = validGrace && parsedGrace !== (settings.data.userDeletionGraceDays ?? 7);

  const trimmedActivity = retentionDays.trim();
  const parsedActivity = Number(trimmedActivity);
  const validActivity = trimmedActivity !== "" && Number.isInteger(parsedActivity) && parsedActivity >= 1 && parsedActivity <= 3_650;
  const hasActivityChanges = validActivity && parsedActivity !== (settings.data.userActivityRetentionDays ?? 7);

  function submitGrace(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!validGrace || !hasGraceChanges || updateGrace.isPending) return;
    setGraceNotice("");
    updateGrace.mutate(parsedGrace);
  }

  function submitActivity(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!validActivity || !hasActivityChanges || updateActivity.isPending) return;
    setActivityNotice("");
    updateActivity.mutate(parsedActivity);
  }

  return (
    <section className="lux-admin-panel lux-admin-user-policy-card" aria-labelledby="lux-admin-user-retention-title">
      <div className="lux-admin-panel-heading">
        <div>
          <h2 id="lux-admin-user-retention-title">数据保留策略</h2>
          <p className="lux-admin-muted">统一管理删除账号的回收站宽限期与用户活动索引的后台清理周期。</p>
        </div>
      </div>

      <div className="lux-users-retention-grid">
        <div className="lux-users-retention-item">
          <h3 id="lux-admin-user-deletion-retention-title">删除账号保留期限</h3>
          <form className="lux-admin-form" aria-labelledby="lux-admin-user-deletion-retention-title" onSubmit={submitGrace}>
            <label>
              移入回收站后保留天数
              <LuxTextField
                type="number"
                min={1}
                max={3_650}
                step={1}
                value={graceDays}
                aria-label="删除账号保留天数"
                aria-invalid={!validGrace}
                onChange={(event) => { setGraceDays(event.target.value); setGraceNotice(""); updateGrace.reset(); }}
                disabled={updateGrace.isPending}
              />
            </label>
            {!validGrace ? <p className="lux-admin-user-playback-validation" role="alert">请输入 1–3650 之间的整数天数。</p> : null}
            <p className="lux-admin-muted">范围为 1–3650 天。新值只影响之后移入回收站的账号；已在回收站中的账号仍按原计划清理时间处理。</p>
            <div className="lux-admin-user-profile-actions">
              <LuxButton tone="primary" type="submit" disabled={!validGrace || !hasGraceChanges || updateGrace.isPending}>
                {updateGrace.isPending ? "保存中…" : "保存保留期限"}
              </LuxButton>
              {graceNotice ? <span role={updateGrace.isError ? "alert" : "status"}>{graceNotice}</span> : null}
            </div>
          </form>
        </div>

        <div className="lux-users-retention-item">
          <h3 id="lux-admin-user-activity-retention-title">活动记录保留</h3>
          <form className="lux-admin-form" aria-labelledby="lux-admin-user-activity-retention-title" onSubmit={submitActivity}>
            <label>
              活动记录保留天数
              <LuxTextField
                type="number"
                min={1}
                max={3_650}
                step={1}
                value={retentionDays}
                aria-label="活动记录保留天数"
                aria-invalid={!validActivity}
                onChange={(event) => { setRetentionDays(event.target.value); setActivityNotice(""); updateActivity.reset(); }}
                disabled={updateActivity.isPending}
              />
            </label>
            {!validActivity ? <p className="lux-admin-user-playback-validation" role="alert">请输入 1–3650 之间的整数天数。</p> : null}
            <p className="lux-admin-muted">范围为 1–3650 天。超过期限的用户活动索引会由后台定期清理；观看进度、已看状态、收藏和文件审计不受影响。</p>
            <div className="lux-admin-user-profile-actions">
              <LuxButton tone="primary" type="submit" disabled={!validActivity || !hasActivityChanges || updateActivity.isPending}>
                {updateActivity.isPending ? "保存中…" : "保存活动保留期限"}
              </LuxButton>
              {activityNotice ? <span role={updateActivity.isError ? "alert" : "status"}>{activityNotice}</span> : null}
            </div>
          </form>
        </div>
      </div>
    </section>
  );
}
