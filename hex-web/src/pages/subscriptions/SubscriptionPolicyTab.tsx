import { useEffect, useMemo, useState } from "react"
import { Save } from "lucide-react"
import { cn } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import {
  DEFAULT_SMART_POLICY,
  LANGUAGE_PRESETS,
  buildSourceIdsPayload,
  formatDefaultStorageOptionText,
  formatStorageOptionLabel,
  parseWaitHoursInput,
  resolveDefaultStorageOption,
  resolveSelectedSourceIds,
  resolveStorageOption,
} from "./constants"
import { SeasonChipsPicker, SourceChipsPicker } from "./SharedControls"
import type {
  PrepareSeasonSummary,
  PrepareSourceOption,
  RuleSetView,
  SmartMemoryView,
  SmartPolicy,
  StorageOption,
  SubscriptionDetail,
} from "./types"

type SubscriptionPolicyTabProps = {
  detail: SubscriptionDetail
  rules: RuleSetView[]
  storages: StorageOption[]
  defaultStorageId?: string
  availableSources: PrepareSourceOption[]
  globalSourceOrder?: string[]
  memory: SmartMemoryView | null
  savingPolicy: boolean
  onSavePolicy: (subId: number, payload: Record<string, unknown>) => Promise<void>
}

export function SubscriptionPolicyTab({
  detail,
  rules,
  storages,
  defaultStorageId,
  availableSources,
  globalSourceOrder = [],
  memory,
  savingPolicy,
  onSavePolicy,
}: SubscriptionPolicyTabProps) {
  const [editMode, setEditMode] = useState<"smart" | "rule">("smart")
  const [editRuleId, setEditRuleId] = useState<number>(0)
  const [editSmartPolicy, setEditSmartPolicy] = useState<SmartPolicy>(DEFAULT_SMART_POLICY)
  const [editLangInput, setEditLangInput] = useState("zh")
  const [editSeasons, setEditSeasons] = useState<number[]>([])
  const [editFollowFuture, setEditFollowFuture] = useState(true)
  const [editUpgrade, setEditUpgrade] = useState(true)
  const [editStorageId, setEditStorageId] = useState("")
  const [editSourceIds, setEditSourceIds] = useState<string[]>([])

  useEffect(() => {
    setEditMode(detail.selection_mode === "rule" ? "rule" : "smart")
    setEditRuleId(detail.rule_set_id || (rules[0]?.id ?? 0))
    const basePol: SmartPolicy = {
      ...DEFAULT_SMART_POLICY,
      ...(memory?.defaults || {}),
      ...(detail.smart_policy || {}),
      allow_upgrade: detail.upgrade_enabled,
    }
    setEditSmartPolicy(basePol)
    const langs = basePol.watchable_languages && basePol.watchable_languages.length > 0
      ? basePol.watchable_languages
      : ["zh"]
    setEditLangInput(langs.join(","))
    setEditSeasons(Array.isArray(detail.seasons) ? [...detail.seasons].sort((a, b) => a - b) : [])
    setEditFollowFuture(Boolean(detail.follow_future))
    setEditUpgrade(Boolean(detail.upgrade_enabled))
    const rawStorageId = (detail.target_storage_id || "").trim()
    const matchedStorage = resolveStorageOption(storages, rawStorageId)
    setEditStorageId(matchedStorage?.id || rawStorageId)
    setEditSourceIds(resolveSelectedSourceIds(availableSources, detail.source_ids, globalSourceOrder))
  }, [detail, memory, rules, storages, availableSources, globalSourceOrder])

  const availableSeasons = useMemo<PrepareSeasonSummary[]>(() => {
    if (detail.kind !== "tv") return []
    if (detail.available_seasons && detail.available_seasons.length > 0) {
      return detail.available_seasons
    }
    const seasonSet = new Map<number, PrepareSeasonSummary>()
    for (const sn of detail.seasons || []) {
      if (sn >= 0) {
        seasonSet.set(sn, {
          season_number: sn,
          name: sn === 0 ? "特别篇" : `第 ${sn} 季`,
          episode_count: 0,
          aired_count: 0,
          emby_owned: 0,
        })
      }
    }
    for (const w of detail.wanted_items || []) {
      if (w.season_number < 0) continue
      const existing = seasonSet.get(w.season_number) || {
        season_number: w.season_number,
        name: w.season_number === 0 ? "特别篇" : `第 ${w.season_number} 季`,
        episode_count: 0,
        aired_count: 0,
        emby_owned: 0,
      }
      existing.episode_count += 1
      if (w.emby_synced) existing.emby_owned += 1
      seasonSet.set(w.season_number, existing)
    }
    return Array.from(seasonSet.values()).sort((a, b) => a.season_number - b.season_number)
  }, [detail])

  const defaultStorage = useMemo(
    () => resolveDefaultStorageOption(storages, defaultStorageId),
    [storages, defaultStorageId]
  )
  const unmatchedEditStorage = Boolean(editStorageId && !resolveStorageOption(storages, editStorageId))
  const noSourceSelected = availableSources.length > 0 && editSourceIds.length === 0

  const handleSaveInlinePolicy = async () => {
    if (noSourceSelected) return
    const langs = editLangInput.split(",").map(s => s.trim()).filter(Boolean)
    const payload: Record<string, unknown> = {
      selection_mode: editMode,
      target_storage_id: editStorageId,
      upgrade_enabled: editUpgrade,
    }
    if (availableSources.length > 0) {
      payload.source_ids = buildSourceIdsPayload(availableSources, editSourceIds, globalSourceOrder)
    }
    if (editMode === "rule") {
      if (editRuleId > 0) payload.rule_set_id = editRuleId
    } else {
      payload.smart_policy = {
        ...editSmartPolicy,
        allow_upgrade: editUpgrade,
        watchable_languages: langs.length > 0 ? langs : ["zh"],
      }
    }
    if (detail.kind === "tv") {
      payload.seasons = editSeasons
      payload.follow_future = editFollowFuture
    }
    await onSavePolicy(detail.id, payload)
  }

  const editLangList = editLangInput.split(",").map(s => s.trim()).filter(Boolean)

  const toggleEditLang = (lang: string) => {
    const next = editLangList.includes(lang)
      ? editLangList.filter(l => l !== lang)
      : [...editLangList, lang]
    setEditLangInput(next.length > 0 ? next.join(",") : "zh")
  }

  const storageSelect = (
    <div className="space-y-1.5">
      <Label className="text-xs">目标云盘实例</Label>
      <select
        className="h-9 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
        value={editStorageId}
        onChange={e => setEditStorageId(e.target.value)}
      >
        <option value="">{formatDefaultStorageOptionText(storages, defaultStorageId)}</option>
        {unmatchedEditStorage && (
          <option value={editStorageId}>{editStorageId}（已停用或未匹配）</option>
        )}
        {storages.map(st => (
          <option key={st.id} value={st.id}>
            {formatStorageOptionLabel(st, st.id === defaultStorage?.id)}
          </option>
        ))}
      </select>
    </div>
  )

  return (
    <div className="space-y-4 rounded-xl border border-border bg-card p-3.5 shadow-[var(--hg-shadow-card)]">
      <div>
        <h3 className="font-semibold text-foreground">订阅策略与订阅源</h3>
        <p className="mt-0.5 text-[11px] text-muted-foreground">
          在侧栏内直接修改后点击保存，系统将即时重新对账并刷新等待中工单
        </p>
      </div>

      <div className="grid gap-3 sm:grid-cols-2">
        <div className="space-y-1.5">
          <Label className="text-xs">选片模式</Label>
          <select
            className="h-9 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
            value={editMode}
            onChange={e => setEditMode(e.target.value as "smart" | "rule")}
          >
            <option value="smart">智能选择（防生肉 + 同季跟组 + 等待预算）</option>
            <option value="rule">适用范围规则组</option>
          </select>
        </div>

        {editMode === "rule" ? (
          <div className="space-y-1.5">
            <Label className="text-xs">规则组</Label>
            <select
              className="h-9 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
              value={editRuleId}
              onChange={e => setEditRuleId(Number(e.target.value))}
            >
              {rules.map(r => (
                <option key={r.id} value={r.id}>
                  {r.name}
                </option>
              ))}
            </select>
          </div>
        ) : (
          storageSelect
        )}
      </div>

      {editMode === "rule" && storageSelect}

      {editMode === "smart" && (
        <div className="space-y-3 rounded-xl border border-border/70 bg-muted/20 p-3">
          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1">
              <Label className="text-xs">目标分辨率</Label>
              <select
                className="h-9 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
                value={editSmartPolicy.target_resolution}
                onChange={e => setEditSmartPolicy(prev => ({ ...prev, target_resolution: e.target.value }))}
              >
                <option value="2160p">2160p (4K)</option>
                <option value="1080p">1080p</option>
              </select>
            </div>
            <div className="space-y-1">
              <Label className="text-xs">目标片源</Label>
              <select
                className="h-9 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
                value={editSmartPolicy.target_source}
                onChange={e => setEditSmartPolicy(prev => ({ ...prev, target_source: e.target.value }))}
              >
                <option value="web-dl">WEB-DL</option>
                <option value="blu-ray">Blu-Ray</option>
                <option value="remux">REMUX</option>
              </select>
            </div>
            <div className="space-y-1">
              <Label className="text-xs">
                {detail.kind === "movie" ? "电影等待预算（小时，0 = 不等待）" : "剧集等待预算（小时，0 = 不等待）"}
              </Label>
              <Input
                type="number"
                min={0}
                value={detail.kind === "movie" ? editSmartPolicy.movie_wait_hours : editSmartPolicy.episode_wait_hours}
                onChange={e => {
                  const v = parseWaitHoursInput(e.target.value)
                  setEditSmartPolicy(prev =>
                    detail.kind === "movie"
                      ? { ...prev, movie_wait_hours: v }
                      : { ...prev, episode_wait_hours: v }
                  )
                }}
              />
            </div>
            <div className="space-y-1">
              <Label className="text-xs">看得懂的语言</Label>
              <div className="flex flex-wrap gap-1 pt-0.5">
                {LANGUAGE_PRESETS.map(l => {
                  const active = editLangList.includes(l.value)
                  return (
                    <button
                      key={l.value}
                      type="button"
                      onClick={() => toggleEditLang(l.value)}
                      className={cn(
                        "rounded-full border px-2 py-0.5 text-[10.5px] font-medium cursor-pointer",
                        active
                          ? "border-primary bg-primary/12 text-primary"
                          : "border-border bg-background text-muted-foreground"
                      )}
                    >
                      {l.label}
                    </button>
                  )
                })}
              </div>
              <Input
                className="h-7.5 text-[11px]"
                placeholder="逗号分隔，如 zh,en"
                value={editLangInput}
                onChange={e => setEditLangInput(e.target.value)}
              />
            </div>
          </div>
          <div className="flex flex-wrap items-center gap-5 pt-0.5">
            <label className="flex items-center gap-2">
              <Switch
                checked={editSmartPolicy.exclude_dv_p5}
                onCheckedChange={v => setEditSmartPolicy(prev => ({ ...prev, exclude_dv_p5: v }))}
              />
              <span>排除 DV P5</span>
            </label>
            <label className="flex items-center gap-2">
              <Switch
                checked={editSmartPolicy.strict_resolution}
                onCheckedChange={v => setEditSmartPolicy(prev => ({ ...prev, strict_resolution: v }))}
              />
              <span>严格匹配目标分辨率</span>
            </label>
          </div>
        </div>
      )}

      {detail.kind === "tv" && availableSeasons.length > 0 && (
        <SeasonChipsPicker
          seasons={availableSeasons}
          selected={editSeasons}
          onChange={setEditSeasons}
          label="追踪季数（修改后按 diff 增删范围，已入库集不会丢失）"
        />
      )}

      <div className="flex flex-wrap items-center gap-6 pt-1">
        {detail.kind === "tv" && (
          <label className="flex items-center gap-2">
            <Switch checked={editFollowFuture} onCheckedChange={setEditFollowFuture} />
            <span>持续追新季 / 未来播出集</span>
          </label>
        )}
        <label className="flex items-center gap-2">
          <Switch checked={editUpgrade} onCheckedChange={setEditUpgrade} />
          <span>允许无痛洗版（旧文件进延迟回收站）</span>
        </label>
      </div>

      <SourceChipsPicker
        sources={availableSources}
        selected={editSourceIds}
        onChange={setEditSourceIds}
        globalSourceOrder={globalSourceOrder}
        label="订阅源与优先级"
      />

      <div className="flex justify-end border-t border-border pt-3">
        <Button size="sm" onClick={() => void handleSaveInlinePolicy()} disabled={savingPolicy || noSourceSelected}>
          <Save className="h-3.5 w-3.5" />
          {savingPolicy ? "保存对账中..." : "保存配置并立即对账"}
        </Button>
      </div>
    </div>
  )
}
