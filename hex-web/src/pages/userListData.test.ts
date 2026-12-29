import assert from "node:assert/strict"
import test from "node:test"
import {
  buildAdminPointsTransactionsURL,
  buildEmbyUserDeleteURL,
  buildPlaybackClientInfo,
  buildUserPlaybackURL,
  filterAdminUsers,
  getAdminUserDisplayName,
  isCurrentEmbyUser,
  normalizeAdminUsers,
  sortAdminUsers,
} from "./userListData.ts"

test("only current Emby users can be operated on in Emby", () => {
  assert.equal(isCurrentEmbyUser({ is_current_emby_user: true }), true)
  assert.equal(isCurrentEmbyUser({ is_current_emby_user: false }), false)
  assert.equal(isCurrentEmbyUser({}), false)
})

test("builds a six-record playback URL using the exact Emby ID", () => {
  assert.equal(buildUserPlaybackURL("user/a b"), "/api/emby/playback-sessions?user=user%2Fa+b&page_size=6")
})

test("builds an admin points transactions URL scoped to one user", () => {
  assert.equal(
    buildAdminPointsTransactionsURL("user/a b", 2, 15),
    "/api/admin/points/transactions?emby_user_id=user%2Fa+b&page=2&page_size=15",
  )
})

test("builds a local Emby user deletion URL with an escaped ID", () => {
  assert.equal(buildEmbyUserDeleteURL("user/a b"), "/api/users/emby/user%2Fa%20b")
})

test("shows a repeated playback IP only once", () => {
  assert.equal(
    buildPlaybackClientInfo(["SenPlayer", "iPad", "123.156.215.230", "123.156.215.230", "中国浙江金华·浦江 | 联通"]),
    "SenPlayer · iPad · 123.156.215.230 · 中国浙江金华·浦江 | 联通",
  )
})

test("keeps distinct playback connection details", () => {
  assert.equal(
    buildPlaybackClientInfo(["SenPlayer", "iPad", "123.156.215.230", "123.156.215.0/24", "中国浙江金华·浦江 | 联通"]),
    "SenPlayer · iPad · 123.156.215.230 · 123.156.215.0/24 · 中国浙江金华·浦江 | 联通",
  )
})

test("normalizes display and Emby user names without leaking raw IDs when names exist", () => {
  const rows = normalizeAdminUsers([
    { emby_user_id: "u1", emby_user_name: "alpha", display_name: "u1", groups: ["VIP"] },
  ])
  assert.equal(rows.length, 1)
  assert.equal(rows[0].display_name, "alpha")
  assert.deepEqual(rows[0].groups, ["VIP"])
})

test("filters by display name, Emby name, and partial ID", () => {
  const users = normalizeAdminUsers([
    { emby_user_id: "u1", emby_user_name: "alpha", display_name: "Alpha User" },
    { emby_user_id: "user-91c", emby_user_name: "beta" },
  ])

  assert.deepEqual(filterAdminUsers(users, "ALPHA").map(user => user.emby_user_id), ["u1"])
  assert.deepEqual(filterAdminUsers(users, "beta").map(user => user.emby_user_id), ["user-91c"])
  assert.deepEqual(filterAdminUsers(users, "91c").map(user => user.emby_user_id), ["user-91c"])
  assert.equal(filterAdminUsers(users, "").length, users.length)
})

test("uses Emby username when the stored display name is the Emby ID", () => {
  assert.equal(getAdminUserDisplayName({
    emby_user_id: "abc123",
    emby_user_name: "zengyu",
    display_name: "abc123",
  }), "zengyu")
})

test("the user list prefers the Emby username over a different display name", () => {
  assert.equal(getAdminUserDisplayName({
    emby_user_id: "abc123",
    emby_user_name: "zengyu",
    display_name: "旧昵称",
  }), "zengyu")
})

test("sorts numeric names before alphabetic names and uses pinyin for Chinese names", () => {
  const users = [
    { emby_user_id: "z", emby_user_name: "张三" },
    { emby_user_id: "a", emby_user_name: "Aki" },
    { emby_user_id: "10", emby_user_name: "10号" },
    { emby_user_id: "2", emby_user_name: "2号" },
    { emby_user_id: "l", emby_user_name: "林墨" },
  ]

  assert.deepEqual(sortAdminUsers(users).map(user => user.emby_user_name), ["2号", "10号", "Aki", "林墨", "张三"])
})
