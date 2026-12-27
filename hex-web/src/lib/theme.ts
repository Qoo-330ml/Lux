import { useSyncExternalStore } from "react"
import { applyTheme, getTheme, getUiTheme, applyUiTheme } from "@/lib/utils"
import type { ThemeMode, UiTheme } from "@/lib/primitives"

export const uiThemeOptions: Array<{ value: UiTheme; label: string; description: string }> = [
  { value: "default", label: "Mediary Liquid Glass 极简风", description: "液态玻璃悬浮底栏、柔和暗灰层级与通透留白卡片。" },
]

export const colorModeOptions: Array<{ value: ThemeMode; label: string; description: string }> = [
  { value: "light", label: "浅色", description: "通透微白画布、淡灰浮层卡片与钴蓝主色" },
  { value: "dark", label: "深色", description: "柔和深炭灰画布、磨砂卡片与天蓝光晕" },
  { value: "system", label: "跟随系统", description: "自动同步操作系统外观" },
]

const themeListeners = new Set<() => void>()

export function notifyUiThemeChanged() {
  themeListeners.forEach(listener => listener())
}

export function setUiTheme(theme: UiTheme) {
  void theme
  applyUiTheme("default")
  notifyUiThemeChanged()
}

export function setColorMode(mode: ThemeMode) {
  applyTheme(mode)
  notifyUiThemeChanged()
}

export function useTheme() {
  const uiTheme = useSyncExternalStore(
    listener => {
      themeListeners.add(listener)
      return () => themeListeners.delete(listener)
    },
    getUiTheme,
    () => "default"
  )

  const colorMode = useSyncExternalStore(
    listener => {
      themeListeners.add(listener)
      return () => themeListeners.delete(listener)
    },
    getTheme,
    () => "system"
  )

  return {
    uiTheme,
    colorMode,
    setUiTheme,
    setColorMode,
    options: uiThemeOptions,
    colorModeOptions,
  }
}
