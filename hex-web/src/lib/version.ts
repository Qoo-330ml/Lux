export const CURRENT_VERSION = "0.0.1"

export interface VersionLog {
  version: string
  date: string
  log: string
}

export const versionHistory: VersionLog[] = []

export const visibleVersionHistory: VersionLog[] = versionHistory
