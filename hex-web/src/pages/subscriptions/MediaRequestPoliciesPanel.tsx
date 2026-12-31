import { Loader2, ShieldCheck, Trash2 } from "lucide-react"
import { useCallback, useEffect, useMemo, useState } from "react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { apiFetch } from "@/lib/utils"
import {
  DEFAULT_MEDIA_REQUEST_GROUP_ID,
  MEDIA_REQUEST_POLICY_MODE_LABELS,
  type MediaRequestGroupPolicy,
  type UserGroupRef,
} from "./mediaRequestsTypes"

type Props = {
  groups?: UserGroupRef[]
}

export default function MediaRequestPoliciesPanel({ groups: externalGroups }: Props) {
  const { toast } = useToast()
  const [policies, setPolicies] = useState<MediaRequestGroupPolicy[]>([])
  const [fetchedGroups, setFetchedGroups] = useState<UserGroupRef[]>([])
  const [loading, setLoading] = useState(true)

  const [policyModal, setPolicyModal] = useState<{
    groupId: string
    groupName: string
    policy: MediaRequestGroupPolicy
  } | null>(null)
  const [savingPolicy, setSavingPolicy] = useState(false)

  const loadPolicies = useCallback(async () => {
    setLoading(true)
    try {
      const res = await apiFetch("/api/media-requests/settings")
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        if (res.status === 404) return
        throw new Error(data.error || "加载求片权限策略失败")
      }
      setPolicies(Array.isArray(data.policies) ? data.policies : [])
      setFetchedGroups(Array.isArray(data.user_groups) ? data.user_groups : [])
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setLoading(false)
    }
  }, [toast])

  useEffect(() => {
    void loadPolicies()
  }, [loadPolicies])

  const userGroups = externalGroups ?? fetchedGroups

  const policyMap = useMemo(() => {
    const map = new Map<string, MediaRequestGroupPolicy>()
    for (const p of policies) {
      if (p.group_id.startsWith("user:")) continue
      map.set(p.group_id, p)
    }
    return map
  }, [policies])

  const defaultPolicy: MediaRequestGroupPolicy = useMemo(
    () =>
      policyMap.get(DEFAULT_MEDIA_REQUEST_GROUP_ID) ?? {
        group_id: DEFAULT_MEDIA_REQUEST_GROUP_ID,
        mode: "request_review",
        max_pending_requests: 5,
        max_requests_per_day: 3,
        max_requests_per_week: 10,
        granules_cost_movie: 0,
        granules_cost_series: 0,
        default_rule_set_id: null,
      },
    [policyMap],
  )

  const handleSavePolicy = async () => {
    if (!policyModal) return
    setSavingPolicy(true)
    try {
      const res = await apiFetch(
        `/api/media-requests/policies/${encodeURIComponent(policyModal.groupId)}`,
        {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(policyModal.policy),
        },
      )
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "保存用户组策略失败")
      toast({ variant: "success", text: `已更新「${policyModal.groupName}」求片权限策略` })
      setPolicyModal(null)
      void loadPolicies()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setSavingPolicy(false)
    }
  }

  const handleDeletePolicyOverride = async (groupId: string, groupName: string) => {
    try {
      const res = await apiFetch(
        `/api/media-requests/policies/${encodeURIComponent(groupId)}`,
        { method: "DELETE" },
      )
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "重置策略失败")
      toast({ variant: "success", text: `已恢复「${groupName}」继承默认策略` })
      void loadPolicies()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    }
  }

  return (
    <section className="space-y-3 rounded-[18px] border border-border bg-card p-4 sm:p-5 shadow-[var(--hg-shadow-card)]">
      <div className="flex items-start gap-2.5">
        <div className="mt-0.5 flex h-8 w-8 shrink-0 items-center justify-center rounded-xl bg-primary/10 text-primary">
          <ShieldCheck className="h-4 w-4" />
        </div>
        <div className="min-w-0">
          <h3 className="text-sm font-semibold text-foreground">用户组求片与虚拟目录权限</h3>
          <p className="mt-0.5 text-xs text-muted-foreground">
            Lux 管理员始终免审直接订阅；普通用户优先级为：单用户单独配置 &gt; 所属用户组（多组取最宽松）&gt; 默认策略。
          </p>
        </div>
      </div>

      {loading && policies.length === 0 ? (
        <div className="flex items-center justify-center py-6 text-xs text-muted-foreground">
          <Loader2 className="mr-2 h-3.5 w-3.5 animate-spin" />
          正在加载求片权限策略...
        </div>
      ) : (
        <div className="divide-y divide-border overflow-hidden rounded-xl border border-border/80 bg-background/40">
          {[
            {
              id: DEFAULT_MEDIA_REQUEST_GROUP_ID,
              name: "默认策略（未单独配置的用户组）",
              isDefault: true,
            },
            ...userGroups.map(g => ({ id: g.id, name: g.name, isDefault: false })),
          ].map(group => {
            const custom = policyMap.get(group.id)
            const effective = custom ?? defaultPolicy
            return (
              <div
                key={group.id}
                className="flex flex-wrap items-center justify-between gap-3 px-3.5 py-3"
              >
                <div className="min-w-0 flex-1 space-y-1">
                  <div className="flex flex-wrap items-center gap-1.5 text-xs font-semibold text-foreground">
                    <span className="truncate">{group.name}</span>
                    {!group.isDefault && !custom && (
                      <Badge variant="default" className="text-[10px]">
                        继承默认
                      </Badge>
                    )}
                    <Badge
                      variant={
                        effective.mode === "auto_approve"
                          ? "success"
                          : effective.mode === "request_review"
                            ? "primary"
                            : effective.mode === "disabled"
                              ? "destructive"
                              : "default"
                      }
                      className="text-[10px]"
                    >
                      {MEDIA_REQUEST_POLICY_MODE_LABELS[effective.mode] ?? effective.mode}
                    </Badge>
                  </div>
                  <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 font-mono text-[11px] text-muted-foreground">
                    <span>
                      配额（待审/日/周）：{effective.max_pending_requests} / {effective.max_requests_per_day} /{" "}
                      {effective.max_requests_per_week}
                    </span>
                    <span>
                      积分（影/剧）：{effective.granules_cost_movie} / {effective.granules_cost_series}
                    </span>
                  </div>
                </div>
                <div className="flex shrink-0 items-center gap-1.5">
                  <Button
                    type="button"
                    size="xs"
                    variant="outline"
                    onClick={() =>
                      setPolicyModal({
                        groupId: group.id,
                        groupName: group.name,
                        policy: { ...effective, group_id: group.id },
                      })
                    }
                  >
                    配置
                  </Button>
                  {!group.isDefault && custom && (
                    <Button
                      type="button"
                      size="xs"
                      variant="ghost"
                      onClick={() => void handleDeletePolicyOverride(group.id, group.name)}
                      title="恢复继承默认策略"
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                    </Button>
                  )}
                </div>
              </div>
            )
          })}
        </div>
      )}

      {/* Group Policy Modal */}
      <Dialog open={Boolean(policyModal)} onOpenChange={open => !open && setPolicyModal(null)}>
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>配置用户组求片权限：{policyModal?.groupName}</DialogTitle>
            <DialogDescription>
              控制该组用户在第三方播放器中搜索未入库影视、点收藏求片、配额与可选积分扣费规则。
            </DialogDescription>
          </DialogHeader>
          {policyModal && (
            <div className="space-y-3 py-2">
              <div className="space-y-1.5">
                <Label className="text-xs">权限模式</Label>
                <Select
                  value={policyModal.policy.mode}
                  onValueChange={val =>
                    setPolicyModal({
                      ...policyModal,
                      policy: { ...policyModal.policy, mode: val },
                    })
                  }
                >
                  <SelectTrigger>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="disabled">
                      {MEDIA_REQUEST_POLICY_MODE_LABELS.disabled}
                    </SelectItem>
                    <SelectItem value="view_only">
                      {MEDIA_REQUEST_POLICY_MODE_LABELS.view_only}
                    </SelectItem>
                    <SelectItem value="request_review">
                      {MEDIA_REQUEST_POLICY_MODE_LABELS.request_review}
                    </SelectItem>
                    <SelectItem value="auto_approve">
                      {MEDIA_REQUEST_POLICY_MODE_LABELS.auto_approve}
                    </SelectItem>
                  </SelectContent>
                </Select>
              </div>
              <div className="grid grid-cols-3 gap-2">
                <div className="space-y-1">
                  <Label className="text-xs">待审上限</Label>
                  <Input
                    type="number"
                    min={0}
                    max={500}
                    value={policyModal.policy.max_pending_requests}
                    onChange={e =>
                      setPolicyModal({
                        ...policyModal,
                        policy: {
                          ...policyModal.policy,
                          max_pending_requests: Number.parseInt(e.target.value, 10) || 0,
                        },
                      })
                    }
                  />
                </div>
                <div className="space-y-1">
                  <Label className="text-xs">每日上限</Label>
                  <Input
                    type="number"
                    min={0}
                    max={500}
                    value={policyModal.policy.max_requests_per_day}
                    onChange={e =>
                      setPolicyModal({
                        ...policyModal,
                        policy: {
                          ...policyModal.policy,
                          max_requests_per_day: Number.parseInt(e.target.value, 10) || 0,
                        },
                      })
                    }
                  />
                </div>
                <div className="space-y-1">
                  <Label className="text-xs">每周上限</Label>
                  <Input
                    type="number"
                    min={0}
                    max={2000}
                    value={policyModal.policy.max_requests_per_week}
                    onChange={e =>
                      setPolicyModal({
                        ...policyModal,
                        policy: {
                          ...policyModal.policy,
                          max_requests_per_week: Number.parseInt(e.target.value, 10) || 0,
                        },
                      })
                    }
                  />
                </div>
              </div>
              <div className="grid grid-cols-2 gap-2">
                <div className="space-y-1">
                  <Label className="text-xs">电影消耗积分（0=免费）</Label>
                  <Input
                    type="number"
                    min={0}
                    value={policyModal.policy.granules_cost_movie}
                    onChange={e =>
                      setPolicyModal({
                        ...policyModal,
                        policy: {
                          ...policyModal.policy,
                          granules_cost_movie: Number.parseInt(e.target.value, 10) || 0,
                        },
                      })
                    }
                  />
                </div>
                <div className="space-y-1">
                  <Label className="text-xs">剧集消耗积分（0=免费）</Label>
                  <Input
                    type="number"
                    min={0}
                    value={policyModal.policy.granules_cost_series}
                    onChange={e =>
                      setPolicyModal({
                        ...policyModal,
                        policy: {
                          ...policyModal.policy,
                          granules_cost_series: Number.parseInt(e.target.value, 10) || 0,
                        },
                      })
                    }
                  />
                </div>
              </div>
            </div>
          )}
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => setPolicyModal(null)}
              disabled={savingPolicy}
            >
              取消
            </Button>
            <Button type="button" onClick={() => void handleSavePolicy()} disabled={savingPolicy}>
              {savingPolicy && <Loader2 className="h-4 w-4 animate-spin" />}
              保存策略
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </section>
  )
}
