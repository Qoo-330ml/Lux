/**
 * `/api/config` 返回值的整理段归一化。
 *
 * 拆分自 `Organizer.tsx`：纯搬迁，类型收窄与默认值回填逻辑保持原样。
 */
import { defaultShareTransfer, defaultTask } from "./constants"
import type { OrganizerConfig } from "./types"

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null
}

export function normalizeOrganizerConfig(data: unknown): OrganizerConfig {
  const raw = isRecord(data) ? data : {}
  const organizer = isRecord(raw.organizer) ? raw.organizer : {}
  const shareTransfer = isRecord(organizer.share_transfer) ? organizer.share_transfer : {}
  const tasks = Array.isArray(organizer.tasks) ? organizer.tasks : []

  return {
    ...raw,
    organizer: {
      ...organizer,
      tmdb_api_key: typeof organizer.tmdb_api_key === "string" ? organizer.tmdb_api_key : "",
      language: typeof organizer.language === "string" ? organizer.language : "zh-CN",
      region: typeof organizer.region === "string" ? organizer.region : "CN",
      share_transfer: { ...defaultShareTransfer, ...shareTransfer },
      tasks: tasks.map(t => {
        const task = isRecord(t) ? t : {}
        const rawNamingMode = typeof task.naming_mode === "string" ? task.naming_mode.trim().toLowerCase() : ""
        const naming_mode: "" | "global" | "custom" =
          rawNamingMode === "global" || rawNamingMode === "custom" ? rawNamingMode : ""
        return {
          ...defaultTask,
          ...task,
          naming_mode,
          metadata: {
            ...defaultTask.metadata,
            ...(isRecord(task.metadata) ? task.metadata : {}),
          },
          task_type: typeof task.task_type === "string" && (task.task_type === "cloud" || task.task_type === "local") ? task.task_type : "cloud",
          local_mode: typeof task.local_mode === "string" && (task.local_mode === "move" || task.local_mode === "hardlink" || task.local_mode === "copy") ? task.local_mode : "copy",
          driver_name: typeof task.driver_name === "string" ? task.driver_name : "",
          auto_generate_strm: Boolean(task.auto_generate_strm),
          strm_task_index: typeof task.strm_task_index === "number" ? task.strm_task_index : -1,
          movie_naming_fields: Array.isArray(task.movie_naming_fields) ? task.movie_naming_fields.filter((field): field is string => typeof field === "string") : [],
          tv_naming_fields: Array.isArray(task.tv_naming_fields) ? task.tv_naming_fields.filter((field): field is string => typeof field === "string") : [],
        }
      }),
    },
  }
}
