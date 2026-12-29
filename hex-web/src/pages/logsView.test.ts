import test from "node:test"
import assert from "node:assert/strict"
import {
  buildLogViewModel,
  formatClockTime,
  formatDayGroupLabel,
  formatEntryForCopy,
  formatLogMetadata,
  formatLogTimestamp,
  formatShortPathFlow,
  getCategoryStyle,
  getLogDomainChannels,
  groupEntriesByDay,
  normalizeCategory,
  normalizeLogLevel,
  orderEntriesForDisplay,
  parseHexlogPayload,
  parseLogMessage,
  resolveChannelCategoryQuery,
  splitHighlightSegments,
  type LogEntry,
} from "./logsView.ts"

test("normalizeCategory trims and lowercases canonical categories", () => {
  assert.equal(normalizeCategory("SYSTEM"), "system")
  assert.equal(normalizeCategory(" 115 "), "115")
  assert.equal(normalizeCategory(""), "other")
  assert.equal(normalizeCategory("organizer"), "organizer")
  assert.equal(getCategoryStyle("organizer").label, "整理")
  assert.equal(getCategoryStyle("subscription").label, "订阅")
  assert.equal(getCategoryStyle("wechatwork").label, "企微")
  assert.equal(getCategoryStyle("hexpool").label, "HexPool")
})

test("normalizeLogLevel normalizes warning alias", () => {
  assert.equal(normalizeLogLevel("warning"), "warn")
  assert.equal(normalizeLogLevel("WARN"), "warn")
  assert.equal(normalizeLogLevel("error"), "error")
  assert.equal(normalizeLogLevel("success"), "success")
  assert.equal(normalizeLogLevel(""), "info")
})

test("parseLogMessage parses pipe-separated fields and tolerates segments without equals", () => {
  const parsed = parseLogMessage(
    "删除 Hexgate 用户记录后清理访客绑定失败 | 用户=alice | 用户ID=123 | 某段没有等号的报错",
  )
  assert.equal(parsed.summary, "删除 Hexgate 用户记录后清理访客绑定失败")
  assert.equal(parsed.fields.length, 2)
  assert.equal(parsed.fields[0].label, "用户")
  assert.equal(parsed.fields[0].value, "alice")
  assert.equal(parsed.fields[1].label, "详情")
  assert.equal(parsed.fields[1].value, "某段没有等号的报错")
})

test("parseLogMessage prioritizes error/resource/user fields for inline preview", () => {
  const parsed = parseLogMessage(
    "播放 (开始) | 来源=/video/a.mkv | 位置=上海 | 资源=黑客帝国 | Emby用户=neo | 115账号=main | IP=1.2.3.4",
  )
  assert.equal(parsed.summary, "播放 (开始)")
  assert.equal(parsed.inlineFields.length, 3)
  assert.deepEqual(
    parsed.inlineFields.map(f => f.label),
    ["资源", "用户", "账号"],
  )
})

test("formatLogTimestamp shows HH:mm:ss for today and includes date for older entries", () => {
  const now = new Date(2026, 11, 9, 23, 30, 0)
  const today = new Date(2026, 11, 9, 8, 5, 9).toISOString()
  const yesterday = new Date(2026, 11, 8, 19, 4, 2).toISOString()
  const lastYear = new Date(2025, 0, 15, 7, 8, 9).toISOString()

  assert.equal(formatLogTimestamp(today, now), "08:05:09")
  assert.equal(formatLogTimestamp(yesterday, now), "12-08 19:04:02")
  assert.equal(formatLogTimestamp(lastYear, now), "2025-01-15 07:08:09")
})

test("splitHighlightSegments highlights case-insensitive matches", () => {
  const segs = splitHighlightSegments("Emby 影子库同步完成 (emby)", "EMBY")
  assert.deepEqual(segs, [
    { text: "Emby", match: true },
    { text: " 影子库同步完成 (", match: false },
    { text: "emby", match: true },
    { text: ")", match: false },
  ])
})

test("orderEntriesForDisplay defaults to newest-first and reverses for terminal stream", () => {
  const entries: LogEntry[] = [
    { id: 3, time: "2026-12-09T12:00:03Z", level: "info", category: "system", message: "newest" },
    { id: 2, time: "2026-12-09T12:00:02Z", level: "info", category: "system", message: "middle" },
    { id: 1, time: "2026-12-09T12:00:01Z", level: "info", category: "system", message: "oldest" },
  ]
  assert.deepEqual(orderEntriesForDisplay(entries, "newest").map(e => e.id), [3, 2, 1])
  assert.deepEqual(orderEntriesForDisplay(entries, "oldest").map(e => e.id), [1, 2, 3])
})

test("formatEntryForCopy and formatLogMetadata produce Hexgate narrative output", () => {
  const legacyEntry: LogEntry = {
    id: 10,
    time: new Date(2026, 11, 9, 23, 1, 2).toISOString(),
    level: "warning",
    category: "115",
    message: "签到失败",
    metadata: '{"code":403}',
  }
  assert.equal(formatLogMetadata(legacyEntry.metadata), '{\n  "code": 403\n}')
  const legacyCopied = formatEntryForCopy(legacyEntry)
  assert.ok(legacyCopied.startsWith("◈ Lux · 2026-12-09 23:01:02 · 115 [WARN]\n签到失败"))
  assert.ok(legacyCopied.includes('"code": 403'))

  const hexEntry: LogEntry = {
    id: 11,
    time: new Date(2026, 11, 11, 1, 17, 58).toISOString(),
    level: "info",
    category: "organizer",
    message: "已将剧集《无职转生 (2021)》的「无职转生 - S03E01.mkv」（1.84 GB）移入 Season 3，耗时 312ms",
    metadata: JSON.stringify({
      schema: "hexgate.log.v1",
      action: "organizer.move",
      duration: "312ms",
      flow: {
        label: "归档路径",
        from: "未整理/无职转生 S03E01.mkv",
        to: "video/每日更新/tv/日番/无职转生 (2021)/Season 3",
      },
      metrics: [
        { label: "文件", value: "1 个" },
        { label: "大小", value: "1.84 GB" },
      ],
      evidence: [
        {
          title: "归属",
          items: [
            { label: "任务", value: "每日整理 (#0)" },
            { label: "存储", value: "115主号 (115)" },
          ],
        },
      ],
      files: [
        {
          name: "无职转生 - S03E01.mkv",
          size: "1.84 GB",
          file_id: "298314881",
          pickcode: "fa82x9k1",
          status: "ok",
        },
      ],
      total_files: 1,
    }),
  }

  assert.ok(parseHexlogPayload(hexEntry.metadata))
  const vm = buildLogViewModel(hexEntry)
  assert.equal(vm.isHexlog, true)
  assert.equal(vm.action, "organizer.move")
  assert.equal(vm.files.length, 1)
  assert.equal(vm.evidence.length, 1)

  const hexCopied = formatEntryForCopy(hexEntry)
  assert.ok(hexCopied.includes("◈ Lux · 2026-12-11 01:17:58 · 整理 [INFO]"))
  assert.ok(hexCopied.includes("· 文件：无职转生 - S03E01.mkv（1.84 GB）"))
  assert.ok(hexCopied.includes("· 归档路径：未整理/无职转生 S03E01.mkv ➔ video/每日更新/tv/日番/无职转生 (2021)/Season 3"))
  assert.ok(hexCopied.includes("· 归属：任务 每日整理 (#0) · 存储 115主号 (115)"))
})

test("resolveChannelCategoryQuery maps domain channels and sub-category overrides", () => {
  assert.equal(resolveChannelCategoryQuery("all", ""), "")
  assert.equal(resolveChannelCategoryQuery("pipeline", ""), "organizer,strm,upload,download,file")
  assert.equal(resolveChannelCategoryQuery("pipeline", "STRM"), "strm")
  assert.equal(resolveChannelCategoryQuery("storage", ""), "115,hexpool")
  assert.equal(resolveChannelCategoryQuery("emby", ""), "emby,playback,ban,user")
  assert.equal(resolveChannelCategoryQuery("emby", "", true), "playback,ban,user")
  assert.equal(resolveChannelCategoryQuery("system", "", true), "system,cron,proxy,wechatwork")
})

test("getLogDomainChannels hides standalone caddy and emby categories only in embedded Lux mode", () => {
  const standalone = getLogDomainChannels(false)
  const embedded = getLogDomainChannels(true)
  assert.ok(standalone.find(ch => ch.id === "emby")?.categories.includes("emby"))
  assert.ok(standalone.find(ch => ch.id === "system")?.categories.includes("caddy"))
  assert.equal(embedded.find(ch => ch.id === "emby")?.categories.includes("emby"), false)
  assert.equal(embedded.find(ch => ch.id === "system")?.categories.includes("caddy"), false)
  assert.deepEqual(embedded.find(ch => ch.id === "emby")?.categories, ["playback", "ban", "user"])
})

test("groupEntriesByDay clusters consecutive logs by local calendar day with friendly labels", () => {
  const now = new Date(2026, 11, 14, 12, 0, 0)
  const today1 = new Date(2026, 11, 14, 11, 30, 5).toISOString()
  const today2 = new Date(2026, 11, 14, 9, 5, 1).toISOString()
  const yesterday = new Date(2026, 11, 13, 21, 0, 0).toISOString()
  const earlier = new Date(2025, 0, 8, 8, 15, 0).toISOString()

  assert.equal(formatClockTime(today1), "11:30:05")
  assert.equal(formatDayGroupLabel(today1, now), "今天")
  assert.equal(formatDayGroupLabel(yesterday, now), "昨天")
  assert.equal(formatDayGroupLabel(earlier, now), "2025 年 1 月 8 日")

  const groups = groupEntriesByDay(
    [
      { id: 4, time: today1, level: "info", category: "system", message: "a" },
      { id: 3, time: today2, level: "info", category: "system", message: "b" },
      { id: 2, time: yesterday, level: "warn", category: "115", message: "c" },
      { id: 1, time: earlier, level: "error", category: "strm", message: "d" },
    ],
    now,
  )
  assert.equal(groups.length, 3)
  assert.equal(groups[0].label, "今天")
  assert.equal(groups[0].entries.length, 2)
  assert.equal(groups[1].label, "昨天")
  assert.equal(groups[2].label, "2025 年 1 月 8 日")
})

test("formatShortPathFlow produces compact leaf-to-leaf path preview", () => {
  assert.equal(
    formatShortPathFlow({ from: "/downloads/raw/movie.mkv", to: "/media/movies/Inception (2010)" }),
    "movie.mkv ➔ Inception (2010)",
  )
  assert.equal(formatShortPathFlow({ to: "/media/tv/Show" }), "Show")
  assert.equal(formatShortPathFlow(undefined), "")
})
