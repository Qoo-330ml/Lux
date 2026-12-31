import { useCallback, useMemo, useState } from "react"
import { Link2, RefreshCw } from "lucide-react"
import { Button } from "@/components/ui/button"
import { SegmentedControl } from "@/components/ui/segmented-control"
import EmbyInvitesDialog from "@/pages/emby/EmbyInvitesDialog"
import { UserTableSection } from "@/pages/emby/UserTableSection"
import { UserGroupsSection } from "@/pages/emby/UserGroupsSection"
import { UserDetailPanel } from "@/pages/emby/UserDetailPanel"
import MediaRequestPoliciesPanel from "@/pages/subscriptions/MediaRequestPoliciesPanel"
import {
  displayName,
  type UserGroup,
  type UserStatusFilter,
  type UserTab,
} from "@/pages/emby/userListViewUtils"
import { useToast } from "@/lib/toast"
import { apiQuery, queryKeys, useApiMutation, useApiQuery } from "@/lib/query"
import { isEmbeddedInLux } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import {
  buildEmbyUserDeleteURL,
  filterAdminUsers,
  isCurrentEmbyUser,
  normalizeAdminUsers,
  sortAdminUsers,
  type AdminUser,
  type EmbyUser,
} from "./userListData"

const USER_DATA_KEYS = [queryKeys.users.emby()] as const
const USER_GROUP_KEYS = [queryKeys.users.root] as const

export default function UserListPage({
  embedded = false,
  groupsOnly = false,
  defaultTab = "users",
}: {
  embedded?: boolean
  groupsOnly?: boolean
  defaultTab?: UserTab
} = {}) {
  const embeddedInLux = isEmbeddedInLux()
  const [tab, setTab] = useState<UserTab>(groupsOnly ? "groups" : defaultTab)
  const activeTab: UserTab = groupsOnly ? "groups" : tab
  const [statusFilter, setStatusFilter] = useState<UserStatusFilter>("all")
  const [searchQuery, setSearchQuery] = useState("")
  const embyUsersQuery = useApiQuery<{ data?: EmbyUser[] }>("/api/users/emby", {
    key: queryKeys.users.emby(),
  })
  const groupsQuery = useApiQuery<{ data?: UserGroup[] }>("/api/users/emby/groups", {
    key: queryKeys.users.groups(),
  })

  const embyUsers = useMemo(
    () => (embyUsersQuery.data?.data || []).filter(user => user.emby_user_id?.trim()),
    [embyUsersQuery.data]
  )
  const groups = useMemo(() => groupsQuery.data?.data || [], [groupsQuery.data])
  const loading = embyUsersQuery.isPending

  const [busy, setBusy] = useState("")
  const [invitesOpen, setInvitesOpen] = useState(false)
  const [detailUser, setDetailUser] = useState<AdminUser | null>(null)

  const { toast } = useToast()
  const show = useCallback((variant: "success" | "error", text: string) => toast({ variant, text }), [toast])

  const allUsers = useMemo(() => normalizeAdminUsers(embyUsers), [embyUsers])
  const sortedUsers = useMemo(() => sortAdminUsers(allUsers), [allUsers])
  const users = useMemo(() => {
    const searched = filterAdminUsers(sortedUsers, searchQuery)
    if (statusFilter === "disabled") return searched.filter(u => u.is_disabled)
    if (statusFilter === "expired") return searched.filter(u => u.is_expired && !u.never_expires)
    if (statusFilter === "never") return searched.filter(u => u.never_expires)
    return searched
  }, [sortedUsers, searchQuery, statusFilter])

  const stats = useMemo(
    () => ({
      total: allUsers.length,
      disabled: allUsers.filter(u => u.is_disabled).length,
      expired: allUsers.filter(u => u.is_expired && !u.never_expires).length,
      never: allUsers.filter(u => u.never_expires).length,
    }),
    [allUsers]
  )

  const mutate = useCallback(
    async (key: string, action: () => Promise<void>, success: string) => {
      setBusy(key)
      try {
        await action()
        show("success", success)
      } catch (error) {
        show("error", getErrorMessage(error))
      } finally {
        setBusy("")
      }
    },
    [show]
  )

  const userDataMutation = useApiMutation(
    (variables: { url: string; method: string; body?: string }) =>
      apiQuery(variables.url, { method: variables.method, body: variables.body }),
    { invalidate: USER_DATA_KEYS }
  )

  const userGroupMutation = useApiMutation(
    (variables: { url: string; method: string; body?: string }) =>
      apiQuery(variables.url, { method: variables.method, body: variables.body }),
    { invalidate: USER_GROUP_KEYS }
  )

  const toggleDisabled = useCallback(
    (user: AdminUser) =>
      mutate(
        `status:${user.emby_user_id}`,
        async () => {
          if (!isCurrentEmbyUser(user)) {
            throw new Error(
              embeddedInLux
                ? "当前 Lux 账号库中不存在该用户，仅可删除历史扩展记录"
                : "当前 Emby 中不存在该用户，仅可删除 Lux 本地记录"
            )
          }
          await userDataMutation.mutateAsync({
            url: `/api/users/emby/${encodeURIComponent(user.emby_user_id)}/disabled`,
            method: "PUT",
            body: JSON.stringify({ disabled: !user.is_disabled }),
          })
          setDetailUser(cur => (cur?.emby_user_id === user.emby_user_id ? { ...cur, is_disabled: !user.is_disabled } : cur))
        },
        user.is_disabled ? "用户已解封" : "用户已封号"
      ),
    [embeddedInLux, mutate, userDataMutation]
  )

  const deleteLocalUser = useCallback(
    (user: AdminUser) => {
      const confirmMsg = embeddedInLux
        ? `确定删除「${displayName(user)}」的扩展台账记录吗？不会删除 Lux 主账号。`
        : `确定从 Lux 删除「${displayName(user)}」的本地记录吗？不会删除 Emby 用户。`
      if (!confirm(confirmMsg)) return
      void mutate(
        `delete:${user.emby_user_id}`,
        async () => {
          await userGroupMutation.mutateAsync({ url: buildEmbyUserDeleteURL(user.emby_user_id), method: "DELETE" })
          setDetailUser(cur => (cur?.emby_user_id === user.emby_user_id ? null : cur))
        },
        "Lux 本地用户记录已删除"
      )
    },
    [embeddedInLux, mutate, userGroupMutation]
  )

  return (
    <div className="space-y-4">
      {embedded ? (
        <div className="flex flex-wrap items-center justify-between gap-2.5">
          {groupsOnly ? (
            <p className="text-xs text-muted-foreground">
              共 <span className="font-medium text-foreground tabular-nums">{groups.length}</span> 个用户组，可按组批量调整封号、到期时间与并发 IP 阈值
            </p>
          ) : (
            <div className="inline-flex items-center gap-1 rounded-full border border-border/70 bg-muted/40 p-0.5 text-xs">
              <button
                type="button"
                onClick={() => setTab("groups")}
                className={`rounded-full px-3 py-1 font-medium transition-colors ${
                  activeTab === "groups" ? "bg-card text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground"
                }`}
              >
                用户组
                <span className="ml-1 text-[11px] opacity-75 tabular-nums">{groups.length}</span>
              </button>
              <button
                type="button"
                onClick={() => setTab("users")}
                className={`rounded-full px-3 py-1 font-medium transition-colors ${
                  activeTab === "users" ? "bg-card text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground"
                }`}
              >
                {embeddedInLux ? "到期与 IP 阈值" : "用户列表"}
                <span className="ml-1 text-[11px] opacity-75 tabular-nums">{stats.total}</span>
              </button>
            </div>
          )}
          <div className="flex flex-wrap items-center gap-2">
            {!embeddedInLux && !groupsOnly && (
              <Button size="xs" variant="outline" onClick={() => setInvitesOpen(true)}>
                <Link2 className="h-3.5 w-3.5" />
                邀请链接
              </Button>
            )}
            <Button
              size="xs"
              variant="outline"
              onClick={() => {
                void embyUsersQuery.refetch()
                void groupsQuery.refetch()
              }}
            >
              <RefreshCw className="h-3.5 w-3.5" />
              刷新
            </Button>
          </div>
        </div>
      ) : (
        <div className="flex flex-wrap items-end justify-between gap-4 border-b border-border pb-4">
          <div>
            <h1 className="text-lg font-semibold tracking-tight text-foreground">
              {embeddedInLux ? "Lux 用户管理" : "Emby 用户管理"}
            </h1>
            <p className="mt-0.5 text-xs text-muted-foreground">
              统一管理 {embeddedInLux ? "Lux" : "Emby"} 用户的到期时间、并发 IP 阈值、用户组、启停封禁与播放历史
            </p>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <SegmentedControl<UserTab>
              value={activeTab}
              options={[
                { value: "users", label: "用户列表" },
                { value: "groups", label: "用户组" },
              ]}
              onChange={setTab}
            />
            <Button size="xs" variant="outline" onClick={() => setInvitesOpen(true)}>
              <Link2 className="h-3.5 w-3.5" />
              邀请链接
            </Button>
            <Button
              size="xs"
              variant="outline"
              onClick={() => {
                void embyUsersQuery.refetch()
                void groupsQuery.refetch()
              }}
            >
              <RefreshCw className="h-3.5 w-3.5" />
              刷新
            </Button>
          </div>
        </div>
      )}

      {!groupsOnly && activeTab === "users" && (
        <UserTableSection
          users={users}
          totalCount={allUsers.length}
          stats={stats}
          loading={loading}
          busy={busy}
          statusFilter={statusFilter}
          searchQuery={searchQuery}
          onStatusFilterChange={setStatusFilter}
          onSearchQueryChange={setSearchQuery}
          onOpenUserDetail={setDetailUser}
          onToggleDisabled={toggleDisabled}
          onDeleteLocalUser={deleteLocalUser}
        />
      )}

      {activeTab === "groups" && (
        <div className="space-y-6">
          <UserGroupsSection
            groups={groups}
            allUsers={allUsers}
            onMutate={mutate}
          />
          <MediaRequestPoliciesPanel
            groups={groups.map(g => ({ id: g.id, name: g.name }))}
          />
        </div>
      )}

      {!groupsOnly && (
        <>
          <UserDetailPanel
            key={detailUser?.emby_user_id ?? "none"}
            user={detailUser}
            groups={groups}
            busy={busy}
            onClose={() => setDetailUser(null)}
            onUpdateUser={setDetailUser}
            onToggleDisabled={toggleDisabled}
            onMutate={mutate}
          />

          <EmbyInvitesDialog
            open={invitesOpen}
            onClose={() => setInvitesOpen(false)}
            groups={groups}
          />
        </>
      )}
    </div>
  )
}
