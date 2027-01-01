import { useCallback, useEffect, useState } from "react"
import { FolderTree, RefreshCw, Sparkles } from "lucide-react"
import { AutoSaveStatus } from "@/components/AutoSaveStatus"
import { Button } from "@/components/ui/button"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { useAutoSave } from "@/lib/autoSave"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { apiFetch } from "@/lib/utils"
import CategoryRulesEditor from "./rules/CategoryRulesEditor"
import NamingRulesEditor from "./rules/NamingRulesEditor"
import RulePreviewSimulator from "./rules/RulePreviewSimulator"
import {
  defaultNamingPolicy,
  normalizeCategoryRule,
  normalizeNamingPolicy,
  parseCategoryPolicy,
  serializeCategoryPolicy,
  type CategoryPreset,
  type CategoryRule,
  type NamingPolicyConfig,
  type NamingPreset,
  type RulesPresetsResponse,
} from "./rules/types"

interface RulesDraftState {
  movie: CategoryRule[]
  tv: CategoryRule[]
  naming: NamingPolicyConfig
}

export default function RulesPage({ embedded = false }: { embedded?: boolean } = {}) {
  const { toast } = useToast()
  const [rawConfig, setRawConfig] = useState<Record<string, unknown> | null>(null)
  const [draft, setDraft] = useState<RulesDraftState | null>(null)
  const [loaded, setLoaded] = useState(false)
  const [resetKey, setResetKey] = useState(0)
  const [activeTab, setActiveTab] = useState<"category" | "naming">("category")
  const [mediaTab, setMediaTab] = useState<"tv" | "movie">("tv")
  const [categoryPresets, setCategoryPresets] = useState<CategoryPreset[]>([])
  const [namingPresets, setNamingPresets] = useState<NamingPreset[]>([])

  const showMsg = useCallback(
    (variant: "success" | "error", text: string) => {
      toast({ text, variant })
    },
    [toast],
  )

  const loadAll = useCallback(async () => {
    try {
      const [cfgRes, presetsRes] = await Promise.all([
        apiFetch("/api/config"),
        apiFetch("/api/organizer/rules/presets"),
      ])
      const cfgJson = await cfgRes.json().catch(() => ({}))
      if (!cfgRes.ok || !cfgJson?.data) {
        throw new Error(cfgJson?.error || "加载分类与命名配置失败")
      }
      const dataObj = cfgJson.data as Record<string, unknown>
      const orgObj =
        typeof dataObj.organizer === "object" && dataObj.organizer !== null
          ? (dataObj.organizer as Record<string, unknown>)
          : {}
      setRawConfig(dataObj)
      setDraft({
        movie: parseCategoryPolicy(dataObj.movie),
        tv: parseCategoryPolicy(dataObj.tv),
        naming: normalizeNamingPolicy(orgObj.naming),
      })
      setResetKey(prev => prev + 1)
      setLoaded(true)

      if (presetsRes.ok) {
        const presetsJson = (await presetsRes.json().catch(() => ({}))) as Partial<RulesPresetsResponse>
        if (Array.isArray(presetsJson.category_presets)) {
          setCategoryPresets(
            presetsJson.category_presets.map(preset => ({
              ...preset,
              movie: Array.isArray(preset.movie) ? preset.movie.map(r => normalizeCategoryRule(r)) : [],
              tv: Array.isArray(preset.tv) ? preset.tv.map(r => normalizeCategoryRule(r)) : [],
            })),
          )
        }
        if (Array.isArray(presetsJson.naming_presets)) {
          setNamingPresets(
            presetsJson.naming_presets.map(preset => ({
              ...preset,
              naming: normalizeNamingPolicy(preset.naming),
            })),
          )
        }
      }
    } catch (err) {
      showMsg("error", getErrorMessage(err, "加载配置失败"))
    }
  }, [showMsg])

  useEffect(() => {
    void loadAll()
  }, [loadAll])

  const persistDraft = useCallback(
    async (next: RulesDraftState) => {
      if (!rawConfig) return
      const prevOrg =
        typeof rawConfig.organizer === "object" && rawConfig.organizer !== null
          ? (rawConfig.organizer as Record<string, unknown>)
          : {}
      const payload = {
        ...rawConfig,
        movie: serializeCategoryPolicy(next.movie),
        tv: serializeCategoryPolicy(next.tv),
        organizer: {
          ...prevOrg,
          naming: next.naming,
        },
      }
      const res = await apiFetch("/api/config", {
        method: "PUT",
        body: JSON.stringify({ data: payload }),
      })
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json?.error || "保存分类与命名规则失败")
      }
      if (json?.data && typeof json.data === "object") {
        setRawConfig(json.data as Record<string, unknown>)
      } else {
        setRawConfig(payload)
      }
      if (json?.reload_error) {
        showMsg("error", `配置已保存，但热加载失败: ${json.reload_error}`)
      }
    },
    [rawConfig, showMsg],
  )

  const autoSaveStatus = useAutoSave(
    draft,
    async value => {
      if (value) await persistDraft(value)
    },
    {
      enabled: loaded,
      resetKey,
      onError: err => showMsg("error", getErrorMessage(err, "自动保存失败")),
    },
  )

  if (!draft) {
    return (
      <div className="space-y-4">
        <div className="h-12 animate-pulse rounded-xl bg-muted" />
        <div className="h-64 animate-pulse rounded-xl bg-muted" />
      </div>
    )
  }

  const orgRaw =
    rawConfig && typeof rawConfig.organizer === "object" && rawConfig.organizer !== null
      ? (rawConfig.organizer as Record<string, unknown>)
      : {}
  const movieDestPath = typeof orgRaw.movie_target_dir === "string" && orgRaw.movie_target_dir ? orgRaw.movie_target_dir : "/Media/Movies"
  const tvDestPath = typeof orgRaw.tv_target_dir === "string" && orgRaw.tv_target_dir ? orgRaw.tv_target_dir : "/Media/TV"

  return (
    <div className="space-y-5">
      {/* 顶栏（独立访问时展示标题，嵌入 Lux 控制台时保留紧凑工具栏） */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        {!embedded ? (
          <div className="space-y-0.5">
            <h1 className="flex items-center gap-2 text-lg font-semibold text-foreground">
              <FolderTree className="h-5 w-5 text-primary" />
              分类与命名规则
            </h1>
            <p className="text-xs text-muted-foreground">
              精细化配置媒体分类文件夹、多级目录、排除条件、全局重命名结构与自定义路径模板。
            </p>
          </div>
        ) : (
          <div className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
            <Sparkles className="h-3.5 w-3.5 text-primary" />
            修改实时自动保存，下方可随时模拟任意片名与 TMDB 属性的最终落盘路径
          </div>
        )}

        <div className="flex items-center gap-2">
          <AutoSaveStatus status={autoSaveStatus} />
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void loadAll()}
          >
            <RefreshCw className="h-3.5 w-3.5" />
            重新载入
          </Button>
        </div>
      </div>

      {/* 主分区切换 */}
      <SegmentedControl
        value={activeTab}
        onChange={v => setActiveTab(v as "category" | "naming")}
        options={[
          { value: "category", label: `分类规则（剧集 ${draft.tv.length} · 电影 ${draft.movie.length}）` },
          {
            value: "naming",
            label: `重命名规则（${draft.naming.mode === "template" ? "模板模式" : "积木模式"}）`,
          },
        ]}
      />

      {activeTab === "category" ? (
        <CategoryRulesEditor
          mediaTab={mediaTab}
          onMediaTabChange={setMediaTab}
          movieRules={draft.movie}
          tvRules={draft.tv}
          presets={categoryPresets}
          onChangeMovieRules={movie => setDraft(prev => (prev ? { ...prev, movie } : prev))}
          onChangeTvRules={tv => setDraft(prev => (prev ? { ...prev, tv } : prev))}
          onApplyPresetAll={preset => {
            setDraft(prev =>
              prev
                ? {
                    ...prev,
                    movie: preset.movie.map(r => ({ ...r })),
                    tv: preset.tv.map(r => ({ ...r })),
                  }
                : prev,
            )
            showMsg("success", `已切换为「${preset.label}」`)
          }}
        />
      ) : (
        <NamingRulesEditor
          naming={draft.naming ?? defaultNamingPolicy}
          presets={namingPresets}
          onChange={naming => setDraft(prev => (prev ? { ...prev, naming } : prev))}
        />
      )}

      {/* 常驻实时规则预览模拟器 */}
      <RulePreviewSimulator
        movieRules={draft.movie}
        tvRules={draft.tv}
        naming={draft.naming}
        movieDestPath={movieDestPath}
        tvDestPath={tvDestPath}
      />
    </div>
  )
}
