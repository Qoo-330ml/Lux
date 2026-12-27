import assert from "node:assert/strict"
import test from "node:test"

import {
  attemptStatusMeta,
  formatAttemptReason,
  formatAttemptUnits,
  summarizeRemotePath,
  type WantedUnitRef,
} from "./timelineFormat.ts"

test("cleans verbose 115 offline JSON error echoing multi-line ed2k links", () => {
  const repeatedEd2k = Array.from(
    { length: 25 },
    (_, i) =>
      `ed2k://|file|石纪元.Dr.Stone.2019.S01E${String(i + 1).padStart(2, "0")}.2160p.BDRip.mkv|1117657599|50F8F536571EEB7D6DBA38B68B68B2F6|/`,
  ).join("\\n")
  const raw =
    `offline download add: {"state":false,"error_msg":"任务已存在，请勿输入重复的链接地址","errno":0,"errtype":"war","errcode":10008,"info_hash":"8dd8de","url":"${repeatedEd2k}"}: offline task existed [已随多行ed2k修复解除拉黑]`

  const res = formatAttemptReason(raw)
  assert.equal(
    res.summary,
    "云端离线添加失败：任务已存在，请勿输入重复的链接地址（errcode 10008） [已随多行ed2k修复解除拉黑]",
  )
  assert.equal(res.summary.includes("ed2k://"), false)
  assert.equal(res.hasRawDetail, true)
})

test("simplifies internal plugin unix socket transport error", () => {
  const raw =
    '上传文件到云盘失败(demo.mkv): Put "http://unix/v1/instances/115-main/upload": context deadline exceeded'
  const res = formatAttemptReason(raw)
  assert.equal(res.summary, "上传文件到云盘失败(demo.mkv)：插件请求超时")
  assert.equal(res.hasRawDetail, true)
})

test("summarizes multi-line ed2k, single ed2k, and magnet links cleanly", () => {
  const multiEd2k = [
    "ed2k://|file|石纪元.Dr.STONE.2019.S00E03.2160p.BDRip.mkv|19489091|8DD8DE383F11AAEA9D818587C21665EA|/",
    "ed2k://|file|石纪元.Dr.Stone.2019.S01E01.2160p.BDRip.mkv|1117657599|50F8F536571EEB7D6DBA38B68B68B2F6|/",
    "ed2k://|file|石纪元.Dr.Stone.2019.S01E02.2160p.BDRip.mkv|212236226|587D052C569A0F73F21133C2D7995DD6|/",
  ].join("\n")

  const multiRes = summarizeRemotePath(multiEd2k)
  assert.equal(multiRes.label, "离线链接")
  assert.equal(multiRes.summary, "ed2k 链接 ×3（首条：石纪元.Dr.STONE.2019.S00E03.2160p.BDRip.mkv）")
  assert.equal(multiRes.hasRawDetail, true)

  const singleRes = summarizeRemotePath(
    "ed2k://|file|石纪元.Dr.Stone.2023.S03E22.mkv|3670415592|5BED9C37FB0EAE5F14B1E2EF81A11D50|/",
  )
  assert.equal(singleRes.label, "离线链接")
  assert.equal(singleRes.summary, "石纪元.Dr.Stone.2023.S03E22.mkv（3.42 GB）")
  assert.equal(singleRes.hasRawDetail, true)

  const magnetRes = summarizeRemotePath(
    "magnet:?xt=urn:btih:40ae7a1d140bc924bd31d42b62ef19ffdf02a4ab&dn=%E6%97%A0%E8%81%8C%E8%BD%AC%E7%94%9F+S01E01",
  )
  assert.equal(magnetRes.label, "磁力链接")
  assert.equal(magnetRes.summary, "无职转生 S01E01")
  assert.equal(magnetRes.hasRawDetail, true)
})

test("formats numeric wanted IDs into compact episode ranges and maps imported status", () => {
  const wantedMap = new Map<number, WantedUnitRef>([
    [1853, { id: 1853, season_number: 3, episode_number: 1 }],
    [1854, { id: 1854, season_number: 3, episode_number: 2 }],
    [1855, { id: 1855, season_number: 3, episode_number: 3 }],
  ])

  assert.equal(formatAttemptUnits("[1853,1854,1855]", wantedMap), "S03E01–E03（3 集）")
  assert.equal(formatAttemptUnits("[9991,9992]", wantedMap), "2 个单元")
  assert.deepEqual(attemptStatusMeta("imported", false), { label: "已导入", variant: "success" })
  assert.deepEqual(attemptStatusMeta("active", false), { label: "进行中", variant: "blue" })
})
