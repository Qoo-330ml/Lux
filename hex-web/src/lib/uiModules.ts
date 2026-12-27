import { useEffect, useState } from "react"

export type UiModulePrefs = {
  subscriptions: boolean
}

const STORAGE_KEY = "hexgate:ui-modules:v1"
const CHANGE_EVENT = "hexgate:ui-modules-changed"

const DEFAULT_PREFS: UiModulePrefs = {
  subscriptions: true,
}

export function loadUiModulePrefs(): UiModulePrefs {
  if (typeof window === "undefined") return DEFAULT_PREFS
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY)
    if (!raw) return DEFAULT_PREFS
    const parsed = JSON.parse(raw) as Partial<UiModulePrefs>
    return {
      subscriptions: typeof parsed.subscriptions === "boolean" ? parsed.subscriptions : DEFAULT_PREFS.subscriptions,
    }
  } catch {
    return DEFAULT_PREFS
  }
}

export function saveUiModulePrefs(next: UiModulePrefs) {
  if (typeof window === "undefined") return
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(next))
  } catch {
    // Ignore storage quota / private mode errors
  }
  window.dispatchEvent(new Event(CHANGE_EVENT))
}

export function useUiModulePrefs() {
  const [prefs, setPrefs] = useState<UiModulePrefs>(loadUiModulePrefs)

  useEffect(() => {
    const sync = () => setPrefs(loadUiModulePrefs())
    window.addEventListener(CHANGE_EVENT, sync)
    window.addEventListener("storage", sync)
    return () => {
      window.removeEventListener(CHANGE_EVENT, sync)
      window.removeEventListener("storage", sync)
    }
  }, [])

  const updatePrefs = (patch: Partial<UiModulePrefs>) => {
    const next = { ...loadUiModulePrefs(), ...patch }
    setPrefs(next)
    saveUiModulePrefs(next)
  }

  return [prefs, updatePrefs] as const
}
