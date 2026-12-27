import { useEffect, useRef, useState } from "react"

export type AutoSaveStatus = "idle" | "pending" | "saving" | "saved" | "error"

type AutoSaveControllerOptions = {
  delay?: number
  onStatusChange?: (status: AutoSaveStatus) => void
  onError?: (error: unknown) => void
}

export function createAutoSaveController<T>(
  save: (value: T) => Promise<void>,
  options: AutoSaveControllerOptions = {},
) {
  const delay = options.delay ?? 700
  let currentValue: T
  let initialized = false
  let saving = false
  let pendingAfterSave = false
  let generation = 0
  // 当前 generation 是否是「基线灌入」（初始值 / reseed）而不是用户编辑；基线永远不触发保存
  let baselineGeneration = -1
  let disposed = false
  let timer: ReturnType<typeof setTimeout> | undefined

  const setStatus = (status: AutoSaveStatus) => options.onStatusChange?.(status)

  const schedule = (scheduledGeneration: number) => {
    if (timer) clearTimeout(timer)
    timer = setTimeout(() => {
      timer = undefined
      if (disposed || scheduledGeneration !== generation) return
      if (saving) {
        pendingAfterSave = true
        return
      }

      const snapshot = currentValue
      saving = true
      setStatus("saving")
      Promise.resolve(save(snapshot))
        .then(() => {
          if (disposed) return
          if (generation === scheduledGeneration) {
            setStatus("saved")
          } else if (generation === baselineGeneration) {
            // 保存期间发生了重新灌入（基线更新）：不要为这份快照再排一次保存
            setStatus("idle")
          } else {
            setStatus("pending")
            schedule(generation)
          }
        })
        .catch(error => {
          if (disposed) return
          setStatus("error")
          options.onError?.(error)
        })
        .finally(() => {
          saving = false
          if (pendingAfterSave && !disposed) {
            pendingAfterSave = false
            setStatus("pending")
            schedule(generation)
          }
        })
    }, delay)
  }

  return {
    update(value: T) {
      if (disposed) return
      currentValue = value
      generation += 1
      if (!initialized) {
        // 首次 update 只建立基线
        initialized = true
        baselineGeneration = generation
        return
      }
      baselineGeneration = -1
      setStatus("pending")
      schedule(generation)
    },
    /**
     * 把 value 作为**新的基线**灌入：取消已排期的保存、本次及之后都不会为这份值发起保存
     * （只有用户后续真正编辑才会触发）。用于「服务端快照重新灌入」——灌入不是用户编辑，
     * 绝不能因此产生 PUT/POST。
     *
     * 语义细节：
     * - 尚未 initialize 时等价于首次 update（建立基线）；
     * - 正在保存中时不会打断在途请求（它写的是用户此前的编辑），但保存完成后的
     *   `pendingAfterSave` 会被清掉，也不会为灌入的快照补一次保存；
     * - 非保存中时状态回到 idle，避免调用方（如「刷新」按钮的忙碌判定）误以为有待保存的修改。
     */
    reseed(value: T) {
      if (disposed) return
      if (timer) {
        clearTimeout(timer)
        timer = undefined
      }
      currentValue = value
      generation += 1
      initialized = true
      baselineGeneration = generation
      pendingAfterSave = false
      if (!saving) setStatus("idle")
    },
    dispose() {
      disposed = true
      if (timer) clearTimeout(timer)
      timer = undefined
    },
  }
}

export function useAutoSave<T>(
  value: T,
  save: (value: T) => Promise<void>,
  options: {
    enabled?: boolean
    delay?: number
    /**
     * 变化时把当前的 `value` 当作**新基线**灌入（调用 controller.reseed）：取消已排期的保存、
     * 不发起任何保存请求。用于「服务端快照重新灌入本地编辑副本」的场景（见 EconomyAdmin）：
     * 灌入不是用户编辑，不能因此触发 PUT/POST。
     *
     * 不传（默认 undefined）时行为与之前完全一致：任何 value 变化都会照常防抖保存。
     */
    resetKey?: unknown
    onError?: (error: unknown) => void
  } = {},
) {
  const enabled = options.enabled ?? true
  const resetKey = options.resetKey
  const [status, setStatus] = useState<AutoSaveStatus>("idle")
  const saveRef = useRef(save)
  const errorRef = useRef(options.onError)
  const controllerRef = useRef<ReturnType<typeof createAutoSaveController<T>> | null>(null)
  const resetKeyRef = useRef(resetKey)

  useEffect(() => {
    saveRef.current = save
  }, [save])

  useEffect(() => {
    errorRef.current = options.onError
  }, [options.onError])

  useEffect(() => {
    if (!enabled) {
      controllerRef.current?.dispose()
      controllerRef.current = null
      // 记住当前的 resetKey：重新启用时是「新建控制器 + 首次 update」，本身就是基线，不需要再 reseed
      resetKeyRef.current = resetKey
      setStatus("idle")
      return
    }

    if (!controllerRef.current) {
      controllerRef.current = createAutoSaveController<T>(value => saveRef.current(value), {
        delay: options.delay,
        onStatusChange: setStatus,
        onError: error => errorRef.current?.(error),
      })
      controllerRef.current.update(value)
      resetKeyRef.current = resetKey
      return
    }

    if (resetKeyRef.current !== resetKey) {
      // 服务端快照重新灌入：把新值设为基线，绝不排期保存
      resetKeyRef.current = resetKey
      controllerRef.current.reseed(value)
      return
    }

    controllerRef.current.update(value)
  }, [enabled, options.delay, resetKey, value])

  useEffect(() => () => controllerRef.current?.dispose(), [])

  return status
}
