export type FileSource = "local" | "cloud"

export type StorageKind = "115" | "webdav" | "openlist" | string

export type CloudStorageRoot = {
  id: string
  name: string
  driver_name?: string
  type: StorageKind
  role?: "admin" | "guest"
  uid?: string
  aliases?: string[]
  base_url?: string
}

export type FileManagerTarget = {
  source?: FileSource
  driverName?: string
  storageType?: string
  role?: "admin" | "guest"
  uid?: string
  name?: string
  label?: string
  token?: number
}

export function resolveCloudStorageId(
  cloudList: CloudStorageRoot[],
  target?: FileManagerTarget | null,
): string {
  if (!target || cloudList.length === 0) return ""
  const trim = (v?: string) => (v || "").trim()
  const reqDriver = trim(target.driverName)
  const reqUid = trim(target.uid)
  const reqName = trim(target.name)
  const reqType = trim(target.storageType).toLowerCase()

  if (reqDriver) {
    const exact = cloudList.find(item => item.id === reqDriver)
    if (exact) return exact.id
  }

  const is115 = reqType === "115" || Boolean(target.role) || Boolean(reqUid)
  if (is115) {
    const list115 = cloudList.filter(item => String(item.type).toLowerCase() === "115")
    if (reqUid && target.role) {
      const m = list115.find(item => trim(item.uid) === reqUid && item.role === target.role)
      if (m) return m.id
    }
    if (reqUid) {
      const m = list115.find(item => trim(item.uid) === reqUid)
      if (m) return m.id
    }
    if (reqName && target.role) {
      const m = list115.find(
        item =>
          item.role === target.role &&
          (trim(item.name) === reqName || (item.aliases ?? []).some(a => trim(a) === reqName)),
      )
      if (m) return m.id
    }
    if (reqName) {
      const m = list115.find(
        item => trim(item.name) === reqName || (item.aliases ?? []).some(a => trim(a) === reqName),
      )
      if (m) return m.id
    }
    if (target.role === "admin") {
      const m = list115.find(item => item.role === "admin")
      if (m) return m.id
    }
  }

  if (reqName) {
    const storageId = `storage:${reqName}`
    const byStorageId = cloudList.find(item => item.id === storageId)
    if (byStorageId) return byStorageId.id
    const byTypeAndName = reqType
      ? cloudList.find(
          item =>
            String(item.type).toLowerCase() === reqType &&
            (trim(item.name) === reqName || trim(item.driver_name) === reqName),
        )
      : undefined
    if (byTypeAndName) return byTypeAndName.id
    const byName = cloudList.find(
      item => trim(item.name) === reqName || trim(item.driver_name) === reqName,
    )
    if (byName) return byName.id
  }

  return ""
}

export type ManagedFile = {
  id?: string
  name: string
  path: string
  is_dir: boolean
  size: number
  modified_at: number
}

export type ClipboardState =
  | {
      source: "cloud"
      driverName: string
      storageType: StorageKind
      accountName: string
      sourcePath: string
      files: { id: string; name: string; path: string; is_dir: boolean }[]
    }
  | {
      source: "local"
      root: string
      rootName: string
      sourcePath: string
      files: { name: string; path: string; is_dir: boolean }[]
    }

export type RootResponse = {
  local_roots: { name: string }[]
  accounts_115: { id: string; name: string; role: "admin" | "guest" }[]
  cloud_storages?: CloudStorageRoot[]
}

export type OrganizerTask = {
  name?: string
  enabled?: boolean
  task_type?: "cloud" | "local"
  source_path?: string
  movie_dest_path?: string
  tv_dest_path?: string
  dry_run?: boolean
}

export type RapidTransferStatus = {
  running: boolean
  source_name?: string
  target_name?: string
  total: number
  processed: number
  transferred: number
  existed: number
  failed: number
  message?: string
}

export type FileOperationStatus = {
  id: number
  title: string
  detail: string
  state: "running" | "success" | "error"
  startedAt: number
}

export function formatSize(size: number): string {
  if (!size) return "-"
  const units = ["B", "KB", "MB", "GB", "TB"]
  let value = size
  let index = 0
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024
    index++
  }
  return `${value.toFixed(index === 0 ? 0 : 1)} ${units[index]}`
}

export function parentPath(path: string): string {
  const parts = path.split("/").filter(Boolean)
  return parts.slice(0, -1).join("/")
}
