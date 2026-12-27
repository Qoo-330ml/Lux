import { describe, it } from "node:test"
import assert from "node:assert/strict"
import {
  classify115VipStatus,
  detectDistinctCookieUIDs,
  detectDuplicateSSOEntConflicts,
  extract115SSOEnt,
  extract115UserID,
  getCookieStableInfoKey,
  groupGuestCookieEntries,
  inferCookieAppLabel,
  isEmbyUserBoundElsewhere,
  maskCookiePreview,
  resolveAccountInfoForIndices,
  simulateTransferRoute,
  summarize115PoolCapacity,
} from "./cookieUtils.ts"
import type { ConfigData, CookieEntry } from "../../lib/config.ts"
import type { AccountInfoData } from "../../features/account/types.ts"
import type { EmbyUserGroup } from "./types.ts"

function mkCookie(partial: Partial<CookieEntry>): CookieEntry {
  return {
    name: "",
    enabled: true,
    cookie: "",
    ...partial,
  }
}

describe("cookieUtils multi-cookie helpers", () => {
  it("extracts 115 UID from standard cookie strings", () => {
    assert.equal(extract115UserID("UID=89231102_A1_1760012; CID=9f812; SEID=e4120"), "89231102")
    assert.equal(extract115UserID("CID=abc; UID=4012988_T1; SEID=xyz"), "4012988")
    assert.equal(extract115UserID("CID=abc; SEID=xyz"), "")
    assert.equal(extract115UserID(""), "")
  })

  it("infers app terminal label from name or cookie UID marker", () => {
    assert.equal(inferCookieAppLabel("主号 QAndroid"), "QAndroid")
    assert.equal(inferCookieAppLabel("Transfer 115 iOS"), "115 iOS")
    assert.equal(inferCookieAppLabel("Momo 微信小程序"), "微信小程序")
    assert.equal(inferCookieAppLabel("客厅", "UID=12345_T1_999; CID=x"), "TV")
    assert.equal(inferCookieAppLabel("自定义", ""), "")
  })

  it("masks cookie string safely for compact previews", () => {
    assert.equal(maskCookiePreview(""), "未填写 Cookie")
    assert.equal(maskCookiePreview("CID=1; UID=89231102_A1_176; SEID=2"), "UID=89231102_A1_176 ···")
  })

  it("groups guest cookies sharing the same 115 UID while keeping empty entries separate", () => {
    const entries: CookieEntry[] = [
      mkCookie({ name: "A QAndroid", cookie: "UID=4012988_A1; CID=1" }),
      mkCookie({ name: "B QAndroid", cookie: "UID=4012991_A1; CID=2" }),
      mkCookie({ name: "A TV", cookie: "UID=4012988_T1; CID=3" }),
      mkCookie({ name: "空小号 1", cookie: "" }),
      mkCookie({ name: "空小号 2", cookie: "" }),
    ]

    const groups = groupGuestCookieEntries(entries)
    assert.equal(groups.length, 4)
    assert.equal(groups[0].uid, "4012988")
    assert.deepEqual(groups[0].indices, [0, 2])
    assert.equal(groups[1].uid, "4012991")
    assert.deepEqual(groups[1].indices, [1])
    assert.equal(groups[2].key, "idx:3")
    assert.equal(groups[3].key, "idx:4")
  })

  it("deduplicates pool capacity across multiple cookies of the same account", () => {
    const TB = 1024 ** 4
    const mainCookies = [
      mkCookie({ name: "主号 QAndroid", enabled: true, cookie: "UID=89231102_A1; CID=1" }),
      mkCookie({ name: "主号 TV", enabled: true, cookie: "UID=89231102_T1; CID=2" }),
      mkCookie({ name: "主号 网页版", enabled: false, cookie: "UID=89231102_A1; CID=3" }),
    ]
    const guestCookies = [
      mkCookie({ name: "小号A QAndroid", enabled: true, load_balance_enabled: true, cookie: "UID=4012988_A1; CID=1" }),
      mkCookie({ name: "小号A TV", enabled: true, load_balance_enabled: true, cookie: "UID=4012988_T1; CID=2" }),
    ]
    const infos: Record<string, AccountInfoData> = {
      "main_cookies:0": { user_name: "Main", face: "", level_name: "SVIP", expire: 0, total_size: 100 * TB, used_size: 40 * TB },
      "main_cookies:1": { user_name: "Main", face: "", level_name: "SVIP", expire: 0, total_size: 100 * TB, used_size: 40 * TB },
      "guest_cookies:0": { user_name: "GuestA", face: "", level_name: "VIP", expire: 0, total_size: 15 * TB, used_size: 13.5 * TB },
      "guest_cookies:1": { user_name: "GuestA", face: "", level_name: "VIP", expire: 0, total_size: 15 * TB, used_size: 13.5 * TB },
    }

    const groups = groupGuestCookieEntries(guestCookies)
    const summary = summarize115PoolCapacity(mainCookies, groups, infos)

    assert.equal(summary.totalBytes, 115 * TB)
    assert.equal(summary.usedBytes, 53.5 * TB)
    assert.equal(summary.warningCount, 1)
    assert.equal(summary.activeAccountCount, 2)
    assert.equal(summary.onlineSlotCount, 4)
    assert.equal(summary.totalSlotCount, 5)
    assert.equal(summary.publicPoolCount, 1)
  })

  it("ignores sibling cookies of the same guest group when checking Emby binding conflicts", () => {
    const guests = [
      mkCookie({ bound_emby_users: [{ id: "u1", name: "Qoo" }] }),
      mkCookie({ bound_emby_users: [{ id: "u1", name: "Qoo" }] }),
      mkCookie({ bound_emby_users: [{ id: "u2", name: "Alex" }] }),
    ]

    assert.equal(isEmbyUserBoundElsewhere(guests, "u1", [0, 1]), false)
    assert.equal(isEmbyUserBoundElsewhere(guests, "u2", [0, 1]), true)
  })

  it("extracts ssoent and infers terminal app labels accurately", () => {
    assert.equal(extract115SSOEnt("UID=12345_F1_999; CID=x"), "F1")
    assert.equal(extract115SSOEnt("UID=12345_R1_999; CID=x"), "R1")
    assert.equal(inferCookieAppLabel("自定义", "UID=12345_F1_999; CID=x"), "115 Android")
    assert.equal(inferCookieAppLabel("自定义", "UID=12345_R1_999; CID=x"), "微信小程序")
    assert.equal(inferCookieAppLabel("自定义", "UID=12345_R2_999; CID=x"), "支付宝小程序")
    assert.equal(inferCookieAppLabel("自定义", "UID=12345_I1_999; CID=x"), "115 iPad")
  })

  it("detects mixed UIDs and duplicate online ssoent conflicts", () => {
    const entries: CookieEntry[] = [
      mkCookie({ name: "Web1", enabled: true, cookie: "UID=1001_A1_1; CID=1" }),
      mkCookie({ name: "Web2", enabled: true, cookie: "UID=1001_A1_2; CID=2" }),
      mkCookie({ name: "iOS", enabled: true, cookie: "UID=1001_D1_3; CID=3" }),
      mkCookie({ name: "DisabledWeb", enabled: false, cookie: "UID=1001_A1_4; CID=4" }),
      mkCookie({ name: "OtherUID", enabled: true, cookie: "UID=2002_A1_5; CID=5" }),
    ]

    assert.deepEqual(detectDistinctCookieUIDs(entries), ["1001", "2002"])
    const conflicts = detectDuplicateSSOEntConflicts(entries)
    assert.equal(conflicts.length, 1)
    assert.equal(conflicts[0].uid, "1001")
    assert.equal(conflicts[0].ssoent, "A1")
    assert.deepEqual(conflicts[0].indices, [0, 1])
  })

  it("resolves account info by stable UID key regardless of slot reordering", () => {
    const cookieA = mkCookie({ name: "A", enabled: true, cookie: "UID=1001_A1_1; CID=1" })
    const cookieB = mkCookie({ name: "B", enabled: true, cookie: "UID=2002_D1_2; CID=2" })
    const keyA = getCookieStableInfoKey(cookieA.cookie)
    const keyB = getCookieStableInfoKey(cookieB.cookie)
    assert.equal(keyA, "uid:1001")
    assert.equal(keyB, "uid:2002")

    const cache: Record<string, AccountInfoData> = {
      [keyA]: { user_id: 1001, user_name: "UserA", face: "", level_name: "VIP", expire: 0, total_size: 100, used_size: 10 },
      [keyB]: { user_id: 2002, user_name: "UserB", face: "", level_name: "SVIP", expire: 0, total_size: 200, used_size: 20 },
    }
    // 调换顺序后，[cookieB, cookieA] 下标 0 仍精准命中 UserB，下标 1 精准命中 UserA
    const reordered = [cookieB, cookieA]
    assert.equal(resolveAccountInfoForIndices("guest_cookies", [0], cache, reordered)?.user_name, "UserB")
    assert.equal(resolveAccountInfoForIndices("guest_cookies", [1], cache, reordered)?.user_name, "UserA")
  })

  it("classifies 115 VIP playability accurately and excludes free/expired guests from playable pool", () => {
    const nowMs = Date.UTC(2026, 5, 10)
    const nowSec = Math.floor(nowMs / 1000)

    assert.equal(classify115VipStatus(null, nowMs).kind, "unknown")
    assert.equal(classify115VipStatus(null, nowMs).playable, true)

    assert.equal(
      classify115VipStatus({ user_name: "Free", face: "", level_name: "普通用户", expire: 0, total_size: 100, used_size: 10 }, nowMs).playable,
      false,
    )
    assert.equal(
      classify115VipStatus({ user_name: "Expired", face: "", level_name: "VIP", expire: nowSec - 60, total_size: 100, used_size: 10 }, nowMs).kind,
      "vip_expired",
    )
    assert.equal(
      classify115VipStatus({ user_name: "Soon", face: "", level_name: "超级VIP", expire: nowSec + 3 * 86400, total_size: 100, used_size: 10 }, nowMs).kind,
      "vip_expiring",
    )
    assert.equal(
      classify115VipStatus({ user_name: "Forever", face: "", level_name: "永久VIP", expire: 0, total_size: 100, used_size: 10 }, nowMs).kind,
      "vip_forever",
    )
  })

  it("simulates P0 -> P1 -> P2 -> P3a -> P3b -> P4 routing with VIP gate and group fallback override", () => {
    const nowMs = Date.UTC(2026, 5, 10)
    const futureExp = Math.floor(nowMs / 1000) + 30 * 86400

    const cookies: ConfigData["cookies"] = {
      cache_ttl: 1800,
      sticky_ttl: 14400,
      qps: 0.8,
      download_qps: 1,
      sign_in_enabled: true,
      transfer_mode: "on",
      instant_transfer_dir: "/Hexgate",
      transfer_fallback_policy: "strict_no_main",
      group_fallback_policies: {
        grp_family: "fallback_main",
      },
      direct_main_emby_users: [{ id: "u_admin", name: "Admin" }],
      direct_main_emby_groups: [],
      coplay_copy_enabled: false,
      coplay_copy_dir: "同播复制缓存",
      coplay_session_ttl: 14400,
      main_cookies: [mkCookie({ name: "主号", enabled: true, cookie: "UID=9000_A1; CID=m1" })],
      guest_cookies: [
        // P1 bound to u_alice but FREE user -> must be skipped by VIP gate!
        mkCookie({
          name: "免费小号",
          enabled: true,
          cookie: "UID=2001_A1; CID=g1",
          bound_emby_users: [{ id: "u_alice", name: "Alice" }],
        }),
        // P2 bound to grp_family (VIP)
        mkCookie({
          name: "家人组VIP",
          enabled: true,
          cookie: "UID=2002_A1; CID=g2",
          bound_emby_groups: [{ id: "grp_family", name: "家人组" }],
        }),
        // P3a group public pool for grp_friends (VIP)
        mkCookie({
          name: "朋友组公共VIP",
          enabled: true,
          cookie: "UID=2003_A1; CID=g3",
          load_balance_enabled: true,
          public_pool_scope: "groups",
          public_pool_groups: [{ id: "grp_friends", name: "朋友组" }],
        }),
      ],
    }

    const infos: Record<string, AccountInfoData> = {
      "uid:2001": { user_id: 2001, user_name: "Free", face: "", level_name: "普通用户", expire: 0, total_size: 100, used_size: 10 },
      "uid:2002": { user_id: 2002, user_name: "FamVIP", face: "", level_name: "超级VIP", expire: futureExp, total_size: 100, used_size: 10 },
      "uid:2003": { user_id: 2003, user_name: "FrdVIP", face: "", level_name: "VIP", expire: futureExp, total_size: 100, used_size: 10 },
    }
    const groups: EmbyUserGroup[] = [
      { id: "grp_family", name: "家人组", members: ["u_alice"] },
      { id: "grp_friends", name: "朋友组", members: ["u_bob"] },
    ]
    const guestGroups = groupGuestCookieEntries(cookies.guest_cookies)

    // P0 direct main
    const rAdmin = simulateTransferRoute({ embyUserID: "u_admin", embyUserName: "Admin", cookies, guestGroups, cookieAccountInfos: infos, embyGroups: groups, nowMs })
    assert.equal(rAdmin.tier, "P0")
    assert.equal(rAdmin.outcome, "main")

    // Alice: P1 free skipped -> falls through to P2 家人组VIP
    const rAlice = simulateTransferRoute({ embyUserID: "u_alice", embyUserName: "Alice", cookies, guestGroups, cookieAccountInfos: infos, embyGroups: groups, nowMs })
    assert.equal(rAlice.tier, "P2")
    assert.equal(rAlice.outcome, "guest")
    assert.equal(rAlice.steps.find(s => s.tier === "P1")?.status, "skip")

    // Bob: hits P3a 朋友组公共VIP
    const rBob = simulateTransferRoute({ embyUserID: "u_bob", embyUserName: "Bob", cookies, guestGroups, cookieAccountInfos: infos, embyGroups: groups, nowMs })
    assert.equal(rBob.tier, "P3a")
    assert.equal(rBob.outcome, "guest")

    // Stranger: no P3b public-all -> P4 global strict_no_main blocks playback
    const rStranger = simulateTransferRoute({ embyUserID: "u_stranger", embyUserName: "Stranger", cookies, guestGroups, cookieAccountInfos: infos, embyGroups: groups, nowMs })
    assert.equal(rStranger.tier, "P4")
    assert.equal(rStranger.outcome, "blocked")
  })
})
