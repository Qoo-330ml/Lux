import assert from "node:assert/strict"
import test from "node:test"

import {
  centsToYuan,
  formatCountdown,
  formatPerDayPrice,
  formatYuan,
  parseJSONStringArray,
  validateNewUsername,
  yuanStringToCents,
} from "./paymentData.ts"

test("formats integer cents to yuan strings accurately without floating point drift", () => {
  assert.equal(centsToYuan(0), "0.00")
  assert.equal(centsToYuan(1), "0.01")
  assert.equal(centsToYuan(1500), "15.00")
  assert.equal(centsToYuan(1999), "19.99")
  assert.equal(centsToYuan(-250), "-2.50")
  assert.equal(formatYuan(4200), "¥42.00")
})

test("parses decimal yuan strings into exact integer cents and rejects invalid inputs", () => {
  assert.equal(yuanStringToCents("0"), 0)
  assert.equal(yuanStringToCents("0.01"), 1)
  assert.equal(yuanStringToCents("15"), 1500)
  assert.equal(yuanStringToCents("15.9"), 1590)
  assert.equal(yuanStringToCents("19.99"), 1999)
  assert.equal(yuanStringToCents(" 100.05 "), 10005)
  assert.equal(yuanStringToCents("19.999"), null)
  assert.equal(yuanStringToCents("-5"), null)
  assert.equal(yuanStringToCents("abc"), null)
  assert.equal(yuanStringToCents(""), null)
})

test("computes per-day price only for positive durations and positive prices", () => {
  assert.equal(formatPerDayPrice(1500, 30), "约 ¥0.50/天")
  assert.equal(formatPerDayPrice(15000, 365), "约 ¥0.41/天")
  assert.equal(formatPerDayPrice(29900, 0), null)
  assert.equal(formatPerDayPrice(0, 30), null)
})

test("formats countdowns as HH:MM:SS and clamps negative remaining time to 00:00:00", () => {
  assert.equal(formatCountdown(0), "00:00:00")
  assert.equal(formatCountdown(-5000), "00:00:00")
  assert.equal(formatCountdown(65_000), "00:01:05")
  assert.equal(formatCountdown(3_661_000), "01:01:01")
})

test("parses JSON string arrays defensively", () => {
  assert.deepEqual(parseJSONStringArray('["4K 直连","支持多端"]'), ["4K 直连", "支持多端"])
  assert.deepEqual(parseJSONStringArray("not-json"), [])
  assert.deepEqual(parseJSONStringArray("{}"), [])
  assert.deepEqual(parseJSONStringArray(null), [])
})

test("validates new Emby usernames according to backend rules", () => {
  assert.equal(validateNewUsername("alice_01"), null)
  assert.equal(validateNewUsername("bob.test-2"), null)
  assert.ok(validateNewUsername("")?.includes("Emby"))
  assert.ok(validateNewUsername("", true)?.includes("Lux"))
  assert.ok(validateNewUsername("ab")?.includes("3~32"))
  assert.ok(validateNewUsername("a".repeat(33))?.includes("3~32"))
  assert.ok(validateNewUsername("用户123")?.includes("英文字母"))
  assert.ok(validateNewUsername("bad name")?.includes("英文字母"))
})
