import { useQuery } from "@tanstack/react-query";
import { Plus, RotateCcw, Search, Trash2, UserCheck } from "lucide-react";
import { FormEvent, lazy, Suspense, useEffect, useMemo, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";
import "./user-management.css";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { useDebouncedValue } from "../../lib/hooks/useDebouncedValue";
import type { AdminUser, AdminUserListStatus, AdminUserSortBy, AdminUserSortOrder } from "../../lib/api/types";
import { AdminUserPermissionCopyDialog } from "./AdminUserPermissionCopyDialog";
import { AdminUserPreferenceCopyDialog } from "./AdminUserPreferenceCopyDialog";
import { AdminUserInvitationsPanel } from "./AdminUserInvitationsPanel";
import { AdminUserRegistrationsPanel } from "./AdminUserRegistrationsPanel";
import { CreateUserDrawer, type CreateUserFormState } from "./users/CreateUserDrawer";
import {
  UserBatchResultsPanel,
  type BatchMembershipResultState,
  type BatchPresetResultState,
  type BatchStatusResultState,
} from "./users/UserBatchResultsPanel";
import { accessTags, ActiveUserRow, avatarInitial, UserMenu } from "./users/UserRowAndMenu";
import { UserSelectionBar } from "./users/UserSelectionBar";
import { useAdminUsersActions } from "./users/useAdminUsersActions";
import { useCurrentUserId } from "./users/useCurrentUserId";
import { UsersWorkspace, type UsersViewKey } from "./users/UsersWorkspace";
import { formatRelativeTime, formatTimestamp } from "./users/format";
import {
  fetchHexAdminUsers,
  findHexUserSummary,
  formatHexExpiry,
  formatHexIpThreshold,
  hexAdminUsersQueryKey,
  resolveUserDisabledState,
} from "./users/hex-membership";
import { LuxButton, LuxSelectField, LuxTextField, luxButtonClass } from "../../components/ui";

const AdminHexUserGroupsPanel = lazy(() =>
  import("../hex/AdminHexUserGroupsPanel").then(({ AdminHexUserGroupsPanel }) => ({ default: AdminHexUserGroupsPanel })),
);

const VIEW_LABELS: Record<UsersViewKey, string> = {
  users: "全部用户",
  pending: "待审批",
  invitations: "邀请",
  groups: "用户组",
  deleted: "回收站",
};

type UsersListFilter = "all" | "active" | "disabled" | "expired" | "never";

const EXPIRY_FILTER_PAGE_SIZE = 100;
const EXPIRY_FILTER_MAX_PAGES = 20;

async function fetchAllAdminUsersForExpiryFilter(params: {
  search: string;
  sortBy: AdminUserSortBy;
  sortOrder: AdminUserSortOrder;
}): Promise<AdminUser[]> {
  const first = await api.adminUsers({
    page: 1,
    pageSize: EXPIRY_FILTER_PAGE_SIZE,
    search: params.search,
    status: "all",
    sortBy: params.sortBy,
    sortOrder: params.sortOrder,
  });
  const collected = [...first.users];
  const totalCount = first.totalCount ?? first.users.length;
  const pageSize = first.pageSize || EXPIRY_FILTER_PAGE_SIZE;
  const totalPages = Math.min(EXPIRY_FILTER_MAX_PAGES, Math.ceil(totalCount / pageSize));
  for (let currentPage = 2; currentPage <= totalPages; currentPage += 1) {
    const next = await api.adminUsers({
      page: currentPage,
      pageSize,
      search: params.search,
      status: "all",
      sortBy: params.sortBy,
      sortOrder: params.sortOrder,
    });
    collected.push(...next.users);
    if (next.users.length < pageSize) break;
  }
  return collected;
}

const SORT_BY_LABELS: Record<AdminUserSortBy, string> = {
  lastActivityAt: "最近活动",
  lastLoginAt: "最近登录",
  createdAt: "创建时间",
};

const EMPTY_CREATE_USER_FORM: CreateUserFormState = {
  username: "",
  displayName: "",
  password: "",
  isAdmin: false,
};

type CopyDialogState = {
  targets: AdminUser[];
  mode: "batch" | "row";
  returnFocusEl?: HTMLElement | null;
};

export function AdminUsersPage() {
  const [searchParams, setSearchParams] = useSearchParams();
  const requestedView = searchParams.get("view");
  const view: UsersViewKey =
    requestedView === "pending"
    || requestedView === "invitations"
    || requestedView === "groups"
    || requestedView === "deleted"
      ? requestedView
      : "users";
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState(20);
  const [searchInput, setSearchInput] = useState("");
  const search = useDebouncedValue(searchInput.trim(), 250);
  const [filter, setFilter] = useState<UsersListFilter>("all");
  const [sortBy, setSortBy] = useState<AdminUserSortBy>("lastActivityAt");
  const [sortOrder, setSortOrder] = useState<AdminUserSortOrder>("desc");
  const [selectedUserIds, setSelectedUserIds] = useState<string[]>([]);
  const [openMenuId, setOpenMenuId] = useState<string | null>(null);
  const [actionError, setActionError] = useState("");
  const [createOpen, setCreateOpen] = useState(false);
  const [form, setForm] = useState<CreateUserFormState>(EMPTY_CREATE_USER_FORM);
  const [formError, setFormError] = useState("");
  const [batchPresetId, setBatchPresetId] = useState("");
  const [batchResults, setBatchResults] = useState<BatchPresetResultState | null>(null);
  const [batchError, setBatchError] = useState("");
  const [batchStatusResults, setBatchStatusResults] = useState<BatchStatusResultState | null>(null);
  const [batchStatusError, setBatchStatusError] = useState("");
  const [batchMembershipResults, setBatchMembershipResults] = useState<BatchMembershipResultState | null>(null);
  const [batchMembershipError, setBatchMembershipError] = useState("");
  const [preferenceCopyDialog, setPreferenceCopyDialog] = useState<CopyDialogState | null>(null);
  const [permissionCopyDialog, setPermissionCopyDialog] = useState<CopyDialogState | null>(null);
  const anyCopyDialogOpen = preferenceCopyDialog !== null || permissionCopyDialog !== null;
  const currentUserId = useCurrentUserId();
  const preferenceCopyButtonRef = useRef<HTMLButtonElement>(null);
  const permissionCopyButtonRef = useRef<HTMLButtonElement>(null);
  const createButtonRef = useRef<HTMLButtonElement>(null);
  const createFirstFieldRef = useRef<HTMLInputElement>(null);
  const batchPanelHeadingRef = useRef<HTMLHeadingElement>(null);
  const listHeadingRef = useRef<HTMLHeadingElement>(null);

  useEffect(() => setPage(1), [view, pageSize, search, filter, sortBy, sortOrder]);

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
    setSelectedUserIds([]);
    setBatchResults(null);
    setBatchError("");
    setBatchStatusResults(null);
    setBatchStatusError("");
    setBatchMembershipResults(null);
    setBatchMembershipError("");
    setActionError("");
  }, [view, page, pageSize, searchInput, filter, sortBy, sortOrder]);

  const isExpiryFilter = view === "users" && (filter === "expired" || filter === "never");
  const queryStatus: AdminUserListStatus =
    view === "deleted" ? "deleted" : isExpiryFilter ? "all" : (filter as AdminUserListStatus);
  const users = useQuery({
    queryKey: queryKeys.adminUsersPage(page, pageSize, search, queryStatus, sortBy, sortOrder),
    queryFn: () => api.adminUsers({ page, pageSize, search, status: queryStatus, sortBy, sortOrder }),
    enabled: view === "deleted" || (view === "users" && !isExpiryFilter),
    placeholderData: (previousData, previousQuery) => {
      const previousStatus = previousQuery?.queryKey[5] ?? "all";
      const previousDeleted = previousStatus === "deleted";
      const currentDeleted = queryStatus === "deleted";
      return previousDeleted === currentDeleted ? previousData : undefined;
    },
  });
  const expiryPoolUsers = useQuery({
    queryKey: [...queryKeys.adminUsers, "expiry-pool", search, sortBy, sortOrder] as const,
    queryFn: () => fetchAllAdminUsersForExpiryFilter({ search, sortBy, sortOrder }),
    enabled: isExpiryFilter,
  });
  const settings = useQuery({ queryKey: queryKeys.adminSettings, queryFn: () => api.adminSettings(), enabled: view === "users" || view === "deleted" });
  const permissionPresets = useQuery({
    queryKey: queryKeys.adminUserPermissionPresets,
    queryFn: () => api.adminUserPermissionPresets(),
    enabled: view === "users" && selectedUserIds.length > 0,
  });
  const hexUsersQuery = useQuery({
    queryKey: hexAdminUsersQueryKey,
    queryFn: ({ signal }) => fetchHexAdminUsers(signal),
    enabled: view === "users",
    retry: false,
    staleTime: 30_000,
  });
  const hexUsers = useMemo(() => hexUsersQuery.data ?? [], [hexUsersQuery.data]);
  const deletionGraceDays = settings.data?.userDeletionGraceDays;
  const expiryFilteredUsers = useMemo(() => {
    if (!isExpiryFilter) return [];
    const pool = expiryPoolUsers.data ?? [];
    return pool.filter((entry) => {
      const summary = findHexUserSummary(hexUsers, entry.id, entry.usernameNormalized);
      if (filter === "expired") return Boolean(summary?.is_expired && !summary?.never_expires);
      if (filter === "never") return Boolean(summary?.never_expires);
      return true;
    });
  }, [expiryPoolUsers.data, filter, hexUsers, isExpiryFilter]);
  const items = useMemo(() => {
    if (!isExpiryFilter) return users.data?.users ?? [];
    const start = (page - 1) * pageSize;
    return expiryFilteredUsers.slice(start, start + pageSize);
  }, [expiryFilteredUsers, isExpiryFilter, page, pageSize, users.data?.users]);
  const disabledCount = useMemo(() => {
    const fromHex = hexUsers.filter((entry) => Boolean(entry.banned || entry.is_disabled)).length;
    const fromPage = items.filter((entry) => Boolean(entry.isDisabled)).length;
    return Math.max(fromHex, fromPage);
  }, [hexUsers, items]);
  const expiredCount = useMemo(
    () => hexUsers.filter((entry) => Boolean(entry.is_expired && !entry.never_expires)).length,
    [hexUsers],
  );
  const neverExpiresCount = useMemo(
    () => hexUsers.filter((entry) => Boolean(entry.never_expires)).length,
    [hexUsers],
  );
  const activeQueryPending = isExpiryFilter ? (expiryPoolUsers.isPending || hexUsersQuery.isPending) : users.isPending;
  const activeQueryFetching = isExpiryFilter ? (expiryPoolUsers.isFetching || hexUsersQuery.isFetching) : users.isFetching;
  const activeQueryError = isExpiryFilter ? expiryPoolUsers.error : users.error;
  const activeQueryHasData = isExpiryFilter ? expiryPoolUsers.data !== undefined : users.data !== undefined;
  const refetchActiveList = () => {
    if (isExpiryFilter) {
      void expiryPoolUsers.refetch();
      void hexUsersQuery.refetch();
    } else {
      void users.refetch();
    }
  };
  const totalCount = isExpiryFilter ? expiryFilteredUsers.length : (users.data?.totalCount ?? 0);
  const totalPages = Math.max(1, Math.ceil(totalCount / pageSize));

  useEffect(() => {
    if (activeQueryHasData && page > totalPages) setPage(totalPages);
  }, [activeQueryHasData, page, totalPages]);
  const isCurrentUser = (user: AdminUser) => Boolean(currentUserId && user.id === currentUserId);
  const selectableItems = items.filter((user) => !isCurrentUser(user));
  const selectedOnCurrentPage = selectableItems.filter((user) => selectedUserIds.includes(user.id));
  const allCurrentPageSelected = selectableItems.length > 0 && selectedOnCurrentPage.length === selectableItems.length;
  const presets = permissionPresets.data?.presets ?? [];

  const {
    invalidateUsers,
    create,
    restoreUser,
    applyBatchPreset,
    updateBatchStatus,
    updateBatchMembership,
    batchActionPending,
    actionsDisabled,
    confirmBatchPreset,
    confirmBatchUserStatus,
    confirmBatchMembership,
    confirmDisable,
    confirmEnable,
    confirmDelete,
    confirmPurge,
    confirmRestore,
  } = useAdminUsersActions({
    form,
    setForm,
    setFormError,
    setCreateOpen,
    createButtonRef,
    setOpenMenuId,
    setActionError,
    setSelectedUserIds,
    setBatchResults,
    setBatchError,
    setBatchStatusResults,
    setBatchStatusError,
    setBatchMembershipResults,
    setBatchMembershipError,
    selectedOnCurrentPage,
    batchPresetId,
    presets,
    deletionGraceDays,
    anyCopyDialogOpen,
    currentUserId,
  });

  function changeView(next: UsersViewKey) {
    setPage(1);
    setSelectedUserIds([]);
    setSearchParams(next === "users" ? {} : { view: next });
  }

  function closeCreate() {
    if (create.isPending) return;
    setCreateOpen(false);
    setForm(EMPTY_CREATE_USER_FORM);
    setFormError("");
    window.requestAnimationFrame(() => createButtonRef.current?.focus());
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (create.isPending) return;
    if (!form.username.trim() || !form.password) {
      setFormError("用户名和密码不能为空");
      return;
    }
    create.mutate();
  }

  function toggleUserSelection(userId: string, selected: boolean) {
    if (actionsDisabled || (currentUserId && userId === currentUserId)) return;
    setSelectedUserIds((current) => selected
      ? current.includes(userId) ? current : [...current, userId]
      : current.filter((id) => id !== userId));
    setBatchError("");
    setBatchStatusError("");
    setBatchMembershipError("");
    setBatchResults(null);
    setBatchStatusResults(null);
    setBatchMembershipResults(null);
  }

  function toggleCurrentPageSelection() {
    if (actionsDisabled) return;
    if (allCurrentPageSelected) {
      const pageIds = new Set(selectableItems.map((user) => user.id));
      setSelectedUserIds((current) => current.filter((id) => !pageIds.has(id)));
    } else {
      setSelectedUserIds((current) => [...new Set([...current, ...selectableItems.map((user) => user.id)])]);
    }
    setBatchError("");
    setBatchStatusError("");
    setBatchMembershipError("");
    setBatchResults(null);
    setBatchStatusResults(null);
    setBatchMembershipResults(null);
  }

  function openPermissionCopy(user: AdminUser, trigger?: HTMLButtonElement | null) {
    setOpenMenuId(null);
    setPermissionCopyDialog({ targets: [user], mode: "row", returnFocusEl: trigger ?? null });
  }

  function openPreferenceCopy(user: AdminUser, trigger?: HTMLButtonElement | null) {
    setOpenMenuId(null);
    setPreferenceCopyDialog({ targets: [user], mode: "row", returnFocusEl: trigger ?? null });
  }

  function restoreFocusAfterCopyDialog(dialog: CopyDialogState | null, batchButton: HTMLButtonElement | null) {
    window.requestAnimationFrame(() => {
      const rowTrigger = dialog?.mode === "row" ? dialog.returnFocusEl : null;
      if (rowTrigger && rowTrigger.isConnected && !(rowTrigger instanceof HTMLButtonElement && rowTrigger.disabled)) {
        rowTrigger.focus();
      } else if (batchButton && batchButton.isConnected && !batchButton.disabled) {
        batchButton.focus();
      } else if (batchPanelHeadingRef.current?.isConnected) {
        batchPanelHeadingRef.current.focus();
      } else {
        listHeadingRef.current?.focus();
      }
    });
  }

  function closePermissionCopyDialog() {
    const dialog = permissionCopyDialog;
    setPermissionCopyDialog(null);
    restoreFocusAfterCopyDialog(dialog, permissionCopyButtonRef.current);
  }

  function closePreferenceCopyDialog() {
    const dialog = preferenceCopyDialog;
    setPreferenceCopyDialog(null);
    restoreFocusAfterCopyDialog(dialog, preferenceCopyButtonRef.current);
  }

  return (
    <div className="lux-admin-page lux-users-page">
      <UsersWorkspace
        activeView={view}
        actions={view === "users" ? (
          <>
            <LuxButton tone="secondary" type="button" onClick={() => changeView("invitations")}>邀请成员</LuxButton>
            <LuxButton tone="primary" ref={createButtonRef} type="button" onClick={() => { setForm(EMPTY_CREATE_USER_FORM); setFormError(""); setCreateOpen(true); }}>
              <Plus size={16} aria-hidden="true" />创建用户
            </LuxButton>
          </>
        ) : undefined}
      >
        {view === "pending" ? (
          <AdminUserRegistrationsPanel />
        ) : view === "invitations" ? (
          <AdminUserInvitationsPanel />
        ) : view === "groups" ? (
          <Suspense fallback={<p className="lux-admin-muted" role="status">正在加载用户组…</p>}>
            <AdminHexUserGroupsPanel />
          </Suspense>
        ) : (
          <>
            {view === "users" && activeQueryHasData ? (
              <section className="lux-users-stats" aria-label="用户概览">
                <div className="lux-users-stat">
                  <span className="lux-users-stat-label">{search || filter !== "all" ? "匹配用户" : "用户总数"}</span>
                  <strong className="lux-users-stat-value">{totalCount}</strong>
                </div>
                <div className="lux-users-stat">
                  <span className="lux-users-stat-label">已禁用</span>
                  <strong className={`lux-users-stat-value${disabledCount > 0 ? " is-danger" : ""}`}>{disabledCount}</strong>
                </div>
                <div className="lux-users-stat">
                  <span className="lux-users-stat-label">已到期</span>
                  <strong className={`lux-users-stat-value${expiredCount > 0 ? " is-warn" : ""}`}>{expiredCount}</strong>
                </div>
                <div className="lux-users-stat">
                  <span className="lux-users-stat-label">永不过期</span>
                  <strong className={`lux-users-stat-value${neverExpiresCount > 0 ? " is-ok" : ""}`}>{neverExpiresCount}</strong>
                </div>
              </section>
            ) : null}
            <section className="lux-users-toolbar" aria-label={`${VIEW_LABELS[view]}筛选`}>
              <label className="lux-users-search">
                <Search size={15} aria-hidden="true" />
                <LuxTextField
                  type="search"
                  aria-label="搜索用户"
                  placeholder="搜索用户名、显示名或邮箱"
                  autoCorrect="off"
                  autoCapitalize="none"
                  spellCheck={false}
                  value={searchInput}
                  onChange={(event) => setSearchInput(event.target.value)}
                />
              </label>
              {view === "users" ? (
                <div className="lux-users-chips" role="group" aria-label="账号状态与到期筛选">
                  {(
                    [
                      ["all", "全部", 0, ""],
                      ["active", "正常", 0, ""],
                      ["disabled", "已禁用", disabledCount, ""],
                      ["expired", "已到期", expiredCount, "is-warn"],
                      ["never", "永不过期", neverExpiresCount, "is-neutral"],
                    ] as const
                  ).map(([value, label, count, countTone]) => (
                    <button key={value} type="button" aria-pressed={filter === value} onClick={() => setFilter(value)}>
                      {label}
                      {count > 0 ? <span className={`lux-users-chip-count${countTone ? ` ${countTone}` : ""}`}>{count}</span> : null}
                    </button>
                  ))}
                </div>
              ) : (
                <span className="lux-users-tag">按删除时间排序</span>
              )}
              {view === "users" ? (
                <div className="lux-users-toolbar-end">
                  {activeQueryHasData ? (
                    <span className="lux-users-toolbar-count">
                      {search || filter !== "all" ? `匹配 ${totalCount} 位用户` : `共 ${totalCount} 位用户`}
                    </span>
                  ) : null}
                  <div className="lux-sort-combo lux-users-sort-combo" aria-label="用户排序">
                    <LuxSelectField
                      className="lux-sort-combo-select"
                      aria-label="排序方式"
                      value={sortBy}
                      onChange={(event) => setSortBy(event.target.value as AdminUserSortBy)}
                    >
                      <option value="lastActivityAt">最近活动</option>
                      <option value="lastLoginAt">最近登录</option>
                      <option value="createdAt">创建时间</option>
                    </LuxSelectField>
                    <span className="lux-sort-combo-divider" aria-hidden="true" />
                    <button
                      type="button"
                      className="lux-users-sort-dir-btn"
                      aria-label={`切换排序方向，当前${sortOrder === "desc" ? "降序" : "升序"}`}
                      aria-pressed={sortOrder === "asc"}
                      onClick={() => setSortOrder((order) => order === "desc" ? "asc" : "desc")}
                    >
                      {sortOrder === "desc" ? "降序 ↓" : "升序 ↑"}
                    </button>
                  </div>
                </div>
              ) : null}
            </section>
            <section className="lux-users-card lux-users-table-card" aria-labelledby="lux-users-list-title" aria-busy={activeQueryFetching}>
              <h2 className="lux-visually-hidden" id="lux-users-list-title" ref={listHeadingRef} tabIndex={-1}>{view === "deleted" ? "已删除用户" : "全部用户"}</h2>
              {view === "deleted" ? <p className="lux-users-note">账号会保留 {deletionGraceDays ?? "配置的"} 天后自动清理。</p> : null}
              {actionError ? <p className="lux-error-copy" role="alert" style={{ padding: "10px 20px 0" }}>{actionError}</p> : null}
              {activeQueryError && activeQueryHasData ? (
                <div className="lux-error-copy" role="alert" style={{ padding: "10px 20px 0", display: "flex", alignItems: "center", gap: 10, flexWrap: "wrap" }}>
                  <span>列表更新失败：{activeQueryError.message}</span>
                  <LuxButton tone="secondary" size="compact" type="button" disabled={activeQueryFetching} onClick={refetchActiveList}>
                    {activeQueryFetching ? "正在重试…" : "重试"}
                  </LuxButton>
                </div>
              ) : null}
              {activeQueryPending && !activeQueryHasData ? (
                <p className="lux-users-empty" role="status">正在读取用户列表…</p>
              ) : activeQueryError && !activeQueryHasData ? (
                <div className="lux-users-empty" role="alert">
                  <p>用户数据加载失败：{activeQueryError.message || "请稍后重试"}</p>
                  <LuxButton tone="secondary" size="compact" type="button" disabled={activeQueryFetching} onClick={refetchActiveList}>
                    {activeQueryFetching ? "正在重试…" : "重试"}
                  </LuxButton>
                </div>
              ) : items.length ? (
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
                                disabled={!selectableItems.length || actionsDisabled}
                                onChange={toggleCurrentPageSelection}
                              />
                            </th>
                          ) : null}
                          <th scope="col">用户</th>
                          {view === "users" ? <th scope="col" className="lux-users-col-access">角色与访问</th> : <th scope="col">删除于</th>}
                          {view === "users" ? <th scope="col" className="lux-users-col-membership">有效期与限额</th> : null}
                          {view === "users" ? (
                            <th scope="col">
                              <button type="button" onClick={() => setSortOrder((order) => order === "desc" ? "asc" : "desc")} aria-label={`按${SORT_BY_LABELS[sortBy]}排序`}>
                                {SORT_BY_LABELS[sortBy]} {sortOrder === "desc" ? "↓" : "↑"}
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
                                <Link className="lux-users-avatar" to={`/admin/users/${encodeURIComponent(user.id)}`} tabIndex={-1} aria-hidden="true">{avatarInitial(user)}</Link>
                                <div className="lux-users-account-copy">
                                  <Link className="lux-users-account-name" to={`/admin/users/${encodeURIComponent(user.id)}`}>{user.displayName || user.usernameNormalized}</Link>
                                  <span className="lux-users-account-meta"><Link className="lux-users-account-username" to={`/admin/users/${encodeURIComponent(user.id)}`} tabIndex={-1} aria-hidden="true">@{user.usernameNormalized}</Link>{user.email ? ` · ${user.email}` : ""}</span>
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
                            membership={findHexUserSummary(hexUsers, user.id, user.usernameNormalized)}
                            sortBy={sortBy}
                            graceDays={deletionGraceDays}
                            selected={!isCurrentUser(user) && selectedUserIds.includes(user.id)}
                            isCurrentUser={isCurrentUser(user)}
                            disabled={actionsDisabled}
                            menuOpen={openMenuId === `table:${user.id}`}
                            onSelect={(selected) => toggleUserSelection(user.id, selected)}
                            onToggleMenu={() => setOpenMenuId((current) => current === `table:${user.id}` ? null : `table:${user.id}`)}
                            onCloseMenu={() => setOpenMenuId(null)}
                            onDisable={() => confirmDisable(user)}
                            onEnable={() => confirmEnable(user, findHexUserSummary(hexUsers, user.id, user.usernameNormalized))}
                            onDelete={() => confirmDelete(user)}
                            onCopyPermission={(trigger) => openPermissionCopy(user, trigger)}
                            onCopyPreference={(trigger) => openPreferenceCopy(user, trigger)}
                          />
                        ))}
                      </tbody>
                    </table>
                  </div>
                  <div className="lux-users-cards">
                    {view === "users" ? (
                      <div className="lux-users-cards-toolbar">
                        <label className="lux-users-cards-select-all">
                          <input
                            type="checkbox"
                            aria-label={allCurrentPageSelected ? "取消本页全选（卡片视图）" : "全选本页（卡片视图）"}
                            checked={allCurrentPageSelected}
                            disabled={!selectableItems.length || actionsDisabled}
                            onChange={toggleCurrentPageSelection}
                          />
                          <span>{allCurrentPageSelected ? "取消本页全选" : "全选本页"}</span>
                        </label>
                        <span className="lux-users-cards-summary">
                          {selectedOnCurrentPage.length > 0 ? `已选 ${selectedOnCurrentPage.length} / ${selectableItems.length}` : `本页可选 ${selectableItems.length} 人`}
                        </span>
                      </div>
                    ) : null}
                    {items.map((user) => view === "deleted" ? (
                      <article className="lux-users-card-item is-deleted" key={user.id}>
                        <div className="lux-users-card-body-main">
                          <div className="lux-users-card-item-head">
                            <Link className="lux-users-avatar" to={`/admin/users/${encodeURIComponent(user.id)}`} tabIndex={-1} aria-hidden="true">{avatarInitial(user)}</Link>
                            <div className="lux-users-account-copy">
                              <Link className="lux-users-account-name" to={`/admin/users/${encodeURIComponent(user.id)}`}>{user.displayName || user.usernameNormalized}</Link>
                              <span className="lux-users-account-meta"><Link className="lux-users-account-username" to={`/admin/users/${encodeURIComponent(user.id)}`} tabIndex={-1} aria-hidden="true">@{user.usernameNormalized}</Link>{user.email ? ` · ${user.email}` : ""}</span>
                            </div>
                            <div className="lux-users-card-head-end">
                              <span className="lux-user-badge is-warn">回收站</span>
                            </div>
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
                        </div>
                      </article>
                    ) : (() => {
                      const membership = findHexUserSummary(hexUsers, user.id, user.usernameNormalized);
                      const { isDisabled, reasonText: disableReason } = resolveUserDisabledState(user, membership);
                      const isSelf = isCurrentUser(user);
                      const isSelected = !isSelf && selectedUserIds.includes(user.id);
                      const displayName = user.displayName || user.usernameNormalized;
                      const detailHref = `/admin/users/${encodeURIComponent(user.id)}`;
                      const timestamp = sortBy === "lastLoginAt"
                        ? user.lastLoginAt
                        : sortBy === "createdAt"
                          ? user.createdAt
                          : user.lastActivityAt;
                      return (
                      <article className={`lux-users-card-item${isSelected ? " is-selected" : ""}${isDisabled ? " is-disabled" : ""}`} key={user.id}>
                        <label
                          className="lux-users-card-select"
                          title={isSelf ? "当前登录账号不可参与批量操作" : undefined}
                        >
                          <input
                            type="checkbox"
                            aria-label={isSelf ? `当前登录账号${displayName}不可批量选择` : `选择${displayName}`}
                            checked={isSelected}
                            disabled={actionsDisabled || isSelf}
                            onChange={(event) => toggleUserSelection(user.id, event.target.checked)}
                          />
                        </label>
                        <div className="lux-users-card-body-main">
                          <div className="lux-users-card-item-head">
                            <Link className="lux-users-avatar" to={detailHref} tabIndex={-1} aria-hidden="true">{avatarInitial(user)}</Link>
                            <div className="lux-users-account-copy">
                              <div className="lux-users-account-head">
                                <Link className="lux-users-account-name" to={detailHref}>{displayName}</Link>
                                {membership?.groups?.map((groupName) => (
                                  <span key={groupName} className="lux-users-tag is-group">{groupName}</span>
                                ))}
                                {isSelf ? <span className="lux-users-tag is-self">当前账号</span> : null}
                              </div>
                              <span className="lux-users-account-meta">
                                <Link className="lux-users-account-username" to={detailHref} tabIndex={-1} aria-hidden="true">@{user.usernameNormalized}</Link>
                                <span className="lux-users-meta-sep" aria-hidden="true">·</span>
                                <span
                                  className="lux-users-card-time"
                                  title={`${SORT_BY_LABELS[sortBy]}：${formatTimestamp(timestamp)}`}
                                >
                                  {formatRelativeTime(timestamp)}
                                </span>
                              </span>
                            </div>
                            <div className="lux-users-card-head-end">
                              {isDisabled
                                ? <span className="lux-user-badge is-warn" title={disableReason || undefined}>已禁用</span>
                                : <span className="lux-user-badge is-ok">正常</span>}
                              <UserMenu
                                user={user}
                                membership={membership}
                                graceDays={deletionGraceDays}
                                isCurrentUser={isSelf}
                                open={openMenuId === `card:${user.id}`}
                                disabled={actionsDisabled}
                                onToggle={() => setOpenMenuId((current) => current === `card:${user.id}` ? null : `card:${user.id}`)}
                                onClose={() => setOpenMenuId(null)}
                                onDisable={() => confirmDisable(user)}
                                onEnable={() => confirmEnable(user, membership)}
                                onDelete={() => confirmDelete(user)}
                                onCopyPermission={(trigger) => openPermissionCopy(user, trigger)}
                                onCopyPreference={(trigger) => openPreferenceCopy(user, trigger)}
                              />
                            </div>
                          </div>
                          {disableReason ? (
                            <p className="lux-users-card-reason" title={disableReason}>{disableReason}</p>
                          ) : null}
                          <div className="lux-users-tags">
                            {accessTags(user)}
                            {(user.currentPlaybackCount ?? 0) > 0 ? (
                              <span className="lux-users-tag is-playing">
                                <i aria-hidden="true" />
                                播放中 {user.currentPlaybackCount}
                              </span>
                            ) : null}
                          </div>
                          <div className="lux-users-card-item-foot">
                            {membership ? (() => {
                              const expiry = formatHexExpiry(membership);
                              const ip = formatHexIpThreshold(membership);
                              return (
                                <Link className="lux-users-card-membership" to={`${detailHref}?section=validity`}>
                                  <span className={`lux-users-membership-sub is-${expiry.tone}`}>{expiry.label}</span>
                                  <span className={`lux-users-ip-pill${ip.isCustom ? " is-custom" : ""}`}>{ip.label}</span>
                                </Link>
                              );
                            })() : null}
                            <div className="lux-users-card-item-foot-actions">
                              {isDisabled && !isSelf ? (
                                <LuxButton
                                  tone="primary"
                                  size="compact"
                                  type="button"
                                  aria-label={`快捷启用${displayName}（卡片视图）`}
                                  disabled={actionsDisabled}
                                  onClick={() => confirmEnable(user, membership)}
                                >
                                  <UserCheck size={14} aria-hidden="true" />
                                  启用
                                </LuxButton>
                              ) : null}
                              <Link className={luxButtonClass({ tone: "secondary", size: "compact" })} to={detailHref}>管理</Link>
                            </div>
                          </div>
                        </div>
                      </article>
                      );
                    })())}
                  </div>
                </>
              ) : (
                <p className="lux-users-empty">
                  {view === "deleted"
                    ? "回收站为空。"
                    : search
                      ? "没有找到匹配的用户。"
                      : filter === "expired"
                        ? "当前没有已到期用户。"
                        : filter === "never"
                          ? "当前没有永不过期用户。"
                          : "当前没有用户。"}
                </p>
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
                  <LuxButton tone="secondary" size="compact" type="button" aria-label="上一页" disabled={page <= 1 || activeQueryFetching} onClick={() => setPage((current) => Math.max(1, current - 1))}>上一页</LuxButton>
                  <LuxButton tone="secondary" size="compact" type="button" aria-label="下一页" disabled={page >= totalPages || activeQueryFetching} onClick={() => setPage((current) => Math.min(totalPages, current + 1))}>下一页</LuxButton>
                </div>
              </footer>
            </section>
            <UserBatchResultsPanel
              batchResults={batchResults}
              batchStatusResults={batchStatusResults}
              batchMembershipResults={batchMembershipResults}
              onClear={() => {
                setBatchResults(null);
                setBatchStatusResults(null);
                setBatchMembershipResults(null);
              }}
            />
            {view === "users" && selectedOnCurrentPage.length > 0 ? (
              <UserSelectionBar
                selectedCount={selectedOnCurrentPage.length}
                batchPanelHeadingRef={batchPanelHeadingRef}
                preferenceCopyButtonRef={preferenceCopyButtonRef}
                permissionCopyButtonRef={permissionCopyButtonRef}
                batchActionPending={batchActionPending}
                anyCopyDialogOpen={anyCopyDialogOpen}
                updatingStatusTo={updateBatchStatus.isPending ? updateBatchStatus.variables?.isDisabled : undefined}
                applyingPreset={applyBatchPreset.isPending}
                updatingMembership={updateBatchMembership.isPending}
                presetsPending={permissionPresets.isPending}
                presetsErrorMessage={permissionPresets.error?.message}
                presets={presets}
                batchPresetId={batchPresetId}
                batchError={batchError}
                batchStatusError={batchStatusError}
                batchMembershipError={batchMembershipError}
                onChangeBatchPresetId={setBatchPresetId}
                onConfirmBatchStatus={confirmBatchUserStatus}
                onConfirmBatchMembership={confirmBatchMembership}
                onOpenCopyPreference={() => setPreferenceCopyDialog({ targets: selectedOnCurrentPage, mode: "batch" })}
                onOpenCopyPermission={() => setPermissionCopyDialog({ targets: selectedOnCurrentPage, mode: "batch" })}
                onConfirmBatchPreset={confirmBatchPreset}
                onClearSelection={() => {
                  if (!batchActionPending && !anyCopyDialogOpen) setSelectedUserIds([]);
                }}
              />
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
      {preferenceCopyDialog ? <AdminUserPreferenceCopyDialog
        targets={preferenceCopyDialog.targets.map((user) => ({ id: user.id, name: user.displayName || user.usernameNormalized }))}
        onClose={closePreferenceCopyDialog}
        onApplied={() => {
          if (preferenceCopyDialog.mode === "batch") setSelectedUserIds([]);
          void invalidateUsers();
        }}
      /> : null}
      {permissionCopyDialog ? <AdminUserPermissionCopyDialog
        targets={permissionCopyDialog.targets.map((user) => ({ id: user.id, name: user.displayName || user.usernameNormalized }))}
        onClose={closePermissionCopyDialog}
        onApplied={() => {
          if (permissionCopyDialog.mode === "batch") setSelectedUserIds([]);
          void invalidateUsers();
        }}
      /> : null}
    </div>
  );
}
