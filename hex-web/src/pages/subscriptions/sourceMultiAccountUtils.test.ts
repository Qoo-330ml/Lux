import assert from "node:assert/strict"
import test from "node:test"

import { normalizeAccountList } from "./sourceMultiAccountUtils.ts"
import { buildEditDraft } from "./sourcePluginUtils.ts"
import type { PluginDescriptor, PluginInstance } from "./types.ts"

test("normalizeAccountList maps hdhaven accounts including primary, VIP, cooldown, and failed cards", () => {
  const snap = normalizeAccountList(
    "hdhaven",
    {
      account_count: 2,
      available_account_count: 1,
      total_points: 680,
      accounts: [
        {
          index: 0,
          account_key: "u1001",
          nickname: "主号栖影",
          user_number: "1001",
          token_hint: "hdt_ab...99",
          is_primary: true,
          ok: true,
          points: 680,
          is_member: true,
          member_type: "永V",
          unlimited_quota: true,
          checkin_today: true,
        },
        {
          index: 1,
          account_key: "u1002",
          display_label: "小号B",
          is_primary: false,
          ok: false,
          error: "Token 已失效",
          in_cooldown: true,
          cooldown_remaining_sec: 42.4,
        },
      ],
    },
    "已查询 2 个栖影账号",
  )

  assert.equal(snap.totalCount, 2)
  assert.equal(snap.availableCount, 1)
  assert.equal(snap.totalPoints, 680)
  assert.equal(snap.accounts.length, 2)
  assert.deepEqual(
    {
      title: snap.accounts[0].title,
      subtitle: snap.accounts[0].subtitle,
      isPrimary: snap.accounts[0].isPrimary,
      vipLabel: snap.accounts[0].vipLabel,
      quotaText: snap.accounts[0].quotaText,
      checkedInToday: snap.accounts[0].checkedInToday,
    },
    {
      title: "主号栖影",
      subtitle: "#1001 · hdt_ab...99",
      isPrimary: true,
      vipLabel: "永V",
      quotaText: "日额度 不限",
      checkedInToday: true,
    },
  )
  assert.equal(snap.accounts[1].ok, false)
  assert.equal(snap.accounts[1].error, "Token 已失效")
  assert.equal(snap.accounts[1].cooldownSec, 42)
})

test("normalizeAccountList maps dian115 entitlements cards with unlock & big package quotas", () => {
  const snap = normalizeAccountList(
    "dian115",
    {
      account_count: 2,
      available_account_count: 2,
      total_points: 120,
      accounts: [
        {
          index: 0,
          account_key: "a@example.com",
          email: "a@example.com",
          nickname: "颠影A",
          points: 90,
          vip: true,
          unlock_remaining: 8,
          unlock_limit: 10,
          big_package_remaining: 2,
          big_package_limit: 3,
          checked_in_today: true,
          last_checkin_result: "盲盒签到命中 +8 积分",
          ok: true,
        },
        {
          index: 1,
          account_key: "b@example.com",
          email: "b@example.com",
          points: 30,
          vip: false,
          unlimited_unlock: true,
          unlimited_big_package: true,
          checked_in_today: false,
          ok: true,
        },
      ],
    },
    "ok",
  )

  assert.equal(snap.totalCount, 2)
  assert.equal(snap.availableCount, 2)
  assert.equal(snap.accounts[0].title, "颠影A")
  assert.equal(snap.accounts[0].subtitle, "a@example.com")
  assert.equal(snap.accounts[0].email, "a@example.com")
  assert.equal(snap.accounts[0].vipLabel, "VIP")
  assert.equal(snap.accounts[0].quotaText, "普通余 8/10")
  assert.equal(snap.accounts[0].extraQuotaText, "大包余 2/3")
  assert.equal(snap.accounts[0].checkedInToday, true)
  assert.equal(snap.accounts[0].lastCheckinResult, "盲盒签到命中 +8 积分")
  assert.equal(snap.accounts[0].isPrimary, true)

  assert.equal(snap.accounts[1].title, "b@example.com")
  assert.equal(snap.accounts[1].subtitle, "")
  assert.equal(snap.accounts[1].quotaText, "普通解锁 不限")
  assert.equal(snap.accounts[1].extraQuotaText, "大包 不限")
  assert.equal(snap.accounts[1].checkedInToday, false)
  assert.equal(snap.accounts[1].isPrimary, false)
})

test("buildEditDraft preserves legacyUsername when schema omits top-level username field", () => {
  const dian115Plugin: PluginDescriptor = {
    id: "dian115",
    running: true,
    manifest: {
      id: "dian115",
      category: "source",
      display_name: "颠影（MADREEL）115 影视库",
      version: "0.3.0",
      api_version: "vfs.v1",
      capabilities: [],
      config_schema: {
        fields: [{ key: "base_url", label: "站点地址", type: "url", default: "https://m.dian115.com" }],
      },
    },
  }
  const inst: PluginInstance = {
    id: "dian115-1",
    name: "颠影",
    category: "source",
    type: "dian115",
    enabled: true,
    base_url: "https://m.dian115.com",
    username: "legacy@example.com",
    extra: {},
  }
  const draft = buildEditDraft(inst, [dian115Plugin])
  assert.equal(draft.legacyUsername, "legacy@example.com")
})
