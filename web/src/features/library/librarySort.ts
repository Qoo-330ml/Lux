import type { LibrarySortBy, LibrarySortOrder } from "../../lib/api/client";
import type { Library } from "../../lib/api/types";

const LIBRARY_SORT_STORAGE_KEY = "lux.library.sort";

export type LibrarySortPreference = {
  sortBy: LibrarySortBy;
  sortOrder: LibrarySortOrder;
};

export const DEFAULT_LIBRARY_SORT_PREFERENCE: LibrarySortPreference = {
  sortBy: "Name",
  sortOrder: "Ascending",
};

export const LIBRARY_SORT_OPTIONS = [
  { value: "Name", label: "标题" },
  { value: "DateCreated", label: "最近添加" },
  { value: "PremiereDate", label: "发行日期" },
  { value: "CommunityRating", label: "评分" },
] as const;

export type HomeVideoFolderPathEntry = { id: string; title: string };

export function homeVideoFolderPath(value: string | null): HomeVideoFolderPathEntry[] {
  if (!value) return [];
  try {
    const parsed: unknown = JSON.parse(value);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter((entry): entry is HomeVideoFolderPathEntry => Boolean(
      entry
      && typeof entry === "object"
      && "id" in entry
      && typeof entry.id === "string"
      && entry.id
      && "title" in entry
      && typeof entry.title === "string",
    ));
  } catch {
    return [];
  }
}

export function libraryItemTypeFilter(kind?: Library["kind"]) {
  if (kind === "SERIES") return "SERIES";
  if (kind === "MOVIE") return "MOVIE";
  if (kind === "MIXED") return "MOVIE,SERIES";
  return undefined;
}

export function readLibrarySortPreference(libraryId: string): LibrarySortPreference {
  const storage = getStorage();
  if (!storage) return DEFAULT_LIBRARY_SORT_PREFERENCE;

  try {
    const stored = JSON.parse(storage.getItem(librarySortStorageKey(libraryId)) ?? "null") as Partial<LibrarySortPreference> | null;
    return {
      sortBy: isLibrarySortBy(stored?.sortBy) ? stored.sortBy : DEFAULT_LIBRARY_SORT_PREFERENCE.sortBy,
      sortOrder: isLibrarySortOrder(stored?.sortOrder) ? stored.sortOrder : DEFAULT_LIBRARY_SORT_PREFERENCE.sortOrder,
    };
  } catch {
    return DEFAULT_LIBRARY_SORT_PREFERENCE;
  }
}

export function saveLibrarySortPreference(libraryId: string, preference: LibrarySortPreference): void {
  const storage = getStorage();
  if (!storage) return;

  try {
    storage.setItem(librarySortStorageKey(libraryId), JSON.stringify(preference));
  } catch {
    // Sort preferences are best-effort when browser storage is unavailable or full.
  }
}

function librarySortStorageKey(libraryId: string): string {
  return `${LIBRARY_SORT_STORAGE_KEY}:${encodeURIComponent(libraryId)}`;
}

function isLibrarySortBy(value: unknown): value is LibrarySortBy {
  return value === "Name" || value === "DateCreated" || value === "PremiereDate" || value === "CommunityRating";
}

function isLibrarySortOrder(value: unknown): value is LibrarySortOrder {
  return value === "Ascending" || value === "Descending";
}

export function defaultSortOrderFor(sortBy: LibrarySortBy): LibrarySortOrder {
  return sortBy === "Name" ? "Ascending" : "Descending";
}

export function readLibrarySortFromSearchParams(params: URLSearchParams): Partial<LibrarySortPreference> {
  const rawSortBy = params.get("sortBy");
  const rawSortOrder = params.get("sortOrder");
  const sortBy = isLibrarySortBy(rawSortBy) ? rawSortBy : undefined;
  const sortOrder = isLibrarySortOrder(rawSortOrder) ? rawSortOrder : undefined;
  if (sortBy) {
    return {
      sortBy,
      sortOrder: sortOrder ?? defaultSortOrderFor(sortBy),
    };
  }
  return sortOrder ? { sortOrder } : {};
}

export function formatLibrarySortOrderLabel(sortBy: LibrarySortBy, sortOrder: LibrarySortOrder): string {
  const ascendingLabel = sortBy === "Name" ? "A → Z" : sortBy === "CommunityRating" ? "从低到高" : "从旧到新";
  const descendingLabel = sortBy === "Name" ? "Z → A" : sortBy === "CommunityRating" ? "从高到低" : "从新到旧";
  return sortOrder === "Ascending" ? ascendingLabel : descendingLabel;
}

function getStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}
