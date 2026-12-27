import { useCallback, useEffect, useState } from "react"
import { ChevronDown, FlaskConical } from "lucide-react"
import { apiFetch, cn } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import type { EvalPrefill } from "./StrategyAndEvalPanel"
import type { CandidateEvalMatch } from "./types"

export function MatcherEvalCard({ evalPrefill }: { evalPrefill?: EvalPrefill | null }) {
  const { toast } = useToast()
  const [evalOpen, setEvalOpen] = useState(false)
  const [evalTitle, setEvalTitle] = useState("")
  const [evalSubtitle, setEvalSubtitle] = useState("")
  const [evalSourceKind, setEvalSourceKind] = useState("cloud_share")
  const [evalMatches, setEvalMatches] = useState<CandidateEvalMatch[] | null>(null)
  const [evalLoading, setEvalLoading] = useState(false)

  const runEvaluation = useCallback(
    async (title: string, subtitle: string, sourceKind: string) => {
      if (!title.trim()) return
      setEvalLoading(true)
      try {
        const res = await apiFetch("/api/subscriptions/candidates/evaluate", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            source_kind: sourceKind,
            provider: sourceKind === "torrent" ? "pt-demo" : "115",
            title: title.trim(),
            subtitle: subtitle.trim(),
          }),
        })
        const data = await res.json()
        if (!res.ok) throw new Error(data.error || "匹配演练失败")
        setEvalMatches(Array.isArray(data.matches) ? data.matches : [])
      } catch (err: unknown) {
        toast({ variant: "error", text: getErrorMessage(err, "匹配演练失败") })
      } finally {
        setEvalLoading(false)
      }
    },
    [toast],
  )

  useEffect(() => {
    if (!evalPrefill || !evalPrefill.title) return
    const nextKind =
      evalPrefill.source_kind === "torrent" || evalPrefill.source_kind === "hexpool"
        ? evalPrefill.source_kind
        : "cloud_share"
    setEvalOpen(true)
    setEvalTitle(evalPrefill.title)
    setEvalSubtitle(evalPrefill.subtitle || "")
    setEvalSourceKind(nextKind)
    void runEvaluation(evalPrefill.title, evalPrefill.subtitle || "", nextKind)
  }, [evalPrefill, runEvaluation])

  return (
    <Card>
      <button
        type="button"
        onClick={() => setEvalOpen(v => !v)}
        className="flex w-full items-center justify-between px-4 py-3 text-left cursor-pointer"
      >
        <div className="flex min-w-0 items-center gap-2">
          <FlaskConical className="h-4 w-4 shrink-0 text-primary" />
          <div className="min-w-0">
            <div className="text-sm font-semibold text-foreground">匹配内核在线演练</div>
            <div className="text-[11px] text-muted-foreground">测试任意资源标题的解析、HDR 与命中判定</div>
          </div>
        </div>
        <ChevronDown className={cn("h-4 w-4 shrink-0 text-muted-foreground transition-transform", evalOpen && "rotate-180")} />
      </button>
      {evalOpen && (
        <CardContent className="space-y-2.5 border-t border-border/70 pt-3 text-xs">
          <div className="flex flex-col gap-2 sm:flex-row">
            <select
              className="h-9 w-full shrink-0 rounded-xl border border-input bg-background px-2.5 text-xs sm:w-auto"
              value={evalSourceKind}
              onChange={e => setEvalSourceKind(e.target.value)}
            >
              <option value="cloud_share">网盘分享</option>
              <option value="hexpool">HexPool 秒传</option>
              <option value="torrent">PT 种子</option>
            </select>
            <Input
              className="min-w-0 flex-1"
              placeholder="主标题，如 Dune.Part.Two.2024.2160p.WEB-DL.DV.HEVC"
              value={evalTitle}
              onChange={e => setEvalTitle(e.target.value)}
            />
          </div>
          <Input
            placeholder="副标题（可选），如 沙丘2 官方中英双字"
            value={evalSubtitle}
            onChange={e => setEvalSubtitle(e.target.value)}
          />
          <Button
            size="xs"
            onClick={() => void runEvaluation(evalTitle, evalSubtitle, evalSourceKind)}
            disabled={evalLoading || !evalTitle.trim()}
          >
            {evalLoading ? "演练中..." : "执行匹配评估"}
          </Button>

          {evalMatches !== null && (
            <div className="space-y-2 border-t border-border pt-2.5">
              {evalMatches.length === 0 ? (
                <p className="text-muted-foreground">未命中任何当前活跃订阅（已按保守策略拦截或无对应订阅）。</p>
              ) : (
                evalMatches.map(m => (
                  <div key={m.subscription_id} className="space-y-1 rounded-xl border border-border bg-background/70 p-2.5">
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                        <span className="min-w-0 break-words font-medium text-foreground">命中：《{m.media_title}》</span>
                        {m.parsed.episode_part_num && m.parsed.episode_part_num > 0 ? (
                          <Badge variant="blue" className="shrink-0 px-1.5 py-0 text-[10px]">
                            Part {m.parsed.episode_part_num}
                          </Badge>
                        ) : null}
                        {m.parsed.is_variety_extra ? (
                          <Badge
                            variant="outline"
                            className="shrink-0 border-violet-500/35 bg-violet-500/10 px-1.5 py-0 text-[10px] text-violet-700 dark:text-violet-300"
                          >
                            extras{m.parsed.variant_label ? ` · ${m.parsed.variant_label}` : ""}
                          </Badge>
                        ) : null}
                      </div>
                      <Badge variant="outline" className="shrink-0 text-[10px]">
                        {m.identity.matched_by} · 覆盖率 {Math.round((m.identity.coverage || 0) * 100)}%
                      </Badge>
                    </div>
                    <p className="text-[11px] text-muted-foreground">
                      解析：{m.parsed.resolution || "-"} / {m.parsed.source_tier || "-"} / {m.parsed.video_codec || "-"} / HDR:
                      {m.parsed.hdr_formats?.join("+") || "SDR"} / 字幕:{m.parsed.subtitle_languages?.join(",") || "无"}
                    </p>
                    <p className="text-[11px]">
                      {m.verdict
                        ? m.verdict.accepted
                          ? `规则组通过（总分 ${m.verdict.score.toFixed(1)}）`
                          : `规则组拒绝：${m.verdict.reject_reason}`
                        : `智能模式：${m.smart_eligible ? "品质合格" : `拒绝(${m.smart_reason})`} · ${m.watchable ? "满足看得懂语言" : "外语生肉(将等字幕)"}`}
                    </p>
                  </div>
                ))
              )}
            </div>
          )}
        </CardContent>
      )}
    </Card>
  )
}
