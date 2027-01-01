import assert from "node:assert/strict"
import test from "node:test"
import { toggleCommaValue } from "./constants.ts"
import {
  isCatchAllRule,
  normalizeNamingPolicy,
  parseCategoryPolicy,
  serializeCategoryPolicy,
} from "./types.ts"

test("parses ordered object and array category policies and serializes cleanly", () => {
  const fromMap = parseCategoryPolicy({
    "4K 电影专区": { folder: "4K电影", resolution: "2160p,4K" },
    港台剧: { origin_country: "HK,TW", exclude_origin_country: "CN" },
    已停用: { enabled: false, genre_ids: "16" },
    未分类: {},
  })
  assert.deepEqual(
    fromMap.map(r => r.name),
    ["4K 电影专区", "港台剧", "已停用", "未分类"],
  )
  assert.equal(fromMap[0].folder, "4K电影")
  assert.equal(fromMap[1].exclude_origin_country, "CN")
  assert.equal(fromMap[2].enabled, false)
  assert.equal(isCatchAllRule(fromMap[3]), true)
  assert.equal(isCatchAllRule(fromMap[1]), false)

  const serialized = serializeCategoryPolicy(fromMap)
  assert.deepEqual(serialized, [
    { name: "4K 电影专区", folder: "4K电影", resolution: "2160p,4K" },
    { name: "港台剧", origin_country: "HK,TW", exclude_origin_country: "CN" },
    { name: "已停用", enabled: false, genre_ids: "16" },
    { name: "未分类" },
  ])

  const roundTripped = parseCategoryPolicy(serialized)
  assert.deepEqual(roundTripped, fromMap)
})

test("normalizes naming policy safely with defaults", () => {
  const n = normalizeNamingPolicy({
    mode: "template",
    season_dir_format: "season_pad",
    include_tmdb_id: true,
    tmdb_id_format: "tmdbid",
    movie_fields: ["quality", "hdr"],
  })
  assert.equal(n.mode, "template")
  assert.equal(n.season_dir_format, "season_pad")
  assert.equal(n.include_tmdb_id, true)
  assert.equal(n.tmdb_id_format, "tmdbid")
  assert.equal(n.separator, " - ")
  assert.equal(n.extras_dir_name, "extras")
  assert.deepEqual(n.movie_fields, ["quality", "hdr"])
  assert.deepEqual(n.tv_fields, ["quality", "video_codec"])
})

test("toggles comma-separated values case-insensitively", () => {
  assert.equal(toggleCommaValue("HK,TW", "CN"), "HK,TW,CN")
  assert.equal(toggleCommaValue("HK,TW", "tw"), "HK")
})
