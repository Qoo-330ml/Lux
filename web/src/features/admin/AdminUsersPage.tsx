import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Plus, RotateCcw, Search, Trash2 } from "lucide-react";
import { FormEvent, useEffect, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { useDebouncedValue } from "../../lib/hooks/useDebouncedValue";
import type { AdminUser, AdminUserListStatus, AdminUserSortBy, AdminUserSortOrder } from "../../lib/api/types";
import { AdminUserPermissionCopyDialog } from "./AdminUserPermissionCopyDialog";
import { AdminUserPreferenceCopyDialog } from "./AdminUserPreferenceCopyDialog";
import { AdminUserInvitationsPanel } from "./AdminUserInvitationsPanel";
import { AdminUserRegistrationsPanel } from "./AdminUserRegistrationsPanel";
import { CreateUserDrawer, type CreateUserFormState } from "./users/CreateUserDrawer";
import { UserBatchResultsPanel, type BatchPresetResultState, type BatchStatusResultState } from "./users/UserBatchResultsPanel";
import { accessTags, ActiveUserRow, avatarInitial, UserMenu, UserStatusBadge } from "./users/UserRowAndMenu";
import { UsersWorkspace, type UsersViewKey } from "./users/UsersWorkspace";
import { formatRelativeTime, formatTimestamp } from "./users/format";
import { LuxButton, LuxSelectField, LuxTextField, useLuxConfirm, luxButtonClass } from "../../components/ui";

const VIEW_LABELS: Record<UsersViewKey, string> = {
  users: "全部用户",
  pending: "待审批",
  invitations: "邀请",
  deleted: "回收站",
};

export function AdminUsersPage() {
  const confirm = useLuxConfirm();
  const queryClient = useQueryClient();
  const [searchParams, setSearchParams] = useSearchParams();
  const requestedView = searchParams.get("view");
  const view: UsersViewKey = requestedView === "pending" || requestedView === "invitations" || requestedView === "deleted" ? requestedView : "users";
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState(20);
  const [searchInput, setSearchInput] = useState("");
  const search = useDebouncedValue(searchInput.trim(), 250);
  const [status, setStatus] = useState<AdminUserListStatus>("all");
  const [sortBy, setSortBy] = useState<AdminUserSortBy>("lastActivityAt");
  const [sortOrder, setSortOrder] = useState<AdminUserSortOrder>("desc");
  const [selectedUserIds, setSelectedUserIds] = useState<string[]>([]);
  const [openMenuId, setOpenMenuId] = useState<string | null>(null);
  const [actionError, setActionError] = useState("");
  const [createOpen, setCreateOpen] = useState(false);
  const [form, setForm] = useState<CreateUserFormState>({ username: "", displayName: "", password: "", isAdmin: false });
  const [formError, setFormError] = useState("");
  const [batchPresetId, setBatchPresetId] = useState("");
  const [batchResults, setBatchResults] = useState<BatchPresetResultState | null>(null);
  const [batchError, setBatchError] = useState("");
  const [batchStatusResults, setBatchStatusResults] = useState<BatchStatusResultState | null>(null);
  const [batchStatusError, setBatchStatusError] = useState("");
  const [copyDialogOpen, setCopyDialogOpen] = useState(false);
  const [permissionCopyDialogOpen, setPermissionCopyDialogOpen] = useState(false);
  const anyCopyDialogOpen = copyDialogOpen || permissionCopyDialogOpen;
  const permissionCopyButtonRef = useRef<HTMLButtonElement>(null);
  const createButtonRef = useRef<HTMLButtonElement>(null);
  const createFirstFieldRef = useRef<HTMLInputElement>(null);
  const batchPanelHeadingRef = useRef<HTMLHeadingElement>(null);
  const listHeadingRef = useRef<HTMLHeadingElement>(null);

  useEffect(() => setPage(1), [view, pageSize, search, status, sortBy, sortOrder]);

  useEffect(() => {
    if (!openMenuId) return;
    function close(event: PointerEvent) {
      const target = event.target as HTMLElement | null;
      if (target?.closest("[data-user-menu]")) return;
      setOpenMenuId(null);
    }
    function closeOnEscape(event: KeyboardEvent) {
      if (event.key === "Escape") setOpenMenuId(null);
    }
    document.addEventListener("pointerdown", close);
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      document.removeEventListener("pointerdown", close);
      document.removeEventListener("keydown", closeOnEscape);
    };
  }, [openMenuId]);

  useEffect(() => {
    if (!createOpen) return;
    createFirstFieldRef.current?.focus();
    function closeOnEscape(event: KeyboardEvent) {
      if (event.key === "Escape") closeCreate();
    }
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [createOpen]);

  useEffect(() => {
    setSelectedUserIds([]);
    setBatchResults(null);
    setBatchError("");
    setBatchStatusResults(null);
    setBatchStatusError("");
    setActionError("");
  }, [view, page, pageSize, searchInput, status, sortBy, sortOrder]);

  const queryStatus: AdminUserListStatus = view === "deleted" ? "deleted" : status;
  const users = useQuery({
    queryKey: queryKeys.adminUsersPage(page, pageSize, search, queryStatus, sortBy, sortOrder),
    queryFn: () => api.adminUsers({ page, pageSize, search, status: queryStatus, sortBy, sortOrder }),
    enabled: view === "users" || view === "deleted",
  });
  const settings = useQuery({ queryKey: queryKeys.adminSettings, queryFn: () => api.adminSettings(), enabled: view === "users" || view === "deleted" });
  const permissionPresets = useQuery({
    queryKey: queryKeys.adminUserPermissionPresets,
    queryFn: () => api.adminUserPermissionPresets(),
    enabled: view === "users" && selectedUserIds.length > 0,
  });
  const deletionGraceDays = settings.data?.userDeletionGraceDays;
  const items = users.data?.users ?? [];
  const totalCount = users.data?.totalCount ?? 0;
  const totalPages = Math.max(1, Math.ceil(totalCount / pageSize));
  const selectedOnCurrentPage = items.filter((user) => selectedUserIds.includes(user.id));
  const allCurrentPageSelected = items.length > 0 && selectedOnCurrentPage.length === items.length;

  const invalidateUsers = () => queryClient.invalidateQueries({ queryKey: queryKeys.adminUsers });
  const create = useMutation({
    mutationFn: () => api.createAdminUser(form),
    onSuccess: () => {
      setForm({ username: "", displayName: "", password: "", isAdmin: false });
      setFormError("");
      setCreateOpen(false);
      createButtonRef.current?.focus();
      void invalidateUsers();
    },
    onError: (error) => setFormError(error.message),
  });
  const disableUser = useMutation({
    mutationFn: (userId: string) => api.disableAdminUser(userId),
    onSuccess: () => { setOpenMenuId(null); void invalidateUsers(); },
    onError: (error) => setActionError(`禁用失败：${error.message}`),
  });
  const enableUser = useMutation({
    mutationFn: (userId: string) => api.updateAdminUser(userId, { isDisabled: false }),
    onSuccess: () => { setOpenMenuId(null); void invalidateUsers(); },
    onError: (error) => setActionError(`启用失败：${error.message}`),
  });
  const deleteUser = useMutation({
    mutationFn: (userId: string) => api.deleteAdminUser(userId),
    onSuccess: () => { setOpenMenuId(null); void invalidateUsers(); },
    onError: (error) => setActionError(`删除失败：${error.message}`),
  });
  const restoreUser = useMutation({
    mutationFn: (userId: string) => api.restoreAdminUser(userId),
    onSuccess: () => { setOpenMenuId(null); void invalidateUsers(); },
    onError: (error) => setActionError(`恢复失败：${error.message}`),
  });
  const purgeUser = useMutation({
    mutationFn: (userId: string) => api.purgeAdminUser(userId),
    onSuccess: () => { setOpenMenuId(null); void invalidateUsers(); },
    onError: (error) => setActionError(`彻底删除失败：${error.message}`),
  });
  const applyBatchPreset = useMutation({
    mutationFn: ({ userIds, presetId }: { userIds: string[]; presetId: string; presetName: string; userNames: Record<string, string> }) => api.applyAdminUserPermissionPresetBatch(userIds, presetId),
    onSuccess: (response, variables) => {
      setBatchResults({
        presetName: variables.presetName,
        results: response.results.map((result) => ({
          ...result,
          userName: variables.userNames[result.userId] ?? result.userId,
        })),
      });
      setBatchError("");
      setSelectedUserIds([]);
      void invalidateUsers();
    },
    onError: (error) => setBatchError(error.message),
  });
  const updateBatchStatus = useMutation({
    mutationFn: ({ userIds, isDisabled }: { userIds: string[]; isDisabled: boolean; userNames: Record<string, string> }) => api.updateAdminUserStatusBatch(userIds, isDisabled),
    onSuccess: (response, variables) => {
      setBatchStatusResults({
        isDisabled: variables.isDisabled,
        results: response.results.map((result) => ({
          ...result,
          userName: variables.userNames[result.userId] ?? result.userId,
        })),
      });
      setBatchStatusError("");
      setSelectedUserIds([]);
      void invalidateUsers();
    },
    onError: (error) => setBatchStatusError(error.message),
  });
  const batchActionPending = applyBatchPreset.isPending || updateBatchStatus.isPending;
  const rowActionPending = disableUser.isPending || enableUser.isPending || deleteUser.isPending || restoreUser.isPending || purgeUser.isPending;
  const actionsDisabled = batchActionPending || anyCopyDialogOpen || rowActionPending;

  if ((view === "users" || view === "deleted") && users.error && !users.data) return <AdminUserState label={users.error.message || "用户数据加载失败"} error />;
  if ((view === "users" || view === "deleted") && users.isPending) return <AdminUserState label="正在读取用户列表…" />;

  function changeView(next: UsersViewKey) {
    setPage(1);
    setSelectedUserIds([]);
    setSearchParams(next === "users" ? {} : { view: next });
  }

  function closeCreate() {
    setCreateOpen(false);
    setFormError("");
    window.requestAnimationFrame(() => createButtonRef.current?.focus());
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!form.username.trim() || !form.password) {
      setFormError("用户名和密码不能为空");
      return;
    }
    create.mutate();
  }

  function toggleUserSelection(userId: string, selected: boolean) {
    setSelectedUserIds((current) => selected
      ? current.includes(userId) ? current : [...current, userId]
      : current.filter((id) => id !== userId));
    setBatchError("");
    setBatchStatusError("");
    setBatchResults(null);
    setBatchStatusResults(null);
  }

  function toggleCurrentPageSelection() {
    if (allCurrentPageSelected) {
      const pageIds = new Set(items.map((user) => user.id));
      setSelectedUserIds((current) => current.filter((id) => !pageIds.has(id)));
    } else {
      setSelectedUserIds((current) => [...new Set([...current, ...items.map((user) => user.id)])]);
    }
    setBatchError("");
    setBatchStatusError("");
    setBatchResults(null);
    setBatchStatusResults(null);
  }

  async function confirmBatchPreset() {
    const preset = permissionPresets.data?.presets.find((candidate) => candidate.id === batchPresetId);
    const targets = selectedOnCurrentPage;
    if (!preset || targets.length === 0 || applyBatchPreset.isPending || anyCopyDialogOpen) return;
    const names = targets.map((user) => user.displayName || user.usernameNormalized).join("、");
    if (!(await confirm(`仅对当前页已选的 ${targets.length} 个用户应用角色预设“${preset.name}”吗？\n${names}`))) return;
    setBatchResults(null);
    setBatchError("");
    setBatchStatusResults(null);
    setBatchStatusError("");
    applyBatchPreset.mutate({
      userIds: targets.map((user) => user.id),
      presetId: preset.id,
      presetName: preset.name,
      userNames: Object.fromEntries(targets.map((user) => [user.id, user.displayName || user.usernameNormalized])),
    });
  }

  async function confirmBatchUserStatus(isDisabled: boolean) {
    const targets = selectedOnCurrentPage;
    if (targets.length === 0 || batchActionPending || anyCopyDialogOpen) return;
    const names = targets.map((user) => user.displayName || user.usernameNormalized).join("、");
    const action = isDisabled ? "禁用" : "启用";
    const effect = isDisabled
      ? "禁用会撤销登录凭证并停止服务端控制的播放；已交给外部播放器的 STRM 链接无法强制中断。"
      : "启用后，用户需要重新登录；已撤销的旧登录不会恢复。";
    if (!(await confirm(`仅对当前页已选的 ${targets.length} 个用户${action}账号吗？\n${names}\n${effect}`))) return;
    setBatchStatusResults(null);
    setBatchStatusError("");
    setBatchResults(null);
    setBatchError("");
    updateBatchStatus.mutate({
      userIds: targets.map((user) => user.id),
      isDisabled,
      userNames: Object.fromEntries(targets.map((user) => [user.id, user.displayName || user.usernameNormalized])),
    });
  }

  async function confirmDisable(user: AdminUser) {
    const displayName = user.displayName || user.usernameNormalized;
    if (actionsDisabled || user.isDisabled) return;
    if (!(await confirm(`确定要禁用账户“${displayName}”吗？账户数据会保留，但用户将无法登录。`))) return;
    setActionError("");
    disableUser.mutate(user.id);
  }

  async function confirmEnable(user: AdminUser) {
    const displayName = user.displayName || user.usernameNormalized;
    if (actionsDisabled || !user.isDisabled) return;
    if (!(await confirm(`确定要启用账户“${displayName}”吗？账户将恢复登录。`))) return;
    setActionError("");
    enableUser.mutate(user.id);
  }

  async function confirmDelete(user: AdminUser) {
    const displayName = user.displayName || user.usernameNormalized;
    const retention = deletionGraceDays === undefined ? "按服务器当前配置的期限保留" : `保留 ${deletionGraceDays} 天`;
    if (actionsDisabled) return;
    if (!(await confirm(`确定将账户“${displayName}”移入回收站吗？账号会${retention}，你可以在期限内恢复。`))) return;
    setActionError("");
    deleteUser.mutate(user.id);
  }

  async function confirmPurge(user: AdminUser) {
    const displayName = user.displayName || user.usernameNormalized;
    if (actionsDisabled) return;
    if (!(await confirm(`彻底删除“${displayName}”将永久移除账号、头像、权限设置、偏好、播放记录和设备关联，无法恢复。媒体文件不会删除。确定继续吗？`))) return;
    setActionError("");
    purgeUser.mutate(user.id);
  }

  function confirmRestore(user: AdminUser) {
    if (actionsDisabled) return;
    setActionError("");
    restoreUser.mutate(user.id);
  }

  function openPermissionCopy(user: AdminUser) {
    setSelectedUserIds([user.id]);
    setOpenMenuId(null);
    setPermissionCopyDialogOpen(true);
  }

  function openPreferenceCopy(user: AdminUser) {
    setSelectedUserIds([user.id]);
    setOpenMenuId(null);
    setCopyDialogOpen(true);
  }

  function closePermissionCopyDialog() {
    setPermissionCopyDialogOpen(false);
    window.requestAnimationFrame(() => {
      if (permissionCopyButtonRef.current && !permissionCopyButtonRef.current.disabled) permissionCopyButtonRef.current.focus();
      else if (batchPanelHeadingRef.current) batchPanelHeadingRef.current.focus();
      else listHeadingRef.current?.focus();
    });
  }

  return (
    <div className="lux-admin-page lux-users-page">
      <UsersWorkspace
        activeView={view}
        actions={view === "users" ? (
          <>
            <LuxButton tone="secondary" type="button" onClick={() => changeView("invitations")}>邀请成员</LuxButton>
            <LuxButton tone="primary" ref={createButtonRef} type="button" onClick={() => { setFormError(""); setCreateOpen(true); }}>
              <Plus size={16} aria-hidden="true" />创建用户
            </LuxButton>
          </>
        ) : undefined}
      >
        {view === "pending" ? <AdminUserRegistrationsPanel /> : view === "invitations" ? <AdminUserInvitationsPanel /> : (
          <>
            <section className="lux-users-toolbar" aria-label={`${VIEW_LABELS[view]}筛选`}>
              <label className="lux-users-search">
                <Search size={15} aria-hidden="true" />
                <LuxTextField
                  type="search"
                  aria-label="搜索用户"
                  placeholder="搜索用户名、显示名或邮箱"
                  value={searchInput}
                  onChange={(event) => setSearchInput(event.target.value)}
                />
              </label>
              {view === "users" ? (
                <div className="lux-users-chips" role="group" aria-label="账号状态">
                  {([["all", "全部"], ["active", "正常"], ["disabled", "已禁用"]] as const).map(([value, label]) => (
                    <button key={value} type="button" aria-pressed={status === value} onClick={() => setStatus(value)}>{label}</button>
                  ))}
                </div>
              ) : (
                <span className="lux-users-tag">按删除时间排序</span>
              )}
              <div className="lux-users-toolbar-end">
                <LuxSelectField aria-label="排序方式" value={sortBy} onChange={(event) => setSortBy(event.target.value as AdminUserSortBy)}>
                  <option value="lastActivityAt">最近活动</option>
                  <option value="lastLoginAt">最近登录</option>
                  <option value="createdAt">创建时间</option>
                </LuxSelectField>
              </div>
            </section>
            <section className="lux-users-card lux-users-table-card" aria-labelledby="lux-users-list-title">
              <h2 className="lux-visually-hidden" id="lux-users-list-title" ref={listHeadingRef} tabIndex={-1}>{view === "deleted" ? "已删除用户" : "全部用户"}</h2>
              {view === "deleted" ? <p className="lux-users-note">账号会保留 {deletionGraceDays ?? "配置的"} 天后自动清理。</p> : null}
              {actionError ? <p className="lux-error-copy" role="alert" style={{ padding: "10px 20px 0" }}>{actionError}</p> : null}
              {users.error ? <p className="lux-error-copy" role="alert" style={{ padding: "10px 20px 0" }}>列表更新失败：{users.error.message}</p> : null}
              {items.length ? (
                <>
                  <div className="lux-users-table-scroll">
                    <table className="lux-users-table" aria-label={view === "deleted" ? "已删除用户列表" : "用户列表"}>
                      <thead>
                        <tr>
                          {view === "users" ? (
                            <th className="lux-users-col-check" scope="col">
                              <input
                                type="checkbox"
                                aria-label={allCurrentPageSelected ? "取消本页全选" : "全选本页"}
                                checked={allCurrentPageSelected}
                                disabled={!items.length || actionsDisabled}
                                onChange={toggleCurrentPageSelection}
                              />
                            </th>
                          ) : null}
                          <th scope="col">用户</th>
                          {view === "users" ? <th scope="col" className="lux-users-col-access">角色与访问</th> : <th scope="col">删除于</th>}
                          {view === "users" ? (
                            <th scope="col">
                              <button type="button" onClick={() => setSortOrder((order) => order === "desc" ? "asc" : "desc")} aria-label="按最近活动排序">
                                最近活动 {sortOrder === "desc" ? "↓" : "↑"}
                              </button>
                            </th>
                          ) : <th scope="col">计划清理</th>}
                          {view === "users" ? <th scope="col">状态</th> : null}
                          <th scope="col" className="lux-users-col-actions">操作</th>
                        </tr>
                      </thead>
                      <tbody>
                        {items.map((user) => view === "deleted" ? (
                          <tr key={user.id} className="lux-users-row">
                            <td>
                              <div className="lux-users-account">
                                <span className="lux-users-avatar" aria-hidden="true">{avatarInitial(user)}</span>
                                <div className="lux-users-account-copy">
                                  <strong className="lux-users-account-name">{user.displayName || user.usernameNormalized}</strong>
                                  <span className="lux-users-account-meta">{user.usernameNormalized}{user.email ? ` · ${user.email}` : ""}</span>
                                </div>
                              </div>
                            </td>
                            <td>{formatTimestamp(user.deletedAt)}</td>
                            <td>{formatTimestamp(user.deletionPurgeAt)}</td>
                            <td className="lux-users-col-actions">
                              <LuxButton tone="secondary" size="compact" type="button" aria-label={`恢复${user.displayName || user.usernameNormalized}账户`} onClick={() => confirmRestore(user)} disabled={actionsDisabled}>
                                <RotateCcw size={15} aria-hidden="true" />{restoreUser.isPending ? "恢复中…" : "恢复"}
                              </LuxButton>
                              <LuxButton tone="secondary" size="compact" className="lux-users-danger-text" type="button" aria-label={`彻底删除${user.displayName || user.usernameNormalized}账户`} onClick={() => confirmPurge(user)} disabled={actionsDisabled}>
                                <Trash2 size={15} aria-hidden="true" />彻底删除
                              </LuxButton>
                            </td>
                          </tr>
                        ) : (
                          <ActiveUserRow
                            key={user.id}
                            user={user}
                            graceDays={deletionGraceDays}
                            selected={selectedUserIds.includes(user.id)}
                            disabled={actionsDisabled}
                            menuOpen={openMenuId === user.id}
                            onSelect={(selected) => toggleUserSelection(user.id, selected)}
                            onToggleMenu={() => setOpenMenuId((current) => current === user.id ? null : user.id)}
                            onDisable={() => confirmDisable(user)}
                            onEnable={() => confirmEnable(user)}
                            onDelete={() => confirmDelete(user)}
                            onCopyPermission={() => openPermissionCopy(user)}
                            onCopyPreference={() => openPreferenceCopy(user)}
                          />
                        ))}
                      </tbody>
                    </table>
                  </div>
                  <div className="lux-users-cards">
                    {items.map((user) => view === "deleted" ? (
                      <article className="lux-users-card-item" key={user.id}>
                        <div className="lux-users-card-item-head">
                          <Link className="lux-users-avatar" to={`/admin/users/${encodeURIComponent(user.id)}`} tabIndex={-1} aria-hidden="true">{avatarInitial(user)}</Link>
                          <div className="lux-users-account-copy">
                            <Link className="lux-users-account-name" to={`/admin/users/${encodeURIComponent(user.id)}`}>{user.displayName || user.usernameNormalized}</Link>
                            <span className="lux-users-account-meta">@{user.usernameNormalized}</span>
                          </div>
                          <span className="lux-user-badge is-warn">回收站</span>
                        </div>
                        <dl className="lux-users-card-item-facts">
                          <div><dt>删除于</dt><dd>{formatTimestamp(user.deletedAt)}</dd></div>
                          <div><dt>计划清理</dt><dd>{formatTimestamp(user.deletionPurgeAt)}</dd></div>
                        </dl>
                        <div className="lux-users-card-item-actions">
                          <LuxButton tone="secondary" size="compact" type="button" aria-label={`恢复${user.displayName || user.usernameNormalized}账户`} onClick={() => confirmRestore(user)} disabled={actionsDisabled}>
                            <RotateCcw size={15} aria-hidden="true" />{restoreUser.isPending ? "恢复中…" : "恢复"}
                          </LuxButton>
                          <LuxButton tone="secondary" size="compact" className="lux-users-danger-text" type="button" aria-label={`彻底删除${user.displayName || user.usernameNormalized}账户`} onClick={() => confirmPurge(user)} disabled={actionsDisabled}>
                            <Trash2 size={15} aria-hidden="true" />彻底删除
                          </LuxButton>
                        </div>
                      </article>
                    ) : (
                      <article className="lux-users-card-item" key={user.id}>
                        <div className="lux-users-card-item-head">
                          <input
                            type="checkbox"
                            aria-label={`选择${user.displayName || user.usernameNormalized}`}
                            checked={selectedUserIds.includes(user.id)}
                            disabled={actionsDisabled}
                            onChange={(event) => toggleUserSelection(user.id, event.target.checked)}
                          />
                          <Link className="lux-users-avatar" to={`/admin/users/${encodeURIComponent(user.id)}`} tabIndex={-1} aria-hidden="true">{avatarInitial(user)}</Link>
                          <div className="lux-users-account-copy">
                            <Link className="lux-users-account-name" to={`/admin/users/${encodeURIComponent(user.id)}`}>{user.displayName || user.usernameNormalized}</Link>
                            <span className="lux-users-account-meta"><Link className="lux-users-account-username" to={`/admin/users/${encodeURIComponent(user.id)}`} tabIndex={-1} aria-hidden="true">@{user.usernameNormalized}</Link></span>
                          </div>
                          <UserStatusBadge user={user} />
                          <UserMenu
                            user={user}
                            graceDays={deletionGraceDays}
                            open={openMenuId === user.id}
                            disabled={actionsDisabled}
                            onToggle={() => setOpenMenuId((current) => current === user.id ? null : user.id)}
                            onDisable={() => confirmDisable(user)}
                            onEnable={() => confirmEnable(user)}
                            onDelete={() => confirmDelete(user)}
                            onCopyPermission={() => openPermissionCopy(user)}
                            onCopyPreference={() => openPreferenceCopy(user)}
                          />
                        </div>
                        <div className="lux-users-tags">{accessTags(user)}</div>
                        <div className="lux-users-card-item-foot">
                          <span>{formatRelativeTime(user.lastActivityAt)}</span>
                          <Link className={luxButtonClass({ tone: "secondary", size: "compact" })} to={`/admin/users/${encodeURIComponent(user.id)}`}>管理</Link>
                        </div>
                      </article>
                    ))}
                  </div>
                </>
              ) : (
                <p className="lux-users-empty">{view === "deleted" ? "回收站为空。" : search ? "没有找到匹配的用户。" : "当前没有用户。"}</p>
              )}
              <footer className="lux-admin-user-pagination lux-users-pager" aria-label="用户列表分页">
                <span>{totalCount ? `显示 ${(page - 1) * pageSize + 1}–${Math.min(page * pageSize, totalCount)} 条，共 ${totalCount} 条` : "共 0 条"}</span>
                <div className="lux-users-pager-actions">
                  <LuxSelectField aria-label="每页条数" value={String(pageSize)} onChange={(event) => setPageSize(Number(event.target.value))}>
                    <option value={20}>每页 20 条</option>
                    <option value={50}>每页 50 条</option>
                    <option value={100}>每页 100 条</option>
                  </LuxSelectField>
                  <span>第 {page} / {totalPages} 页</span>
                  <LuxButton tone="secondary" size="compact" type="button" aria-label="上一页" disabled={page <= 1 || users.isFetching} onClick={() => setPage((current) => Math.max(1, current - 1))}>上一页</LuxButton>
                  <LuxButton tone="secondary" size="compact" type="button" aria-label="下一页" disabled={page >= totalPages || users.isFetching} onClick={() => setPage((current) => Math.min(totalPages, current + 1))}>下一页</LuxButton>
                </div>
              </footer>
            </section>
            <UserBatchResultsPanel
              batchResults={batchResults}
              batchStatusResults={batchStatusResults}
              onClear={() => {
                setBatchResults(null);
                setBatchStatusResults(null);
              }}
            />
            {view === "users" && selectedOnCurrentPage.length > 0 ? (
              <section className="lux-users-selection" role="region" aria-label="批量操作" aria-labelledby="lux-users-batch-title">
                <strong id="lux-users-batch-title" ref={batchPanelHeadingRef} tabIndex={-1}>当前页已选 {selectedOnCurrentPage.length} 人</strong>
                <span className="lux-users-selection-hint">仅对当前页勾选的用户操作，换页或筛选后清空</span>
                <div className="lux-users-selection-divider" aria-hidden="true" />
                <LuxButton tone="secondary" size="compact" type="button" aria-label="批量启用用户" onClick={() => confirmBatchUserStatus(false)} disabled={batchActionPending || anyCopyDialogOpen}>{updateBatchStatus.isPending && updateBatchStatus.variables?.isDisabled === false ? "启用中…" : "批量启用"}</LuxButton>
                <LuxButton tone="secondary" size="compact" type="button" aria-label="批量禁用用户" onClick={() => confirmBatchUserStatus(true)} disabled={batchActionPending || anyCopyDialogOpen}>{updateBatchStatus.isPending && updateBatchStatus.variables?.isDisabled === true ? "禁用中…" : "批量禁用"}</LuxButton>
                <LuxButton tone="secondary" size="compact" type="button" aria-label="复制偏好" onClick={() => setCopyDialogOpen(true)} disabled={batchActionPending || anyCopyDialogOpen}>复制偏好</LuxButton>
                <LuxButton tone="secondary" size="compact" ref={permissionCopyButtonRef} type="button" aria-label="复制权限" onClick={() => setPermissionCopyDialogOpen(true)} disabled={batchActionPending || anyCopyDialogOpen}>复制权限</LuxButton>
                <label>角色预设
                  <LuxSelectField aria-label="批量角色预设" value={batchPresetId} onChange={(event) => setBatchPresetId(event.target.value)} disabled={permissionPresets.isPending || batchActionPending || anyCopyDialogOpen}>
                    <option value="">选择角色预设</option>
                    {(permissionPresets.data?.presets ?? []).map((preset) => <option key={preset.id} value={preset.id}>{preset.name}</option>)}
                  </LuxSelectField>
                </label>
                <LuxButton tone="primary" size="compact" type="button" aria-label="批量应用角色预设" onClick={confirmBatchPreset} disabled={!batchPresetId || !permissionPresets.data?.presets.some((preset) => preset.id === batchPresetId) || batchActionPending || anyCopyDialogOpen}>{applyBatchPreset.isPending ? "应用中…" : "应用预设"}</LuxButton>
                <span className="lux-users-selection-spacer" />
                <LuxButton tone="secondary" size="compact" type="button" onClick={() => setSelectedUserIds([])}>清除选择</LuxButton>
                {permissionPresets.error ? <p className="lux-error-copy" role="alert" style={{ flexBasis: "100%" }}>角色预设加载失败：{permissionPresets.error.message}</p> : null}
                {batchError ? <p className="lux-error-copy" role="alert" style={{ flexBasis: "100%" }}>批量应用失败：{batchError}</p> : null}
                {batchStatusError ? <p className="lux-error-copy" role="alert" style={{ flexBasis: "100%" }}>批量状态更新失败：{batchStatusError}</p> : null}
              </section>
            ) : null}
          </>
        )}
      </UsersWorkspace>
      {createOpen ? (
        <CreateUserDrawer
          form={form}
          formError={formError}
          pending={create.isPending}
          firstFieldRef={createFirstFieldRef}
          onChange={setForm}
          onClose={closeCreate}
          onSubmit={submit}
        />
      ) : null}
      {copyDialogOpen ? <AdminUserPreferenceCopyDialog
        targets={selectedOnCurrentPage.map((user) => ({ id: user.id, name: user.displayName || user.usernameNormalized }))}
        onClose={() => setCopyDialogOpen(false)}
        onApplied={() => {
          setSelectedUserIds([]);
          void invalidateUsers();
        }}
      /> : null}
      {permissionCopyDialogOpen ? <AdminUserPermissionCopyDialog
        targets={selectedOnCurrentPage.map((user) => ({ id: user.id, name: user.displayName || user.usernameNormalized }))}
        onClose={closePermissionCopyDialog}
        onApplied={() => {
          setSelectedUserIds([]);
          void invalidateUsers();
        }}
      /> : null}
    </div>
  );
}

function AdminUserState({ label, error = false }: { label: string; error?: boolean }) {
  return <section className="lux-admin-page-state" role={error ? "alert" : "status"}><h1>{error ? "用户数据加载失败" : "正在加载用户"}</h1><p>{label}</p></section>;
}
