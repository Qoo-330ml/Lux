import { useState } from "react"
import { ChevronDown, Plus, Save, SlidersHorizontal, Trash2 } from "lucide-react"
import { apiFetch, cn } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import {
  COUNTRY_PRESETS,
  GENRE_PRESETS,
  HDR_PRESETS,
  RESOLUTION_PRESETS,
} from "./constants"
import { ChipToggleGroup } from "./SharedControls"
import type { RuleSetView } from "./types"

type RuleDraft = {
  id: number
  is_default: boolean
  name: string
  priority: number
  kind: string
  countries: string[]
  extraCountries: string
  genres: number[]
  extraGenres: string
  resolutions: string[]
  hdrAllowed: string[]
  excludeDVP5: boolean
  freeOnly: boolean
  excludeHR: boolean
  upgradeEnabled: boolean
}

function buildRuleDraft(r: RuleSetView): RuleDraft {
  const presetCountrySet = new Set(COUNTRY_PRESETS.map(c => c.value))
  const presetGenreSet = new Set(GENRE_PRESETS.map(g => g.value))
  const allCountries = r.scope.origin_countries || []
  const allGenres = r.scope.genre_ids || []
  return {
    id: r.id,
    is_default: r.is_default,
    name: r.name,
    priority: r.priority || 20,
    kind: r.scope.kinds?.[0] || "",
    countries: allCountries.filter(c => presetCountrySet.has(c)),
    extraCountries: allCountries.filter(c => !presetCountrySet.has(c)).join(","),
    genres: allGenres.filter(g => presetGenreSet.has(g)),
    extraGenres: allGenres.filter(g => !presetGenreSet.has(g)).join(","),
    resolutions: r.spec.resolutions || [],
    hdrAllowed: r.spec.hdr_allowed || [],
    excludeDVP5: Boolean(r.spec.exclude_dv_p5 ?? true),
    freeOnly: Boolean(r.spec.free_only ?? false),
    excludeHR: Boolean(r.spec.exclude_hr ?? true),
    upgradeEnabled: Boolean(r.upgrade_enabled ?? true),
  }
}

function emptyNewRuleDraft(): RuleDraft {
  return {
    id: 0,
    is_default: false,
    name: "",
    priority: 20,
    kind: "",
    countries: [],
    extraCountries: "",
    genres: [],
    extraGenres: "",
    resolutions: ["2160p", "1080p"],
    hdrAllowed: ["HDR10", "DV", "SDR"],
    excludeDVP5: true,
    freeOnly: false,
    excludeHR: true,
    upgradeEnabled: true,
  }
}

export function RuleSetsCard({
  rules,
  onRulesChanged,
}: {
  rules: RuleSetView[]
  onRulesChanged: () => Promise<void>
}) {
  const { toast } = useToast()
  const [expandedRuleId, setExpandedRuleId] = useState<number | "new" | null>(null)
  const [ruleDraft, setRuleDraft] = useState<RuleDraft>(emptyNewRuleDraft)
  const [ruleSaving, setRuleSaving] = useState(false)
  const [confirmDeleteId, setConfirmDeleteId] = useState<number>(0)

  const toggleExpandRule = (rule: RuleSetView) => {
    setConfirmDeleteId(0)
    if (expandedRuleId === rule.id) {
      setExpandedRuleId(null)
      return
    }
    setExpandedRuleId(rule.id)
    setRuleDraft(buildRuleDraft(rule))
  }

  const openNewRule = () => {
    setConfirmDeleteId(0)
    setExpandedRuleId("new")
    setRuleDraft(emptyNewRuleDraft())
  }

  const saveRuleDraft = async () => {
    if (!ruleDraft.name.trim()) {
      toast({ variant: "error", text: "请填写规则组名称" })
      return
    }
    setRuleSaving(true)
    try {
      const extraC = ruleDraft.extraCountries.split(",").map(s => s.trim().toUpperCase()).filter(Boolean)
      const countries = Array.from(new Set([...ruleDraft.countries, ...extraC]))
      const extraG = ruleDraft.extraGenres
        .split(",")
        .map(s => Number(s.trim()))
        .filter(n => Number.isFinite(n) && n > 0)
      const genres = Array.from(new Set([...ruleDraft.genres, ...extraG]))

      const scope: RuleSetView["scope"] = {}
      if (ruleDraft.kind) scope.kinds = [ruleDraft.kind]
      if (countries.length > 0) scope.origin_countries = countries
      if (genres.length > 0) scope.genre_ids = genres

      const isEdit = ruleDraft.id > 0
      const url = isEdit ? `/api/subscription-rules/${ruleDraft.id}` : "/api/subscription-rules"
      const method = isEdit ? "PUT" : "POST"

      const res = await apiFetch(url, {
        method,
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          id: isEdit ? ruleDraft.id : undefined,
          name: ruleDraft.name.trim(),
          is_default: ruleDraft.is_default,
          priority: ruleDraft.priority,
          scope,
          spec: {
            resolutions: ruleDraft.resolutions,
            hdr_allowed: ruleDraft.hdrAllowed,
            exclude_dv_p5: ruleDraft.excludeDVP5,
            free_only: ruleDraft.freeOnly,
            exclude_hr: ruleDraft.excludeHR,
          },
          upgrade_enabled: ruleDraft.upgradeEnabled,
          upgrade_ladder: ["resolution", "source"],
        }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "保存规则组失败")
      toast({
        variant: "success",
        text: isEdit ? `已更新规则组「${ruleDraft.name.trim()}」` : `已新建规则组「${ruleDraft.name.trim()}」`,
      })
      setExpandedRuleId(null)
      await onRulesChanged()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err, "保存规则组失败") })
    } finally {
      setRuleSaving(false)
    }
  }

  const deleteRule = async (id: number) => {
    try {
      const res = await apiFetch(`/api/subscription-rules/${id}`, { method: "DELETE" })
      if (!res.ok) throw new Error("删除规则组失败")
      toast({ variant: "success", text: "规则组已删除" })
      setConfirmDeleteId(0)
      if (expandedRuleId === id) setExpandedRuleId(null)
      await onRulesChanged()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err, "删除规则组失败") })
    }
  }

  const renderRuleForm = () => (
    <div className="mt-3 space-y-3 border-t border-border/70 pt-3 text-xs">
      <div className="grid gap-3 sm:grid-cols-2">
        <div className="space-y-1">
          <Label className="text-xs">规则组名称</Label>
          <Input
            placeholder="如：日漫 1080p 专用"
            value={ruleDraft.name}
            onChange={e => setRuleDraft(prev => ({ ...prev, name: e.target.value }))}
          />
        </div>
        <div className="space-y-1">
          <Label className="text-xs">适用类型</Label>
          <select
            className="h-9 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
            value={ruleDraft.kind}
            onChange={e => setRuleDraft(prev => ({ ...prev, kind: e.target.value }))}
          >
            <option value="">不限类型</option>
            <option value="tv">仅剧集 (tv)</option>
            <option value="movie">仅电影 (movie)</option>
          </select>
        </div>
      </div>

      <div className="space-y-1.5">
        <Label className="text-xs">国家 / 地区</Label>
        <ChipToggleGroup
          options={COUNTRY_PRESETS}
          selected={ruleDraft.countries}
          onToggle={c =>
            setRuleDraft(prev => ({
              ...prev,
              countries: prev.countries.includes(c) ? prev.countries.filter(x => x !== c) : [...prev.countries, c],
            }))
          }
        />
      </div>

      <div className="space-y-1.5">
        <Label className="text-xs">TMDB 题材</Label>
        <ChipToggleGroup
          options={GENRE_PRESETS}
          selected={ruleDraft.genres}
          onToggle={g =>
            setRuleDraft(prev => ({
              ...prev,
              genres: prev.genres.includes(g) ? prev.genres.filter(x => x !== g) : [...prev.genres, g],
            }))
          }
        />
      </div>

      <div className="space-y-1.5">
        <Label className="text-xs">允许分辨率</Label>
        <ChipToggleGroup
          options={RESOLUTION_PRESETS.map(v => ({ value: v, label: v }))}
          selected={ruleDraft.resolutions}
          onToggle={r =>
            setRuleDraft(prev => ({
              ...prev,
              resolutions: prev.resolutions.includes(r)
                ? prev.resolutions.filter(x => x !== r)
                : [...prev.resolutions, r],
            }))
          }
        />
      </div>

      <AdvancedSection
        title="高级筛选与 PT 约束"
        summary={`优先级 ${ruleDraft.priority}${ruleDraft.freeOnly ? " · 仅 Free" : ""}${ruleDraft.excludeHR ? " · 排 H&R" : ""}`}
      >
        <div className="space-y-3">
          <div className="grid gap-3 sm:grid-cols-3">
            <div className="space-y-1">
              <Label className="text-xs">匹配优先级</Label>
              <Input
                type="number"
                value={ruleDraft.priority}
                onChange={e => setRuleDraft(prev => ({ ...prev, priority: Number(e.target.value) || 20 }))}
              />
            </div>
            <div className="space-y-1">
              <Label className="text-xs">附加地区代码</Label>
              <Input
                placeholder="如 FR,DE"
                value={ruleDraft.extraCountries}
                onChange={e => setRuleDraft(prev => ({ ...prev, extraCountries: e.target.value }))}
              />
            </div>
            <div className="space-y-1">
              <Label className="text-xs">附加题材 ID</Label>
              <Input
                placeholder="如 10765"
                value={ruleDraft.extraGenres}
                onChange={e => setRuleDraft(prev => ({ ...prev, extraGenres: e.target.value }))}
              />
            </div>
          </div>
          <div className="space-y-1.5">
            <Label className="text-xs">HDR 白名单</Label>
            <ChipToggleGroup
              options={HDR_PRESETS.map(v => ({ value: v, label: v }))}
              selected={ruleDraft.hdrAllowed}
              onToggle={h =>
                setRuleDraft(prev => ({
                  ...prev,
                  hdrAllowed: prev.hdrAllowed.includes(h)
                    ? prev.hdrAllowed.filter(x => x !== h)
                    : [...prev.hdrAllowed, h],
                }))
              }
            />
          </div>
          <div className="flex flex-wrap items-center gap-5 pt-0.5">
            <label className="flex items-center gap-1.5">
              <Switch checked={ruleDraft.excludeDVP5} onCheckedChange={v => setRuleDraft(prev => ({ ...prev, excludeDVP5: v }))} />
              <span>排除 DV P5</span>
            </label>
            <label className="flex items-center gap-1.5">
              <Switch checked={ruleDraft.freeOnly} onCheckedChange={v => setRuleDraft(prev => ({ ...prev, freeOnly: v }))} />
              <span>PT 仅 Free</span>
            </label>
            <label className="flex items-center gap-1.5">
              <Switch checked={ruleDraft.excludeHR} onCheckedChange={v => setRuleDraft(prev => ({ ...prev, excludeHR: v }))} />
              <span>排除 H&amp;R</span>
            </label>
          </div>
        </div>
      </AdvancedSection>

      <div className="flex justify-end gap-2 pt-1">
        <Button type="button" size="xs" variant="outline" onClick={() => setExpandedRuleId(null)}>
          取消
        </Button>
        <Button type="button" size="xs" onClick={() => void saveRuleDraft()} disabled={ruleSaving}>
          <Save className="h-3.5 w-3.5" />
          {ruleSaving ? "保存中..." : "保存规则组"}
        </Button>
      </div>
    </div>
  )

  return (
    <Card className="lg:col-span-7">
      <CardHeader className="pb-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div>
            <CardTitle className="flex items-center gap-1.5 text-sm font-semibold">
              <SlidersHorizontal className="h-4 w-4 text-primary" />
              适用范围规则组（{rules.length}）
            </CardTitle>
            <CardDescription className="text-xs">
              点击任意规则组即可原地展开编辑，支持标签点选国家与 TMDB 题材
            </CardDescription>
          </div>
          <Button size="xs" onClick={openNewRule}>
            <Plus className="h-3.5 w-3.5" />
            新建规则组
          </Button>
        </div>
      </CardHeader>
      <CardContent className="space-y-2.5 text-xs">
        {expandedRuleId === "new" && (
          <div className="rounded-xl border border-primary/50 bg-primary/[0.04] p-3">
            <div className="font-semibold text-foreground">新建规则组</div>
            {renderRuleForm()}
          </div>
        )}

        {rules.map(r => {
          const isOpen = expandedRuleId === r.id
          const genreLabels = (r.scope.genre_ids || []).map(id => {
            const found = GENRE_PRESETS.find(g => g.value === id)
            return found ? found.label : `#${id}`
          })
          return (
            <div
              key={r.id}
              className={cn(
                "rounded-xl border p-3 transition-colors",
                isOpen ? "border-primary/50 bg-primary/[0.03]" : "border-border bg-card/60",
              )}
            >
              <div className="flex flex-wrap items-start justify-between gap-2">
                <button
                  type="button"
                  onClick={() => toggleExpandRule(r)}
                  className="min-w-0 flex-1 text-left cursor-pointer"
                >
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="break-words font-semibold text-foreground">{r.name}</span>
                    {r.is_default && <Badge variant="teal" className="text-[10px]">默认兜底</Badge>}
                    <Badge variant="outline" className="text-[10px]">优先级 {r.priority}</Badge>
                  </div>
                  {!isOpen && (
                    <div className="mt-1 text-[11px] text-muted-foreground">
                      {r.scope.kinds?.join("/") || "不限类型"} · {r.scope.origin_countries?.join("/") || "不限地区"} ·{" "}
                      {genreLabels.join("/") || "不限题材"} · {r.spec.resolutions?.join("/") || "不限分辨率"}
                    </div>
                  )}
                </button>

                <div className="ml-auto flex shrink-0 items-center gap-1">
                  {!r.is_default &&
                    (confirmDeleteId === r.id ? (
                      <div className="flex items-center gap-1">
                        <Button size="xs" variant="destructive" onClick={() => void deleteRule(r.id)}>
                          确认删除
                        </Button>
                        <Button size="xs" variant="ghost" onClick={() => setConfirmDeleteId(0)}>
                          取消
                        </Button>
                      </div>
                    ) : (
                      <Button
                        variant="ghost"
                        size="icon-sm"
                        className="h-7 w-7 text-rose-500"
                        title="删除规则组"
                        onClick={() => setConfirmDeleteId(r.id)}
                      >
                        <Trash2 className="h-3.5 w-3.5" />
                      </Button>
                    ))}
                  <Button variant="ghost" size="xs" onClick={() => toggleExpandRule(r)}>
                    {isOpen ? "收起" : "编辑"}
                    <ChevronDown className={cn("h-3.5 w-3.5 transition-transform", isOpen && "rotate-180")} />
                  </Button>
                </div>
              </div>
              {isOpen && renderRuleForm()}
            </div>
          )
        })}
      </CardContent>
    </Card>
  )
}
