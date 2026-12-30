import assert from "node:assert/strict"
import test from "node:test"
import {
  getAllCachedPluginActions,
  getCachedPluginAction,
  invalidatePluginInstanceCache,
  isCacheableReadAction,
  resetPluginActionCacheForTests,
  setCachedPluginAction,
} from "./pluginActionCache.ts"

function installMockLocalStorage() {
  const backing = new Map<string, string>()
  const mock: Storage = {
    get length() {
      return backing.size
    },
    clear() {
      backing.clear()
    },
    getItem(key: string) {
      return backing.has(key) ? backing.get(key)! : null
    },
    key(index: number) {
      return Array.from(backing.keys())[index] ?? null
    },
    removeItem(key: string) {
      backing.delete(key)
    },
    setItem(key: string, value: string) {
      backing.set(key, String(value))
    },
  }
  Object.defineProperty(globalThis, "localStorage", {
    value: mock,
    configurable: true,
    writable: true,
  })
  return backing
}

test("pluginActionCache persists sanitized entries, restores across reloads, and strips secrets", () => {
  const backing = installMockLocalStorage()
  resetPluginActionCacheForTests()

  assert.equal(isCacheableReadAction("entitlements"), true)
  assert.equal(isCacheableReadAction("account_info"), true)
  assert.equal(isCacheableReadAction("history_status"), true)
  assert.equal(isCacheableReadAction("checkin"), false)
  assert.equal(isCacheableReadAction("add_account"), false)

  setCachedPluginAction(
    "dian115",
    "inst-1",
    "entitlements",
    {
      account_count: 1,
      accounts: [
        {
          account_key: "a@example.com",
          points: 42,
          checked_in_today: true,
          token: "should-strip",
          password: "secret-password",
          token_hint: "hdt_...1234",
        },
      ],
      config_patch: { extra: { accounts: "secret" } },
    },
    "cached ok",
    1_000_000,
  )

  const cached = getCachedPluginAction("dian115", "inst-1", "entitlements", 1_005_000)
  assert.ok(cached)
  assert.equal(cached.message, "cached ok")
  assert.equal(cached.data.config_patch, undefined)
  const accs = cached.data.accounts as Array<Record<string, unknown>>
  assert.equal(accs[0].points, 42)
  assert.equal(accs[0].token, undefined)
  assert.equal(accs[0].password, undefined)
  assert.equal(accs[0].token_hint, "hdt_...1234")

  // Verify persistence in localStorage
  assert.equal(backing.size, 1)
  const rawStored = Array.from(backing.values())[0]
  assert.equal(rawStored.includes("should-strip"), false)
  assert.equal(rawStored.includes("secret-password"), false)

  const all = getAllCachedPluginActions("dian115", "inst-1", 1_005_000)
  assert.ok(all.entitlements)
  assert.equal(all.entitlements.updated_at, 1_000_000)

  // Invalidate specific instance
  invalidatePluginInstanceCache("dian115", "inst-1")
  assert.equal(getCachedPluginAction("dian115", "inst-1", "entitlements", 1_005_000), null)
})

test("pluginActionCache expires stale entries past TTL", () => {
  installMockLocalStorage()
  resetPluginActionCacheForTests()

  const t0 = 1_000_000
  setCachedPluginAction("hdhaven", "inst-2", "account_info", { account_count: 2 }, "ok", t0)
  const expiredAt = t0 + 8 * 24 * 60 * 60 * 1000
  assert.equal(getCachedPluginAction("hdhaven", "inst-2", "account_info", expiredAt), null)
})
