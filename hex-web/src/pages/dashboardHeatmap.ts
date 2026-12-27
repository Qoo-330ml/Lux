export interface PlaybackHeatmapPointLike {
  date: string
  count: number
}

export interface PlaybackHeatmapWeekLike {
  start_date: string
  end_date: string
}

export interface PlaybackHeatmapDay {
  date: string
  count: number
}

export interface PlaybackCalendarDay {
  date: string
  dayOfMonth: number
  count: number
  inRange: boolean
}

export interface PlaybackCalendarMonth {
  key: string
  year: number
  month: number
  label: string
  leadingEmptyDays: number
  days: PlaybackCalendarDay[]
  total: number
  activeDays: number
}

export type PlaybackHeatLevel = 0 | 1 | 2 | 3 | 4

export function getPlaybackHeatLevel(count: number, maxCount: number): PlaybackHeatLevel {
  if (count <= 0 || maxCount <= 0) return 0
  const ratio = count / maxCount
  if (ratio >= 0.75) return 4
  if (ratio >= 0.5) return 3
  if (ratio >= 0.25) return 2
  return 1
}

function parseDateParts(dateKey: string): { year: number; month: number; day: number } | null {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(dateKey)
  if (!match) return null
  const year = Number(match[1])
  const month = Number(match[2])
  const day = Number(match[3])
  if (!Number.isInteger(year) || month < 1 || month > 12 || day < 1 || day > 31) return null
  return { year, month, day }
}

function formatDateKey(year: number, month: number, day: number) {
  return `${year}-${String(month).padStart(2, "0")}-${String(day).padStart(2, "0")}`
}

export function buildPlaybackCalendarMonths(
  weeks: ReadonlyArray<PlaybackHeatmapWeekLike>,
  dailyCounts: ReadonlyMap<string, number>,
  maxMonths = 3,
  referenceDate?: string,
): PlaybackCalendarMonth[] {
  if (weeks.length === 0 || maxMonths <= 0) return []
  const rangeStart = weeks[0].start_date
  const rawRangeEnd = weeks[weeks.length - 1].end_date
  let rangeEnd = rawRangeEnd

  if (referenceDate && parseDateParts(referenceDate) && referenceDate >= rangeStart && referenceDate < rawRangeEnd) {
    let latestActiveDate = ""
    for (const [date, count] of dailyCounts.entries()) {
      if (count > 0 && date <= rawRangeEnd && date > latestActiveDate) {
        latestActiveDate = date
      }
    }
    rangeEnd = latestActiveDate > referenceDate ? latestActiveDate : referenceDate
  }

  const startParts = parseDateParts(rangeStart)
  const endParts = parseDateParts(rangeEnd)
  if (!startParts || !endParts) return []

  const coveredMonths: Array<{ year: number; month: number }> = []
  let cursorYear = startParts.year
  let cursorMonth = startParts.month
  while (cursorYear < endParts.year || (cursorYear === endParts.year && cursorMonth <= endParts.month)) {
    coveredMonths.push({ year: cursorYear, month: cursorMonth })
    cursorMonth += 1
    if (cursorMonth > 12) {
      cursorMonth = 1
      cursorYear += 1
    }
  }

  return coveredMonths.slice(-maxMonths).map(({ year, month }) => {
    const firstDay = new Date(Date.UTC(year, month - 1, 1))
    const leadingEmptyDays = (firstDay.getUTCDay() + 6) % 7
    const daysInMonth = new Date(Date.UTC(year, month, 0)).getUTCDate()
    const days: PlaybackCalendarDay[] = []
    let total = 0
    let activeDays = 0

    for (let dayOfMonth = 1; dayOfMonth <= daysInMonth; dayOfMonth += 1) {
      const date = formatDateKey(year, month, dayOfMonth)
      const inRange = date >= rangeStart && date <= rangeEnd
      const count = inRange ? (dailyCounts.get(date) || 0) : 0
      if (inRange) {
        total += count
        if (count > 0) activeDays += 1
      }
      days.push({ date, dayOfMonth, count, inRange })
    }

    return {
      key: `${year}-${String(month).padStart(2, "0")}`,
      year,
      month,
      label: `${year} 年 ${month} 月`,
      leadingEmptyDays,
      days,
      total,
      activeDays,
    }
  })
}

export function takeRecentPlaybackHeatmapWeeks<T>(weeks: ReadonlyArray<T>, maxWeeks = 12) {
  if (maxWeeks <= 0) return []
  return weeks.slice(-maxWeeks)
}

export function aggregatePlaybackCountsByDate(points: ReadonlyArray<PlaybackHeatmapPointLike>) {
  const counts = new Map<string, number>()
  for (const point of points) {
    if (!point.date) continue
    const count = Number.isFinite(point.count) ? point.count : 0
    counts.set(point.date, (counts.get(point.date) || 0) + count)
  }
  return counts
}

export function buildPlaybackHeatmapWeek(week: PlaybackHeatmapWeekLike, dailyCounts: ReadonlyMap<string, number>) {
  const start = new Date(`${week.start_date}T00:00:00`)
  return Array.from({ length: 7 }, (_, dayIndex): PlaybackHeatmapDay => {
    const date = new Date(start)
    date.setDate(date.getDate() + dayIndex)
    const dateKey = date.toLocaleDateString("sv-SE")
    return { date: dateKey, count: dailyCounts.get(dateKey) || 0 }
  })
}

export function formatPlaybackHeatmapMonth(dateKey: string) {
  const date = new Date(`${dateKey}T00:00:00`)
  return Number.isNaN(date.getTime()) ? "" : `${date.getMonth() + 1}月`
}

export function formatPlaybackHeatmapWeekLabel(dateKey: string) {
  const date = new Date(`${dateKey}T00:00:00`)
  return Number.isNaN(date.getTime()) ? "" : `${date.getMonth() + 1}/${date.getDate()}`
}
