import { useState } from "react"
import { Plus, Trash2, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Input } from "@/components/ui/input"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { apiQuery, queryKeys, useApiMutation } from "@/lib/query"
import type { AdminUser } from "../userListData"
import { displayName, type UserGroup } from "./userListViewUtils"

const USER_DATA_KEYS = [queryKeys.users.emby()] as const
const USER_GROUP_KEYS = [queryKeys.users.root] as const

type UserGroupsSectionProps = {
  groups: UserGroup[]
  allUsers: AdminUser[]
  onMutate: (key: string, action: () => Promise<void>, success: string) => Promise<void>
}

export function UserGroupsSection({ groups, allUsers, onMutate }: UserGroupsSectionProps) {
  const [newGroupName, setNewGroupName] = useState("")
  const [groupMember, setGroupMember] = useState<Record<string, string>>({})
  const [groupDays, setGroupDays] = useState<Record<string, string>>({})
  const [groupDates, setGroupDates] = useState<Record<string, string>>({})
  const [groupIPs, setGroupIPs] = useState<Record<string, string>>({})

  const userGroupMutation = useApiMutation(
    (variables: { url: string; method: string; body?: string }) =>
      apiQuery(variables.url, { method: variables.method, body: variables.body }),
    { invalidate: USER_GROUP_KEYS }
  )

  const applyGroupMutation = useApiMutation(
    async (variables: { action: "add" | "date" | "clear" | "never" | "ip"; ids: string[]; days?: number; date?: string; threshold?: number }) => {
      const { action, ids } = variables
      if (action === "add") {
        await apiQuery("/api/users/emby/batch-expiry", { method: "POST", body: JSON.stringify({ user_ids: ids, days: variables.days }) })
      } else if (action === "date") {
        await Promise.all(
          ids.map(id =>
            apiQuery(`/api/users/emby/${encodeURIComponent(id)}/expiry`, {
              method: "PUT",
              body: JSON.stringify({ expires_at: variables.date, never_expires: false }),
            })
          )
        )
      } else if (action === "ip") {
        await Promise.all(
          ids.map(id =>
            apiQuery(`/api/users/emby/${encodeURIComponent(id)}/ip-threshold`, {
              method: "PUT",
              body: JSON.stringify({ ip_threshold: variables.threshold }),
            })
          )
        )
      } else {
        await apiQuery(
          action === "never" ? "/api/users/emby/batch-never-expire" : "/api/users/emby/batch-clear-expiry",
          { method: "POST", body: JSON.stringify({ user_ids: ids }) }
        )
      }
    },
    { invalidate: USER_DATA_KEYS }
  )

  const groupRequest = (key: string, url: string, options: RequestInit, success: string) =>
    onMutate(
      key,
      async () => {
        await userGroupMutation.mutateAsync({
          url,
          method: options.method || "GET",
          body: typeof options.body === "string" ? options.body : undefined,
        })
      },
      success
    )

  const applyGroup = (group: UserGroup, action: "add" | "date" | "clear" | "never" | "ip") =>
    onMutate(
      `group:${group.id}`,
      async () => {
        const ids = group.members || []
        if (!ids.length) throw new Error("用户组暂无成员")
        if (action === "add") {
          const days = Number(groupDays[group.id])
          if (!days) throw new Error("请填写增加天数")
          await applyGroupMutation.mutateAsync({ action, ids, days })
        } else if (action === "date") {
          const date = groupDates[group.id]
          if (!date) throw new Error("请选择到期日期")
          await applyGroupMutation.mutateAsync({ action, ids, date })
        } else if (action === "ip") {
          const raw = (groupIPs[group.id] || "").trim()
          const threshold = raw === "" ? 0 : Number(raw)
          if (!Number.isInteger(threshold) || threshold < 0 || threshold === 1) throw new Error("IP 阈值至少为 2；留空表示默认")
          await applyGroupMutation.mutateAsync({ action, ids, threshold })
        } else {
          await applyGroupMutation.mutateAsync({ action, ids })
        }
      },
      "用户组批量操作已完成"
    )

  return (
    <div className="space-y-4">
      <div className="flex max-w-md gap-2">
        <Input
          value={newGroupName}
          onChange={e => setNewGroupName(e.target.value)}
          placeholder="输入新用户组名称..."
        />
        <Button
          onClick={() => {
            const name = newGroupName.trim()
            if (name) {
              void groupRequest(
                "group:create",
                "/api/users/emby/groups",
                { method: "POST", body: JSON.stringify({ name }) },
                "用户组已创建"
              ).then(() => setNewGroupName(""))
            }
          }}
        >
          <Plus className="h-3.5 w-3.5" />
          创建
        </Button>
      </div>

      {groups.length === 0 ? (
        <EmptyState title="暂无用户组" description="可按分组批量调整到期时间、IP 阈值或启停状态。" />
      ) : (
        <div className="grid gap-4 xl:grid-cols-2">
          {groups.map(group => {
            const members = allUsers.filter(u => group.members?.includes(u.emby_user_id))
            const available = allUsers.filter(u => !group.members?.includes(u.emby_user_id))
            return (
              <section key={group.id} className="space-y-3 rounded-[18px] border border-border bg-card p-4 sm:p-5 shadow-[var(--hg-shadow-card)]">
                <div className="flex items-center justify-between gap-2 border-b border-border pb-3">
                  <div className="min-w-0">
                    <h2 className="truncate text-sm font-semibold text-foreground">{group.name}</h2>
                    <p className="font-mono text-[11px] text-muted-foreground">{members.length} 名成员</p>
                  </div>
                  <Button
                    size="xs"
                    variant="destructive"
                    className="shrink-0"
                    onClick={() =>
                      groupRequest(`group:${group.id}`, `/api/users/emby/groups/${encodeURIComponent(group.id)}`, { method: "DELETE" }, "用户组已删除")
                    }
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                    删除
                  </Button>
                </div>

                <div className="flex gap-2">
                  <Select value={groupMember[group.id] || ""} onValueChange={v => setGroupMember(p => ({ ...p, [group.id]: v }))}>
                    <SelectTrigger className="min-w-0 flex-1"><SelectValue placeholder="选择成员加入..." /></SelectTrigger>
                    <SelectContent>
                      {available.map(u => (
                        <SelectItem key={u.emby_user_id} value={u.emby_user_id}>{displayName(u)}</SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                  <Button
                    size="sm"
                    variant="secondary"
                    className="shrink-0"
                    onClick={() => {
                      const userID = groupMember[group.id]
                      if (userID) {
                        void groupRequest(
                          `group:${group.id}`,
                          `/api/users/emby/groups/${encodeURIComponent(group.id)}/members`,
                          { method: "POST", body: JSON.stringify({ user_id: userID }) },
                          "成员已添加"
                        ).then(() => {
                          setGroupMember(p => ({ ...p, [group.id]: "" }))
                        })
                      }
                    }}
                  >
                    添加
                  </Button>
                </div>

                <div className="flex flex-wrap gap-1.5">
                  {members.map(u => (
                    <button
                      key={u.emby_user_id}
                      type="button"
                      className="inline-flex items-center gap-1 rounded border border-border bg-background px-2 py-0.5 text-xs text-foreground hover:border-destructive/40 hover:text-destructive"
                      onClick={() =>
                        groupRequest(
                          `group:${group.id}`,
                          `/api/users/emby/groups/${encodeURIComponent(group.id)}/members/${encodeURIComponent(u.emby_user_id)}`,
                          { method: "DELETE" },
                          "成员已移除"
                        )
                      }
                    >
                      <span>{displayName(u)}</span>
                      <X className="h-3 w-3" />
                    </button>
                  ))}
                </div>

                <AdvancedSection title="批量管控操作" summary="封号 / 到期 / IP 阈值" contentClassName="space-y-2.5">
                  <div className="flex flex-wrap gap-1.5">
                    <Button size="xs" variant="destructive" onClick={() => groupRequest(`group:${group.id}`, `/api/users/emby/groups/${encodeURIComponent(group.id)}/disabled`, { method: "PUT", body: JSON.stringify({ disabled: true }) }, "成员已封号")}>批量封号</Button>
                    <Button size="xs" variant="outline" onClick={() => groupRequest(`group:${group.id}`, `/api/users/emby/groups/${encodeURIComponent(group.id)}/disabled`, { method: "PUT", body: JSON.stringify({ disabled: false }) }, "成员已解封")}>批量解封</Button>
                    <Button size="xs" variant="outline" onClick={() => applyGroup(group, "never")}>永不过期</Button>
                    <Button size="xs" variant="outline" onClick={() => applyGroup(group, "clear")}>清除到期</Button>
                  </div>
                  <div className="grid grid-cols-1 gap-2 md:grid-cols-3">
                    <div className="flex items-center gap-1.5">
                      <Input className="h-8 min-w-0 flex-1" type="number" value={groupDays[group.id] || ""} onChange={e => setGroupDays(p => ({ ...p, [group.id]: e.target.value }))} placeholder="加天数" />
                      <Button size="xs" variant="outline" className="h-8 shrink-0" onClick={() => applyGroup(group, "add")}>增加</Button>
                    </div>
                    <div className="flex items-center gap-1.5">
                      <Input className="h-8 min-w-0 flex-1" type="date" value={groupDates[group.id] || ""} onChange={e => setGroupDates(p => ({ ...p, [group.id]: e.target.value }))} />
                      <Button size="xs" variant="outline" className="h-8 shrink-0" onClick={() => applyGroup(group, "date")}>设到期</Button>
                    </div>
                    <div className="flex items-center gap-1.5">
                      <Input className="h-8 min-w-0 flex-1" type="number" value={groupIPs[group.id] || ""} onChange={e => setGroupIPs(p => ({ ...p, [group.id]: e.target.value }))} placeholder="IP 阈值" />
                      <Button size="xs" variant="outline" className="h-8 shrink-0" onClick={() => applyGroup(group, "ip")}>存 IP</Button>
                    </div>
                  </div>
                </AdvancedSection>
              </section>
            )
          })}
        </div>
      )}
    </div>
  )
}
