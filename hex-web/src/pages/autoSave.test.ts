import assert from "node:assert/strict"
import test from "node:test"
import { createAutoSaveController } from "../lib/autoSave.ts"

const wait = (milliseconds: number) => new Promise(resolve => setTimeout(resolve, milliseconds))

test("debounces edits and saves the latest value", async () => {
  const saved: string[] = []
  const controller = createAutoSaveController<string>(async value => {
    saved.push(value)
  }, { delay: 5 })

  controller.update("initial")
  controller.update("first draft")
  controller.update("latest draft")
  await wait(20)

  assert.deepEqual(saved, ["latest draft"])
  controller.dispose()
})

test("saves a newer edit after an in-flight save completes", async () => {
  const saved: string[] = []
  let releaseFirstSave: () => void = () => undefined
  const controller = createAutoSaveController<string>(value => {
    saved.push(value)
    if (value !== "first draft") return Promise.resolve()
    return new Promise<void>(resolve => { releaseFirstSave = resolve })
  }, { delay: 5 })

  controller.update("initial")
  controller.update("first draft")
  await wait(12)
  controller.update("latest draft")
  await wait(12)
  assert.deepEqual(saved, ["first draft"])

  releaseFirstSave()
  await wait(20)

  assert.deepEqual(saved, ["first draft", "latest draft"])
  controller.dispose()
})

test("reseed（服务端快照重新灌入）不会触发保存，随后真实编辑仍会保存", async () => {
  const saved: string[] = []
  const statuses: string[] = []
  const controller = createAutoSaveController<string>(async value => {
    saved.push(value)
  }, { delay: 5, onStatusChange: status => statuses.push(status) })

  controller.update("server-snapshot-1")   // 基线：不保存
  await wait(15)
  assert.deepEqual(saved, [])

  controller.update("user-edit-1")         // 用户真实编辑：照常保存
  await wait(15)
  assert.deepEqual(saved, ["user-edit-1"])

  // 模拟「点刷新 → 新快照重新灌入」：resetKey 变化时 useAutoSave 调用的就是 controller.reseed()
  statuses.length = 0
  controller.reseed("server-snapshot-2")
  await wait(60)                            // 远超 debounce delay（5ms）
  assert.deepEqual(saved, ["user-edit-1"], "灌入新快照后不允许出现任何保存")
  assert.deepEqual(statuses, ["idle"], "灌入后状态应回到 idle（不能是 pending/saving）")

  controller.update("user-edit-2")         // 灌入之后的真实编辑仍然要保存
  await wait(15)
  assert.deepEqual(saved, ["user-edit-1", "user-edit-2"])
  controller.dispose()
})

test("reseed 会取消已经排期但尚未发出的保存", async () => {
  const saved: string[] = []
  const controller = createAutoSaveController<string>(async value => {
    saved.push(value)
  }, { delay: 30 })

  controller.update("server-snapshot-1")
  controller.update("half-typed-edit")      // 已排期
  await wait(5)
  controller.reseed("server-snapshot-2")    // 排期期间重新灌入
  await wait(60)

  assert.deepEqual(saved, [], "被灌入取消的排期不能补发")
  controller.dispose()
})

test("reseed 发生在保存进行中时，不会为灌入的快照补发保存", async () => {
  const saved: string[] = []
  let release: () => void = () => undefined
  const controller = createAutoSaveController<string>(value => {
    saved.push(value)
    return new Promise<void>(resolve => { release = resolve })
  }, { delay: 5 })

  controller.update("server-snapshot-1")
  controller.update("user-edit-1")
  await wait(15)                            // 保存已发出并挂起
  assert.deepEqual(saved, ["user-edit-1"])

  controller.reseed("server-snapshot-2")    // 在途保存期间灌入
  release()
  await wait(30)

  assert.deepEqual(saved, ["user-edit-1"], "在途保存结束后不能为灌入的快照补发保存")
  controller.dispose()
})

test("连续两次刷新灌入：既不保存，也不会停留在 pending（避免误报“有修改尚未保存”）", async () => {
  const saved: string[] = []
  const statuses: string[] = []
  const controller = createAutoSaveController<string>(async value => {
    saved.push(value)
  }, { delay: 5, onStatusChange: status => statuses.push(status) })

  controller.update("server-snapshot-1")
  await wait(15)

  statuses.length = 0
  controller.reseed("server-snapshot-2")
  await wait(20)
  controller.reseed("server-snapshot-3")     // 立刻再点一次刷新
  await wait(40)

  assert.deepEqual(saved, [], "两次灌入都不能产生保存请求")
  assert.equal(statuses.at(-1), "idle", "灌入后必须回到 idle，刷新按钮才不会误判为“保存中”")
  controller.dispose()
})
