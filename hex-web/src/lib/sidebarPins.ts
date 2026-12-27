import { useCallback, useEffect, useMemo, useState } from "react"
import {
  Bell,
  Cloud,
  CreditCard,
  Download,
  Globe,
  Puzzle,
  ScrollText,
  Tv,
  Workflow,
  type LucideIcon,
} from "lucide-react"

export type PinnableSidebarPage = {
  to: string
  label: string
  icon: LucideIcon
}

export const PINNABLE_SIDEBAR_PAGES: readonly PinnableSidebarPage[] = [
  { to: "/emby", label: "Emby", icon: Tv },
  { to: "/storage", label: "存储与文件", icon: Cloud },
  { to: "/pipeline", label: "媒体管线", icon: Workflow },
  { to: "/downloaders", label: "下载器", icon: Download },
  { to: "/payments", label: "支付与积分", icon: CreditCard },
  { to: "/logs", label: "系统日志", icon: ScrollText },
  { to: "/settings/general", label: "基础与偏好", icon: Globe },
  { to: "/settings/notify", label: "通知通道", icon: Bell },
  { to: "/settings/extensions", label: "订阅源与插件", icon: Puzzle },
]

const VALID_PIN_MAP = new Map<string, PinnableSidebarPage>(
  PINNABLE_SIDEBAR_PAGES.map(item => [item.to, item])
)

const STORAGE_KEY = "hexgate:sidebar-pins:v1"
const CHANGE_EVENT = "hexgate:sidebar-pins-changed"

export function findPinnableSidebarPage(pathname: string): PinnableSidebarPage | null {
  for (const item of PINNABLE_SIDEBAR_PAGES) {
    if (pathname === item.to || pathname.startsWith(`${item.to}/`)) {
      return item
    }
  }
  return null
}

export function normalizePinnedPaths(raw: unknown): string[] {
  if (!Array.isArray(raw)) return []
  const seen = new Set<string>()
  const result: string[] = []
  for (const item of raw) {
    if (typeof item !== "string") continue
    if (!VALID_PIN_MAP.has(item) || seen.has(item)) continue
    seen.add(item)
    result.push(item)
  }
  return result
}

export function loadPinnedPaths(): string[] {
  if (typeof window === "undefined") return []
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY)
    if (!raw) return []
    return normalizePinnedPaths(JSON.parse(raw))
  } catch {
    return []
  }
}

export function savePinnedPaths(paths: string[]) {
  if (typeof window === "undefined") return
  const normalized = normalizePinnedPaths(paths)
  try {
    if (normalized.length === 0) {
      window.localStorage.removeItem(STORAGE_KEY)
    } else {
      window.localStorage.setItem(STORAGE_KEY, JSON.stringify(normalized))
    }
  } catch {
    // Ignore storage quota / private mode errors
  }
  window.dispatchEvent(new Event(CHANGE_EVENT))
}

export function useSidebarPins() {
  const [pinnedPaths, setPinnedPaths] = useState<string[]>(loadPinnedPaths)

  useEffect(() => {
    const sync = () => setPinnedPaths(loadPinnedPaths())
    window.addEventListener(CHANGE_EVENT, sync)
    window.addEventListener("storage", sync)
    return () => {
      window.removeEventListener(CHANGE_EVENT, sync)
      window.removeEventListener("storage", sync)
    }
  }, [])

  const pinnedSet = useMemo(() => new Set(pinnedPaths), [pinnedPaths])

  const pinnedItems = useMemo(
    () =>
      pinnedPaths
        .map(path => VALID_PIN_MAP.get(path))
        .filter((item): item is PinnableSidebarPage => Boolean(item)),
    [pinnedPaths]
  )

  const isPinned = useCallback((to: string) => pinnedSet.has(to), [pinnedSet])

  const togglePin = useCallback((to: string) => {
    if (!VALID_PIN_MAP.has(to)) return false
    const current = loadPinnedPaths()
    const exists = current.includes(to)
    const next = exists ? current.filter(p => p !== to) : [...current, to]
    setPinnedPaths(next)
    savePinnedPaths(next)
    return !exists
  }, [])

  const unpin = useCallback((to: string) => {
    const current = loadPinnedPaths()
    if (!current.includes(to)) return
    const next = current.filter(p => p !== to)
    setPinnedPaths(next)
    savePinnedPaths(next)
  }, [])

  return {
    pinnedPaths,
    pinnedItems,
    isPinned,
    togglePin,
    unpin,
  }
}
