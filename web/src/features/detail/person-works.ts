import type { MediaItem, PersonDetail } from "../../lib/api/types";

export type YearGroup = {
  key: string;
  label: string;
  items: MediaItem[];
};

export type PersonWorksView = "grid" | "timeline";
export type PersonWorksSort = "year" | "rating";

const BIO_CLAMP_THRESHOLD = 110;

export function departmentLabel(department: string): string {
  const normalized = department.trim().toLowerCase();
  if (normalized === "acting") return "演员";
  if (normalized === "directing") return "导演";
  if (normalized === "writing") return "编剧";
  if (normalized === "production") return "制片";
  return department;
}

export function resolveWorkYear(item: MediaItem): number | undefined {
  if (item.productionYear != null && Number.isInteger(item.productionYear) && item.productionYear >= 1800 && item.productionYear <= 2999) {
    return item.productionYear;
  }
  const match = item.premiereDate?.match(/^(\d{4})\b/);
  if (!match) return undefined;
  const year = Number(match[1]);
  return Number.isInteger(year) && year >= 1800 && year <= 2999 ? year : undefined;
}

export function sortWorks(items: MediaItem[], sort: PersonWorksSort): MediaItem[] {
  return items
    .map((item, index) => ({ item, index, year: resolveWorkYear(item), rating: item.rating ?? -1 }))
    .sort((left, right) => {
      if (sort === "rating") {
        if (right.rating !== left.rating) return right.rating - left.rating;
        const leftYear = left.year ?? -1;
        const rightYear = right.year ?? -1;
        if (rightYear !== leftYear) return rightYear - leftYear;
        return left.index - right.index;
      }
      const leftYear = left.year ?? -1;
      const rightYear = right.year ?? -1;
      if (rightYear !== leftYear) return rightYear - leftYear;
      if (right.rating !== left.rating) return right.rating - left.rating;
      return left.index - right.index;
    })
    .map((entry) => entry.item);
}

export function groupWorksByYear(items: MediaItem[]): YearGroup[] {
  const byYear = new Map<number, MediaItem[]>();
  const unknown: MediaItem[] = [];
  for (const item of items) {
    const year = resolveWorkYear(item);
    if (year == null) {
      unknown.push(item);
      continue;
    }
    const bucket = byYear.get(year);
    if (bucket) {
      bucket.push(item);
    } else {
      byYear.set(year, [item]);
    }
  }
  const groups: YearGroup[] = Array.from(byYear.entries())
    .sort(([left], [right]) => right - left)
    .map(([year, groupItems]) => ({
      key: String(year),
      label: `${year}年`,
      items: groupItems,
    }));
  if (unknown.length > 0) {
    groups.push({ key: "unknown", label: "年份未知", items: unknown });
  }
  return groups;
}

export function computeWorksSummary(items: MediaItem[], total: number): { yearSpan?: string; total: number } {
  const years = items.map(resolveWorkYear).filter((year): year is number => year != null);
  if (years.length === 0) return { total };
  const minYear = Math.min(...years);
  const maxYear = Math.max(...years);
  return {
    yearSpan: minYear === maxYear ? `${minYear}年` : `${minYear}年–${maxYear}年`,
    total,
  };
}

export function computeWorksAverageRating(items: MediaItem[]): string | undefined {
  const ratings = items
    .map((item) => item.rating)
    .filter((rating): rating is number => typeof rating === "number" && Number.isFinite(rating) && rating > 0);
  if (ratings.length === 0) return undefined;
  return (ratings.reduce((sum, value) => sum + value, 0) / ratings.length).toFixed(1);
}

export function collectTypeCounts(items: MediaItem[]): Array<[string, number]> {
  const counts = new Map<string, number>();
  for (const item of items) {
    const key = item.itemType || "OTHER";
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  return Array.from(counts.entries());
}

export function buildBiographyText(detail: PersonDetail): string {
  if (detail.biography?.trim()) return detail.biography;
  const parts: string[] = [];
  if (detail.birthday && detail.placeOfBirth) {
    parts.push(`${detail.birthday}出生于${detail.placeOfBirth}`);
  } else if (detail.birthday) {
    parts.push(`生于 ${detail.birthday}`);
  } else if (detail.placeOfBirth) {
    parts.push(`出生于${detail.placeOfBirth}`);
  }
  if (detail.knownForDepartment) {
    parts.push(`主要从事 ${detail.knownForDepartment} 工作`);
  }
  return parts.length > 0 ? `${detail.name}，${parts.join("，")}。` : "暂无简介。";
}

export function shouldClampBiography(text: string): boolean {
  if (text.length > BIO_CLAMP_THRESHOLD) return true;
  return /<br\s*\/?>|\n/i.test(text);
}
