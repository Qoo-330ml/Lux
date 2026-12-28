import { useEffect, useRef, useState } from "react"
import { Zap } from "lucide-react"
import { cn, isEmbeddedInLux } from "@/lib/utils"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import {
  DEFAULT_SMART_POLICY,
  buildSourceIdsPayload,
  formatDefaultStorageOptionText,
  formatStorageIdentity,
  formatStorageOptionLabel,
  parseWaitHoursInput,
  resolveDefaultStorageOption,
  resolveStorageOption,
  sortSubscriptionSources,
} from "./constants"
import { SeasonChipsPicker, SourceChipsPicker } from "./SharedControls"
import type {
  PrepareSourceOption,
  PrepareSubscriptionResult,
  RuleSetView,
  SmartPolicy,
  StorageOption,
} from "./types"

type Props = {
  open: boolean
  onOpenChange: (open: boolean) => void
  preparing: boolean
  prepareData: PrepareSubscriptionResult | null
  rules: RuleSetView[]
  storages: StorageOption[]
  availableSources?: PrepareSourceOption[]
  globalSourceOrder?: string[]
  submitting: boolean
  onSubmit: (payload: {
    selection_mode: "smart" | "rule"
    rule_set_id?: number
    smart_policy?: SmartPolicy
    seasons?: number[]
    follow_future: boolean
    target_storage_id: string
    source_ids: string[]
    upgrade_enabled: boolean
    searchImmediately: boolean
  }) => Promise<void>
}

export default function PrepareSubscriptionDialog({
  open,
  onOpenChange,
  preparing,
  prepareData,
  rules,
  storages,
  availableSources = [],
  globalSourceOrder = [],
  submitting,
  onSubmit,
}: Props) {
  const [mode, setMode] = useState<"smart" | "rule">("smart")
  const [ruleId, setRuleId] = useState<number>(0)
  const [smartPolicy, setSmartPolicy] = useState<SmartPolicy>(DEFAULT_SMART_POLICY)
  const [seasons, setSeasons] = useState<number[]>([])
  const [followFuture, setFollowFuture] = useState(true)
  const [upgradeEnabled, setUpgradeEnabled] = useState(true)
  const [storageId, setStorageId] = useState("")
  const [selectedSourceIds, setSelectedSourceIds] = useState<string[]>([])
  const [submittingAction, setSubmittingAction] = useState<"create_only" | "create_and_search" | null>(null)
  const initializedKeyRef = useRef("")

  useEffect(() => {
    if (!submitting || !open) {
      setSubmittingAction(null)
    }
  }, [submitting, open])

  const effectiveSources = prepareData?.available_sources ?? availableSources
  const effectiveGlobalOrder =
    prepareData?.global_source_order && prepareData.global_source_order.length > 0
      ? prepareData.global_source_order
      : globalSourceOrder
  const defaultStorage = resolveDefaultStorageOption(storages, prepareData?.default_storage_id)

  useEffect(() => {
    if (!open || !prepareData) {
      initializedKeyRef.current = ""
      return
    }
    const key = `${prepareData.kind}:${prepareData.tmdb_id}`
    if (initializedKeyRef.current === key) return
    initializedKeyRef.current = key
    setMode("smart")
    setRuleId(prepareData.matched_rule_set_id || (rules[0]?.id ?? 0))
    setSmartPolicy({
      ...DEFAULT_SMART_POLICY,
      ...(prepareData.smart_policy || {}),
    })
    // 第 0 季（特别篇 / Specials）默认不自动勾选，供用户按需手动点选
    setSeasons(prepareData.seasons.map(s => s.season_number).filter(n => n > 0))
    setFollowFuture(prepareData.kind === "tv")
    setUpgradeEnabled(prepareData.smart_policy?.allow_upgrade ?? true)
    const resolvedDefault = resolveDefaultStorageOption(storages, prepareData.default_storage_id)
    setStorageId(resolvedDefault?.id || "")
    const sourcesForInit = prepareData.available_sources ?? availableSources
    const orderForInit =
      prepareData.global_source_order && prepareData.global_source_order.length > 0
        ? prepareData.global_source_order
        : globalSourceOrder
    setSelectedSourceIds(sortSubscriptionSources(sourcesForInit, orderForInit).map(src => src.id))
  }, [open, prepareData, rules, storages, availableSources, globalSourceOrder])

  const waitHours = prepareData?.kind === "movie" ? smartPolicy.movie_wait_hours : smartPolicy.episode_wait_hours
  const waitPresets = prepareData?.kind === "movie" ? [0, 6, 12] : [0, 4, 8]
  const noSourceSelected = effectiveSources.length > 0 && selectedSourceIds.length === 0
  const selectedStorage = storageId ? resolveStorageOption(storages, storageId) : undefined

  const triggerSubmit = (searchImmediately: boolean) => {
    if (!prepareData || noSourceSelected || submitting) return
    setSubmittingAction(searchImmediately ? "create_and_search" : "create_only")
    void onSubmit({
      selection_mode: mode,
      rule_set_id: mode === "rule" && ruleId > 0 ? ruleId : undefined,
      smart_policy: mode === "smart" ? { ...smartPolicy, allow_upgrade: upgradeEnabled } : undefined,
      seasons: prepareData.kind === "tv" ? seasons : undefined,
      follow_future: prepareData.kind === "tv" ? followFuture : false,
      target_storage_id: storageId,
      source_ids: buildSourceIdsPayload(effectiveSources, selectedSourceIds, effectiveGlobalOrder),
      upgrade_enabled: upgradeEnabled,
      searchImmediately,
    })
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{prepareData ? `新建订阅预检：${prepareData.title}` : isEmbeddedInLux() ? "正在预检 TMDB 与媒体库..." : "正在预检 TMDB 与 Emby 影子库..."}</DialogTitle>
          <DialogDescription>
            建单时即可微调清晰度、等待预算与追踪季数，并支持创建后立即搜源
          </DialogDescription>
        </DialogHeader>

        {preparing || !prepareData ? (
          <div className="py-8 text-center text-xs text-muted-foreground">{isEmbeddedInLux() ? "正在拉取季集与媒体库对账信息..." : "正在拉取季集与 Emby 对账信息..."}</div>
        ) : (
          <div className="space-y-4 text-xs">
            <div className="rounded-xl border border-emerald-500/30 bg-emerald-500/10 p-3">
              <div className="font-medium text-foreground">
                {prepareData.emby_owned_total > 0
                  ? `${isEmbeddedInLux() ? "媒体库" : "Emby 影子库"}已有 ${prepareData.emby_owned_total} 集，建单后自动跳过`
                  : "已自动匹配最佳默认策略"}
              </div>
              <p className="mt-1 text-muted-foreground">{prepareData.smart_explanation}</p>
            </div>

            {prepareData.kind === "tv" && prepareData.seasons.length > 0 && (
              <SeasonChipsPicker
                seasons={prepareData.seasons}
                selected={seasons}
                onChange={setSeasons}
                label="追踪季数"
              />
            )}

            <SourceChipsPicker
              sources={effectiveSources}
              selected={selectedSourceIds}
              onChange={setSelectedSourceIds}
              globalSourceOrder={effectiveGlobalOrder}
              label="订阅源与优先级"
            />

            <div className="space-y-1.5">
              <div className="flex items-center justify-between gap-2">
                <Label className="text-xs">目标云盘实例</Label>
                {selectedStorage && selectedStorage.id === defaultStorage?.id && (
                  <span className="text-[10.5px] text-muted-foreground">当前为默认入云账号</span>
                )}
              </div>
              <select
                className="h-9 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
                value={storageId}
                onChange={e => setStorageId(e.target.value)}
              >
                <option value="">{formatDefaultStorageOptionText(storages, prepareData.default_storage_id)}</option>
                {storages.map(st => (
                  <option key={st.id} value={st.id}>
                    {formatStorageOptionLabel(st, st.id === defaultStorage?.id)}
                  </option>
                ))}
              </select>
              {storageId === "" && defaultStorage && (
                <p className="text-[11px] text-muted-foreground">
                  跟随系统默认将入云至：{formatStorageIdentity(defaultStorage)}
                </p>
              )}
            </div>

            <div className="flex flex-wrap items-center gap-6">
              {prepareData.kind === "tv" && (
                <label className="flex items-center gap-2">
                  <Switch checked={followFuture} onCheckedChange={setFollowFuture} />
                  <span>持续追新季 / 未来集</span>
                </label>
              )}
              <label className="flex items-center gap-2">
                <Switch checked={upgradeEnabled} onCheckedChange={setUpgradeEnabled} />
                <span>允许自动洗版</span>
              </label>
            </div>

            <AdvancedSection
              title="选片策略"
              summary={
                mode === "smart"
                  ? `智能 · ${smartPolicy.target_resolution} · ${smartPolicy.target_source.toUpperCase()} · 等 ${waitHours}h`
                  : `规则组 · ${rules.find(r => r.id === ruleId)?.name || "自定义"}`
              }
            >
              <div className="space-y-3">
                <div className="grid gap-3 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label className="text-xs">选片模式</Label>
                    <select
                      className="h-9 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
                      value={mode}
                      onChange={e => setMode(e.target.value as "smart" | "rule")}
                    >
                      <option value="smart">智能选择（防生肉 + 等待预算）</option>
                      <option value="rule">适用范围规则组</option>
                    </select>
                  </div>
                  {mode === "rule" && (
                    <div className="space-y-1.5">
                      <Label className="text-xs">规则组</Label>
                      <select
                        className="h-9 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
                        value={ruleId}
                        onChange={e => setRuleId(Number(e.target.value))}
                      >
                        {rules.map(r => (
                          <option key={r.id} value={r.id}>
                            {r.name} {r.id === prepareData.matched_rule_set_id ? "（命中）" : ""}
                          </option>
                        ))}
                      </select>
                    </div>
                  )}
                </div>

                {mode === "smart" && (
                  <div className="space-y-3 rounded-xl border border-border/70 bg-background/60 p-3">
                    <div className="grid gap-3 sm:grid-cols-2">
                      <div className="space-y-1.5">
                        <Label className="text-xs">目标分辨率</Label>
                        <div className="flex flex-wrap gap-1.5">
                          {[
                            { value: "2160p", label: "2160p (4K)" },
                            { value: "1080p", label: "1080p" },
                          ].map(opt => (
                            <button
                              key={opt.value}
                              type="button"
                              onClick={() => setSmartPolicy(prev => ({ ...prev, target_resolution: opt.value }))}
                              className={cn(
                                "rounded-full border px-2.5 py-1 text-[11px] font-medium transition-colors cursor-pointer",
                                smartPolicy.target_resolution === opt.value
                                  ? "border-primary bg-primary/12 text-primary"
                                  : "border-border bg-background text-muted-foreground hover:border-primary/40"
                              )}
                            >
                              {opt.label}
                            </button>
                          ))}
                        </div>
                      </div>
                      <div className="space-y-1.5">
                        <Label className="text-xs">目标片源</Label>
                        <select
                          className="h-8.5 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
                          value={smartPolicy.target_source}
                          onChange={e => setSmartPolicy(prev => ({ ...prev, target_source: e.target.value }))}
                        >
                          <option value="web-dl">WEB-DL</option>
                          <option value="blu-ray">Blu-Ray</option>
                          <option value="remux">REMUX</option>
                        </select>
                      </div>
                    </div>
                    <div className="grid gap-3 sm:grid-cols-2">
                      <div className="space-y-1.5">
                        <Label className="text-xs">
                          {prepareData.kind === "movie" ? "电影等待预算（小时）" : "新集等待预算（小时）"}
                        </Label>
                        <div className="flex flex-wrap items-center gap-1.5">
                          {waitPresets.map(h => (
                            <button
                              key={h}
                              type="button"
                              onClick={() =>
                                setSmartPolicy(prev =>
                                  prepareData.kind === "movie"
                                    ? { ...prev, movie_wait_hours: h }
                                    : { ...prev, episode_wait_hours: h }
                                )
                              }
                              className={cn(
                                "rounded-full border px-2.5 py-1 text-[11px] font-medium transition-colors cursor-pointer",
                                waitHours === h
                                  ? "border-primary bg-primary/12 text-primary"
                                  : "border-border bg-background text-muted-foreground hover:border-primary/40"
                              )}
                            >
                              {h === 0 ? "0h" : `${h}h`}
                            </button>
                          ))}
                          <Input
                            type="number"
                            min={0}
                            className="h-8 w-20 px-2 py-1 text-center text-xs font-mono"
                            value={waitHours}
                            onChange={e => {
                              const v = parseWaitHoursInput(e.target.value)
                              setSmartPolicy(prev =>
                                prepareData.kind === "movie"
                                  ? { ...prev, movie_wait_hours: v }
                                  : { ...prev, episode_wait_hours: v }
                              )
                            }}
                          />
                        </div>
                      </div>
                      <div className="flex items-end pb-1">
                        <label className="flex items-center gap-2">
                          <Switch
                            checked={smartPolicy.exclude_dv_p5}
                            onCheckedChange={v => setSmartPolicy(prev => ({ ...prev, exclude_dv_p5: v }))}
                          />
                          <span>排除 DV P5</span>
                        </label>
                      </div>
                    </div>
                  </div>
                )}
              </div>
            </AdvancedSection>
          </div>
        )}

        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={submitting}>取消</Button>
          <Button
            variant="secondary"
            onClick={() => triggerSubmit(false)}
            disabled={preparing || !prepareData || submitting || noSourceSelected}
          >
            {submitting && submittingAction === "create_only" ? "创建中..." : "仅创建订阅"}
          </Button>
          <Button
            onClick={() => triggerSubmit(true)}
            disabled={preparing || !prepareData || submitting || noSourceSelected}
          >
            <Zap className="h-3.5 w-3.5" />
            {submitting && submittingAction === "create_and_search" ? "创建中..." : "创建并立即搜源"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
