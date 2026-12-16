const RECENT_SEARCHES_KEY = "lux.search.recent.v1";
const MAX_RECENT_SEARCHES = 8;

export function loadRecentSearches(): string[] {
  if (typeof window === "undefined") return [];
  try {
    const raw = window.localStorage.getItem(RECENT_SEARCHES_KEY);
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

function persistRecentSearches(terms: string[]): string[] {
  const next = terms.slice(0, MAX_RECENT_SEARCHES);
  if (typeof window !== "undefined") {
    try {
      if (next.length) {
        window.localStorage.setItem(RECENT_SEARCHES_KEY, JSON.stringify(next));
      } else {
        window.localStorage.removeItem(RECENT_SEARCHES_KEY);
      }
    } catch {
      // Storage may be unavailable in private browsing or restricted contexts.
    }
  }
  return next;
}

export function addRecentSearch(current: string[], term: string): string[] {
  const trimmed = term.trim();
  if (!trimmed) return current;
  return persistRecentSearches([trimmed, ...current.filter((entry) => entry !== trimmed)]);
}

export function removeRecentSearch(current: string[], term: string): string[] {
  return persistRecentSearches(current.filter((entry) => entry !== term));
}

export function clearRecentSearches(): string[] {
  return persistRecentSearches([]);
}
