import type { QueryClient } from "@tanstack/react-query";
import { queryKeys } from "./query-keys";
import type { AuthSession } from "./types";
import { csrfCookie, writeClientCookie, writeStoredCsrfToken } from "./transport";

export const SESSION_LOGOUT_STORAGE_KEY = "lux_session_logout_at";
export const LEGACY_RECENT_SEARCHES_KEY = "lux.search.recent.v1";
export const RECENT_SEARCHES_STORAGE_PREFIX = "lux.search.recent.v2:";
export const HOME_LIBRARY_IDS_STORAGE_PREFIX = "lux.home-library-ids.v1:";

export function clearHomeLibraryIdsCache(userId?: string | null) {
  if (typeof window === "undefined") return;
  try {
    if (userId && userId.trim()) {
      window.sessionStorage.removeItem(`${HOME_LIBRARY_IDS_STORAGE_PREFIX}${encodeURIComponent(userId.trim())}`);
      return;
    }
    for (let index = window.sessionStorage.length - 1; index >= 0; index -= 1) {
      const key = window.sessionStorage.key(index);
      if (key && key.startsWith(HOME_LIBRARY_IDS_STORAGE_PREFIX)) {
        window.sessionStorage.removeItem(key);
      }
    }
  } catch {
    // Restricted storage policies should not prevent logout.
  }
}

export function recentSearchesStorageKey(userId: string): string {
  return `${RECENT_SEARCHES_STORAGE_PREFIX}${encodeURIComponent(userId)}`;
}

/**
 * Removes stored recent searches for a specific user (or all users when `userId` is omitted),
 * plus any legacy unscoped key so search history never leaks across accounts after logout.
 */
export function clearStoredRecentSearches(userId?: string | null) {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.removeItem(LEGACY_RECENT_SEARCHES_KEY);
    if (userId && userId.trim()) {
      window.localStorage.removeItem(recentSearchesStorageKey(userId.trim()));
      return;
    }
    for (let index = window.localStorage.length - 1; index >= 0; index -= 1) {
      const key = window.localStorage.key(index);
      if (key && key.startsWith(RECENT_SEARCHES_STORAGE_PREFIX)) {
        window.localStorage.removeItem(key);
      }
    }
  } catch {
    // Restricted storage policies should not prevent logout.
  }
}

/**
 * Query roots that outlive a session.
 *
 * - `me` decides between the login page and the shell in `App`. Dropping it detaches the observer
 *   that reports the `401`, so it is invalidated instead of removed.
 * - `setup` / `setup/database` describe the server before anybody signed in, and `login-background`
 *   is the artwork the login page shows. Removing them makes the app flash "正在启动 Lux" (and land
 *   on the error screen when that request then fails) on its way back to the login page.
 *
 * Everything else in `query-keys.ts` is account-scoped, so this stays a short deny-list: a new
 * user-data key is cleared automatically instead of silently leaking into the next session.
 */
const SESSION_SURVIVING_ROOTS: readonly string[] = [
  queryKeys.me[0],
  queryKeys.setup[0],
  queryKeys.loginBackground[0],
];

/**
 * Drops every account-scoped cached query and leaves the session query alone.
 *
 * The QueryClient is a page-wide singleton (`web/src/main.tsx`) that outlives a login, and most
 * query keys carry no user dimension (`home/*`, `favorites`, `watch-history`, `playback`,
 * `admin/*`). With `staleTime: 60_000` and `refetchOnWindowFocus: false` a second account signing
 * in on the same tab would otherwise keep reading the previous account's continue-watching,
 * history and favorites until those entries go stale.
 *
 * `App` uses this when `/auth/me` answers `401` on its own (a reconnect, or an explicit
 * invalidation): nothing there may touch `me`, because refetching a query that already answers
 * `401` would just repeat it.
 */
export function clearUserCaches(queryClient: QueryClient) {
  const userId = queryClient.getQueryData<AuthSession>(queryKeys.me)?.user?.id;
  clearStoredRecentSearches(userId);
  clearHomeLibraryIdsCache(userId);
  queryClient.removeQueries({
    predicate: (query) => !SESSION_SURVIVING_ROOTS.includes(String(query.queryKey[0])),
  });
}

export function clearLocalAuthTokens() {
  writeStoredCsrfToken(null);
  writeClientCookie(csrfCookie, "", 0);
}

export function broadcastSessionLogout() {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(SESSION_LOGOUT_STORAGE_KEY, `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`);
  } catch {
    // Restricted storage policies should not prevent local logout.
  }
}

export function subscribeCrossTabLogout(onLogout: () => void): () => void {
  if (typeof window === "undefined") return () => {};
  const handleStorage = (event: StorageEvent) => {
    if (event.key !== SESSION_LOGOUT_STORAGE_KEY || !event.newValue) return;
    onLogout();
  };
  window.addEventListener("storage", handleStorage);
  return () => window.removeEventListener("storage", handleStorage);
}

/**
 * The full sign-out: drop the account's caches, then invalidate `me` so its observer re-reads the
 * session, gets `401` and hands the UI to the login page. Shared by the explicit logout and the
 * realtime "session revoked" path.
 */
export function clearSessionCaches(queryClient: QueryClient, options: { broadcast?: boolean } = {}) {
  clearUserCaches(queryClient);
  if (options.broadcast !== false) {
    broadcastSessionLogout();
  }
  void queryClient.invalidateQueries({ queryKey: queryKeys.me });
}
