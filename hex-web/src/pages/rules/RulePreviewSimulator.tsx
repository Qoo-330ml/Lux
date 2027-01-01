import { useEffect, useState } from "react"
import { CheckCircle2, ChevronDown, ChevronUp, FolderOpen, PlayCircle, XCircle } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { apiFetch, cn } from "@/lib/utils"
import { SIMULATOR_SAMPLES, splitCommaValues } from "./constants"
import {
  serializeCategoryPolicy,
  type CategoryRule,
  type NamingPolicyConfig,
  type RulesPreviewResponse,
} from "./types"

export default function RulePreviewSimulator({
  movieRules,
  tvRules,
  naming,
  movieDestPath,
  tvDestPath,
}: {
  movieRules: CategoryRule[]
  tvRules: CategoryRule[]
  naming: NamingPolicyConfig
  movieDestPath?: string
  tvDestPath?: string
}) {
  const firstSample = SIMULATOR_SAMPLES[0]
  const [selectedSampleId, setSelectedSampleId] = useState(firstSample.id)
  const [mediaType, setMediaType] = useState<"movie" | "tv">(firstSample.media_type)
  const [fileName, setFileName] = useState(firstSample.file_name)
  const [title, setTitle] = useState(firstSample.title)
  const [originalTitle, setOriginalTitle] = useState(firstSample.original_title)
  const [year, setYear] = useState(String(firstSample.year))
  const [tmdbId, setTmdbId] = useState(String(firstSample.tmdb_id))
  const [genreIds, setGenreIds] = useState(firstSample.genre_ids.join(","))
  const [originCountry, setOriginCountry] = useState(firstSample.origin_country.join(","))
  const [originalLanguage, setOriginalLanguage] = useState(firstSample.original_language)
  const [voteAverage, setVoteAverage] = useState(String(firstSample.vote_average))

  const [loading, setLoading] = useState(false)
  const [error, setError] = useState("")
  const [result, setResult] = useState<RulesPreviewResponse | null>(null)
  const [showTrace, setShowTrace] = useState(false)
  const [showInputs, setShowInputs] = useState(false)

  const applySample = (id: string) => {
    const found = SIMULATOR_SAMPLES.find(s => s.id === id)
    if (!found) return
    setSelectedSampleId(found.id)
    setMediaType(found.media_type)
    setFileName(found.file_name)
    setTitle(found.title)
    setOriginalTitle(found.original_title)
    setYear(String(found.year))
    setTmdbId(String(found.tmdb_id))
    setGenreIds(found.genre_ids.join(","))
    setOriginCountry(found.origin_country.join(","))
    setOriginalLanguage(found.original_language)
    setVoteAverage(String(found.vote_average))
  }

  useEffect(() => {
    let active = true
    const timer = setTimeout(async () => {
      setLoading(true)
      setError("")
      try {
        const parsedGenres = splitCommaValues(genreIds)
          .map(v => Number(v))
          .filter(n => Number.isFinite(n) && n > 0)
        const parsedCountries = splitCommaValues(originCountry).map(v => v.toUpperCase())
        const parsedYear = Number(year)
        const parsedTmdbId = Number(tmdbId)
        const parsedRating = Number(voteAverage)

        const res = await apiFetch("/api/organizer/rules/preview", {
          method: "POST",
          body: JSON.stringify({
            media_type: mediaType,
            file_name: fileName,
            title,
            original_title: originalTitle,
            year: Number.isFinite(parsedYear) && parsedYear > 0 ? parsedYear : null,
            tmdb_id: Number.isFinite(parsedTmdbId) && parsedTmdbId > 0 ? parsedTmdbId : 0,
            genre_ids: parsedGenres,
            origin_country: parsedCountries,
            original_language: originalLanguage.trim(),
            vote_average: Number.isFinite(parsedRating) ? parsedRating : 0,
            movie_dest_path: movieDestPath || "/Media/Movies",
            tv_dest_path: tvDestPath || "/Media/TV",
            movie_policy: serializeCategoryPolicy(movieRules),
            tv_policy: serializeCategoryPolicy(tvRules),
            naming,
          }),
        })
        const data = await res.json().catch(() => ({}))
        if (!active) return
        if (!res.ok) {
          setError(data?.error || "预览计算失败")
          setResult(null)
        } else {
          setResult(data as RulesPreviewResponse)
        }
      } catch (err) {
        if (active) {
          setError(err instanceof Error ? err.message : "预览请求失败")
        }
      } finally {
        if (active) setLoading(false)
      }
    }, 220)

    return () => {
      active = false
      clearTimeout(timer)
    }
  }, [
    mediaType,
    fileName,
    title,
    originalTitle,
    year,
    tmdbId,
    genreIds,
    originCountry,
    originalLanguage,
    voteAverage,
    movieRules,
    tvRules,
    naming,
    movieDestPath,
    tvDestPath,
  ])

  const parsedTags = result
    ? [
        result.parsed.resolution && `分辨率: ${result.parsed.resolution}`,
        result.parsed.source && `片源: ${result.parsed.source}`,
        result.parsed.release_type && `版本: ${result.parsed.release_type}`,
        result.parsed.hdr && `HDR: ${result.parsed.hdr}`,
        result.parsed.video_codec && `视频: ${result.parsed.video_codec}`,
        result.parsed.audio_codec && `音频: ${result.parsed.audio_codec}`,
        result.parsed.subtitle && `字幕: ${result.parsed.subtitle}`,
        result.parsed.release_group && `发布组: ${result.parsed.release_group}`,
      ].filter((s): s is string => Boolean(s))
    : []

  return (
    <div className="space-y-4 rounded-xl border border-border bg-card p-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <PlayCircle className="h-4 w-4 text-primary" />
          <span className="text-sm font-semibold text-foreground">实时规则效果预览</span>
          {loading && <span className="text-xs text-muted-foreground">计算中…</span>}
        </div>
        <Button
          type="button"
          variant="outline"
          size="xs"
          onClick={() => setShowInputs(v => !v)}
          className="h-7 gap-1"
        >
          {showInputs ? "收起自定义测试参数" : "自定义测试文件名 / TMDB 属性"}
          {showInputs ? <ChevronUp className="h-3.5 w-3.5" /> : <ChevronDown className="h-3.5 w-3.5" />}
        </Button>
      </div>

      {/* 快捷样本条 */}
      <div className="flex flex-wrap gap-1.5">
        {SIMULATOR_SAMPLES.map(sample => (
          <button
            key={sample.id}
            type="button"
            onClick={() => applySample(sample.id)}
            className={cn(
              "rounded-full border px-2.5 py-1 text-xs font-medium transition-colors",
              selectedSampleId === sample.id
                ? "border-primary/40 bg-primary/12 text-primary"
                : "border-border bg-background/60 text-muted-foreground hover:border-primary/40 hover:text-foreground",
            )}
          >
            {sample.label}
          </button>
        ))}
      </div>

      {/* 可折叠的自定义测试输入 */}
      {showInputs && (
        <div className="space-y-3 rounded-lg border border-border bg-secondary/20 p-3.5">
          <div className="flex flex-wrap items-center gap-3">
            <SegmentedControl
              value={mediaType}
              onChange={v => {
                setSelectedSampleId("")
                setMediaType(v as "movie" | "tv")
              }}
              options={[
                { value: "tv", label: "剧集" },
                { value: "movie", label: "电影" },
              ]}
            />
            <div className="min-w-[240px] flex-1">
              <Input
                value={fileName}
                onChange={e => {
                  setSelectedSampleId("")
                  setFileName(e.target.value)
                }}
                placeholder="输入待测原始文件名，如 Severance.S02E05.2160p.DV.HEVC.mkv"
                className="h-8 font-mono text-xs"
              />
            </div>
          </div>

          <div className="grid gap-2.5 sm:grid-cols-2 lg:grid-cols-4">
            <div className="space-y-1">
              <Label className="text-[11px]">中文标题</Label>
              <Input value={title} onChange={e => setTitle(e.target.value)} className="h-8 text-xs" />
            </div>
            <div className="space-y-1">
              <Label className="text-[11px]">原名</Label>
              <Input value={originalTitle} onChange={e => setOriginalTitle(e.target.value)} className="h-8 text-xs" />
            </div>
            <div className="space-y-1">
              <Label className="text-[11px]">年份</Label>
              <Input value={year} onChange={e => setYear(e.target.value)} className="h-8 font-mono text-xs" />
            </div>
            <div className="space-y-1">
              <Label className="text-[11px]">TMDB ID / 评分</Label>
              <div className="flex gap-1.5">
                <Input value={tmdbId} onChange={e => setTmdbId(e.target.value)} placeholder="ID" className="h-8 font-mono text-xs" />
                <Input value={voteAverage} onChange={e => setVoteAverage(e.target.value)} placeholder="评分" className="h-8 w-20 font-mono text-xs" />
              </div>
            </div>
            <div className="space-y-1">
              <Label className="text-[11px]">TMDB 类型 ID（逗号分隔）</Label>
              <Input value={genreIds} onChange={e => setGenreIds(e.target.value)} placeholder="16,18" className="h-8 font-mono text-xs" />
            </div>
            <div className="space-y-1">
              <Label className="text-[11px]">出品地区（逗号分隔）</Label>
              <Input value={originCountry} onChange={e => setOriginCountry(e.target.value)} placeholder="US,GB" className="h-8 font-mono text-xs" />
            </div>
            <div className="space-y-1">
              <Label className="text-[11px]">原始语言</Label>
              <Input value={originalLanguage} onChange={e => setOriginalLanguage(e.target.value)} placeholder="en / zh / ja" className="h-8 font-mono text-xs" />
            </div>
          </div>
        </div>
      )}

      {/* 输出结果 */}
      {error && (
        <div className="rounded-lg border border-destructive/30 bg-destructive/10 px-3 py-2 text-xs text-destructive">
          {error}
        </div>
      )}

      {result && (
        <div className="space-y-3 rounded-xl border border-primary/25 bg-primary/[0.04] p-3.5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-2 text-xs">
              <FolderOpen className="h-4 w-4 text-primary" />
              <span className="font-medium text-foreground">最终落盘路径</span>
              {result.matched_category ? (
                <Badge className="bg-primary/15 text-primary hover:bg-primary/15">
                  命中分类：{result.matched_category.rule_name}
                  {result.matched_category.folder !== result.matched_category.rule_name
                    ? ` → ${result.matched_category.folder}`
                    : ""}
                </Badge>
              ) : (
                <Badge variant="outline">未命中任何分类目录</Badge>
              )}
              {result.plan.is_extra && <Badge variant="warning">识别为花絮 / Extras</Badge>}
            </div>

            <button
              type="button"
              onClick={() => setShowTrace(v => !v)}
              className="inline-flex items-center gap-1 text-xs font-medium text-primary hover:underline"
            >
              {showTrace ? "收起匹配轨迹" : `查看逐条规则匹配轨迹 (${result.trace.length})`}
              {showTrace ? <ChevronUp className="h-3.5 w-3.5" /> : <ChevronDown className="h-3.5 w-3.5" />}
            </button>
          </div>

          <code className="block break-all rounded-lg border border-border bg-background px-3 py-2.5 font-mono text-xs leading-relaxed text-foreground">
            {result.plan.target_path}
          </code>

          {parsedTags.length > 0 && (
            <div className="flex flex-wrap items-center gap-1.5">
              <span className="text-[11px] text-muted-foreground">解析标签：</span>
              {parsedTags.map(tag => (
                <span key={tag} className="rounded bg-secondary px-1.5 py-0.5 text-[11px] text-muted-foreground">
                  {tag}
                </span>
              ))}
            </div>
          )}

          {showTrace && (
            <div className="max-h-64 space-y-1 overflow-y-auto rounded-lg border border-border bg-background/80 p-2.5">
              {result.trace.map(item => (
                <div
                  key={`${item.index}-${item.name}`}
                  className={cn(
                    "flex items-center justify-between gap-2 rounded px-2 py-1 text-xs",
                    item.matched
                      ? "bg-success/12 text-foreground"
                      : !item.enabled
                        ? "text-muted-foreground/60"
                        : "text-muted-foreground",
                  )}
                >
                  <div className="flex min-w-0 items-center gap-1.5">
                    {item.matched ? (
                      <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-success" />
                    ) : (
                      <XCircle className="h-3.5 w-3.5 shrink-0 opacity-45" />
                    )}
                    <span className="font-mono text-[11px] opacity-70">#{item.index + 1}</span>
                    <span className={cn("truncate", item.matched && "font-semibold")}>{item.name}</span>
                    {item.is_fallback && (
                      <span className="rounded bg-muted px-1 text-[10px]">兜底</span>
                    )}
                  </div>
                  <span className="shrink-0 text-[11px]">{item.reason}</span>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  )
}
