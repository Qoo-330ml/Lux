import { useEffect, useRef } from "react"
import { queryClient, queryKeys } from "@/lib/query"
import {
  apiUrl,
  clearToken,
  getToken,
  isEmbeddedBase,
  redirectToLogin,
  resetEmbeddedSessionCache,
} from "@/lib/utils"

export interface ServerChangeEvent {
  topic: string
  topics: string[]
  detail?: Record<string, unknown>
  ts: number
}

type EventListener = {
  topics: Set<string> | null
  handler: (event: ServerChangeEvent) => void
}

const listeners = new Set<EventListener>()
let running = false
let abortController: AbortController | null = null
let reconnectTimer: ReturnType<typeof setTimeout> | null = null
let backoffMs = 1000
let visibilityBound = false

const MAX_BACKOFF_MS = 30_000

export function parseSSEFrame(rawFrame: string): { event: string; data: string } | null {
  const lines = rawFrame.split(/\r?\n/)
  let eventName = "message"
  const dataLines: string[] = []
  for (const line of lines) {
    if (!line || line.startsWith(":")) continue
    const sep = line.indexOf(":")
    const field = sep === -1 ? line : line.slice(0, sep)
    let value = sep === -1 ? "" : line.slice(sep + 1)
    if (value.startsWith(" ")) value = value.slice(1)
    if (field === "event") {
      eventName = value.trim() || "message"
    } else if (field === "data") {
      dataLines.push(value)
    }
  }
  if (dataLines.length === 0) return null
  return { event: eventName, data: dataLines.join("\n") }
}

function invalidateQueriesForTopics(topics: string[]) {
  const set = new Set(topics)
  if (set.has("emby")) {
    void queryClient.invalidateQueries({ queryKey: queryKeys.users.root })
    void queryClient.invalidateQueries({ queryKey: queryKeys.invites.root })
  }
  if (set.has("playback")) {
    void queryClient.invalidateQueries({ queryKey: queryKeys.playback.root })
  }
  if (set.has("subscriptions")) {
    void queryClient.invalidateQueries({ queryKey: queryKeys.ruleGroups.root })
  }
}

function dispatchServerChange(event: ServerChangeEvent) {
  const topicList = Array.isArray(event.topics) && event.topics.length > 0
    ? event.topics
    : event.topic
      ? [event.topic]
      : []
  if (topicList.length === 0) return

  invalidateQueriesForTopics(topicList)

  for (const listener of listeners) {
    if (!listener.topics || topicList.some(t => listener.topics!.has(t))) {
      try {
        listener.handler(event)
      } catch {
        // 避免单个订阅者异常阻断事件分发
      }
    }
  }
}

function clearReconnectTimer() {
  if (reconnectTimer !== null) {
    clearTimeout(reconnectTimer)
    reconnectTimer = null
  }
}

function scheduleReconnect() {
  if (!running) return
  if (typeof document !== "undefined" && document.hidden) return
  clearReconnectTimer()
  const delay = backoffMs
  backoffMs = Math.min(backoffMs * 2, MAX_BACKOFF_MS)
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null
    void connectStream()
  }, delay)
}

async function connectStream() {
  if (!running) return
  if (typeof document !== "undefined" && document.hidden) return
  const token = getToken()
  if (!token && !isEmbeddedBase()) return

  abortController?.abort()
  const controller = new AbortController()
  abortController = controller

  try {
    const headers: Record<string, string> = {
      Accept: "text/event-stream",
    }
    if (token) {
      headers.Authorization = `Bearer ${token}`
    }
    const res = await fetch(apiUrl("/api/events"), {
      method: "GET",
      credentials: "same-origin",
      headers,
      cache: "no-store",
      signal: controller.signal,
    })

    if (res.status === 401) {
      stopServerEvents()
      clearToken()
      resetEmbeddedSessionCache()
      redirectToLogin()
      return
    }
    if (!res.ok || !res.body) {
      throw new Error(`SSE HTTP ${res.status}`)
    }

    backoffMs = 1000
    const reader = res.body.getReader()
    const decoder = new TextDecoder("utf-8")
    let buffer = ""

    while (running && !controller.signal.aborted) {
      const { value, done } = await reader.read()
      if (done) break
      buffer += decoder.decode(value, { stream: true })
      const frames = buffer.split(/\r?\n\r?\n/)
      buffer = frames.pop() ?? ""
      for (const frame of frames) {
        const parsed = parseSSEFrame(frame)
        if (!parsed || parsed.event !== "change") continue
        try {
          const payload = JSON.parse(parsed.data) as ServerChangeEvent
          dispatchServerChange(payload)
        } catch {
          // ignore malformed frames
        }
      }
    }
  } catch (err) {
    if (err instanceof Error && err.name === "AbortError") {
      return
    }
  } finally {
    if (abortController === controller) {
      abortController = null
    }
  }

  if (running) {
    scheduleReconnect()
  }
}

function handleVisibilityChange() {
  if (!running || typeof document === "undefined") return
  if (document.hidden) {
    clearReconnectTimer()
    abortController?.abort()
    abortController = null
  } else {
    backoffMs = 1000
    clearReconnectTimer()
    void connectStream()
  }
}

export function startServerEvents() {
  if (running) return
  running = true
  backoffMs = 1000
  if (typeof document !== "undefined" && !visibilityBound) {
    document.addEventListener("visibilitychange", handleVisibilityChange)
    visibilityBound = true
  }
  void connectStream()
}

export function stopServerEvents() {
  running = false
  clearReconnectTimer()
  abortController?.abort()
  abortController = null
  if (typeof document !== "undefined" && visibilityBound) {
    document.removeEventListener("visibilitychange", handleVisibilityChange)
    visibilityBound = false
  }
}

export function subscribeServerEvents(
  topics: string[] | null,
  handler: (event: ServerChangeEvent) => void,
): () => void {
  const normalized = topics && topics.length > 0
    ? new Set(topics.map(t => t.trim().toLowerCase()).filter(Boolean))
    : null
  const entry: EventListener = { topics: normalized, handler }
  listeners.add(entry)
  return () => {
    listeners.delete(entry)
  }
}

export interface UseServerEventOptions {
  enabled?: boolean
  /** 合并突发 SSE 事件的防抖间隔（毫秒），默认 300ms；传 0 表示立即触发。 */
  debounceMs?: number
}

export function useServerEvent(
  topics: string[],
  handler: (event: ServerChangeEvent) => void,
  options: boolean | UseServerEventOptions = true,
) {
  const enabled = typeof options === "boolean" ? options : (options.enabled ?? true)
  const debounceMs = typeof options === "boolean" ? 300 : (options.debounceMs ?? 300)
  const handlerRef = useRef(handler)
  const topicsKey = topics.join(",")

  useEffect(() => {
    handlerRef.current = handler
  }, [handler])

  useEffect(() => {
    if (!enabled) return
    const list = topicsKey ? topicsKey.split(",").filter(Boolean) : null
    if (debounceMs <= 0) {
      return subscribeServerEvents(list, ev => handlerRef.current(ev))
    }

    let timer: ReturnType<typeof setTimeout> | null = null
    let latestEvent: ServerChangeEvent | null = null
    const unsubscribe = subscribeServerEvents(list, ev => {
      latestEvent = ev
      if (timer !== null) {
        clearTimeout(timer)
      }
      timer = setTimeout(() => {
        timer = null
        const toDispatch = latestEvent
        latestEvent = null
        if (toDispatch) {
          handlerRef.current(toDispatch)
        }
      }, debounceMs)
    })

    return () => {
      unsubscribe()
      if (timer !== null) {
        clearTimeout(timer)
        timer = null
      }
      latestEvent = null
    }
  }, [enabled, topicsKey, debounceMs])
}
