export const dashboardResourceSelectionStorageKey = "hexgate_dashboard_resource_selection_v1"
export const totalNetworkInterface = "__total"

export interface DashboardResourceSelection {
  diskPath?: string
  networkInterface?: string
}

type StorageLike = Pick<Storage, "getItem" | "setItem">

function getDefaultStorage(): StorageLike | undefined {
  try {
    return typeof window === "undefined" ? undefined : window.localStorage
  } catch {
    return undefined
  }
}

function normalizeSelection(value: unknown): DashboardResourceSelection {
  if (!value || typeof value !== "object") return {}

  const selection = value as Record<string, unknown>
  const normalized: DashboardResourceSelection = {}
  if (typeof selection.diskPath === "string" && selection.diskPath.trim()) normalized.diskPath = selection.diskPath
  if (typeof selection.networkInterface === "string" && selection.networkInterface.trim()) {
    normalized.networkInterface = selection.networkInterface
  }
  return normalized
}

export function loadDashboardResourceSelection(storage = getDefaultStorage()): DashboardResourceSelection {
  if (!storage) return {}

  try {
    const raw = storage.getItem(dashboardResourceSelectionStorageKey)
    return raw ? normalizeSelection(JSON.parse(raw)) : {}
  } catch {
    return {}
  }
}

export function saveDashboardResourceSelection(selection: DashboardResourceSelection, storage = getDefaultStorage()) {
  if (!storage) return

  try {
    storage.setItem(dashboardResourceSelectionStorageKey, JSON.stringify(normalizeSelection(selection)))
  } catch {
    // Browser storage can be unavailable in private or restricted contexts.
  }
}

export function sanitizeDashboardResourceSelection(
  selection: DashboardResourceSelection,
  options: { diskPaths?: string[]; networkInterfaces?: string[] },
): Required<DashboardResourceSelection> {
  const diskPath = selection.diskPath && options.diskPaths && !options.diskPaths.includes(selection.diskPath)
    ? ""
    : selection.diskPath || ""
  let networkInterface = selection.networkInterface || totalNetworkInterface
  if (options.networkInterfaces && networkInterface !== totalNetworkInterface && !options.networkInterfaces.includes(networkInterface)) {
    networkInterface = totalNetworkInterface
  }

  return { diskPath, networkInterface }
}
