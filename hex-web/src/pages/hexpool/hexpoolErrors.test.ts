import assert from "node:assert/strict"
import test from "node:test"

import { formatFriendlyActivitySummary, formatFriendlyHexPoolReason } from "../../lib/hexpoolErrors.ts"

test("formats legacy RATE_LIMITED hourly quota message into readable Chinese", () => {
  const raw = "hexpool receive failed (RATE_LIMITED): hourly assist quota reached"
  assert.equal(
    formatFriendlyHexPoolReason(raw),
    "对方协助节点本小时分享额度已用完，稍后配额恢复会自动重试",
  )
})

test("strips Lucky 504 HTML error page from legacy gateway errors", () => {
  const raw = `hexpool receive failed (INTERNAL_ERROR): gateway /hexpool/v1/challenge returned 504: <!DOCTYPE html>
    <html lang="zh"><head><title>Lucky Warning</title></head><body><h1>504 Gateway Timeout</h1></body></html>`
  const got = formatFriendlyHexPoolReason(raw)
  assert.equal(got, "HexPool 网关响应超时，稍后会自动重试（HTTP 504）")
  assert.equal(got.includes("<html"), false)
  assert.equal(got.includes("Lucky"), false)
})

test("formats legacy subscription activity summary cleanly", () => {
  const summary =
    "HexPool 协作秒传失败（玉簟秋 S01E14 - 2160p H265 HDSWEB.mkv），将自动回落后续通道: hexpool receive failed (RATE_LIMITED): hourly assist quota reached"
  assert.equal(
    formatFriendlyActivitySummary(summary, "hexpool_rapid_failed"),
    "《玉簟秋 S01E14 - 2160p H265 HDSWEB.mkv》秒传未成功：对方协助节点本小时分享额度已用完，稍后配额恢复会自动重试，将自动尝试后续通道",
  )
})

test("uses local perspective for assist direction logs", () => {
  assert.equal(
    formatFriendlyHexPoolReason("hourly assist quota reached", "assist"),
    "本机本小时协助额度已用完",
  )
})
