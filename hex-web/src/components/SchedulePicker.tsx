import { useState } from "react"
import { Label } from "@/components/ui/label"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { Button } from "@/components/ui/button"
import { Clock } from "lucide-react"

interface SchedulePickerProps {
  schedule: boolean
  cronExpr: string
  onScheduleChange: (v: boolean) => void
  onCronExprChange: (v: string) => void
  noHeader?: boolean
}

const presets = [
  { label: "每小时", cron: "0 * * * *" },
  { label: "每6小时", cron: "0 */6 * * *" },
  { label: "每12小时", cron: "0 */12 * * *" },
  { label: "每天 0:00", cron: "0 0 * * *" },
  { label: "每天 6:00", cron: "0 6 * * *" },
  { label: "每天 12:00", cron: "0 12 * * *" },
  { label: "每天 18:00", cron: "0 18 * * *" },
]

function parseDailyCron(cron: string): { hour: number; minute: number } | null {
  const parts = cron.trim().split(/\s+/)
  if (parts.length === 5 && parts[2] === "*" && parts[3] === "*" && parts[4] === "*") {
    const minute = parseInt(parts[0], 10)
    const hour = parseInt(parts[1], 10)
    if (!isNaN(minute) && !isNaN(hour)) {
      return { hour, minute }
    }
  }
  return null
}

export default function SchedulePicker({ schedule, cronExpr, onScheduleChange, onCronExprChange, noHeader = false }: SchedulePickerProps) {
  const [mode, setMode] = useState<"preset" | "daily" | "custom">(() => {
    if (!cronExpr) return "preset"
    const daily = parseDailyCron(cronExpr)
    if (daily) return "daily"
    const isPreset = presets.some(p => p.cron === cronExpr)
    if (isPreset) return "preset"
    return "custom"
  })

  const dailyTime = (() => {
    const d = parseDailyCron(cronExpr)
    if (d) {
      return `${String(d.hour).padStart(2, "0")}:${String(d.minute).padStart(2, "0")}`
    }
    return "00:00"
  })()

  const handleDailyTimeChange = (time: string) => {
    const [h, m] = time.split(":").map(Number)
    if (!isNaN(h) && !isNaN(m)) {
      onCronExprChange(`${m} ${h} * * *`)
    }
  }

  const handleModeChange = (newMode: "preset" | "daily" | "custom") => {
    setMode(newMode)
    if (newMode === "preset" && !presets.some(p => p.cron === cronExpr)) {
      onCronExprChange("0 */6 * * *")
    } else if (newMode === "daily") {
      onCronExprChange("0 0 * * *")
    } else if (newMode === "custom" && !cronExpr) {
      onCronExprChange("0 */6 * * *")
    }
  }

  return (
    <div className={noHeader ? "" : "space-y-2"}>
      {!noHeader && (
        <div className="flex items-center gap-2">
          <Switch checked={schedule} onCheckedChange={onScheduleChange} />
          <Label className="text-xs flex items-center gap-1">
            <Clock className="h-3 w-3" />
            定时执行
          </Label>
        </div>
      )}

      {(noHeader || schedule) && (
        <div className={noHeader ? "space-y-2" : "space-y-2 sm:ml-6"}>
          <div className="flex flex-wrap items-center gap-1.5">
            {(["preset", "daily", "custom"] as const).map((m) => (
              <Button
                key={m}
                type="button"
                variant={mode === m ? "secondary" : "outline"}
                size="xs"
                onClick={() => handleModeChange(m)}
              >
                {m === "preset" ? "预设" : m === "daily" ? "每天" : "自定义"}
              </Button>
            ))}
          </div>

          {mode === "preset" && (
            <div className="flex flex-wrap gap-1.5">
              {presets.map((p) => (
                <Button
                  key={p.cron}
                  type="button"
                  variant={cronExpr === p.cron ? "default" : "outline"}
                  size="xs"
                  onClick={() => onCronExprChange(p.cron)}
                >
                  {p.label}
                </Button>
              ))}
            </div>
          )}

          {mode === "daily" && (
            <div className="flex flex-wrap items-center gap-2">
              <Label className="text-xs whitespace-nowrap">每天</Label>
              <Input
                type="time"
                value={dailyTime}
                onChange={(e) => handleDailyTimeChange(e.target.value)}
                className="min-w-[8.5rem] w-auto h-9 sm:h-8 text-xs"
              />
              <span className="text-xs whitespace-nowrap text-muted-foreground">执行</span>
            </div>
          )}

          {mode === "custom" && (
            <div className="space-y-1">
              <Input
                value={cronExpr}
                onChange={(e) => onCronExprChange(e.target.value)}
                placeholder="0 */6 * * *"
                className="h-8 text-xs font-mono"
              />
              <p className="text-xs text-muted-foreground">
                Cron 表达式（分 时 日 月 周），如：0 */6 * * * 表示每6小时
              </p>
            </div>
          )}

          {cronExpr && (
            <p className="text-xs text-muted-foreground">
              当前规则：<code className="bg-muted px-1 py-0.5 rounded text-xs font-mono">{cronExpr}</code>
            </p>
          )}
        </div>
      )}
    </div>
  )
}
