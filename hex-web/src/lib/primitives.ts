export type ThemeMode = "system" | "light" | "dark"
export type UiTheme = "default"

export function normalizeTheme(value: unknown): ThemeMode {
  return value === "light" || value === "dark" || value === "system" ? value : "dark"
}

export function normalizeUiTheme(value?: unknown): UiTheme {
  void value
  return "default"
}

export function getErrorMessage(err: unknown, fallback = "请求失败"): string {
  return err instanceof Error ? err.message : fallback
}
