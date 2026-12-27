import assert from "node:assert/strict"
import test from "node:test"

import {
  aggregatePlaybackCountsByDate,
  buildPlaybackCalendarMonths,
  buildPlaybackHeatmapWeek,
  formatPlaybackHeatmapMonth,
  formatPlaybackHeatmapWeekLabel,
  getPlaybackHeatLevel,
  takeRecentPlaybackHeatmapWeeks,
} from "./dashboardHeatmap.ts"

test("keeps only the most recent twelve weeks for the dashboard", () => {
  const weeks = ["week-1", "week-2", "week-3", "week-4", "week-5", "week-6", "week-7", "week-8", "week-9", "week-10", "week-11", "week-12", "week-13"]

  assert.deepEqual(takeRecentPlaybackHeatmapWeeks(weeks), ["week-2", "week-3", "week-4", "week-5", "week-6", "week-7", "week-8", "week-9", "week-10", "week-11", "week-12", "week-13"])
})

test("aggregates hourly playback points into daily totals", () => {
  const counts = aggregatePlaybackCountsByDate([
    { date: "2026-07-13", count: 2 },
    { date: "2026-07-13", count: 3 },
    { date: "2026-07-14", count: 1 },
  ])

  assert.deepEqual([...counts.entries()], [
    ["2026-07-13", 5],
    ["2026-07-14", 1],
  ])
})

test("builds seven day cells from a Monday week start", () => {
  const days = buildPlaybackHeatmapWeek(
    { start_date: "2026-07-13", end_date: "2026-07-19" },
    new Map([["2026-07-15", 4]]),
  )

  assert.deepEqual(days, [
    { date: "2026-07-13", count: 0 },
    { date: "2026-07-14", count: 0 },
    { date: "2026-07-15", count: 4 },
    { date: "2026-07-16", count: 0 },
    { date: "2026-07-17", count: 0 },
    { date: "2026-07-18", count: 0 },
    { date: "2026-07-19", count: 0 },
  ])
})

test("formats month labels for the heatmap axis", () => {
  assert.equal(formatPlaybackHeatmapMonth("2026-07-13"), "7月")
  assert.equal(formatPlaybackHeatmapMonth("invalid"), "")
})

test("formats week start labels for the heatmap axis", () => {
  assert.equal(formatPlaybackHeatmapWeekLabel("2026-07-13"), "7/13")
  assert.equal(formatPlaybackHeatmapWeekLabel("invalid"), "")
})

test("builds three natural calendar months with Monday offsets and range bounds", () => {
  const weeks = [
    { start_date: "2026-10-05", end_date: "2026-10-11" },
    { start_date: "2026-12-21", end_date: "2026-12-27" },
  ]
  const counts = new Map([
    ["2026-10-04", 99], // out of range before rangeStart
    ["2026-10-05", 5],
    ["2026-12-24", 46],
    ["2026-12-28", 88], // out of range after rangeEnd
  ])

  const months = buildPlaybackCalendarMonths(weeks, counts, 3)

  assert.deepEqual(
    months.map(m => ({ key: m.key, label: m.label, total: m.total, activeDays: m.activeDays, leadingEmptyDays: m.leadingEmptyDays, dayCount: m.days.length })),
    [
      { key: "2026-10", label: "2026 年 10 月", total: 5, activeDays: 1, leadingEmptyDays: 3, dayCount: 31 },
      { key: "2026-11", label: "2026 年 11 月", total: 0, activeDays: 0, leadingEmptyDays: 6, dayCount: 30 },
      { key: "2026-12", label: "2026 年 12 月", total: 46, activeDays: 1, leadingEmptyDays: 1, dayCount: 31 },
    ],
  )
  assert.equal(months[0].days[3].inRange, false)
  assert.equal(months[0].days[3].count, 0)
  assert.equal(months[0].days[4].inRange, true)
  assert.equal(months[0].days[4].count, 5)
  assert.equal(months[2].days[27].inRange, false)
  assert.equal(months[2].days[27].count, 0)
})

test("caps calendar months to the most recent three across a year boundary", () => {
  const weeks = [
    { start_date: "2026-10-26", end_date: "2026-11-01" },
    { start_date: "2027-01-11", end_date: "2027-01-17" },
  ]

  const months = buildPlaybackCalendarMonths(weeks, new Map([["2027-01-15", 12]]), 3)

  assert.deepEqual(
    months.map(m => m.key),
    ["2026-11", "2026-12", "2027-01"],
  )
  assert.equal(months[2].total, 12)
})

test("maps daily counts into five heat levels", () => {
  assert.equal(getPlaybackHeatLevel(0, 40), 0)
  assert.equal(getPlaybackHeatLevel(5, 0), 0)
  assert.equal(getPlaybackHeatLevel(8, 40), 1)
  assert.equal(getPlaybackHeatLevel(10, 40), 2)
  assert.equal(getPlaybackHeatLevel(20, 40), 3)
  assert.equal(getPlaybackHeatLevel(30, 40), 4)
})

test("handles leap years, non-leap years, and century rules accurately", () => {
  const leap2028 = buildPlaybackCalendarMonths(
    [{ start_date: "2028-02-01", end_date: "2028-02-29" }],
    new Map([["2028-02-29", 7]]),
    3,
  )
  assert.equal(leap2028[0].days.length, 29)
  assert.equal(leap2028[0].leadingEmptyDays, 1) // 2028-02-01 is Tuesday
  assert.equal(leap2028[0].days[28].date, "2028-02-29")
  assert.equal(leap2028[0].days[28].count, 7)

  const common2026 = buildPlaybackCalendarMonths(
    [{ start_date: "2026-02-01", end_date: "2026-02-28" }],
    new Map(),
    3,
  )
  assert.equal(common2026[0].days.length, 28)
  assert.equal(common2026[0].leadingEmptyDays, 6) // 2026-02-01 is Sunday

  const centuryNonLeap2100 = buildPlaybackCalendarMonths(
    [{ start_date: "2100-02-01", end_date: "2100-02-28" }],
    new Map(),
    3,
  )
  assert.equal(centuryNonLeap2100[0].days.length, 28)

  const centuryLeap2400 = buildPlaybackCalendarMonths(
    [{ start_date: "2400-02-01", end_date: "2400-02-29" }],
    new Map(),
    3,
  )
  assert.equal(centuryLeap2400[0].days.length, 29)
})

test("does not prematurely show an empty next month when the current week crosses a month boundary", () => {
  const weeks = [
    { start_date: "2026-10-12", end_date: "2026-10-18" },
    { start_date: "2026-12-28", end_date: "2027-01-03" },
  ]
  const counts = new Map([["2026-12-29", 15]])

  const months = buildPlaybackCalendarMonths(weeks, counts, 3, "2026-12-29")

  assert.deepEqual(
    months.map(m => m.key),
    ["2026-10", "2026-11", "2026-12"],
  )
  assert.equal(months[2].days[28].inRange, true) // 2026-12-29
  assert.equal(months[2].days[29].inRange, false) // 2026-12-30 (future)
})

test("preserves server-recorded counts ahead of browser referenceDate across timezones", () => {
  const weeks = [
    { start_date: "2026-10-12", end_date: "2026-10-18" },
    { start_date: "2026-12-28", end_date: "2027-01-03" },
  ]
  const counts = new Map([["2026-12-30", 4]])

  const months = buildPlaybackCalendarMonths(weeks, counts, 3, "2026-12-29")

  assert.equal(months[2].days[29].date, "2026-12-30")
  assert.equal(months[2].days[29].inRange, true)
  assert.equal(months[2].days[29].count, 4)
})
