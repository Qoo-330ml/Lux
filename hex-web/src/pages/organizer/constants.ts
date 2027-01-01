/**
 * 整理页面的常量。
 *
 * 拆分自 `Organizer.tsx`：纯搬迁，取值与字段顺序保持原样。
 */
import type { OrganizerStrmTask, OrganizerTask, ShareTransferConfig } from "./types"

export const organizerRecordFetchLimit = 1000

export const defaultTask: OrganizerTask = {
  name: "",
  enabled: true,
  task_type: "cloud",
  local_mode: "copy",
  driver_name: "",
  metadata: {
    enabled: false,
    nfo: true,
    poster: true,
    backdrop: true,
    banner: false,
    logo: true,
    thumb: false,
    disc: false,
    fanart_api_key: "",
  },
  source_path: "/Lux收件箱",
  movie_dest_path: "",
  tv_dest_path: "",
  auto_generate_strm: false,
  strm_task_index: -1,
  schedule: false,
  cron_expr: "*/10 * * * *",
  dry_run: true,
  min_video_size_mb: 100,
  naming_mode: "global",
  movie_naming_fields: [],
  tv_naming_fields: [],
}

export const defaultShareTransfer: ShareTransferConfig = {
  enabled: false,
  save_path: "/Lux收件箱",
  auto_organize: true,
  auto_generate_strm: true,
}

/** 未配置 STRM 任务时的空列表（保持引用稳定，避免 useMemo 每次返回新数组） */
export const noStrmTasks: OrganizerStrmTask[] = []
