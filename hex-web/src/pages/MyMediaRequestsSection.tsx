import { Film, Heart, Loader2, RefreshCw, Tv, Undo2 } from "lucide-react"
import { useCallback, useEffect, useState } from "react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Table, TableCell, TableHead, TableHeaderCell, TableRow, TableWrap } from "@/components/ui/table"
import { userApiFetch } from "@/lib/economy"
import { formatDateTime } from "@/lib/payment"
import { useToast } from "@/lib/toast"
import { cn } from "@/lib/utils"

interface PortalMediaRequest {
  id: number
  kind: string
  tmdb_id: number
  title: string
  original_title: string
  year: number
  poster_path: string
  requested_seasons: number[]
  status: string
  requester_count: number
  review_note: string
  fulfilled_lux_item_id: string
  fulfilled_at: string
  granules_charged: number
  granules_refunded: boolean
  can_withdraw: boolean
  created_at: string
  updated_at: string
}

function renderRequestStatus(status: string) {
  switch (status) {
    case "pending":
      return <Badge variant="warning">待管理员审核</Badge>
    case "approved":
    case "subscribed":
      return <Badge variant="primary">追更入库中</Badge>
    case "fulfilled":
      return <Badge variant="success">已入库可观看</Badge>
    case "rejected":
      return <Badge variant="destructive">未通过</Badge>
    case "cancelled":
      return <Badge variant="default">已撤回</Badge>
    default:
      return <Badge variant="default">{status}</Badge>
  }
}

export default function MyMediaRequestsSection() {
  const { toast } = useToast()
  const [items, setItems] = useState<PortalMediaRequest[]>([])
  const [loading, setLoading] = useState(false)
  const [withdrawingId, setWithdrawingId] = useState<number | null>(null)

  const load = useCallback(async () => {
    setLoading(true)
    try {
      const res = await userApiFetch("/api/portal/media-requests")
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "加载我的求片记录失败")
      setItems(Array.isArray(data.items) ? data.items : [])
    } catch (err: unknown) {
      toast({
        variant: "error",
        text: err instanceof Error ? err.message : "加载我的求片记录失败",
      })
    } finally {
      setLoading(false)
    }
  }, [toast])

  useEffect(() => {
    void load()
  }, [load])

  const handleWithdraw = async (item: PortalMediaRequest) => {
    setWithdrawingId(item.id)
    try {
      const res = await userApiFetch(`/api/portal/media-requests/${item.id}`, {
        method: "DELETE",
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "撤回求片失败")
      const refunded = typeof data.refunded_granules === "number" ? data.refunded_granules : 0
      toast({
        variant: "success",
        text:
          refunded > 0
            ? `已撤回《${item.title}》，退还 ${refunded} 积分`
            : `已撤回《${item.title}》的求片申请`,
      })
      void load()
    } catch (err: unknown) {
      toast({
        variant: "error",
        text: err instanceof Error ? err.message : "撤回求片失败",
      })
    } finally {
      setWithdrawingId(null)
    }
  }

  return (
    <section className="space-y-4">
      <div className="flex items-center justify-between gap-3">
        <div className="flex items-center gap-2">
          <Heart className="h-4 w-4 text-primary" />
          <div>
            <h2 className="text-base font-semibold text-foreground">我的求片</h2>
            <p className="text-xs text-muted-foreground">
              在第三方播放器中搜索未入库影视并点「收藏 ❤️」提交的求片进度会显示在这里。
            </p>
          </div>
        </div>
        <Button type="button" variant="outline" size="sm" onClick={() => void load()} disabled={loading}>
          <RefreshCw className={cn("h-3.5 w-3.5", loading && "animate-spin")} />
          刷新
        </Button>
      </div>

      {loading && items.length === 0 ? (
        <div className="flex items-center justify-center py-12 text-sm text-muted-foreground">
          <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          正在加载求片记录...
        </div>
      ) : items.length === 0 ? (
        <div className="rounded-xl border border-dashed border-border py-12 text-center text-sm text-muted-foreground">
          您还没有提交过求片记录。在第三方 Emby 播放器中搜索想看的未入库影视并点收藏即可发起求片。
        </div>
      ) : (
        <TableWrap>
          <Table>
            <TableHead>
              <TableRow>
                <TableHeaderCell>影视名称</TableHeaderCell>
                <TableHeaderCell>状态</TableHeaderCell>
                <TableHeaderCell>积分</TableHeaderCell>
                <TableHeaderCell>说明</TableHeaderCell>
                <TableHeaderCell>提交时间</TableHeaderCell>
                <TableHeaderCell className="text-right">操作</TableHeaderCell>
              </TableRow>
            </TableHead>
            <tbody>
              {items.map(item => (
                <TableRow key={item.id}>
                  <TableCell>
                    <div className="flex items-center gap-2">
                      {item.kind === "tv" ? (
                        <Tv className="h-4 w-4 shrink-0 text-muted-foreground" />
                      ) : (
                        <Film className="h-4 w-4 shrink-0 text-muted-foreground" />
                      )}
                      <div>
                        <div className="font-medium text-foreground">
                          {item.title}
                          {item.year > 0 ? ` (${item.year})` : ""}
                        </div>
                        {item.requested_seasons.length > 0 && (
                          <div className="text-[11px] text-muted-foreground">
                            季号：{item.requested_seasons.map(s => `S${s}`).join(", ")}
                          </div>
                        )}
                      </div>
                    </div>
                  </TableCell>
                  <TableCell>{renderRequestStatus(item.status)}</TableCell>
                  <TableCell className="font-mono text-xs">
                    {item.granules_charged > 0 ? (
                      item.granules_refunded ? (
                        <span className="text-emerald-600">已退还 {item.granules_charged}</span>
                      ) : (
                        <span className="text-muted-foreground">-{item.granules_charged}</span>
                      )
                    ) : (
                      <span className="text-muted-foreground">免费</span>
                    )}
                  </TableCell>
                  <TableCell className="max-w-[220px] text-xs text-muted-foreground">
                    {item.review_note || (item.status === "fulfilled" ? "已自动迁移到您的收藏列表" : "—")}
                  </TableCell>
                  <TableCell className="font-mono text-[11px] text-muted-foreground">
                    {formatDateTime(item.created_at)}
                  </TableCell>
                  <TableCell className="text-right">
                    {item.can_withdraw ? (
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        disabled={withdrawingId === item.id}
                        onClick={() => void handleWithdraw(item)}
                      >
                        {withdrawingId === item.id ? (
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                        ) : (
                          <Undo2 className="h-3.5 w-3.5" />
                        )}
                        撤回
                      </Button>
                    ) : (
                      <span className="text-xs text-muted-foreground">—</span>
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </tbody>
          </Table>
        </TableWrap>
      )}
    </section>
  )
}
