export type LuxTheme = "light" | "dark";
export type LuxAccentColor = "silver" | "podcast" | "berry" | "ocean" | "amber" | "mint";
export type LibraryMoveDirection = "up" | "down";

export type AccountSettings = {
  theme: LuxTheme;
  accentColor: LuxAccentColor;
  libraryOrder: string[];
  showMediaLibraries: boolean;
  showContinueWatching: boolean;
  audioLanguage: string;
  subtitleLanguage: string;
  autoPlayNextEpisode: boolean;
  playedPercent: number;
};

export const ACCOUNT_SETTINGS_STORAGE_KEY = "lux.account.settings";

export const DEFAULT_ACCOUNT_SETTINGS: AccountSettings = {
  theme: "dark",
  accentColor: "silver",
  libraryOrder: [],
  showMediaLibraries: true,
  showContinueWatching: true,
  audioLanguage: "原始音轨",
  subtitleLanguage: "简体中文",
  autoPlayNextEpisode: true,
  playedPercent: 95,
};

export function accountSettingsStorageKey(userId?: string): string {
  return userId ? `${ACCOUNT_SETTINGS_STORAGE_KEY}:${encodeURIComponent(userId)}` : ACCOUNT_SETTINGS_STORAGE_KEY;
}

export function readAccountSettings(userId?: string): AccountSettings {
  return readStoredAccountSettings(userId) ?? { ...DEFAULT_ACCOUNT_SETTINGS };
}

export function readStoredAccountSettings(userId?: string): AccountSettings | null {
  const storage = getStorage();
  if (!storage) return null;

  try {
    const raw = storage.getItem(accountSettingsStorageKey(userId));
    if (!raw) return null;
    const stored = JSON.parse(raw) as Partial<AccountSettings> | null;
    if (!stored || typeof stored !== "object" || Array.isArray(stored)) return null;

    return {
      theme: stored.theme === "light" ? "light" : "dark",
      accentColor: isAccentColor(stored.accentColor) ? stored.accentColor : DEFAULT_ACCOUNT_SETTINGS.accentColor,
      libraryOrder: Array.isArray(stored.libraryOrder)
        ? stored.libraryOrder.filter((id): id is string => typeof id === "string")
        : [],
      showMediaLibraries: stored.showMediaLibraries !== false,
      showContinueWatching: stored.showContinueWatching !== false,
      audioLanguage: typeof stored.audioLanguage === "string" ? stored.audioLanguage : DEFAULT_ACCOUNT_SETTINGS.audioLanguage,
      subtitleLanguage: typeof stored.subtitleLanguage === "string" ? stored.subtitleLanguage : DEFAULT_ACCOUNT_SETTINGS.subtitleLanguage,
      autoPlayNextEpisode: stored.autoPlayNextEpisode !== false,
      playedPercent: typeof stored.playedPercent === "number" && stored.playedPercent >= 1 && stored.playedPercent <= 100
        ? Math.trunc(stored.playedPercent)
        : DEFAULT_ACCOUNT_SETTINGS.playedPercent,
    };
  } catch {
    return null;
  }
}

export function saveAccountSettings(settings: AccountSettings, userId?: string): void {
  const storage = getStorage();
  if (!storage) return;

  try {
    storage.setItem(accountSettingsStorageKey(userId), JSON.stringify(settings));
  } catch {
    // Preferences are best-effort when browser storage is unavailable or full.
  }
}

export function moveLibrary(
  libraryIds: string[],
  index: number,
  direction: LibraryMoveDirection,
): string[] {
  const nextIndex = direction === "up" ? index - 1 : index + 1;
  if (index < 0 || index >= libraryIds.length || nextIndex < 0 || nextIndex >= libraryIds.length) {
    return libraryIds;
  }

  const next = [...libraryIds];
  [next[index], next[nextIndex]] = [next[nextIndex], next[index]];
  return next;
}

export function orderLibraries<T extends { id: string }>(libraries: T[], savedOrder: string[]): T[] {
  const positions = new Map(savedOrder.map((id, index) => [id, index]));
  return [...libraries].sort((left, right) => (positions.get(left.id) ?? Number.MAX_SAFE_INTEGER) - (positions.get(right.id) ?? Number.MAX_SAFE_INTEGER));
}

export function applyAccountTheme(theme: LuxTheme): void {
  if (typeof document !== "undefined") {
    document.documentElement.dataset.luxTheme = theme;
    document.documentElement.classList.toggle("dark", theme !== "light");
    document.documentElement.style.colorScheme = theme;
    const favicon = document.querySelector<HTMLLinkElement>('link[rel="icon"]');
    if (favicon) favicon.href = theme === "light" ? "/favicon.svg" : "/favicon-white.svg";
    const themeColor = document.querySelector<HTMLMetaElement>('meta[name="theme-color"]');
    if (themeColor) themeColor.content = theme === "light" ? "#ffffff" : "#000000";
    const statusBar = document.querySelector<HTMLMetaElement>('meta[name="apple-mobile-web-app-status-bar-style"]');
    if (statusBar) statusBar.content = theme === "light" ? "default" : "black-translucent";
  }
  const storage = getStorage();
  if (storage) {
    try {
      storage.setItem("hexgate_theme", theme);
    } catch {
      // Ignore storage write errors when syncing theme with embedded Hexgate.
    }
  }
}

export function applyAccountAccent(accentColor: LuxAccentColor): void {
  if (typeof document !== "undefined") {
    document.documentElement.dataset.luxAccent = accentColor;
  }
}

function isAccentColor(value: unknown): value is LuxAccentColor {
  return value === "silver"
    || value === "podcast"
    || value === "berry"
    || value === "ocean"
    || value === "amber"
    || value === "mint";
}

function getStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}
