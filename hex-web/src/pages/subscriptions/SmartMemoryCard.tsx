import { useEffect, useState } from "react"
import { Brain, Save } from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { LANGUAGE_PRESETS, parseWaitHoursInput } from "./constants"
import { ChipToggleGroup } from "./SharedControls"
import type { SmartMemoryView } from "./types"

export function SmartMemoryCard({
  memory,
  onMemoryLoaded,
}: {
  memory: SmartMemoryView | null
  onMemoryLoaded: (mem: SmartMemoryView) => void
}) {
  const { toast } = useToast()
  const [memDraft, setMemDraft] = useState<SmartMemoryView | null>(memory)
  const [langInput, setLangInput] = useState("zh")
  const [memSaving, setMemSaving] = useState(false)

  useEffect(() => {
    if (memory) {
      setMemDraft(memory)
      setLangInput((memory.watchable_languages || ["zh"]).join(","))
      return
    }
    void (async () => {
      try {
        const res = await apiFetch("/api/subscriptions/smart-memory")
        if (!res.ok) return
        const data = (await res.json()) as SmartMemoryView
        setMemDraft(data)
        setLangInput((data.watchable_languages || ["zh"]).join(","))
        onMemoryLoaded(data)
      } catch {
        // silent initial load failure; user can retry on save
      }
    })()
  }, [memory, onMemoryLoaded])

  const saveSmartMemory = async () => {
    if (!memDraft) return
    setMemSaving(true)
    try {
      const langs = langInput.split(",").map(s => s.trim()).filter(Boolean)
      const payload: SmartMemoryView = {
        ...memDraft,
        watchable_languages: langs.length > 0 ? langs : ["zh"],
      }
      const res = await apiFetch("/api/subscriptions/smart-memory", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "保存失败")
      setMemDraft(data)
      onMemoryLoaded(data)
      toast({ variant: "success", text: `智能记忆已保存（修订 v${data.revision}）` })
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err, "保存智能记忆失败") })
    } finally {
      setMemSaving(false)
    }
  }

  const memLangs = langInput.split(",").map(s => s.trim()).filter(Boolean)
  const toggleMemLang = (val: string) => {
    const next = memLangs.includes(val) ? memLangs.filter(x => x !== val) : [...memLangs, val]
    setLangInput(next.length > 0 ? next.join(",") : "zh")
  }

  return (
    <Card>
      <CardHeader className="pb-3">
        <CardTitle className="flex items-center gap-1.5 text-sm font-semibold">
          <Brain className="h-4 w-4 text-primary" />
          智能选择全局记忆 {memDraft ? `(v${memDraft.revision})` : ""}
        </CardTitle>
        <CardDescription className="text-xs">
          防生肉语言、默认画质目标与新剧/新片等待预算
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-3 text-xs">
        {!memDraft ? (
          <div className="py-4 text-center text-muted-foreground">正在读取智能记忆...</div>
        ) : (
          <>
            <div className="space-y-1.5">
              <Label className="text-xs">看得懂的语言（防生肉判定）</Label>
              <ChipToggleGroup options={LANGUAGE_PRESETS} selected={memLangs} onToggle={toggleMemLang} />
            </div>
            <div className="grid gap-3 sm:grid-cols-2">
              <div className="space-y-1">
                <Label className="text-xs">默认目标分辨率</Label>
                <select
                  className="h-9 w-full rounded-[10px] border border-input bg-secondary/50 px-2.5 text-xs text-foreground focus:outline-none"
                  value={memDraft.defaults.target_resolution}
                  onChange={e =>
                    setMemDraft({ ...memDraft, defaults: { ...memDraft.defaults, target_resolution: e.target.value } })
                  }
                >
                  <option value="2160p">2160p (4K)</option>
                  <option value="1080p">1080p</option>
                </select>
              </div>
              <div className="space-y-1">
                <Label className="text-xs">默认目标片源</Label>
                <select
                  className="h-9 w-full rounded-[10px] border border-input bg-secondary/50 px-2.5 text-xs text-foreground focus:outline-none"
                  value={memDraft.defaults.target_source}
                  onChange={e =>
                    setMemDraft({ ...memDraft, defaults: { ...memDraft.defaults, target_source: e.target.value } })
                  }
                >
                  <option value="web-dl">WEB-DL</option>
                  <option value="blu-ray">Blu-Ray</option>
                  <option value="remux">REMUX</option>
                </select>
              </div>
            </div>
            <div className="flex flex-wrap items-center gap-5 pt-0.5">
              <label className="flex items-center gap-2">
                <Switch
                  checked={memDraft.defaults.exclude_dv_p5}
                  onCheckedChange={v =>
                    setMemDraft({ ...memDraft, defaults: { ...memDraft.defaults, exclude_dv_p5: v } })
                  }
                />
                <span>排除 DV P5</span>
              </label>
              <label className="flex items-center gap-2">
                <Switch
                  checked={memDraft.defaults.allow_upgrade}
                  onCheckedChange={v =>
                    setMemDraft({ ...memDraft, defaults: { ...memDraft.defaults, allow_upgrade: v } })
                  }
                />
                <span>默认允许洗版</span>
              </label>
            </div>
            <AdvancedSection
              title="语言代码与等待预算"
              summary={`剧集 ${memDraft.defaults.episode_wait_hours}h · 电影 ${memDraft.defaults.movie_wait_hours}h`}
            >
              <div className="space-y-3">
                <div className="space-y-1">
                  <Label className="text-xs">自定义语言代码（BCP-47）</Label>
                  <Input
                    className="h-8 text-xs"
                    value={langInput}
                    onChange={e => setLangInput(e.target.value)}
                    placeholder="逗号分隔，如 zh,en"
                  />
                </div>
                <div className="grid gap-3 sm:grid-cols-2">
                  <div className="space-y-1">
                    <Label className="text-xs">剧集等待预算（小时）</Label>
                    <Input
                      type="number"
                      min={0}
                      value={memDraft.defaults.episode_wait_hours}
                      onChange={e =>
                        setMemDraft({
                          ...memDraft,
                          defaults: { ...memDraft.defaults, episode_wait_hours: parseWaitHoursInput(e.target.value) },
                        })
                      }
                    />
                  </div>
                  <div className="space-y-1">
                    <Label className="text-xs">电影等待预算（小时）</Label>
                    <Input
                      type="number"
                      min={0}
                      value={memDraft.defaults.movie_wait_hours}
                      onChange={e =>
                        setMemDraft({
                          ...memDraft,
                          defaults: { ...memDraft.defaults, movie_wait_hours: parseWaitHoursInput(e.target.value) },
                        })
                      }
                    />
                  </div>
                </div>
              </div>
            </AdvancedSection>
            <div className="flex justify-end pt-1">
              <Button size="xs" onClick={() => void saveSmartMemory()} disabled={memSaving}>
                <Save className="h-3.5 w-3.5" />
                {memSaving ? "保存中..." : "保存智能记忆"}
              </Button>
            </div>
          </>
        )}
      </CardContent>
    </Card>
  )
}
