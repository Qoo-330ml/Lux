import assert from "node:assert/strict"
import test from "node:test"
import { decideWholeDocumentSeed, type WholeDocumentSeedInput } from "../lib/wholeDocumentSeed.ts"

/**
 * 场景基线：首次渲染时缓存里的快照来自 1000ms 那次 fetch，
 * 挂载后又成功取到一次（1050ms），尚未灌入本地副本。
 */
const base: WholeDocumentSeedInput = {
  dataUpdatedAt: 1050,
  initialDataUpdatedAt: 1000,
  seeded: false,
  reseedArmedAt: null,
  savedTick: 0,
  reseedArmedTick: 0,
  autosaveIdle: true,
}

const decide = (patch: Partial<WholeDocumentSeedInput>) => decideWholeDocumentSeed({ ...base, ...patch })

test("首次挂载：只拿到缓存快照（dataUpdatedAt 未前移）时不允许灌入", () => {
  // 「改设置 → 离开 → 30s 内回来」时，本地副本只能来自缓存快照，这种整份写回会回退刚保存的修改
  assert.equal(decide({ dataUpdatedAt: 1000 }), "wait")
})

test("首次挂载：挂载后成功取到新数据才允许灌入", () => {
  assert.equal(decide({}), "seed")
})

test("首次挂载：refetch 失败（dataUpdatedAt 不前移）不允许灌入", () => {
  // 失败只更新 errorUpdatedAt / errorUpdateCount，dataUpdatedAt 仍是 1000
  assert.equal(decide({ dataUpdatedAt: 1000 }), "wait")
})

test("已灌入：普通 refetch（无手动刷新）不覆盖本地编辑", () => {
  assert.equal(decide({ seeded: true, dataUpdatedAt: 7000 }), "wait")
})

test("已灌入：手动刷新但刷新后的 fetch 还没回来，不覆盖本地编辑", () => {
  assert.equal(decide({ seeded: true, dataUpdatedAt: 1050, reseedArmedAt: 1100 }), "wait")
})

test("已灌入：手动刷新且刷新后的 fetch 已完成、自动保存空闲时重新灌入", () => {
  assert.equal(decide({ seeded: true, dataUpdatedAt: 1200, reseedArmedAt: 1100 }), "seed")
})

test("已灌入：刷新之后又发生过保存，放弃覆盖（避免用陈旧响应回退刚保存的内容）", () => {
  assert.equal(decide({ seeded: true, dataUpdatedAt: 1200, reseedArmedAt: 1100, savedTick: 2, reseedArmedTick: 1 }), "disarm")
})

test("已灌入：自动保存仍在 pending/saving（或上次保存失败），放弃覆盖", () => {
  assert.equal(decide({ seeded: true, dataUpdatedAt: 1200, reseedArmedAt: 1100, autosaveIdle: false }), "disarm")
})

test("刷新前刚保存过（tick 对齐）时刷新仍被允许", () => {
  const armed = { seeded: true, dataUpdatedAt: 9000, reseedArmedAt: 8000, savedTick: 3, reseedArmedTick: 3 }
  assert.equal(decide(armed), "seed")
})
