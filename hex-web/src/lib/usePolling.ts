/**
 * usePolling —— 前端统一轮询 hook
 *
 * 语义（务必与调用点需求对照）：
 * 1. 间隔：每 `intervalMs` 毫秒触发一次回调（内部用 setTimeout 链实现，周期从上次 tick 起算，
 *    与 setInterval 的节奏一致）；`intervalMs` 变化会重建定时器。
 * 2. 启用/停用：`options.enabled`（默认 true）为 false 时不排期、不执行；重新置为 true 时按
 *    `immediate` 决定是否立即执行一次。卸载或 enabled 变 false 时清理定时器。
 * 3. 首次执行：`options.immediate`（默认 true）为 true 时，挂载/重新启用时立即执行一次回调；
 *    为 false 时第一次执行发生在 `intervalMs` 之后（用于那些“首次请求已由别处 effect 处理，
 *    避免重复首发”的场景）。
 * 4. 页面可见性：`options.pauseWhenHidden`（默认 true）为 true 时，`document.hidden` 期间暂停
 *    （不执行、不排期，进行中的回调不会被中断）；页面重新可见时立即执行一次并继续按间隔轮询。
 *    注意：可见性恢复后的“立即执行一次”不受 `immediate` 影响，始终发生。
 * 5. 不重叠：上一次回调返回的 Promise 尚未 settle 时，本次 tick 被跳过（不会并发调用回调）；
 *    跳过之后仍按原节奏排下一次 tick，因此单次请求变慢不会累积堆积。
 * 5b. 悬挂兜底：`options.staleAfterMs`（默认 max(intervalMs*10, 60000)）用于防止“请求永不返回”
 *    （半开连接、后端不响应）导致轮询永久停摆 —— 上一次调用开始后超过该时长仍未 settle，则
 *    abort 它的 controller、复位在途标记并发起新的一次。被放弃的旧调用若之后才 settle，只按
 *    调用序号判断，不会错误复位新调用的在途状态（因此新调用仍在飞行时后续 tick 依然跳过）。
 * 6. 回调始终是最新的：通过 ref 调用，闭包/内联箭头函数变化不会重建定时器；调用方无需
 *    useCallback 包裹回调，也不会因为回调身份变化而重启轮询。
 * 7. 取消：回调收到一个 AbortSignal；卸载、enabled 变 false 或 `restartKey` 变化时 abort 该
 *    在途请求（回调不使用时无任何影响）。回调里抛错/拒绝会被 hook 吞掉，避免 unhandled
 *    rejection —— 错误处理仍由调用方在回调内自行完成。
 * 8. 重置：`options.restartKey` 变化会让定时器重建，并按 `immediate` 决定是否立即再执行一次
 *    （用于“切页/换筛选条件后需要立刻重新拉取”的场景）。
 *
 * 兼容性注意：本 hook 不改变回调内部逻辑，只负责“何时调用”。原来在 effect 里先手动首发一次
 * 再 setInterval 的写法，应改为依赖 `immediate: true` 并把手动首发改成依赖该首发，避免重复请求。
 */
import { useEffect, useRef } from "react"

/** 轮询回调；可返回 Promise 表示一次异步请求（用于“不重叠”判定） */
export type PollingCallback = (signal: AbortSignal) => void | Promise<unknown>

export type UsePollingOptions = {
  /** 是否启用轮询，默认 true */
  enabled?: boolean
  /** 挂载/重新启用时是否立即执行一次，默认 true */
  immediate?: boolean
  /** 页面不可见（document.hidden）时是否暂停，默认 true */
  pauseWhenHidden?: boolean
  /** 变化时重建定时器（并按 immediate 决定是否立即再执行一次），用于依赖变化的场景 */
  restartKey?: unknown
  /**
   * 悬挂请求兜底阈值（毫秒）：上一次调用超过该时长仍未 settle 时 abort 并重发。
   * 默认 max(intervalMs * 10, 60000)；传 0 或负数视为使用默认值。
   */
  staleAfterMs?: number
}

export function usePolling(
  callback: PollingCallback,
  intervalMs: number,
  options: UsePollingOptions = {},
) {
  const { enabled = true, immediate = true, pauseWhenHidden = true, restartKey, staleAfterMs } = options
  const callbackRef = useRef(callback)

  useEffect(() => {
    callbackRef.current = callback
  }, [callback])

  useEffect(() => {
    if (!enabled) return

    const doc = typeof document === "undefined" ? undefined : document
    const hidden = () => pauseWhenHidden && Boolean(doc?.hidden)
    const delay = intervalMs > 0 ? intervalMs : 0
    // 悬挂请求兜底阈值：超过该时长仍未 settle 就认为卡死，abort 后重发
    const staleAfter = staleAfterMs !== undefined && staleAfterMs > 0
      ? staleAfterMs
      : Math.max(intervalMs * 10, 60_000)

    let disposed = false
    let timer: ReturnType<typeof setTimeout> | undefined
    let inFlight = false
    let controller: AbortController | undefined
    // 调用序号：只有“最新一次调用”有权复位在途状态，避免被兜底放弃的旧调用迟到 settle 时
    // 把新调用的 inFlight 错误复位（那样会破坏“不重叠”）
    let callSeq = 0
    let activeSeq = 0
    let startedAt = 0

    const clearTimer = () => {
      if (timer !== undefined) {
        clearTimeout(timer)
        timer = undefined
      }
    }

    const scheduleNext = () => {
      clearTimer()
      if (disposed) return
      timer = setTimeout(() => {
        timer = undefined
        tick()
      }, delay)
    }

    const invoke = () => {
      const currentSeq = ++callSeq
      activeSeq = currentSeq
      const current = new AbortController()
      controller = current
      startedAt = Date.now()
      inFlight = true
      void (async () => {
        try {
          await callbackRef.current(current.signal)
        } catch {
          // 轮询回调自行处理错误；这里吞掉，避免产生 unhandled rejection
        } finally {
          if (activeSeq === currentSeq) {
            inFlight = false
            if (controller === current) controller = undefined
          }
        }
      })()
    }

    // 发起一次调用：上一次未 settle 且未超时就跳过本次（不重叠）；超过 staleAfter 视为悬挂，
    // abort 旧请求、复位在途标记后重发
    const runOnce = () => {
      if (inFlight) {
        if (Date.now() - startedAt < staleAfter) return
        controller?.abort()
        controller = undefined
        inFlight = false
      }
      invoke()
    }

    const tick = () => {
      if (disposed) return
      // 页面隐藏时暂停：不执行、不排期，等 visibilitychange 恢复
      if (hidden()) return
      runOnce()
      scheduleNext()
    }

    const handleVisibilityChange = () => {
      if (disposed) return
      clearTimer()
      if (hidden()) return
      runOnce()
      scheduleNext()
    }

    if (doc && pauseWhenHidden) doc.addEventListener("visibilitychange", handleVisibilityChange)

    if (!hidden()) {
      if (immediate) runOnce()
      scheduleNext()
    }

    return () => {
      disposed = true
      clearTimer()
      if (doc && pauseWhenHidden) doc.removeEventListener("visibilitychange", handleVisibilityChange)
      controller?.abort()
    }
  }, [enabled, intervalMs, immediate, pauseWhenHidden, restartKey, staleAfterMs])
}
