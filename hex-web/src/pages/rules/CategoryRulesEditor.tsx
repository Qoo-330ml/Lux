import { useState } from "react"
import {
  ArrowDown,
  ArrowUp,
  ChevronDown,
  ChevronUp,
  Copy,
  FolderTree,
  Plus,
  Sparkles,
  Trash2,
} from "lucide-react"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Switch } from "@/components/ui/switch"
import { cn } from "@/lib/utils"
import {
  COUNTRY_OPTIONS,
  HDR_OPTIONS,
  LANGUAGE_OPTIONS,
  MOVIE_GENRE_OPTIONS,
  RELEASE_TYPE_OPTIONS,
  RESOLUTION_OPTIONS,
  TV_GENRE_OPTIONS,
  formatRuleTokenLabel,
  splitCommaValues,
  toggleCommaValue,
  type OptionItem,
} from "./constants"
import {
  createEmptyCategoryRule,
  isCatchAllRule,
  type CategoryPreset,
  type CategoryRule,
} from "./types"

function TokenChipPicker({
  label,
  value,
  options,
  placeholder,
  tone = "include",
  onChange,
}: {
  label: string
  value: string
  options: OptionItem[]
  placeholder: string
  tone?: "include" | "exclude"
  onChange: (next: string) => void
}) {
  const activeSet = new Set(splitCommaValues(value).map(v => v.toLowerCase()))

  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between gap-2">
        <Label className="text-xs font-medium">{label}</Label>
        {value.trim() && (
          <button
            type="button"
            onClick={() => onChange("")}
            className="text-[11px] text-muted-foreground hover:text-foreground"
          >
            清空
          </button>
        )}
      </div>
      <Input
        value={value}
        onChange={e => onChange(e.target.value)}
        placeholder={placeholder}
        className="h-8 font-mono text-xs"
      />
      <div className="flex flex-wrap gap-1.5">
        {options.map(opt => {
          const active = activeSet.has(opt.value.toLowerCase())
          return (
            <button
              key={opt.value}
              type="button"
              onClick={() => onChange(toggleCommaValue(value, opt.value))}
              className={cn(
                "rounded-md border px-2 py-0.5 text-[11px] font-medium transition-colors",
                active
                  ? tone === "exclude"
                    ? "border-destructive/40 bg-destructive/12 text-destructive"
                    : "border-primary/40 bg-primary/12 text-primary"
                  : "border-border bg-card text-muted-foreground hover:border-primary/40 hover:text-foreground",
              )}
            >
              {opt.label}
            </button>
          )
        })}
      </div>
    </div>
  )
}

function summarizeRuleConditions(rule: CategoryRule): Array<{ text: string; tone?: "default" | "exclude" | "advanced" | "fallback" }> {
  const chips: Array<{ text: string; tone?: "default" | "exclude" | "advanced" | "fallback" }> = []

  if (rule.genre_ids.trim()) {
    const names = splitCommaValues(rule.genre_ids).map(v => formatRuleTokenLabel("genre", v))
    chips.push({ text: `类型: ${names.join(" / ")}` })
  }
  if (rule.exclude_genre_ids.trim()) {
    const names = splitCommaValues(rule.exclude_genre_ids).map(v => formatRuleTokenLabel("genre", v))
    chips.push({ text: `排除类型: ${names.join(" / ")}`, tone: "exclude" })
  }
  if (rule.origin_country.trim()) {
    const names = splitCommaValues(rule.origin_country).map(v => formatRuleTokenLabel("country", v))
    chips.push({ text: `地区: ${names.join(" / ")}` })
  }
  if (rule.exclude_origin_country.trim()) {
    const names = splitCommaValues(rule.exclude_origin_country).map(v => formatRuleTokenLabel("country", v))
    chips.push({ text: `排除地区: ${names.join(" / ")}`, tone: "exclude" })
  }
  if (rule.original_language.trim()) {
    const names = splitCommaValues(rule.original_language).map(v => formatRuleTokenLabel("lang", v))
    chips.push({ text: `语言: ${names.join(" / ")}` })
  }
  if (rule.exclude_original_language.trim()) {
    const names = splitCommaValues(rule.exclude_original_language).map(v => formatRuleTokenLabel("lang", v))
    chips.push({ text: `排除语言: ${names.join(" / ")}`, tone: "exclude" })
  }
  if (rule.resolution.trim()) {
    chips.push({ text: `分辨率: ${rule.resolution.trim()}`, tone: "advanced" })
  }
  if (rule.hdr.trim()) {
    chips.push({ text: `HDR: ${rule.hdr.trim()}`, tone: "advanced" })
  }
  if (rule.release_type.trim()) {
    chips.push({ text: `版本: ${rule.release_type.trim()}`, tone: "advanced" })
  }
  if (rule.year.trim()) {
    chips.push({ text: `年份: ${rule.year.trim()}`, tone: "advanced" })
  }
  if (rule.vote_average_min.trim() || rule.vote_average_max.trim()) {
    const lo = rule.vote_average_min.trim() || "0"
    const hi = rule.vote_average_max.trim() || "10"
    chips.push({ text: `评分: ${lo}–${hi}`, tone: "advanced" })
  }
  if (rule.keywords.trim()) {
    chips.push({ text: `关键词: ${rule.keywords.trim()}`, tone: "advanced" })
  }
  if (chips.length === 0) {
    chips.push({ text: "兜底规则（无条件匹配剩余条目）", tone: "fallback" })
  }
  return chips
}

export default function CategoryRulesEditor({
  mediaTab,
  onMediaTabChange,
  movieRules,
  tvRules,
  presets,
  onChangeMovieRules,
  onChangeTvRules,
  onApplyPresetAll,
}: {
  mediaTab: "tv" | "movie"
  onMediaTabChange: (tab: "tv" | "movie") => void
  movieRules: CategoryRule[]
  tvRules: CategoryRule[]
  presets: CategoryPreset[]
  onChangeMovieRules: (rules: CategoryRule[]) => void
  onChangeTvRules: (rules: CategoryRule[]) => void
  onApplyPresetAll: (preset: CategoryPreset) => void
}) {
  const [expandedIndex, setExpandedIndex] = useState<number | null>(null)
  const rules = mediaTab === "tv" ? tvRules : movieRules
  const setRules = mediaTab === "tv" ? onChangeTvRules : onChangeMovieRules
  const genreOptions = mediaTab === "tv" ? TV_GENRE_OPTIONS : MOVIE_GENRE_OPTIONS

  const updateRule = <K extends keyof CategoryRule>(index: number, key: K, val: CategoryRule[K]) => {
    const next = [...rules]
    next[index] = { ...next[index], [key]: val }
    setRules(next)
  }

  const moveRule = (index: number, delta: -1 | 1) => {
    const target = index + delta
    if (target < 0 || target >= rules.length) return
    const next = [...rules]
    const [item] = next.splice(index, 1)
    next.splice(target, 0, item)
    setRules(next)
    if (expandedIndex === index) setExpandedIndex(target)
    else if (expandedIndex === target) setExpandedIndex(index)
  }

  const duplicateRule = (index: number) => {
    const src = rules[index]
    const copy: CategoryRule = { ...src, name: `${src.name} (副本)` }
    const next = [...rules]
    next.splice(index + 1, 0, copy)
    setRules(next)
    setExpandedIndex(index + 1)
  }

  const deleteRule = (index: number) => {
    const next = rules.filter((_, i) => i !== index)
    setRules(next)
    if (expandedIndex === index) setExpandedIndex(null)
    else if (expandedIndex !== null && expandedIndex > index) setExpandedIndex(expandedIndex - 1)
  }

  const addRule = () => {
    const catchAllIdx = rules.findIndex(isCatchAllRule)
    const insertAt = catchAllIdx >= 0 ? catchAllIdx : rules.length
    const fresh = createEmptyCategoryRule(mediaTab === "tv" ? "自定义剧集分类" : "自定义电影分类")
    const next = [...rules]
    next.splice(insertAt, 0, fresh)
    setRules(next)
    setExpandedIndex(insertAt)
  }

  return (
    <div className="space-y-4">
      {/* 预设切换条 */}
      {presets.length > 0 && (
        <div className="rounded-xl border border-border bg-secondary/20 p-3.5">
          <div className="mb-2.5 flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
              <Sparkles className="h-3.5 w-3.5 text-primary" />
              一键套用分类预设（同时更新电影与剧集规则，可再按需微调）
            </div>
            <span className="text-[11px] text-muted-foreground">
              规则按自上而下顺序匹配，第一条命中即生效；无条件兜底规则自动延后
            </span>
          </div>
          <div className="grid gap-2 md:grid-cols-3">
            {presets.map(preset => (
              <button
                key={preset.id}
                type="button"
                onClick={() => {
                  onApplyPresetAll(preset)
                  setExpandedIndex(null)
                }}
                className="flex flex-col items-start gap-1 rounded-lg border border-border bg-card p-3 text-left transition-colors hover:border-primary/50 hover:bg-card/80"
              >
                <div className="flex w-full items-center justify-between gap-2">
                  <span className="text-xs font-semibold text-foreground">{preset.label}</span>
                  <Badge variant="default" className="text-[10px]">
                    影 {preset.movie.length} / 剧 {preset.tv.length}
                  </Badge>
                </div>
                <p className="line-clamp-2 text-[11px] leading-relaxed text-muted-foreground">
                  {preset.description}
                </p>
              </button>
            ))}
          </div>
        </div>
      )}

      {/* 剧集 / 电影切换 + 新增按钮 */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <SegmentedControl
          value={mediaTab}
          onChange={v => {
            onMediaTabChange(v as "tv" | "movie")
            setExpandedIndex(null)
          }}
          options={[
            { value: "tv", label: `剧集分类 (${tvRules.length})` },
            { value: "movie", label: `电影分类 (${movieRules.length})` },
          ]}
        />
        <Button type="button" size="sm" onClick={addRule}>
          <Plus className="h-4 w-4" />
          新增{mediaTab === "tv" ? "剧集" : "电影"}分类规则
        </Button>
      </div>

      {/* 规则列表 */}
      <div className="space-y-2.5">
        {rules.map((rule, index) => {
          const isOpen = expandedIndex === index
          const chips = summarizeRuleConditions(rule)
          const effectiveFolder = rule.folder.trim() || rule.name.trim()
          const hasAdvanced = Boolean(
            rule.year.trim() ||
              rule.vote_average_min.trim() ||
              rule.vote_average_max.trim() ||
              rule.resolution.trim() ||
              rule.hdr.trim() ||
              rule.release_type.trim() ||
              rule.keywords.trim(),
          )

          return (
            <div
              key={`${mediaTab}-${index}`}
              className={cn(
                "overflow-hidden rounded-xl border transition-colors",
                rule.enabled ? "border-border bg-card" : "border-border/60 bg-muted/30 opacity-75",
              )}
            >
              {/* 规则摘要行 */}
              <div className="flex flex-wrap items-center justify-between gap-2 px-3.5 py-2.5">
                <div className="flex min-w-0 flex-1 items-center gap-2.5">
                  <span className="inline-flex h-6 w-7 shrink-0 items-center justify-center rounded-md bg-secondary font-mono text-[11px] font-semibold text-muted-foreground">
                    #{index + 1}
                  </span>
                  <Switch
                    checked={rule.enabled}
                    onCheckedChange={v => updateRule(index, "enabled", v)}
                    aria-label={`启用 ${rule.name}`}
                  />
                  <button
                    type="button"
                    onClick={() => setExpandedIndex(isOpen ? null : index)}
                    className="flex min-w-0 flex-1 flex-col items-start gap-1 text-left"
                  >
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-sm font-semibold text-foreground">{rule.name || "未命名规则"}</span>
                      {effectiveFolder && effectiveFolder !== rule.name.trim() && (
                        <span className="inline-flex items-center gap-1 rounded bg-primary/10 px-1.5 py-0.5 font-mono text-[11px] text-primary">
                          <FolderTree className="h-3 w-3" />
                          {effectiveFolder}
                        </span>
                      )}
                      {!rule.enabled && (
                        <Badge variant="outline" className="text-[10px] text-muted-foreground">
                          已停用
                        </Badge>
                      )}
                    </div>
                    <div className="flex flex-wrap gap-1.5">
                      {chips.map((chip, cIdx) => (
                        <span
                          key={cIdx}
                          className={cn(
                            "rounded px-1.5 py-0.5 text-[11px]",
                            chip.tone === "exclude" && "bg-destructive/10 text-destructive",
                            chip.tone === "advanced" && "bg-amber-500/12 text-amber-600 dark:text-amber-400",
                            chip.tone === "fallback" && "bg-muted text-muted-foreground",
                            (!chip.tone || chip.tone === "default") && "bg-secondary/70 text-foreground/85",
                          )}
                        >
                          {chip.text}
                        </span>
                      ))}
                    </div>
                  </button>
                </div>

                {/* 操作按钮 */}
                <div className="flex shrink-0 items-center gap-1">
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="h-7 w-7"
                    disabled={index === 0}
                    title="上移优先级"
                    onClick={() => moveRule(index, -1)}
                  >
                    <ArrowUp className="h-3.5 w-3.5" />
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="h-7 w-7"
                    disabled={index === rules.length - 1}
                    title="下移优先级"
                    onClick={() => moveRule(index, 1)}
                  >
                    <ArrowDown className="h-3.5 w-3.5" />
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="h-7 w-7"
                    title="复制规则"
                    onClick={() => duplicateRule(index)}
                  >
                    <Copy className="h-3.5 w-3.5" />
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="h-7 w-7 text-destructive hover:bg-destructive/10 hover:text-destructive"
                    title="删除规则"
                    onClick={() => deleteRule(index)}
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </Button>
                  <Button
                    type="button"
                    variant="outline"
                    size="xs"
                    className="ml-1 h-7 gap-1"
                    onClick={() => setExpandedIndex(isOpen ? null : index)}
                  >
                    {isOpen ? "收起" : "编辑"}
                    {isOpen ? <ChevronUp className="h-3.5 w-3.5" /> : <ChevronDown className="h-3.5 w-3.5" />}
                  </Button>
                </div>
              </div>

              {/* 展开后的精细规则编辑器 */}
              {isOpen && (
                <div className="space-y-4 border-t border-border bg-background/50 p-4">
                  <div className="grid gap-3 sm:grid-cols-2">
                    <div className="space-y-1.5">
                      <Label className="text-xs">规则名称（默认作为文件夹名）</Label>
                      <Input
                        value={rule.name}
                        onChange={e => updateRule(index, "name", e.target.value)}
                        placeholder="如：美剧、港台剧、日本动画电影"
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label className="text-xs">
                        目标子目录路径（可选，支持多级目录如 <code className="font-mono">动漫/国漫</code>）
                      </Label>
                      <Input
                        value={rule.folder}
                        onChange={e => updateRule(index, "folder", e.target.value)}
                        placeholder={`留空则使用规则名「${rule.name || "..."}」`}
                        className="font-mono"
                      />
                    </div>
                  </div>

                  {/* 核心 TMDB 条件：类型 / 地区 / 语言（含排除） */}
                  <div className="grid gap-4 lg:grid-cols-2">
                    <TokenChipPicker
                      label="包含 TMDB 类型（满足任意一个即命中）"
                      value={rule.genre_ids}
                      options={genreOptions}
                      placeholder="例如：16 或 10764,10767"
                      onChange={v => updateRule(index, "genre_ids", v)}
                    />
                    <TokenChipPicker
                      label="排除 TMDB 类型（含任意一个则不命中）"
                      value={rule.exclude_genre_ids}
                      options={genreOptions}
                      placeholder="例如：16（排除动画）"
                      tone="exclude"
                      onChange={v => updateRule(index, "exclude_genre_ids", v)}
                    />
                  </div>

                  <div className="grid gap-4 lg:grid-cols-2">
                    <TokenChipPicker
                      label="包含出品国家/地区（ISO 两位代码）"
                      value={rule.origin_country}
                      options={COUNTRY_OPTIONS}
                      placeholder="例如：US,CA 或 HK,TW"
                      onChange={v => updateRule(index, "origin_country", v)}
                    />
                    <TokenChipPicker
                      label="排除出品国家/地区（如港台剧排除 CN 合拍）"
                      value={rule.exclude_origin_country}
                      options={COUNTRY_OPTIONS}
                      placeholder="例如：CN"
                      tone="exclude"
                      onChange={v => updateRule(index, "exclude_origin_country", v)}
                    />
                  </div>

                  <div className="grid gap-4 lg:grid-cols-2">
                    <TokenChipPicker
                      label="包含原始语言（ISO 语言代码）"
                      value={rule.original_language}
                      options={LANGUAGE_OPTIONS}
                      placeholder="例如：zh,cn 或 ja"
                      onChange={v => updateRule(index, "original_language", v)}
                    />
                    <TokenChipPicker
                      label="排除原始语言"
                      value={rule.exclude_original_language}
                      options={LANGUAGE_OPTIONS}
                      placeholder="例如：zh"
                      tone="exclude"
                      onChange={v => updateRule(index, "exclude_original_language", v)}
                    />
                  </div>

                  {/* 精细条件：分辨率 / HDR / 版本 / 年份 / 评分 / 关键词正则 */}
                  <AdvancedSection
                    title="高级精细条件（画质 / HDR / 年份 / 评分 / 关键词正则）"
                    summary={hasAdvanced ? "已启用高级筛选" : "未设置"}
                    defaultOpen={hasAdvanced}
                    contentClassName="space-y-4"
                  >
                    <div className="grid gap-4 lg:grid-cols-2">
                      <TokenChipPicker
                        label="分辨率匹配（支持 4K / 2160p / 1080p）"
                        value={rule.resolution}
                        options={RESOLUTION_OPTIONS}
                        placeholder="例如：2160p,4K"
                        onChange={v => updateRule(index, "resolution", v)}
                      />
                      <TokenChipPicker
                        label="HDR 匹配（any 表示任意 HDR，dv 表示杜比视界）"
                        value={rule.hdr}
                        options={HDR_OPTIONS}
                        placeholder="例如：dv,HDR10+"
                        onChange={v => updateRule(index, "hdr", v)}
                      />
                    </div>

                    <TokenChipPicker
                      label="版本 / 片源 / 特别版（匹配 release_type / source / edition）"
                      value={rule.release_type}
                      options={RELEASE_TYPE_OPTIONS}
                      placeholder="例如：REMUX,IMAX"
                      onChange={v => updateRule(index, "release_type", v)}
                    />

                    <div className="grid gap-3 sm:grid-cols-3">
                      <div className="space-y-1.5">
                        <Label className="text-xs">年份或区间</Label>
                        <Input
                          value={rule.year}
                          onChange={e => updateRule(index, "year", e.target.value)}
                          placeholder="2020-2026 / ..1999 / >=2024"
                          className="h-8 font-mono text-xs"
                        />
                      </div>
                      <div className="space-y-1.5">
                        <Label className="text-xs">TMDB 最低评分</Label>
                        <Input
                          value={rule.vote_average_min}
                          onChange={e => updateRule(index, "vote_average_min", e.target.value)}
                          placeholder="如：8.0"
                          className="h-8 font-mono text-xs"
                        />
                      </div>
                      <div className="space-y-1.5">
                        <Label className="text-xs">TMDB 最高评分</Label>
                        <Input
                          value={rule.vote_average_max}
                          onChange={e => updateRule(index, "vote_average_max", e.target.value)}
                          placeholder="如：10.0"
                          className="h-8 font-mono text-xs"
                        />
                      </div>
                    </div>

                    <div className="space-y-1.5">
                      <Label className="text-xs">
                        标题 / 文件名关键词或正则（逗号分隔多个条件；正则用 <code className="font-mono">/pattern/i</code> 包裹）
                      </Label>
                      <Input
                        value={rule.keywords}
                        onChange={e => updateRule(index, "keywords", e.target.value)}
                        placeholder="例如：国语,IMAX 或 /dune|沙丘/i"
                        className="h-8 font-mono text-xs"
                      />
                    </div>
                  </AdvancedSection>
                </div>
              )}
            </div>
          )
        })}
      </div>
    </div>
  )
}
