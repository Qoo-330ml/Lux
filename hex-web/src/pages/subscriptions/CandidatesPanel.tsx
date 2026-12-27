import { useCallback, useEffect, useRef, useState } from "react"
import { DownloadCloud, FlaskConical, Plus, RefreshCw, Rss } from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Badge } from "@/components/ui/badge"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { EmptyState } from "@/components/ui/empty-state"
import type { ResourceCandidate } from "./types"

type Props = {
  onDispatched?: () => void
  onEvaluateCandidate?: (candidate: ResourceCandidate) => void
}

export default function CandidatesPanel({ onDispatched, onEvaluateCandidate }: Props) {
  const { toast } = useToast()
  const [candidates, setCandidates] = useState<ResourceCandidate[]>([])
  const [query, setQuery] = useState("")
  const [loading, setLoading] = useState(true)
  const [polling, setPolling] = useState(false)

  const [ingestOpen, setIngestOpen] = useState(false)
  const [ingTitle, setIngTitle] = useState("")
  const [ingURL, setIngURL] = useState("")
  const [ingCode, setIngCode] = useState("")
  const [ingTMDB, setIngTMDB] = useState("")
  const [ingSubmitting, setIngSubmitting] = useState(false)
  const reqSeqRef = useRef(0)

  const loadCandidates = useCallback(async () => {
    const seq = ++reqSeqRef.current
    setLoading(true)
    try {
      const res = await apiFetch(`/api/subscriptions/candidates?limit=80&q=${encodeURIComponent(query.trim())}`)
      const data = await res.json()
      if (seq !== reqSeqRef.current) return
      if (!res.ok) throw new Error(data.error || "加载候选池失败")
      setCandidates(data.candidates || [])
    } catch (err) {
      if (seq !== reqSeqRef.current) return
      toast({ variant: "error", text: getErrorMessage(err, "加载候选池失败") })
    } finally {
      if (seq === reqSeqRef.current) setLoading(false)
    }
  }, [query, toast])

  useEffect(() => {
    const timer = setTimeout(() => { void loadCandidates() }, 200)
    return () => clearTimeout(timer)
  }, [loadCandidates])

  const handlePollFeeds = async () => {
    setPolling(true)
    try {
      const res = await apiFetch("/api/subscriptions/poll-feeds", { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "拉取失败")
      toast({
        variant: "success",
        text: `Feed 拉取完成：入池 ${data.upserted || 0} 条，自动命中投递 ${data.dispatched || 0} 单元`,
      })
      await loadCandidates()
      if (data.dispatched > 0) onDispatched?.()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "Feed 拉取失败") })
    } finally {
      setPolling(false)
    }
  }

  const handleManualIngest = async () => {
    if (!ingTitle.trim() || !ingURL.trim()) {
      toast({ variant: "error", text: "请填写标题和分享/磁力链接" })
      return
    }
    setIngSubmitting(true)
    try {
      const res = await apiFetch("/api/subscriptions/candidates/ingest", {
        method: "POST",
        body: JSON.stringify({
          source_id: "manual_web",
          dispatch: true,
          items: [
            {
              title: ingTitle.trim(),
              download_url: ingURL.trim(),
              receive_code: ingCode.trim(),
              tmdb_id: Number(ingTMDB) || 0,
            },
          ],
        }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "投喂失败")
      toast({
        variant: "success",
        text: `已入池 ${data.upserted || 0} 条，被动匹配自动投递 ${data.dispatched || 0} 单元`,
      })
      setIngestOpen(false)
      setIngTitle("")
      setIngURL("")
      setIngCode("")
      setIngTMDB("")
      await loadCandidates()
      if (data.dispatched > 0) onDispatched?.()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "投喂失败") })
    } finally {
      setIngSubmitting(false)
    }
  }

  return (
    <Card>
      <CardHeader className="pb-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div>
            <CardTitle className="text-sm font-semibold">统一资源候选池 ({candidates.length})</CardTitle>
            <CardDescription className="text-xs">
              所有外部源拉取或手动/Webhook 投喂的网盘分享与磁力资源自动指纹去重，并实时触发被动匹配入库
            </CardDescription>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <Button size="sm" variant="outline" onClick={() => void handlePollFeeds()} disabled={polling}>
              <Rss className="mr-1.5 h-3.5 w-3.5" />
              {polling ? "拉取中..." : "拉取全部源 Feed"}
            </Button>
            <Button size="sm" onClick={() => setIngestOpen(true)}>
              <Plus className="mr-1.5 h-3.5 w-3.5" />
              投喂网盘链接
            </Button>
          </div>
        </div>
      </CardHeader>
      <CardContent className="space-y-3">
        <div className="flex gap-2">
          <Input
            placeholder="按片名 / 网盘类型筛选候选池..."
            value={query}
            onChange={e => setQuery(e.target.value)}
            onKeyDown={e => e.key === "Enter" && void loadCandidates()}
          />
          <Button variant="outline" size="sm" onClick={() => void loadCandidates()} disabled={loading}>
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
          </Button>
        </div>

        {candidates.length === 0 && !loading ? (
          <EmptyState
            icon={<DownloadCloud className="h-5 w-5" />}
            title="候选池暂无记录"
            description="配置源站后点击「拉取全部源 Feed」，或点击「投喂网盘链接」验证自动匹配。"
          />
        ) : (
          <div className="divide-y divide-border overflow-hidden rounded-xl border border-border">
            {candidates.map(c => (
              <div key={c.id} className="flex items-start justify-between gap-2.5 px-3.5 py-2.5 text-xs transition-colors hover:bg-muted/25">
                <div className="min-w-0 flex-1 space-y-0.5">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <Badge variant="outline" className="px-1.5 py-0 text-[10px]">
                      {c.provider || c.source_kind}
                    </Badge>
                    {c.tmdb_id ? (
                      <Badge variant="teal" className="px-1.5 py-0 text-[10px]">#{c.tmdb_id}</Badge>
                    ) : null}
                    <span className="min-w-0 max-w-full break-words [overflow-wrap:anywhere] line-clamp-2 font-medium text-foreground" title={c.title}>
                      {c.title}
                    </span>
                  </div>
                  <p className="truncate text-[11px] text-muted-foreground">
                    <span>{c.source_instance_id || "-"}</span>
                    <span> · {new Date(c.last_seen_at).toLocaleString()}</span>
                    {c.download_url && (
                      <span> · {c.download_url}{c.receive_code ? ` (${c.receive_code})` : ""}</span>
                    )}
                  </p>
                </div>
                {onEvaluateCandidate && (
                  <Button
                    size="xs"
                    variant="ghost"
                    className="h-7 shrink-0 px-2 text-[11px]"
                    onClick={() => onEvaluateCandidate(c)}
                  >
                    <FlaskConical className="h-3 w-3" />
                    演练
                  </Button>
                )}
              </div>
            ))}
          </div>
        )}
      </CardContent>

      <Dialog open={ingestOpen} onOpenChange={setIngestOpen}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>手动投喂网盘分享 / 磁力资源</DialogTitle>
            <DialogDescription>提交后立即去重入池，并触发所有追更中订阅的被动匹配与 Cloud-First 秒存</DialogDescription>
          </DialogHeader>
          <div className="space-y-3 text-xs">
            <div className="space-y-1">
              <Label className="text-xs">资源标题（含片名 / 季集 / 清晰度）</Label>
              <Input
                placeholder="例如：沙丘2 Dune.Part.Two.2024.2160p.WEB-DL.HDR10.简繁中字"
                value={ingTitle}
                onChange={e => setIngTitle(e.target.value)}
              />
            </div>
            <div className="space-y-1">
              <Label className="text-xs">分享链接 / 磁力 / ed2k</Label>
              <Input
                placeholder="https://115cdn.com/s/xxxx?password=yyyy 或 magnet:?xt=..."
                value={ingURL}
                onChange={e => setIngURL(e.target.value)}
              />
            </div>
            <div className="grid gap-3 sm:grid-cols-2">
              <div className="space-y-1">
                <Label className="text-xs">提取码（可选，链接已含则可留空）</Label>
                <Input value={ingCode} onChange={e => setIngCode(e.target.value)} />
              </div>
              <div className="space-y-1">
                <Label className="text-xs">TMDB ID（可选，精确锚定）</Label>
                <Input type="number" value={ingTMDB} onChange={e => setIngTMDB(e.target.value)} />
              </div>
            </div>
          </div>
          <DialogFooter>
            <Button variant="outline" onClick={() => setIngestOpen(false)}>取消</Button>
            <Button onClick={() => void handleManualIngest()} disabled={ingSubmitting}>
              {ingSubmitting ? "入池匹配中..." : "入池并触发匹配"}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </Card>
  )
}
