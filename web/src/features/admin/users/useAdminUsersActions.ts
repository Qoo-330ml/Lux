import { useMutation, useQueryClient } from "@tanstack/react-query";
import type { Dispatch, RefObject, SetStateAction } from "react";
import { useLuxConfirm } from "../../../components/ui";
import { api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";
import type { AdminUser, AdminUserPermissionPreset } from "../../../lib/api/types";
import type { CreateUserFormState } from "./CreateUserDrawer";
import { formatHexBanReason, hexAdminUsersQueryKey, type HexAdminUserSummary } from "./hex-membership";
import type { BatchPresetResultState, BatchStatusResultState } from "./UserBatchResultsPanel";

type UseAdminUsersActionsOptions = {
  form: CreateUserFormState;
  setForm: Dispatch<SetStateAction<CreateUserFormState>>;
  setFormError: Dispatch<SetStateAction<string>>;
  setCreateOpen: Dispatch<SetStateAction<boolean>>;
  createButtonRef: RefObject<HTMLButtonElement | null>;
  setOpenMenuId: Dispatch<SetStateAction<string | null>>;
  setActionError: Dispatch<SetStateAction<string>>;
  setSelectedUserIds: Dispatch<SetStateAction<string[]>>;
  setBatchResults: Dispatch<SetStateAction<BatchPresetResultState | null>>;
  setBatchError: Dispatch<SetStateAction<string>>;
  setBatchStatusResults: Dispatch<SetStateAction<BatchStatusResultState | null>>;
  setBatchStatusError: Dispatch<SetStateAction<string>>;
  selectedOnCurrentPage: AdminUser[];
  batchPresetId: string;
  presets: readonly AdminUserPermissionPreset[];
  deletionGraceDays?: number;
  anyCopyDialogOpen: boolean;
  currentUserId?: string;
};

export function useAdminUsersActions({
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
  selectedOnCurrentPage,
  batchPresetId,
  presets,
  deletionGraceDays,
  anyCopyDialogOpen,
  currentUserId,
}: UseAdminUsersActionsOptions) {
  const confirm = useLuxConfirm();
  const queryClient = useQueryClient();

  const invalidateUsers = () => Promise.all([
    queryClient.invalidateQueries({ queryKey: queryKeys.adminUsers }),
    queryClient.invalidateQueries({ queryKey: queryKeys.adminUserRoot }),
    queryClient.invalidateQueries({ queryKey: queryKeys.adminUserAccessRoot }),
    queryClient.invalidateQueries({ queryKey: hexAdminUsersQueryKey }),
  ]);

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
    onSuccess: (_result, userId) => {
      setOpenMenuId(null);
      setSelectedUserIds((current) => current.filter((id) => id !== userId));
      void invalidateUsers();
    },
    onError: (error) => setActionError(`禁用失败：${error.message}`),
  });

  const enableUser = useMutation({
    mutationFn: (userId: string) => api.updateAdminUser(userId, { isDisabled: false }),
    onSuccess: () => { setOpenMenuId(null); void invalidateUsers(); },
    onError: (error) => setActionError(`启用失败：${error.message}`),
  });

  const deleteUser = useMutation({
    mutationFn: (userId: string) => api.deleteAdminUser(userId),
    onSuccess: (_result, userId) => {
      setOpenMenuId(null);
      setSelectedUserIds((current) => current.filter((id) => id !== userId));
      void invalidateUsers();
    },
    onError: (error) => setActionError(`删除失败：${error.message}`),
  });

  const restoreUser = useMutation({
    mutationFn: (userId: string) => api.restoreAdminUser(userId),
    onSuccess: () => { setOpenMenuId(null); void invalidateUsers(); },
    onError: (error) => setActionError(`恢复失败：${error.message}`),
  });

  const purgeUser = useMutation({
    mutationFn: (userId: string) => api.purgeAdminUser(userId),
    onSuccess: (_result, userId) => {
      setOpenMenuId(null);
      setSelectedUserIds((current) => current.filter((id) => id !== userId));
      queryClient.removeQueries({ queryKey: queryKeys.adminUser(userId) });
      queryClient.removeQueries({ queryKey: queryKeys.adminUserAccess(userId) });
      void invalidateUsers();
    },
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

  async function confirmBatchPreset() {
    const preset = presets.find((candidate) => candidate.id === batchPresetId);
    const targets = selectedOnCurrentPage.filter((user) => !currentUserId || user.id !== currentUserId);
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
    const targets = selectedOnCurrentPage.filter((user) => !currentUserId || user.id !== currentUserId);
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
    setOpenMenuId(null);
    if (actionsDisabled || user.isDisabled) return;
    if (currentUserId && user.id === currentUserId) {
      setActionError("不能禁用当前登录的管理员账号。");
      return;
    }
    if (!(await confirm(`确定要禁用账户“${displayName}”吗？账户数据会保留，但用户将无法登录。`))) return;
    setActionError("");
    disableUser.mutate(user.id);
  }

  async function confirmEnable(user: AdminUser, membership?: HexAdminUserSummary) {
    const displayName = user.displayName || user.usernameNormalized;
    const hasReason = Boolean(membership?.banned);
    setOpenMenuId(null);
    if (actionsDisabled || (!user.isDisabled && !hasReason)) return;
    const prompt = hasReason
      ? `确定要启用账户“${displayName}”吗？启用后将清除「${formatHexBanReason(membership?.ban_reason, membership?.ban_message)}」限制并恢复登录。`
      : `确定要启用账户“${displayName}”吗？账户将恢复登录。`;
    if (!(await confirm(prompt))) return;
    setActionError("");
    enableUser.mutate(user.id);
  }

  async function confirmDelete(user: AdminUser) {
    const displayName = user.displayName || user.usernameNormalized;
    const retention = deletionGraceDays === undefined ? "按服务器当前配置的期限保留" : `保留 ${deletionGraceDays} 天`;
    setOpenMenuId(null);
    if (actionsDisabled) return;
    if (currentUserId && user.id === currentUserId) {
      setActionError("不能将当前登录的管理员账号移入回收站。");
      return;
    }
    if (!(await confirm(`确定将账户“${displayName}”移入回收站吗？账号会${retention}，你可以在期限内恢复。`))) return;
    setActionError("");
    deleteUser.mutate(user.id);
  }

  async function confirmPurge(user: AdminUser) {
    const displayName = user.displayName || user.usernameNormalized;
    if (actionsDisabled) return;
    if (currentUserId && user.id === currentUserId) {
      setActionError("不能彻底删除当前登录的管理员账号。");
      return;
    }
    if (!(await confirm(`彻底删除“${displayName}”将永久移除账号、头像、权限设置、偏好、播放记录和设备关联，无法恢复。媒体文件不会删除。确定继续吗？`))) return;
    setActionError("");
    purgeUser.mutate(user.id);
  }

  function confirmRestore(user: AdminUser) {
    if (actionsDisabled) return;
    setActionError("");
    restoreUser.mutate(user.id);
  }

  return {
    invalidateUsers,
    create,
    restoreUser,
    applyBatchPreset,
    updateBatchStatus,
    batchActionPending,
    actionsDisabled,
    confirmBatchPreset,
    confirmBatchUserStatus,
    confirmDisable,
    confirmEnable,
    confirmDelete,
    confirmPurge,
    confirmRestore,
  };
}
