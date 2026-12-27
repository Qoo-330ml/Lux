export interface UploadTask {
  index: number
  name: string
  enabled: boolean
  local_path: string
  remote_path: string
  conflict_mode: string
  driver_name?: string
  cookie_name?: string
  watch: boolean
  rapid_upload: boolean
  generate_strm: boolean
  strm_task_index: number
  include_exts?: string[]
  exclude_exts?: string[]
  exclude_dirs?: string[]
  delete_after_upload?: boolean
  rapid_cooldown_mode?: string
  rapid_cooldown_minutes?: number[]
  running: boolean
}

export interface FileEntry {
  rel_path: string
  abs_path: string
  size: number
  mod_time: string
  local_sha1: string
  remote_sha1: string
  status: string
  message: string
}

export interface TaskProgress {
  task_name: string
  running: boolean
  total: number
  completed: number
  skipped: number
  failed: number
  files: FileEntry[]
  start_time: string | null
  end_time: string | null
}

export interface UploadRecord {
  id: number
  task_name: string
  file_name: string
  file_path: string
  remote_path: string
  file_size: number
  sha1: string
  status: string
  upload_type: string
  message: string
  created_at: string
}
