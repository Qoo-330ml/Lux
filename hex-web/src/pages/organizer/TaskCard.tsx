/**
 * 单个整理任务的编辑表单（渲染在 Organizer 右侧抽屉中）。
 * 将高频的来源/目标目录置于首屏，命名规则、最小体积、演练模式、定时与 STRM 联动收拢至高级选项。
 */
import { memo } from "react"
import { useNavigate } from "react-router-dom"
import { Clock, ExternalLink, FolderTree, Settings, Trash2 } from "lucide-react"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import SchedulePicker from "@/components/SchedulePicker"
import RemoteFolderPicker from "@/components/RemoteFolderPicker"
import NamingRuleBuilder from "./NamingRuleBuilder"
import { resolveCloudDriverOptionValue, type CloudDriverOption } from "@/lib/config"
import { hexRoute } from "@/lib/utils"
import type { LocalMetadataConfig, OrganizerStrmTask, OrganizerTask } from "./types"

type TaskCardProps = {
  index: number
  task: OrganizerTask
  driverOptions: CloudDriverOption[]
  strmTasks: OrganizerStrmTask[]
  folderBrowseDisabledReason: string
  onUpdateTask: <K extends keyof OrganizerTask>(index: number, field: K, value: OrganizerTask[K]) => void
  onUpdateTaskFields: (index: number, values: Partial<OrganizerTask>) => void
  onUpdateTaskMetadata: <K extends keyof LocalMetadataConfig>(index: number, field: K, value: LocalMetadataConfig[K]) => void
  onRemoveTask: (index: number) => void
  onOpenMetadataSettings: (index: number) => void
  onDone?: () => void
}

const TaskCard = memo(function TaskCard({
  index,
  task,
  driverOptions,
  strmTasks,
  folderBrowseDisabledReason,
  onUpdateTask,
  onUpdateTaskFields,
  onUpdateTaskMetadata,
  onRemoveTask,
  onOpenMetadataSettings,
  onDone,
}: TaskCardProps) {
  const navigate = useNavigate()
  const effectiveNamingMode: "global" | "custom" =
    task.naming_mode === "custom" ||
    (task.naming_mode !== "global" &&
      (task.movie_naming_fields.length > 0 || task.tv_naming_fields.length > 0))
      ? "custom"
      : "global"

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-2.5">
        <label className="flex min-w-0 cursor-pointer items-center gap-2 whitespace-nowrap text-sm font-medium">
          <Switch checked={task.enabled} onCheckedChange={v => onUpdateTask(index, "enabled", v)} />
          启用任务
        </label>
        <SegmentedControl
          value={task.task_type}
          options={[
            { value: "cloud", label: "云端整理" },
            { value: "local", label: "本地整理" },
          ]}
          onChange={value => onUpdateTask(index, "task_type", value)}
          className="shrink-0"
        />
      </div>

      <div className="space-y-1.5">
        <Label>任务名称</Label>
        <Input
          value={task.name}
          onChange={e => onUpdateTask(index, "name", e.target.value)}
          placeholder={`整理任务 #${index + 1}`}
        />
      </div>

      {task.task_type !== "local" ? (
        (() => {
          const resolvedDriver = resolveCloudDriverOptionValue(driverOptions, task.driver_name)
          const hasMatchedDriver = resolvedDriver !== "" && driverOptions.some(opt => opt.value === resolvedDriver)
          return (
            <div className="space-y-1.5">
              <Label>云存储源</Label>
              <Select
                value={resolvedDriver || "__default__"}
                onValueChange={v => onUpdateTask(index, "driver_name", v === "__default__" ? "" : v)}
              >
                <SelectTrigger>
                  <SelectValue placeholder="自动（默认存储）" />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="__default__">自动（优先 115，否则默认云存储）</SelectItem>
                  {driverOptions.map(opt => (
                    <SelectItem key={opt.value} value={opt.value}>{opt.label}</SelectItem>
                  ))}
                  {resolvedDriver && !hasMatchedDriver && (
                    <SelectItem value={resolvedDriver}>{resolvedDriver}（未匹配到已启用配置）</SelectItem>
                  )}
                </SelectContent>
              </Select>
            </div>
          )
        })()
      ) : (
        <div className="space-y-1.5">
          <Label>本地整理方式</Label>
          <Select value={task.local_mode || "copy"} onValueChange={v => onUpdateTask(index, "local_mode", v)}>
            <SelectTrigger><SelectValue /></SelectTrigger>
            <SelectContent>
              <SelectItem value="move">移动</SelectItem>
              <SelectItem value="hardlink">硬链接</SelectItem>
              <SelectItem value="copy">复制</SelectItem>
            </SelectContent>
          </Select>
        </div>
      )}

      <div className="space-y-3">
        <div className="space-y-1.5">
          <Label>{task.task_type === "local" ? "本地来源目录" : "云端来源目录"}</Label>
          {task.task_type === "local" ? (
            <Input value={task.source_path} onChange={e => onUpdateTask(index, "source_path", e.target.value)} placeholder="/downloads/completed" className="font-mono" />
          ) : (
            <RemoteFolderPicker
              value={task.source_path}
              driverName={task.driver_name || ""}
              placeholder="从云端根目录选择"
              browseDisabledReason={folderBrowseDisabledReason}
              onChange={path => onUpdateTask(index, "source_path", path)}
            />
          )}
        </div>

        <div className="space-y-1.5">
          <Label>{task.task_type === "local" ? "本地电影目标目录" : "电影目标目录"}</Label>
          {task.task_type === "local" ? (
            <Input value={task.movie_dest_path} onChange={e => onUpdateTask(index, "movie_dest_path", e.target.value)} placeholder="/media/movies" className="font-mono" />
          ) : (
            <RemoteFolderPicker
              value={task.movie_dest_path}
              driverName={task.driver_name || ""}
              placeholder="从云端根目录选择"
              browseDisabledReason={folderBrowseDisabledReason}
              onChange={path => onUpdateTask(index, "movie_dest_path", path)}
            />
          )}
        </div>

        <div className="space-y-1.5">
          <Label>{task.task_type === "local" ? "本地剧集目标目录" : "剧集目标目录"}</Label>
          {task.task_type === "local" ? (
            <Input value={task.tv_dest_path} onChange={e => onUpdateTask(index, "tv_dest_path", e.target.value)} placeholder="/media/tv" className="font-mono" />
          ) : (
            <RemoteFolderPicker
              value={task.tv_dest_path}
              driverName={task.driver_name || ""}
              placeholder="从云端根目录选择"
              browseDisabledReason={folderBrowseDisabledReason}
              onChange={path => onUpdateTask(index, "tv_dest_path", path)}
            />
          )}
        </div>
      </div>

      {task.task_type === "cloud" && (
        <div className="space-y-2.5 rounded-xl border border-border bg-secondary/25 p-3.5">
          <label className="flex cursor-pointer items-center justify-between gap-2 text-sm font-medium">
            <span>整理后自动生成 STRM</span>
            <Switch
              checked={task.auto_generate_strm}
              onCheckedChange={v => onUpdateTaskFields(index, {
                auto_generate_strm: v,
                strm_task_index: v && task.strm_task_index < 0 && strmTasks.length > 0 ? 0 : task.strm_task_index,
              })}
            />
          </label>
          {task.auto_generate_strm && (
            <Select
              value={task.strm_task_index >= 0 ? String(task.strm_task_index) : "none"}
              onValueChange={v => onUpdateTask(index, "strm_task_index", v === "none" ? -1 : Number(v))}
              disabled={strmTasks.length === 0}
            >
              <SelectTrigger className="min-w-0 overflow-hidden whitespace-nowrap">
                <SelectValue className="min-w-0 truncate" placeholder="选择 STRM 任务" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="none">不选择</SelectItem>
                {strmTasks.map((strmTask, strmIdx) => (
                  <SelectItem key={strmIdx} value={String(strmIdx)}>
                    {strmTask.name || `STRM任务 #${strmIdx + 1}`}
                    {strmTask.enabled === false ? "（未启用）" : ""}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          )}
        </div>
      )}

      <AdvancedSection
        title="命名规则、定时与高级选项"
        summary={`最小 ${task.min_video_size_mb}MB · ${task.schedule ? "已定时" : "手动"}${task.dry_run ? " · 演练" : ""}`}
        contentClassName="space-y-4"
      >
        <div className="space-y-1.5">
          <Label className="text-xs">最小视频体积 (MB)</Label>
          <Input
            type="number"
            value={task.min_video_size_mb}
            onChange={e => onUpdateTask(index, "min_video_size_mb", Number(e.target.value))}
            className="font-mono"
          />
        </div>

        <div className="space-y-3 rounded-xl border border-border bg-secondary/20 p-3.5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
              <FolderTree className="h-3.5 w-3.5 text-primary" />
              命名规则来源
            </div>
            <SegmentedControl
              value={effectiveNamingMode}
              onChange={v => onUpdateTask(index, "naming_mode", v === "custom" ? "custom" : "global")}
              options={[
                { value: "global", label: "跟随全局规则" },
                { value: "custom", label: "本任务自定义" },
              ]}
            />
          </div>

          {effectiveNamingMode === "global" ? (
            <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border bg-background/60 px-3 py-2.5 text-xs text-muted-foreground">
              <span>当前将自动使用「分类与命名」中配置的全局地区分类、目录结构与重命名规则。</span>
              <Button
                type="button"
                variant="outline"
                size="xs"
                className="shrink-0 gap-1"
                onClick={() => navigate(hexRoute("/rules"))}
              >
                前往「分类与命名」
                <ExternalLink className="h-3 w-3" />
              </Button>
            </div>
          ) : (
            <div className="space-y-3">
              <div className="flex flex-wrap items-center justify-between gap-2 text-[11px] text-muted-foreground">
                <span>仅覆盖本任务的文件名标签；分类文件夹、TMDB ID 与季目录格式仍统一由「分类与命名」管理。</span>
                <button
                  type="button"
                  onClick={() => navigate(hexRoute("/rules"))}
                  className="inline-flex items-center gap-1 font-medium text-primary hover:underline"
                >
                  调整分类与目录结构
                  <ExternalLink className="h-3 w-3" />
                </button>
              </div>
              <NamingRuleBuilder
                title="本任务电影命名标签"
                kind="movie"
                value={task.movie_naming_fields}
                onChange={fields => onUpdateTaskFields(index, { naming_mode: "custom", movie_naming_fields: fields })}
              />
              <NamingRuleBuilder
                title="本任务剧集命名标签"
                kind="tv"
                value={task.tv_naming_fields}
                onChange={fields => onUpdateTaskFields(index, { naming_mode: "custom", tv_naming_fields: fields })}
              />
            </div>
          )}
        </div>

        <div className="divide-y divide-border overflow-hidden rounded-xl border border-border bg-secondary/25">
          <label className="flex cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-sm">
            <span>演练模式（仅预览识别结果，不移动文件）</span>
            <Switch checked={task.dry_run} onCheckedChange={v => onUpdateTask(index, "dry_run", v)} />
          </label>
          {task.task_type === "local" && (
            <div className="flex flex-wrap items-center justify-between gap-2 px-3.5 py-2.5 text-sm">
              <label className="flex min-w-0 cursor-pointer items-center gap-2">
                <Switch
                  checked={Boolean(task.metadata?.enabled)}
                  onCheckedChange={v => onUpdateTaskMetadata(index, "enabled", v)}
                />
                <span>本地元数据刮削</span>
              </label>
              <Button
                type="button"
                size="xs"
                variant="outline"
                className="shrink-0"
                onClick={() => onOpenMetadataSettings(index)}
              >
                <Settings className="h-3.5 w-3.5" />
                刮削设置
              </Button>
            </div>
          )}
          <label className="flex cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-sm">
            <span className="flex items-center gap-1.5">
              <Clock className="h-3.5 w-3.5 text-muted-foreground" />
              定时执行
            </span>
            <Switch checked={task.schedule} onCheckedChange={v => onUpdateTask(index, "schedule", v)} />
          </label>
        </div>

        {task.schedule && (
          <SchedulePicker
            schedule={task.schedule}
            cronExpr={task.cron_expr}
            onScheduleChange={v => onUpdateTask(index, "schedule", v)}
            onCronExprChange={v => onUpdateTask(index, "cron_expr", v)}
            noHeader
          />
        )}
      </AdvancedSection>

      <div className="flex items-center justify-between border-t border-border pt-4">
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className="text-destructive hover:bg-destructive/10 hover:text-destructive"
          onClick={() => onRemoveTask(index)}
        >
          <Trash2 className="h-3.5 w-3.5" />
          删除任务
        </Button>
        {onDone && (
          <Button type="button" size="sm" onClick={onDone}>
            完成
          </Button>
        )}
      </div>
    </div>
  )
})

export default TaskCard
