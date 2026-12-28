import { useCallback, useMemo, useState } from "react"
import {
  Check,
  Copy,
  FolderOpen,
  Link2,
  Loader2,
  Plus,
  RefreshCw,
  ShieldCheck,
  Trash2,
} from "lucide-react"
import SlidePanel from "@/components/SlidePanel"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { apiQuery, useApiMutation, useApiQuery } from "@/lib/query"
import { useServerEvent } from "@/lib/sse"
import { useToast } from "@/lib/toast"
import { getErrorMessage } from "@/lib/config"
import { appPath, isEmbeddedInLux } from "@/lib/utils"

interface EmbyLibraryItem {
  id: string
  name: string
  path?: string
}

interface EmbyInviteRecord {
  code: string
  token_prefix: string
  status: "active" | "used" | "expired" | "revoked"
  expires_at: string
  max_uses: number
  used_count: number
  remaining_uses: number
  group_id: string
  library_scope: "all" | "selected"
  allowed_library_ids: string[]
  allowed_library_names: string[]
  account_valid_days: number
  account_expiry_date?: string
  invitee_emby_user_name?: string
  note?: string
  created_at: string
}

interface CreatedInviteBanner {
  code: string
  invite_url: string
  invite_path: string
}

interface Props {
  open: boolean
  onClose: () => void
  groups: Array<{ id: string; name: string }>
}

const INVITES_QUERY_KEY = ["hexgate", "emby", "invites"] as const
const LIBRARIES_QUERY_KEY = ["hexgate", "emby", "libraries"] as const

function statusBadge(status: EmbyInviteRecord["status"]) {
  switch (status) {
    case "active":
      return <Badge variant="success">可用</Badge>
    case "used":
      return <Badge variant="default">已用完</Badge>
    case "expired":
      return <Badge variant="warning">已过期</Badge>
    default:
      return <Badge variant="destructive">已撤销</Badge>
  }
}

export default function EmbyInvitesDialog({ open, onClose, groups }: Props) {
  const { toast } = useToast()
  const embedded = isEmbeddedInLux()
  const brand = embedded ? "Lux" : "Emby"

  const invitesQuery = useApiQuery<{ items?: EmbyInviteRecord[] }>("/api/emby/invites", {
    key: INVITES_QUERY_KEY,
    enabled: open,
    staleTime: 0,
    refetchOnMount: "always",
  })

  const librariesQuery = useApiQuery<{ items?: EmbyLibraryItem[] }>("/api/emby/libraries", {
    key: LIBRARIES_QUERY_KEY,
    enabled: open,
    staleTime: 60_000,
  })

  const refetchInvites = useCallback(() => {
    if (open) void invitesQuery.refetch()
  }, [open, invitesQuery])

  useServerEvent(["emby"], refetchInvites, open)

  const invites = useMemo(() => invitesQuery.data?.items || [], [invitesQuery.data])
  const libraries = useMemo(() => librariesQuery.data?.items || [], [librariesQuery.data])

  const [libraryScope, setLibraryScope] = useState<"all" | "selected">("all")
  const [selectedLibIDs, setSelectedLibIDs] = useState<string[]>([])
  const [expiresInHours, setExpiresInHours] = useState("24")
  const [maxUses, setMaxUses] = useState("1")
  const [accountValidDays, setAccountValidDays] = useState("0")
  const [groupID, setGroupID] = useState("__none__")
  const [note, setNote] = useState("")
  const [createdBanner, setCreatedBanner] = useState<CreatedInviteBanner | null>(null)
  const [copied, setCopied] = useState(false)

  const createMutation = useApiMutation(
    (payload: Record<string, unknown>) =>
      apiQuery<{
        data: EmbyInviteRecord
        invite_token: string
        invite_path: string
        invite_url: string
      }>("/api/emby/invites", {
        method: "POST",
        body: JSON.stringify(payload),
      }),
    { invalidate: [INVITES_QUERY_KEY] }
  )

  const deleteMutation = useApiMutation(
    (code: string) => apiQuery(`/api/emby/invites/${encodeURIComponent(code)}`, { method: "DELETE" }),
    { invalidate: [INVITES_QUERY_KEY] }
  )

  const toggleLibrary = (id: string) => {
    setSelectedLibIDs(prev => (prev.includes(id) ? prev.filter(item => item !== id) : [...prev, id]))
  }

  const resolvedLink = (banner: CreatedInviteBanner) => {
    if (banner.invite_url.startsWith("http://") || banner.invite_url.startsWith("https://")) {
      return banner.invite_url
    }
    return `${window.location.origin}${appPath(banner.invite_path)}`
  }

  const copyLink = async (url: string) => {
    try {
      await navigator.clipboard.writeText(url)
      setCopied(true)
      toast({ variant: "success", text: "邀请链接已复制到剪贴板" })
      window.setTimeout(() => setCopied(false), 1800)
    } catch {
      toast({ variant: "error", text: "复制失败，请手动选中复制" })
    }
  }

  const handleCreate = async () => {
    if (libraryScope === "selected" && selectedLibIDs.length === 0) {
      toast({ variant: "error", text: "请至少选择一个允许访问的媒体库" })
      return
    }
    const libNameMap = new Map(libraries.map(l => [l.id, l.name]))
    try {
      const res = await createMutation.mutateAsync({
        expires_in_hours: Math.max(1, Number(expiresInHours) || 24),
        max_uses: Math.max(1, Number(maxUses) || 1),
        library_scope: libraryScope,
        allowed_library_ids: libraryScope === "selected" ? selectedLibIDs : [],
        allowed_library_names:
          libraryScope === "selected" ? selectedLibIDs.map(id => libNameMap.get(id) || id) : [],
        account_valid_days: Math.max(0, Number(accountValidDays) || 0),
        group_id: groupID === "__none__" ? "" : groupID,
        note: note.trim(),
      })
      const banner: CreatedInviteBanner = {
        code: res.data.code,
        invite_url: res.invite_url,
        invite_path: res.invite_path,
      }
      setCreatedBanner(banner)
      setNote("")
      toast({ variant: "success", text: "邀请链接已生成，明文链接仅显示一次" })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "创建邀请链接失败") })
    }
  }

  const handleDelete = async (code: string) => {
    try {
      await deleteMutation.mutateAsync(code)
      if (createdBanner?.code === code) setCreatedBanner(null)
      toast({ variant: "success", text: "邀请链接已删除" })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "删除失败") })
    }
  }

  return (
    <SlidePanel
      open={open}
      onClose={onClose}
      title={`${brand} 一次性邀请链接`}
      description="按媒体库授权范围生成自助注册链接，数据库仅存 SHA-256 哈希"
      width="672px"
    >
      <div className="space-y-5">
        {createdBanner && (
          <div className="rounded-2xl border border-success/35 bg-success/10 p-4 space-y-2.5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <span className="flex min-w-0 items-center gap-1.5 text-xs font-semibold text-success">
                <ShieldCheck className="h-4 w-4 shrink-0" />
                <span>新邀请链接已签发（仅展示这一次）</span>
              </span>
              <Button
                size="xs"
                variant="outline"
                className="shrink-0"
                onClick={() => void copyLink(resolvedLink(createdBanner))}
              >
                {copied ? <Check className="h-3.5 w-3.5 text-success" /> : <Copy className="h-3.5 w-3.5" />}
                {copied ? "已复制" : "一键复制"}
              </Button>
            </div>
            <div className="rounded-xl border border-border/70 bg-background/80 px-3 py-2 font-mono text-[12px] break-all text-foreground select-all">
              {resolvedLink(createdBanner)}
            </div>
          </div>
        )}

        {/* 创建表单 */}
        <div className="rounded-2xl border border-border/70 bg-card/60 p-4 space-y-4">
          <div className="flex items-center justify-between">
            <span className="text-xs font-semibold text-foreground">生成新邀请链接</span>
            <Badge variant="outline" className="text-[11px]">
              原子防重用 · 无明文落库
            </Badge>
          </div>

          <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
            <div className="space-y-1.5">
              <Label className="text-xs text-muted-foreground">链接有效期（小时）</Label>
              <Input
                type="number"
                min={1}
                max={720}
                value={expiresInHours}
                onChange={e => setExpiresInHours(e.target.value)}
              />
              <div className="flex gap-1">
                {[
                  { label: "24h", val: "24" },
                  { label: "72h", val: "72" },
                  { label: "7天", val: "168" },
                ].map(p => (
                  <button
                    key={p.val}
                    type="button"
                    onClick={() => setExpiresInHours(p.val)}
                    className={`rounded-full px-2 py-0.5 text-[11px] border transition-colors cursor-pointer ${
                      expiresInHours === p.val
                        ? "border-primary bg-primary/12 text-primary"
                        : "border-border/70 text-muted-foreground hover:text-foreground"
                    }`}
                  >
                    {p.label}
                  </button>
                ))}
              </div>
            </div>

            <div className="space-y-1.5">
              <Label className="text-xs text-muted-foreground">可用次数</Label>
              <Input
                type="number"
                min={1}
                max={50}
                value={maxUses}
                onChange={e => setMaxUses(e.target.value)}
              />
              <span className="text-[11px] text-muted-foreground">默认 1 次（一次性）</span>
            </div>

            <div className="space-y-1.5">
              <Label className="text-xs text-muted-foreground">账号有效天数（0=不限）</Label>
              <Input
                type="number"
                min={0}
                value={accountValidDays}
                onChange={e => setAccountValidDays(e.target.value)}
              />
              <span className="text-[11px] text-muted-foreground">写入 Lux 账号到期时间</span>
            </div>
          </div>

          {/* 媒体库权限 */}
          <div className="space-y-2">
            <Label className="text-xs text-muted-foreground">媒体库可见范围</Label>
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={() => setLibraryScope("all")}
                className={`rounded-xl border px-3 py-1.5 text-xs font-medium transition-colors cursor-pointer ${
                  libraryScope === "all"
                    ? "border-primary bg-primary/12 text-primary"
                    : "border-border/70 text-muted-foreground hover:text-foreground"
                }`}
              >
                全部媒体库
              </button>
              <button
                type="button"
                onClick={() => setLibraryScope("selected")}
                className={`rounded-xl border px-3 py-1.5 text-xs font-medium transition-colors cursor-pointer ${
                  libraryScope === "selected"
                    ? "border-primary bg-primary/12 text-primary"
                    : "border-border/70 text-muted-foreground hover:text-foreground"
                }`}
              >
                指定媒体库
              </button>
            </div>

            {libraryScope === "selected" && (
              <div className="rounded-xl border border-border/70 bg-muted/30 p-3">
                {librariesQuery.isPending ? (
                  <div className="flex items-center gap-2 text-xs text-muted-foreground">
                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    正在读取 {brand} 媒体库...
                  </div>
                ) : libraries.length === 0 ? (
                  <div className="text-xs text-muted-foreground">
                    {embedded
                      ? "当前 Lux 尚未创建媒体库，请先在媒体库管理中新建或选择“全部媒体库”"
                      : "未读取到 Emby 媒体库，请确认 Emby 地址与 API Key 已配置"}
                  </div>
                ) : (
                  <div className="flex flex-wrap gap-1.5">
                    {libraries.map(lib => {
                      const active = selectedLibIDs.includes(lib.id)
                      return (
                        <button
                          key={lib.id}
                          type="button"
                          onClick={() => toggleLibrary(lib.id)}
                          className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-1 text-xs transition-colors cursor-pointer ${
                            active
                              ? "border-primary bg-primary/15 text-primary font-medium"
                              : "border-border/70 bg-card/70 text-muted-foreground hover:text-foreground"
                          }`}
                        >
                          <FolderOpen className="h-3 w-3" />
                          {lib.name}
                        </button>
                      )
                    })}
                  </div>
                )}
              </div>
            )}
          </div>

          <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
            <div className="space-y-1.5">
              <Label className="text-xs text-muted-foreground">自动加入用户组（可选）</Label>
              <Select value={groupID} onValueChange={setGroupID}>
                <SelectTrigger>
                  <SelectValue placeholder="不指定用户组" />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="__none__">不指定用户组</SelectItem>
                  {groups.map(g => (
                    <SelectItem key={g.id} value={g.id}>
                      {g.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>

            <div className="space-y-1.5">
              <Label className="text-xs text-muted-foreground">备注（可选）</Label>
              <Input
                value={note}
                onChange={e => setNote(e.target.value)}
                placeholder="例如：给朋友小明"
              />
            </div>
          </div>

          <div className="flex justify-end">
            <Button
              size="sm"
              onClick={() => void handleCreate()}
              disabled={createMutation.isPending}
            >
              {createMutation.isPending ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <Plus className="h-3.5 w-3.5" />
              )}
              生成邀请链接
            </Button>
          </div>
        </div>

        {/* 历史邀请列表 */}
        <div className="space-y-2.5">
          <div className="flex items-center justify-between">
            <span className="text-xs font-semibold text-foreground">
              已签发邀请记录 ({invites.length})
            </span>
            <Button size="xs" variant="outline" onClick={() => void invitesQuery.refetch()}>
              <RefreshCw className="h-3 w-3" />
              刷新
            </Button>
          </div>

          {invitesQuery.isPending ? (
            <div className="flex items-center justify-center py-8 text-xs text-muted-foreground">
              <Loader2 className="mr-2 h-4 w-4 animate-spin" />
              加载邀请记录...
            </div>
          ) : invites.length === 0 ? (
            <EmptyState
              icon={<Link2 className="h-5 w-5" />}
              title="暂无邀请链接"
              description="在上方选择媒体库权限与有效期后即可生成一次性注册链接"
            />
          ) : (
            <div className="space-y-2">
              {invites.map(inv => (
                <div
                  key={inv.code}
                  className="rounded-xl border border-border/70 bg-card/60 p-3 flex items-start justify-between gap-2.5"
                >
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      {statusBadge(inv.status)}
                      <span className="font-mono text-xs font-medium text-foreground">{inv.code}</span>
                      <span className="text-[11px] text-muted-foreground tabular-nums">
                        已用 {inv.used_count}/{inv.max_uses}
                      </span>
                      {inv.account_valid_days > 0 && (
                        <Badge variant="outline" className="text-[10.5px]">
                          账号 {inv.account_valid_days} 天
                        </Badge>
                      )}
                    </div>
                    <div className="flex flex-wrap items-center gap-1.5 text-[11.5px] text-muted-foreground">
                      <span>到期：{new Date(inv.expires_at).toLocaleString("zh-CN", { hour12: false })}</span>
                      {inv.invitee_emby_user_name && (
                        <span>· 已注册：{inv.invitee_emby_user_name}</span>
                      )}
                      {inv.note && <span>· {inv.note}</span>}
                    </div>
                    <div className="flex flex-wrap gap-1 pt-0.5">
                      {inv.library_scope === "selected" ? (
                        (inv.allowed_library_names.length ? inv.allowed_library_names : inv.allowed_library_ids).map(
                          lib => (
                            <Badge key={lib} variant="blue" className="text-[10.5px]">
                              {lib}
                            </Badge>
                          )
                        )
                      ) : (
                        <Badge variant="teal" className="text-[10.5px]">
                          全部媒体库
                        </Badge>
                      )}
                    </div>
                  </div>

                  <Button
                    size="xs"
                    variant="ghost"
                    className="shrink-0 text-muted-foreground hover:text-destructive"
                    onClick={() => void handleDelete(inv.code)}
                    disabled={deleteMutation.isPending}
                    title="删除邀请链接"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </Button>
                </div>
              ))}
            </div>
          )}
        </div>
      </div>
    </SlidePanel>
  )
}
