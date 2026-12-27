import assert from "node:assert/strict"
import test from "node:test"

import {
  buildSourceIdsPayload,
  formatDefaultStorageOptionText,
  formatPartWindowRemaining,
  formatStorageCompactLabel,
  formatStorageIdentity,
  formatStorageOptionLabel,
  getWantedPartSummary,
  resolveDefaultStorageOption,
  resolveSelectedSourceIds,
  sortSubscriptionSources,
} from "./constants.ts"
import {
  formatSEWithPart,
  resolveEpisodePlanDisplayMeta,
  summarizeEpisodePlanRows,
} from "../../lib/episodePlanTags.ts"
import type { PrepareSourceOption, StorageOption } from "./types.ts"

const sampleStorages: StorageOption[] = [
  {
    id: "ol-nas",
    name: "家里NAS",
    type: "openlist",
    enabled: true,
    username: "admin",
    account_label: "admin @ 192.168.1.2:5244",
  },
  {
    id: "主力115",
    name: "主力115",
    type: "115",
    enabled: true,
    uid: "89231102",
    cookie_count: 2,
    account_label: "UID 89231102 · 2终端",
    is_default: true,
    aliases: ["主力115 微信小程序", "uid:89231102"],
  },
]

test("resolves default storage by alias and formats clear cloud + account labels", () => {
  const def = resolveDefaultStorageOption(sampleStorages, "主力115 微信小程序")
  assert.equal(def?.id, "主力115")

  assert.equal(
    formatStorageIdentity(sampleStorages[0]),
    "OpenList · 家里NAS（admin @ 192.168.1.2:5244）"
  )
  assert.equal(
    formatStorageOptionLabel(sampleStorages[1], true),
    "115网盘 · 主力115（UID 89231102 · 2终端） · 默认"
  )
  assert.equal(
    formatDefaultStorageOptionText(sampleStorages, "uid:89231102"),
    "默认云盘（115网盘 · 主力115（UID 89231102 · 2终端））"
  )
  assert.equal(
    formatStorageCompactLabel(sampleStorages, "", "主力115"),
    "115网盘 · 主力115（UID 89231102 · 2终端）（默认）"
  )
  assert.equal(
    formatDefaultStorageOptionText([], ""),
    "默认云盘（暂未配置可用云盘）"
  )
})

test("sorts subscription sources and preserves explicit click-order priority", () => {
  const sources: PrepareSourceOption[] = [
    { id: "pt-hd", name: "HDHome", plugin_type: "pt" },
    { id: "hexpool", name: "HexPool 协作池", plugin_type: "hexpool" },
    { id: "tmdb-1", name: "TMDB 索引源", plugin_type: "tmdb_index" },
    { id: "pansou-1", name: "盘搜", plugin_type: "pansou" },
    { id: "tg-1", name: "TG 频道", plugin_type: "tg" },
    { id: "future-plug", name: "新插件", plugin_type: "custom_cloud" },
  ]

  // Default order: TG -> PanSou -> HexPool -> external plugins (localeCompare tie-break) -> PT.
  const ordered = sortSubscriptionSources(sources)
  assert.deepEqual(
    ordered.map(s => s.id),
    ["tg-1", "pansou-1", "hexpool", "future-plug", "tmdb-1", "pt-hd"]
  )

  // Empty bound list defaults to all sources in recommended default order.
  assert.deepEqual(
    resolveSelectedSourceIds(sources, []),
    ["tg-1", "pansou-1", "hexpool", "future-plug", "tmdb-1", "pt-hd"]
  )

  // Selecting all available sources in default order produces [] (unrestricted default).
  assert.deepEqual(
    buildSourceIdsPayload(sources, ["tg-1", "pansou-1", "hexpool", "future-plug", "tmdb-1", "pt-hd"]),
    []
  )

  // Selecting all available sources in CUSTOM click order preserves the exact order!
  assert.deepEqual(
    buildSourceIdsPayload(sources, ["hexpool", "tmdb-1", "tg-1", "pansou-1", "future-plug", "pt-hd"]),
    ["hexpool", "tmdb-1", "tg-1", "pansou-1", "future-plug", "pt-hd"]
  )

  // Selecting a subset preserves exact click order (first clicked = leftmost).
  assert.deepEqual(buildSourceIdsPayload(sources, ["tmdb-1", "tg-1"]), ["tmdb-1", "tg-1"])

  // Resolving explicit bound IDs preserves left-to-right order and supports hexpool_rapid alias.
  assert.deepEqual(resolveSelectedSourceIds(sources, ["hexpool_rapid", "tg-1", "tmdb-1"]), [
    "hexpool",
    "tg-1",
    "tmdb-1",
  ])

  // When globalSourceOrder is configured, default order & payload reset follow globalSourceOrder.
  const globalOrder = ["pt-hd", "hexpool_rapid", "tmdb-1"]
  assert.deepEqual(
    sortSubscriptionSources(sources, globalOrder).map(s => s.id),
    ["pt-hd", "hexpool", "tmdb-1", "tg-1", "pansou-1", "future-plug"]
  )
  assert.deepEqual(
    resolveSelectedSourceIds(sources, [], globalOrder),
    ["pt-hd", "hexpool", "tmdb-1", "tg-1", "pansou-1", "future-plug"]
  )
  assert.deepEqual(
    buildSourceIdsPayload(
      sources,
      ["pt-hd", "hexpool", "tmdb-1", "tg-1", "pansou-1", "future-plug"],
      globalOrder
    ),
    []
  )
  assert.deepEqual(
    buildSourceIdsPayload(
      sources,
      ["tg-1", "pansou-1", "hexpool", "tmdb-1", "future-plug", "pt-hd"],
      globalOrder
    ),
    ["tg-1", "pansou-1", "hexpool", "tmdb-1", "future-plug", "pt-hd"]
  )
})

test("summarizes multi-part subscription follow-up state and window countdown", () => {
  const now = Date.parse("2026-12-19T08:00:00Z")
  const s1 = getWantedPartSummary(
    {
      fulfilled_parts: [1],
      active_part_nums: [2],
      part_followup_pending: true,
      part_window_until: "2026-12-22T20:00:00Z",
    },
    now
  )
  assert.deepEqual(s1.fulfilledParts, [1])
  assert.deepEqual(s1.activeParts, [2])
  assert.equal(s1.compactLabel, "P1→P2")
  assert.equal(s1.isFollowupPending, true)
  assert.equal(s1.isWindowActive, true)
  assert.equal(formatPartWindowRemaining("2026-12-22T20:00:00Z", now), "剩余 3 天 12 小时")

  const s2 = getWantedPartSummary(
    {
      fulfilled_parts: [2, 1, 2],
      part_window_until: "2026-12-19T12:30:00Z",
    },
    now
  )
  assert.deepEqual(s2.fulfilledParts, [1, 2])
  assert.equal(s2.compactLabel, "P1/P2")
  assert.equal(s2.isWindowActive, true)
  assert.equal(formatPartWindowRemaining("2026-12-19T12:30:00Z", now), "剩余 4h30m")

  const s3 = getWantedPartSummary(
    {
      fulfilled_parts: [1, 2, 3],
      part_window_until: "2026-12-25T00:00:00Z",
    },
    now
  )
  assert.equal(s3.compactLabel, "P1/P2/P3")
  assert.equal(s3.isWindowActive, false)
})

test("resolves Part/extras/pilot/air-date display tags and category summary for episode plans", () => {
  const rows = [
    {
      file_path: "Who.is.the.Murderer.S09E01.Part1.2160p.mkv",
      source_season: 9,
      source_episode: 1,
      selected: true,
      episode_part_num: 1,
      content_kind: "main",
      archive_target: "main",
      note: "分段正片（Part 1）",
    },
    {
      file_path: "Who.is.the.Murderer.S09E01.Part2.2160p.mkv",
      source_season: 9,
      source_episode: 1,
      selected: true,
      note: "分段正片（Part 2）",
    },
    {
      file_path: "Divas.Hit.the.Road.S05E03.Plus.1080p.mkv",
      source_season: 5,
      source_episode: 3,
      selected: true,
      note: "衍生内容（加更），将归入 extras 目录",
    },
    {
      file_path: "Sisters.Who.Make.Waves.S05E00.Pilot.1080p.mkv",
      source_season: 5,
      source_episode: 0,
      selected: true,
      content_kind: "pilot",
      note: "先导片（E00），入库时按 TMDB 对齐",
    },
  ]

  const m2 = resolveEpisodePlanDisplayMeta(rows[1])
  assert.equal(m2.partNum, 2)
  assert.equal(m2.isExtras, false)
  assert.equal(formatSEWithPart(9, 1, m2.partNum), "S09E01 · P2")

  const m3 = resolveEpisodePlanDisplayMeta(rows[2])
  assert.equal(m3.isExtras, true)
  assert.equal(m3.variantLabel, "加更")
  assert.equal(m3.isNeutralNote, true)

  const summary = summarizeEpisodePlanRows(rows)
  assert.equal(summary.partCount, 2)
  assert.equal(summary.extrasCount, 1)
  assert.equal(summary.selectedExtrasCount, 1)
  assert.equal(summary.pilotOrDateCount, 1)
})
