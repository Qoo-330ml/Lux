import { useState } from "react"
import { Code2, Layers, Sparkles } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import NamingRuleBuilder from "@/pages/organizer/NamingRuleBuilder"
import {
  SEASON_DIR_OPTIONS,
  SEPARATOR_OPTIONS,
  TEMPLATE_VARIABLES,
  TMDB_ID_FORMAT_OPTIONS,
} from "./constants"
import type { NamingPolicyConfig, NamingPreset, SeasonDirFormat, TmdbIdFormat } from "./types"

type TemplateFocus = "movie_template" | "tv_template" | "tv_extra_template"

export default function NamingRulesEditor({
  naming,
  presets,
  onChange,
}: {
  naming: NamingPolicyConfig
  presets: NamingPreset[]
  onChange: (next: NamingPolicyConfig) => void
}) {
  const [activeTemplateField, setActiveTemplateField] = useState<TemplateFocus>("tv_template")

  const update = <K extends keyof NamingPolicyConfig>(key: K, val: NamingPolicyConfig[K]) => {
    onChange({ ...naming, [key]: val })
  }

  const appendToken = (token: string) => {
    const cur = naming[activeTemplateField] || ""
    update(activeTemplateField, `${cur}${token}`)
  }

  return (
    <div className="space-y-5">
      {/* 命名风格预设 */}
      {presets.length > 0 && (
        <div className="rounded-xl border border-border bg-secondary/20 p-3.5">
          <div className="mb-2.5 flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
              <Sparkles className="h-3.5 w-3.5 text-primary" />
              命名风格预设（一键套用后可自由微调）
            </div>
            <span className="text-[11px] text-muted-foreground">
              全局规则将自动生效于所有「跟随全局」的云端整理、本地整理与直传规划任务
            </span>
          </div>
          <div className="grid gap-2 md:grid-cols-2 lg:grid-cols-3">
            {presets.map(preset => (
              <button
                key={preset.id}
                type="button"
                onClick={() => onChange({ ...naming, ...preset.naming })}
                className="flex flex-col items-start gap-1 rounded-lg border border-border bg-card p-3 text-left transition-colors hover:border-primary/50 hover:bg-card/80"
              >
                <div className="flex w-full items-center justify-between gap-2">
                  <span className="text-xs font-semibold text-foreground">{preset.label}</span>
                  <Badge variant="default" className="text-[10px]">
                    {preset.naming.mode === "template" ? "模板" : "积木"}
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

      {/* 模式切换 */}
      <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border bg-card p-4">
        <div className="space-y-0.5">
          <div className="text-sm font-semibold text-foreground">重命名模式</div>
          <p className="text-xs text-muted-foreground">
            {naming.mode === "template"
              ? "高级模板模式：完全自定义电影、剧集与花絮的相对路径及文件名格式，空字段自动清理多余括号与分隔符。"
              : "积木可视化模式：通过开关和标签积木自由组合目录结构与文件名后缀，简单直观不易出错。"}
          </p>
        </div>
        <SegmentedControl
          value={naming.mode}
          onChange={v => update("mode", v === "template" ? "template" : "fields")}
          options={[
            { value: "fields", label: "积木可视化模式" },
            { value: "template", label: "高级路径模板" },
          ]}
        />
      </div>

      {/* 通用目录与格式结构选项 */}
      <div className="space-y-4 rounded-xl border border-border bg-card p-4">
        <div className="flex items-center gap-2 text-sm font-semibold text-foreground">
          <Layers className="h-4 w-4 text-primary" />
          目录结构与通用格式
        </div>

        <div className="grid gap-4 md:grid-cols-3">
          <div className="space-y-1.5">
            <Label className="text-xs">季目录格式（Season Folder）</Label>
            <Select
              value={naming.season_dir_format}
              onValueChange={v => update("season_dir_format", v as SeasonDirFormat)}
            >
              <SelectTrigger>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {SEASON_DIR_OPTIONS.map(opt => (
                  <SelectItem key={opt.value} value={opt.value}>
                    {opt.label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>

          <div className="space-y-1.5">
            <Label className="text-xs">字段分隔符</Label>
            <Select
              value={naming.separator}
              onValueChange={v => update("separator", v)}
            >
              <SelectTrigger>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {SEPARATOR_OPTIONS.map(opt => (
                  <SelectItem key={opt.value} value={opt.value}>
                    {opt.label}（{opt.sample}）
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>

          <div className="space-y-1.5">
            <Label className="text-xs">花絮 / 特典子目录名</Label>
            <Input
              value={naming.extras_dir_name}
              onChange={e => update("extras_dir_name", e.target.value)}
              placeholder="extras"
              className="font-mono"
            />
          </div>
        </div>

        <div className="divide-y divide-border overflow-hidden rounded-xl border border-border bg-secondary/20">
          <div className="flex flex-wrap items-center justify-between gap-3 px-3.5 py-2.5">
            <label className="flex cursor-pointer items-center gap-2.5 text-sm">
              <Switch
                checked={naming.include_tmdb_id}
                onCheckedChange={v => update("include_tmdb_id", v)}
              />
              <div>
                <div className="font-medium text-foreground">作品目录附带 TMDB ID 标签</div>
                <div className="text-xs text-muted-foreground">
                  Lux / Emby / Plex 扫描器均原生识别，彻底避免同名翻拍作品错配
                </div>
              </div>
            </label>
            {naming.include_tmdb_id && (
              <Select
                value={naming.tmdb_id_format}
                onValueChange={v => update("tmdb_id_format", v as TmdbIdFormat)}
              >
                <SelectTrigger className="w-56">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {TMDB_ID_FORMAT_OPTIONS.map(opt => (
                    <SelectItem key={opt.value} value={opt.value}>
                      {opt.label} {opt.sample}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            )}
          </div>

          <label className="flex cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-sm">
            <div>
              <div className="font-medium text-foreground">作品目录附带双语原名</div>
              <div className="text-xs text-muted-foreground">
                当原名与中文标题不同时，自动拼入原名，如 <code className="font-mono">人生切割术 Severance (2022)</code>
              </div>
            </div>
            <Switch
              checked={naming.include_original_title}
              onCheckedChange={v => update("include_original_title", v)}
            />
          </label>

          <label className="flex cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-sm">
            <div>
              <div className="font-medium text-foreground">剧集文件名附带年份</div>
              <div className="text-xs text-muted-foreground">
                开启后输出 <code className="font-mono">人生切割术 (2022) - S02E05...</code>，关闭则输出 <code className="font-mono">人生切割术 - S02E05...</code>
              </div>
            </div>
            <Switch
              checked={naming.tv_filename_include_year}
              onCheckedChange={v => update("tv_filename_include_year", v)}
            />
          </label>
        </div>
      </div>

      {/* 积木模式：电影 & 剧集标签字段构建器 */}
      <div className="space-y-4 rounded-xl border border-border bg-card p-4">
        <div className="space-y-0.5">
          <div className="text-sm font-semibold text-foreground">
            {naming.mode === "template"
              ? "媒体标签集合（供模板变量 {media_tags} 引用）"
              : "文件名媒体参数标签（支持增删与左右调整顺序）"}
          </div>
          <p className="text-xs text-muted-foreground">
            点击下方按钮添加标签，点击已选标签的左右箭头调整先后顺序；未解析到的参数会自动跳过。
          </p>
        </div>

        <NamingRuleBuilder
          title="全局电影文件名标签"
          kind="movie"
          value={naming.movie_fields}
          separator={naming.separator}
          onChange={fields => update("movie_fields", fields)}
        />

        <NamingRuleBuilder
          title="全局剧集文件名标签"
          kind="tv"
          value={naming.tv_fields}
          separator={naming.separator}
          tvIncludeYear={naming.tv_filename_include_year}
          onChange={fields => update("tv_fields", fields)}
        />
      </div>

      {/* 高级模板模式编辑器 */}
      {naming.mode === "template" && (
        <div className="space-y-4 rounded-xl border border-border bg-card p-4">
          <div className="flex items-center gap-2 text-sm font-semibold text-foreground">
            <Code2 className="h-4 w-4 text-primary" />
            自定义路径模板（位于分类目录之下，留空则回退到积木模式）
          </div>

          <div className="space-y-3">
            <div className="space-y-1.5">
              <Label className="text-xs">电影路径模板</Label>
              <Input
                value={naming.movie_template}
                onFocus={() => setActiveTemplateField("movie_template")}
                onChange={e => update("movie_template", e.target.value)}
                placeholder="{title} ({year}) {tmdb_tag}/{title} ({year}) - {media_tags}{ext}"
                className="font-mono text-xs"
              />
            </div>

            <div className="space-y-1.5">
              <Label className="text-xs">剧集正片路径模板</Label>
              <Input
                value={naming.tv_template}
                onFocus={() => setActiveTemplateField("tv_template")}
                onChange={e => update("tv_template", e.target.value)}
                placeholder="{title} ({year}) {tmdb_tag}/{season_dir}/{title} - {episode_code} - {media_tags}{ext}"
                className="font-mono text-xs"
              />
            </div>

            <div className="space-y-1.5">
              <Label className="text-xs">剧集花絮 / 特典路径模板（可选）</Label>
              <Input
                value={naming.tv_extra_template}
                onFocus={() => setActiveTemplateField("tv_extra_template")}
                onChange={e => update("tv_extra_template", e.target.value)}
                placeholder="{title} ({year}) {tmdb_tag}/extras/{title} - {custom}{ext}"
                className="font-mono text-xs"
              />
            </div>
          </div>

          <div className="space-y-2 rounded-lg border border-border bg-secondary/20 p-3">
            <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
              <span className="font-medium text-foreground">
                点击变量插入到当前聚焦模板（
                {activeTemplateField === "movie_template"
                  ? "电影模板"
                  : activeTemplateField === "tv_extra_template"
                    ? "剧集花絮模板"
                    : "剧集正片模板"}
                ）
              </span>
              <span className="text-[11px] text-muted-foreground">
                空括号 <code className="font-mono">()</code> / <code className="font-mono">[]</code> 与多余分隔符会自动清理
              </span>
            </div>
            <div className="flex flex-wrap gap-1.5">
              {TEMPLATE_VARIABLES.filter(
                v => activeTemplateField !== "movie_template" || v.scope === "all",
              ).map(item => (
                <button
                  key={item.token}
                  type="button"
                  title={`${item.label}（示例：${item.example}）`}
                  onClick={() => appendToken(item.token)}
                  className="inline-flex items-center gap-1 rounded-md border border-border bg-card px-2 py-1 text-[11px] transition-colors hover:border-primary/50 hover:text-primary"
                >
                  <code className="font-mono font-semibold">{item.token}</code>
                  <span className="text-muted-foreground">{item.label}</span>
                </button>
              ))}
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
