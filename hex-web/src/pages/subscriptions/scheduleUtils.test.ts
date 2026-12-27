import assert from "node:assert/strict"
import test from "node:test"

import {
  addDaysToISODate,
  buildMonthCalendarCells,
  buildWeekDates,
  diffISODays,
  formatEpisodeLabel,
  formatEpisodeRangeLabel,
  formatScheduleDayLabel,
  formatScheduleDayParts,
  formatShortAirDate,
  getMondayOfISOWeek,
  groupDayEntriesByShow,
  groupScheduleEntriesByDate,
} from "./scheduleUtils.ts"

test("adds days cleanly across month and year boundaries without timezone drift", () => {
  assert.equal(addDaysToISODate("2026-12-31", 1), "2027-01-01")
  assert.equal(addDaysToISODate("2026-12-14", -1), "2026-12-13")
  assert.equal(addDaysToISODate("invalid", 1), "")
})

test("formats relative day labels and short air dates", () => {
  assert.equal(formatScheduleDayLabel("2026-12-14", "2026-12-14"), "今天 · 12月14日 周一")
  assert.equal(formatScheduleDayLabel("2026-12-15", "2026-12-14"), "明天 · 12月15日 周二")
  assert.equal(formatScheduleDayLabel("2026-12-13", "2026-12-14"), "昨天 · 12月13日 周日")
  assert.equal(formatScheduleDayLabel("2027-01-02", "2026-12-14"), "2027年1月2日 周六")

  assert.equal(formatShortAirDate("2026-12-14", "2026-12-14"), "今天")
  assert.equal(formatShortAirDate("2026-12-15", "2026-12-14"), "明天")
  assert.equal(formatShortAirDate("2026-12-18", "2026-12-14"), "12-18")
  assert.equal(formatShortAirDate("2027-01-02", "2026-12-14"), "2027-01-02")
})

test("formats episode labels for movie and tv", () => {
  assert.equal(formatEpisodeLabel("movie", 0, 0), "正片")
  assert.equal(formatEpisodeLabel("tv", 1, 5), "S01E05")
  assert.equal(formatEpisodeLabel("tv", 12, 10), "S12E10")
})

test("builds Monday-first month calendar grid cells", () => {
  // 2026-12-01 is Tuesday -> grid starts on Monday 2026-11-30 and has 35 cells (5 rows).
  const cells = buildMonthCalendarCells(2026, 12)
  assert.equal(cells.length, 35)
  assert.deepEqual(cells[0], { dateStr: "2026-11-30", day: 30, inCurrentMonth: false })
  assert.deepEqual(cells[1], { dateStr: "2026-12-01", day: 1, inCurrentMonth: true })
  assert.deepEqual(cells[cells.length - 1], { dateStr: "2027-01-03", day: 3, inCurrentMonth: false })
})

test("groups schedule entries chronologically by air_date", () => {
  const groups = groupScheduleEntriesByDate([
    { id: 1, air_date: "2026-12-16" },
    { id: 2, air_date: "2026-12-14" },
    { id: 3, air_date: "2026-12-16" },
    { id: 4, air_date: "  " },
  ])
  assert.equal(groups.length, 2)
  assert.equal(groups[0].date, "2026-12-14")
  assert.deepEqual(groups[0].items.map(i => i.id), [2])
  assert.equal(groups[1].date, "2026-12-16")
  assert.deepEqual(groups[1].items.map(i => i.id), [1, 3])
})

test("groups day entries by subscription and formats episode ranges", () => {
  const grouped = groupDayEntriesByShow([
    { subscription_id: 101, kind: "tv", season_number: 1, episode_number: 22 },
    { subscription_id: 102, kind: "tv", season_number: 1, episode_number: 11 },
    { subscription_id: 101, kind: "tv", season_number: 1, episode_number: 20 },
    { subscription_id: 101, kind: "tv", season_number: 1, episode_number: 21 },
  ])
  assert.equal(grouped.length, 2)
  assert.equal(grouped[0].subscriptionId, 101)
  assert.deepEqual(grouped[0].items.map(i => i.episode_number), [20, 21, 22])
  assert.equal(formatEpisodeRangeLabel(grouped[0].items), "S01E20–22")
  assert.equal(formatEpisodeRangeLabel(grouped[1].items), "S01E11")

  assert.equal(
    formatEpisodeRangeLabel([
      { kind: "tv", season_number: 1, episode_number: 3 },
      { kind: "tv", season_number: 1, episode_number: 6 },
    ]),
    "S01 · 2 集",
  )
  assert.equal(
    formatEpisodeRangeLabel([{ kind: "movie", season_number: 0, episode_number: 0 }]),
    "正片",
  )
})

test("computes Monday-first ISO weeks and day heading parts", () => {
  assert.equal(diffISODays("2026-12-18", "2026-12-16"), 2)
  assert.equal(getMondayOfISOWeek("2026-12-16"), "2026-12-14")
  assert.equal(getMondayOfISOWeek("2026-12-20"), "2026-12-14")

  const thisWeek = buildWeekDates("2026-12-16", 0)
  assert.equal(thisWeek.length, 7)
  assert.equal(thisWeek[0], "2026-12-14")
  assert.equal(thisWeek[6], "2026-12-20")

  const nextWeek = buildWeekDates("2026-12-16", 1)
  assert.equal(nextWeek[0], "2026-12-21")
  assert.equal(nextWeek[6], "2026-12-27")

  assert.deepEqual(formatScheduleDayParts("2026-12-16", "2026-12-16"), { title: "今天", subtitle: "12月16日 周三" })
  assert.deepEqual(formatScheduleDayParts("2026-12-17", "2026-12-16"), { title: "明天", subtitle: "12月17日 周四" })
  assert.deepEqual(formatScheduleDayParts("2026-12-18", "2026-12-16"), { title: "后天", subtitle: "12月18日 周五" })
  assert.deepEqual(formatScheduleDayParts("2026-12-22", "2026-12-16"), { title: "12月22日", subtitle: "周二 · 6天后" })
})
