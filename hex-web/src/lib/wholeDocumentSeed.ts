/**
 * 「整份写回」类页面的本地副本灌入判定（约定见 lib/query.ts 文件头）。
 *
 * 背景：有些页面会把 GET 回来的一整份配置放进本地 state 编辑，再用 PUT/POST **整份**写回
 * （例如 EconomyAdmin 的 settings / config）。如果本地副本来自缓存快照，就会出现
 * 「改 A → 离开 → 30s 内回到本页 → 改 B → 自动保存把旧快照整份写回 → A 的修改被静默回退」。
 *
 * 因此把「什么时候允许用服务端数据灌入本地副本」抽成这个纯函数（无任何 import，
 * 便于用 node --experimental-strip-types 直接单测），由页面用它做门闩：
 * - 首次（未灌入）：只接受**本次挂载之后成功取到**的数据（`dataUpdatedAt` 比首次渲染时更大）；
 * - 已灌入：只接受「用户手动刷新 → 刷新后的 fetch 已完成 → 期间没有再保存 → 自动保存空闲」的重新灌入；
 * - 其余一律保持本地副本不动（fail-safe：宁可少灌一次，也不要把旧快照写回服务端）。
 *
 * 为什么用 `dataUpdatedAt` 与「首次渲染时读到的值」比较，而不是跟 `Date.now()`（挂载时刻）比较：
 * TanStack Query 只在 fetch **成功**时更新 `dataUpdatedAt`，失败只会动 `errorUpdatedAt`。
 * 所以「比首次渲染时更大」既能排除缓存快照，也能排除「refetch 失败但仍拿到旧 data」的情况；
 * 而跟挂载时刻比较时，同毫秒完成会被误判成旧快照。注意 `dataUpdatedAt` 是毫秒时间戳，
 * 理论上两次成功 fetch 落在同一毫秒会退回 fail-safe（不灌入，自动保存保持关闭），属可接受的保守行为。
 */

export type WholeDocumentSeedInput = {
  /** query 最近一次成功 fetch 的时间戳（TanStack Query 的 dataUpdatedAt） */
  dataUpdatedAt: number
  /** 组件首次渲染时读到的 dataUpdatedAt：缓存快照对应的就是它 */
  initialDataUpdatedAt: number
  /** 是否已经灌入过本地副本 */
  seeded: boolean
  /** 用户点「刷新」的时间戳；null 表示当前没有待处理的手动刷新 */
  reseedArmedAt: number | null
  /** 整份写回成功次数（每次保存成功后自增） */
  savedTick: number
  /** 点「刷新」那一刻的 savedTick 快照 */
  reseedArmedTick: number
  /** 自动保存是否空闲（status 为 idle 或 saved） */
  autosaveIdle: boolean
}

/** seed：可以灌入；wait：继续等待（保持现状）；disarm：放弃这次手动刷新的重新灌入 */
export type WholeDocumentSeedDecision = "seed" | "wait" | "disarm"

export function decideWholeDocumentSeed(input: WholeDocumentSeedInput): WholeDocumentSeedDecision {
  const {
    dataUpdatedAt,
    initialDataUpdatedAt,
    seeded,
    reseedArmedAt,
    savedTick,
    reseedArmedTick,
    autosaveIdle,
  } = input

  // 1) 只接受「本次挂载之后成功取到」的数据：
  //    缓存快照的 dataUpdatedAt 等于首次渲染时读到的值；refetch 失败不会前移 dataUpdatedAt，同样被拒绝
  if (dataUpdatedAt <= initialDataUpdatedAt) return "wait"
  if (!seeded) return "seed"

  // 2) 已灌入过：只有用户手动刷新、且刷新之后完成的 fetch 才允许覆盖本地编辑
  if (reseedArmedAt === null) return "wait"
  if (dataUpdatedAt < reseedArmedAt) return "wait"

  // 3) 刷新之后发生过保存（本地副本可能比这份响应更新），或自动保存尚未空闲 → 放弃覆盖
  if (savedTick !== reseedArmedTick || !autosaveIdle) return "disarm"

  return "seed"
}
