import {
  clearStoredRecentSearches,
  recentSearchesStorageKey,
} from "../../lib/api/session";

const MAX_RECENT_SEARCHES = 8;

function normalizedUserId(userId?: string | null): string | null {
  const trimmed = userId?.trim();
  return trimmed ? trimmed : null;
}

export function loadRecentSearches(userId?: string | null): string[] {
  const scopedUser = normalizedUserId(userId);
  if (!scopedUser || typeof window === "undefined") return [];
  try {
    const raw = window.localStorage.getItem(recentSearchesStorageKey(scopedUser));
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed
      .filter((entry): entry is string => typeof entry === "string" && entry.trim().length > 0)
      .slice(0, MAX_RECENT_SEARCHES);
  } catch {
    return [];
  }
}

function persistRecentSearches(terms: string[], userId?: string | null): string[] {
  const next = terms.slice(0, MAX_RECENT_SEARCHES);
  const scopedUser = normalizedUserId(userId);
  if (scopedUser && typeof window !== "undefined") {
    try {
      const storageKey = recentSearchesStorageKey(scopedUser);
      if (next.length) {
        window.localStorage.setItem(storageKey, JSON.stringify(next));
      } else {
        window.localStorage.removeItem(storageKey);
      }
    } catch {
      // Storage may be unavailable in private browsing or restricted contexts.
    }
  }
  return next;
}

export function addRecentSearch(current: string[], term: string, userId?: string | null): string[] {
  const trimmed = term.trim();
  if (!trimmed) return current;
  return persistRecentSearches([trimmed, ...current.filter((entry) => entry !== trimmed)], userId);
}

export function recordRecentSearch(term: string, userId?: string | null): string[] {
  const trimmed = term.trim();
  if (!trimmed) return loadRecentSearches(userId);
  return addRecentSearch(loadRecentSearches(userId), trimmed, userId);
}

export function removeRecentSearch(current: string[], term: string, userId?: string | null): string[] {
  return persistRecentSearches(current.filter((entry) => entry !== term), userId);
}

export function clearRecentSearches(userId?: string | null): string[] {
  const scopedUser = normalizedUserId(userId);
  if (scopedUser) {
    clearStoredRecentSearches(scopedUser);
  }
  return [];
}
