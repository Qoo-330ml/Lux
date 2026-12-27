const WEEKDAYS_CN = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"]

export type CalendarDayCell = {
  dateStr: string
  day: number
  inCurrentMonth: boolean
}

export function pad2(n: number): string {
  return String(n).padStart(2, "0")
}

export function getLocalTodayString(now: Date = new Date()): string {
  return `${now.getFullYear()}-${pad2(now.getMonth() + 1)}-${pad2(now.getDate())}`
}

export function parseISODateParts(dateStr: string): { year: number; month: number; day: number } | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(dateStr.trim())
  if (!m) return null
  const year = Number(m[1])
  const month = Number(m[2])
  const day = Number(m[3])
  if (month < 1 || month > 12 || day < 1 || day > 31) return null
  const probe = new Date(Date.UTC(year, month - 1, day))
  if (
    probe.getUTCFullYear() !== year ||
    probe.getUTCMonth() !== month - 1 ||
    probe.getUTCDate() !== day
  ) {
    return null
  }
  return { year, month, day }
}

export function addDaysToISODate(dateStr: string, deltaDays: number): string {
  const parts = parseISODateParts(dateStr)
  if (!parts) return ""
  const dt = new Date(Date.UTC(parts.year, parts.month - 1, parts.day + deltaDays))
  return `${dt.getUTCFullYear()}-${pad2(dt.getUTCMonth() + 1)}-${pad2(dt.getUTCDate())}`
}

export function diffISODays(dateA: string, dateB: string): number {
  const a = parseISODateParts(dateA)
  const b = parseISODateParts(dateB)
  if (!a || !b) return 0
  const utcA = Date.UTC(a.year, a.month - 1, a.day)
  const utcB = Date.UTC(b.year, b.month - 1, b.day)
  return Math.round((utcA - utcB) / 86400000)
}

export function getWeekdayCN(dateStr: string): string {
  const parts = parseISODateParts(dateStr)
  if (!parts) return ""
  const dt = new Date(Date.UTC(parts.year, parts.month - 1, parts.day))
  return WEEKDAYS_CN[dt.getUTCDay()] ?? ""
}

export function formatScheduleDayParts(
  dateStr: string,
  todayStr: string,
): { title: string; subtitle: string } {
  const parts = parseISODateParts(dateStr)
  if (!parts) return { title: dateStr, subtitle: "" }
  const weekday = getWeekdayCN(dateStr)
  const todayParts = parseISODateParts(todayStr)
  const sameYear = todayParts ? parts.year === todayParts.year : true
  const dateText = sameYear ? `${parts.month}月${parts.day}日` : `${parts.year}年${parts.month}月${parts.day}日`
  const diff = todayStr ? diffISODays(dateStr, todayStr) : Number.NaN

  if (diff === 0) return { title: "今天", subtitle: `${dateText} ${weekday}` }
  if (diff === 1) return { title: "明天", subtitle: `${dateText} ${weekday}` }
  if (diff === 2) return { title: "后天", subtitle: `${dateText} ${weekday}` }
  if (diff === -1) return { title: "昨天", subtitle: `${dateText} ${weekday}` }
  if (Number.isFinite(diff) && diff > 2) {
    return { title: dateText, subtitle: `${weekday} · ${diff}天后` }
  }
  return { title: dateText, subtitle: weekday }
}

export function formatScheduleDayLabel(dateStr: string, todayStr: string): string {
  const parts = parseISODateParts(dateStr)
  if (!parts) return dateStr
  const weekday = getWeekdayCN(dateStr)
  const todayParts = parseISODateParts(todayStr)
  const sameYear = todayParts ? parts.year === todayParts.year : true
  const dateText = sameYear ? `${parts.month}月${parts.day}日` : `${parts.year}年${parts.month}月${parts.day}日`

  if (dateStr === todayStr) return `今天 · ${dateText} ${weekday}`
  if (todayStr && dateStr === addDaysToISODate(todayStr, 1)) return `明天 · ${dateText} ${weekday}`
  if (todayStr && dateStr === addDaysToISODate(todayStr, -1)) return `昨天 · ${dateText} ${weekday}`
  return `${dateText} ${weekday}`
}

export function formatShortAirDate(dateStr: string, todayStr: string): string {
  const parts = parseISODateParts(dateStr)
  if (!parts) return dateStr
  if (dateStr === todayStr) return "今天"
  if (todayStr && dateStr === addDaysToISODate(todayStr, 1)) return "明天"
  const todayParts = parseISODateParts(todayStr)
  if (todayParts && parts.year !== todayParts.year) {
    return `${parts.year}-${pad2(parts.month)}-${pad2(parts.day)}`
  }
  return `${pad2(parts.month)}-${pad2(parts.day)}`
}

export function formatEpisodeLabel(kind: string, season: number, episode: number): string {
  if (kind === "movie") return "正片"
  if (season >= 0 && episode > 0) {
    return `S${pad2(season)}E${pad2(episode)}`
  }
  if (episode > 0) return `E${pad2(episode)}`
  return "正片"
}

export function buildMonthCalendarCells(year: number, month: number): CalendarDayCell[] {
  const firstDay = new Date(Date.UTC(year, month - 1, 1))
  // Convert Sunday=0..Saturday=6 into Monday=0..Sunday=6
  const startOffset = (firstDay.getUTCDay() + 6) % 7
  const daysInMonth = new Date(Date.UTC(year, month, 0)).getUTCDate()
  const totalCells = Math.ceil((startOffset + daysInMonth) / 7) * 7

  const firstMonthStr = `${year}-${pad2(month)}-01`
  const gridStartStr = addDaysToISODate(firstMonthStr, -startOffset)
  const cells: CalendarDayCell[] = []
  for (let i = 0; i < totalCells; i++) {
    const dateStr = addDaysToISODate(gridStartStr, i)
    const parts = parseISODateParts(dateStr)!
    cells.push({
      dateStr,
      day: parts.day,
      inCurrentMonth: parts.year === year && parts.month === month,
    })
  }
  return cells
}

export function groupScheduleEntriesByDate<T extends { air_date: string }>(
  items: T[],
): Array<{ date: string; items: T[] }> {
  const map = new Map<string, T[]>()
  for (const item of items) {
    const date = item.air_date.trim()
    if (!date) continue
    const list = map.get(date) || []
    list.push(item)
    map.set(date, list)
  }
  return Array.from(map.entries())
    .sort((a, b) => a[0].localeCompare(b[0]))
    .map(([date, list]) => ({ date, items: list }))
}

export function groupDayEntriesByShow<
  T extends { subscription_id: number; season_number: number; episode_number: number },
>(items: T[]): Array<{ subscriptionId: number; items: T[] }> {
  const map = new Map<number, T[]>()
  for (const item of items) {
    const list = map.get(item.subscription_id) || []
    list.push(item)
    map.set(item.subscription_id, list)
  }
  return Array.from(map.entries()).map(([subscriptionId, list]) => ({
    subscriptionId,
    items: [...list].sort(
      (a, b) => a.season_number - b.season_number || a.episode_number - b.episode_number,
    ),
  }))
}

export function formatEpisodeRangeLabel(
  items: Array<{ kind: string; season_number: number; episode_number: number }>,
): string {
  if (items.length === 0) return ""
  const first = items[0]
  if (first.kind === "movie") return "正片"
  if (items.length === 1) {
    return formatEpisodeLabel(first.kind, first.season_number, first.episode_number)
  }
  const sorted = [...items].sort(
    (a, b) => a.season_number - b.season_number || a.episode_number - b.episode_number,
  )
  const head = sorted[0]
  const tail = sorted[sorted.length - 1]
  const sameSeason = sorted.every(it => it.season_number === head.season_number)
  if (sameSeason && head.season_number >= 0 && head.episode_number > 0) {
    let contiguous = true
    for (let i = 1; i < sorted.length; i++) {
      if (sorted[i].episode_number !== sorted[i - 1].episode_number + 1) {
        contiguous = false
        break
      }
    }
    if (contiguous) {
      return `S${pad2(head.season_number)}E${pad2(head.episode_number)}–${pad2(tail.episode_number)}`
    }
    return `S${pad2(head.season_number)} · ${sorted.length} 集`
  }
  return `${sorted.length} 集`
}

export function getMondayOfISOWeek(dateStr: string): string {
  const parts = parseISODateParts(dateStr)
  if (!parts) return ""
  const dt = new Date(Date.UTC(parts.year, parts.month - 1, parts.day))
  const mondayOffset = (dt.getUTCDay() + 6) % 7
  return addDaysToISODate(dateStr, -mondayOffset)
}

export function buildWeekDates(anchorDateStr: string, weekOffset: number = 0): string[] {
  const monday = getMondayOfISOWeek(anchorDateStr)
  if (!monday) return []
  const shiftedMonday = addDaysToISODate(monday, weekOffset * 7)
  const out: string[] = []
  for (let i = 0; i < 7; i++) {
    out.push(addDaysToISODate(shiftedMonday, i))
  }
  return out
}

const SHOW_ACCENT_PALETTE = [
  "#2563eb", // blue
  "#dc2626", // red
  "#0d9488", // teal
  "#d97706", // amber
  "#7c3aed", // violet
  "#db2777", // pink
  "#0284c7", // sky
  "#16a34a", // emerald
]

export function getShowAccentColor(subscriptionId: number): string {
  const idx = Math.abs(Math.trunc(subscriptionId)) % SHOW_ACCENT_PALETTE.length
  return SHOW_ACCENT_PALETTE[idx]
}
