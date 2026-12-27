import { useCallback, useEffect, useState } from "react"
import { apiFetch } from "@/lib/utils"
import { useServerEvent } from "@/lib/sse"

export async function fetchUserPreference<T>(key: string): Promise<{ exists: boolean; value: T | null }> {
  const res = await apiFetch(`/api/user/preferences/${encodeURIComponent(key)}`)
  if (!res.ok) {
    throw new Error(`加载偏好失败 (${res.status})`)
  }
  const data = (await res.json()) as { exists?: boolean; value?: T | null }
  return {
    exists: Boolean(data.exists),
    value: (data.value ?? null) as T | null,
  }
}

export async function saveUserPreference<T>(key: string, value: T): Promise<void> {
  const res = await apiFetch(`/api/user/preferences/${encodeURIComponent(key)}`, {
    method: "PUT",
    body: JSON.stringify({ value }),
  })
  if (!res.ok) {
    throw new Error(`保存偏好失败 (${res.status})`)
  }
}

/**
 * 跨设备同步的用户偏好 hook：
 * - 首帧立即读取 localStorage（无闪烁）
 * - 挂载时自动从后端 /api/user/preferences/:key 拉取覆盖
 * - 修改时同步写入 localStorage 与服务端，并监听 SSE preferences 事件实现多标签/多端同步
 */
export function useSyncedPreference<T>(
  prefKey: string,
  localStorageKey: string,
  fallback: T,
  parse: (raw: unknown) => T | null,
): [T, (next: T) => void] {
  const [value, setValue] = useState<T>(() => {
    try {
      const raw = localStorage.getItem(localStorageKey)
      if (raw !== null) {
        try {
          const parsedJson = parse(JSON.parse(raw))
          if (parsedJson !== null) return parsedJson
        } catch {
          const parsedRaw = parse(raw)
          if (parsedRaw !== null) return parsedRaw
        }
      }
    } catch {
      // ignore storage read errors
    }
    return fallback
  })

  const hydrateFromServer = useCallback(() => {
    let active = true
    void fetchUserPreference<unknown>(prefKey)
      .then(result => {
        if (!active || !result.exists) return
        const parsed = parse(result.value)
        if (parsed === null) return
        setValue(parsed)
        try {
          localStorage.setItem(localStorageKey, typeof parsed === "string" ? parsed : JSON.stringify(parsed))
        } catch {
          // ignore storage quota errors
        }
      })
      .catch(() => {
        // 离线或接口异常时静默保留本地偏好
      })
    return () => {
      active = false
    }
  }, [localStorageKey, parse, prefKey])

  useEffect(() => hydrateFromServer(), [hydrateFromServer])

  useServerEvent(["preferences"], ev => {
    if (ev.detail?.key && ev.detail.key !== prefKey) return
    hydrateFromServer()
  })

  const update = useCallback((next: T) => {
    setValue(next)
    try {
      localStorage.setItem(localStorageKey, typeof next === "string" ? next : JSON.stringify(next))
    } catch {
      // ignore storage quota errors
    }
    void saveUserPreference(prefKey, next).catch(() => {
      // 写回失败不影响本地即时切换
    })
  }, [localStorageKey, prefKey])

  return [value, update]
}
