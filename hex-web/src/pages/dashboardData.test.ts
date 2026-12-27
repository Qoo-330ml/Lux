import assert from "node:assert/strict"
import test from "node:test"

import {
  dashboardResourceSelectionStorageKey,
  loadDashboardResourceSelection,
  sanitizeDashboardResourceSelection,
  saveDashboardResourceSelection,
  totalNetworkInterface,
} from "./dashboardData.ts"

function createStorage() {
  const values = new Map<string, string>()
  return {
    getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => values.set(key, value),
  }
}

test("persists dashboard resource selections in browser storage", () => {
  const storage = createStorage()

  saveDashboardResourceSelection({ diskPath: "/media/tv", networkInterface: "en0" }, storage)

  assert.deepEqual(loadDashboardResourceSelection(storage), {
    diskPath: "/media/tv",
    networkInterface: "en0",
  })
  assert.equal(storage.getItem(dashboardResourceSelectionStorageKey)?.includes("/media/tv"), true)
})

test("ignores malformed or incomplete stored selections", () => {
  const storage = createStorage()
  storage.setItem(dashboardResourceSelectionStorageKey, "not-json")
  assert.deepEqual(loadDashboardResourceSelection(storage), {})

  storage.setItem(dashboardResourceSelectionStorageKey, JSON.stringify({ diskPath: 123, networkInterface: null }))
  assert.deepEqual(loadDashboardResourceSelection(storage), {})
})

test("falls back when a stored path or interface is no longer available", () => {
  assert.deepEqual(
    sanitizeDashboardResourceSelection(
      { diskPath: "/old", networkInterface: "eth-old" },
      { diskPaths: ["/media"], networkInterfaces: ["eth0"] },
    ),
    { diskPath: "", networkInterface: totalNetworkInterface },
  )
})

test("keeps a stored path while the server has not provided path options", () => {
  assert.deepEqual(
    sanitizeDashboardResourceSelection({ diskPath: "/media", networkInterface: "en0" }, {}),
    { diskPath: "/media", networkInterface: "en0" },
  )
})
