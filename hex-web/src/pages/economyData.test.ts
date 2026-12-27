import assert from "node:assert/strict"
import test from "node:test"

import {
  computeGraceProgress,
  computeUserRedPacketCost,
  deriveCouponStatus,
  formatGranulesDelta,
  getWalletTxTypeLabel,
  normalizeMyPortalProfile,
  normalizeMyShopItems,
} from "./economyData.ts"

test("computes grace progress and warning threshold accurately", () => {
  assert.deepEqual(computeGraceProgress(0, 30, 25), { pct: 0, remainingDays: 30, isWarning: false })
  assert.deepEqual(computeGraceProgress(25, 30, 25), { pct: 83, remainingDays: 5, isWarning: true })
  assert.deepEqual(computeGraceProgress(35, 30, 25), { pct: 100, remainingDays: 0, isWarning: true })
})

test("computes user red packet fee with ceiling rounding", () => {
  assert.deepEqual(computeUserRedPacketCost(100, 5), { fee: 5, totalDeduct: 105 })
  assert.deepEqual(computeUserRedPacketCost(101, 5), { fee: 6, totalDeduct: 107 })
  assert.deepEqual(computeUserRedPacketCost(100, 0), { fee: 0, totalDeduct: 100 })
})

test("derives coupon lifecycle status", () => {
  const now = new Date("2026-06-15T12:00:00Z").getTime()
  assert.equal(
    deriveCouponStatus({ enabled: false, claimed_count: 0, max_claims: 5, remaining_granules: 50 }, now).code,
    "disabled"
  )
  assert.equal(
    deriveCouponStatus({ enabled: true, claimed_count: 5, max_claims: 5, remaining_granules: 0 }, now).code,
    "exhausted"
  )
  assert.equal(
    deriveCouponStatus(
      { enabled: true, claimed_count: 1, max_claims: 5, remaining_granules: 40, expires_at: "2026-06-14T00:00:00Z" },
      now
    ).code,
    "expired"
  )
  assert.equal(
    deriveCouponStatus(
      { enabled: true, claimed_count: 1, max_claims: 5, remaining_granules: 40, expires_at: "2026-06-16T00:00:00Z" },
      now
    ).code,
    "active"
  )
})

test("formats deltas and transaction labels", () => {
  assert.equal(formatGranulesDelta(20), "+20")
  assert.equal(formatGranulesDelta(-15), "-15")
  assert.equal(getWalletTxTypeLabel("invite_rebate"), "邀请首单返利")
  assert.equal(getWalletTxTypeLabel("unknown_code"), "unknown_code")
})

test("normalizes null slices and missing nested objects in portal profile and shop items", () => {
  const profile = normalizeMyPortalProfile({
    emby_user_id: "u1",
    emby_user_name: "alice",
    groups: null as unknown as [],
    active_perks: null as unknown as [],
    checkin_calendar: null as unknown as undefined,
    ban: null as unknown as undefined,
    settings: null as unknown as undefined,
  })
  assert.deepEqual(profile.groups, [])
  assert.deepEqual(profile.active_perks, [])
  assert.deepEqual(profile.checkin_calendar.days, [])
  assert.equal(profile.ban.active, false)
  assert.equal(profile.settings.points_per_yuan, 10)

  const shop = normalizeMyShopItems([
    {
      id: "s1",
      name: "7天续费",
      description: "",
      item_type: "renew_days",
      cost_granules: 80,
      duration_days: 7,
      ip_delta: 0,
      group_id: "",
      valid_days: 0,
      stock: 0,
      sold: 0,
      remaining: -1,
      sold_out: false,
      per_user_limit: 0,
      user_redeemed: 0,
      badge: "",
      features: null as unknown as string[],
    },
  ])
  assert.deepEqual(shop[0].features, [])
  assert.deepEqual(normalizeMyShopItems(null), [])
})
