import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react"
import { createPortal } from "react-dom"
import { AlertCircle, ChevronRight, Folder, Home, Loader2, RefreshCw } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { apiFetch } from "@/lib/utils"

interface RemoteFolder {
  id: string
  name: string
  path: string
}

interface RemoteFolderPickerProps {
  value: string
  placeholder?: string
  driverName?: string
  disabled?: boolean
  browseDisabledReason?: string
  onChange: (value: string) => void
}

function crumbsFor(path: string) {
  const parts = path.split("/").filter(Boolean)
  return [
    { label: "根目录", path: "" },
    ...parts.map((part, index) => ({
      label: part,
      path: parts.slice(0, index + 1).join("/"),
    })),
  ]
}

export default function RemoteFolderPicker({
  value,
  placeholder = "从云端根目录选择",
  driverName = "",
  disabled = false,
  browseDisabledReason = "",
  onChange,
}: RemoteFolderPickerProps) {
  const [open, setOpen] = useState(false)
  const [currentPath, setCurrentPath] = useState("")
  const [folders, setFolders] = useState<RemoteFolder[]>([])
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState("")
  const containerRef = useRef<HTMLDivElement>(null)
  const abortRef = useRef<AbortController | null>(null)
  const requestIdRef = useRef(0)
  const dropdownId = useId()
  const [position, setPosition] = useState({ top: 0, left: 0, width: 0, maxHeight: 0 })
  const activePath = open ? currentPath : value
  const crumbs = useMemo(() => crumbsFor(currentPath), [currentPath])
  const browseDisabled = disabled || Boolean(browseDisabledReason)

  const abortPending = useCallback(() => {
    requestIdRef.current += 1
    abortRef.current?.abort()
    abortRef.current = null
  }, [])

  useEffect(() => {
    return () => {
      abortPending()
    }
  }, [abortPending])

  const loadFolders = useCallback(async (path: string, refresh = false) => {
    const requestId = ++requestIdRef.current
    abortRef.current?.abort()
    const ac = new AbortController()
    abortRef.current = ac

    setLoading(true)
    setError("")
    try {
      const params = new URLSearchParams()
      params.set("path", path)
      if (driverName) params.set("driver_name", driverName)
      if (refresh) params.set("refresh", "1")
      const res = await apiFetch(`/api/115/folders?${params}`, { signal: ac.signal })
      const data = await res.json()
      if (requestIdRef.current !== requestId || ac.signal.aborted) return
      if (!res.ok) throw new Error(data.error || "读取目录失败")
      setCurrentPath(data.path || "")
      setFolders(data.folders || [])
    } catch (err: unknown) {
      if (
        requestIdRef.current !== requestId ||
        ac.signal.aborted ||
        (err instanceof DOMException && err.name === "AbortError")
      ) {
        return
      }
      setError(err instanceof Error ? err.message : "读取目录失败")
      setFolders([])
    } finally {
      if (requestIdRef.current === requestId) {
        if (abortRef.current === ac) abortRef.current = null
        setLoading(false)
      }
    }
  }, [driverName])

  const cancelAndClose = useCallback(() => {
    abortPending()
    setLoading(false)
    setOpen(false)
  }, [abortPending])

  const commitAndClose = useCallback(() => {
    abortPending()
    setLoading(false)
    if (currentPath !== value) onChange(currentPath)
    setOpen(false)
  }, [abortPending, currentPath, onChange, value])

  useEffect(() => {
    if (!open) {
      queueMicrotask(() => setPosition({ top: 0, left: 0, width: 0, maxHeight: 0 }))
      return
    }

    const updatePosition = () => {
      if (containerRef.current) {
        const rect = containerRef.current.getBoundingClientRect()
        const gap = 4
        const padding = 12
        const preferredHeight = 320
        const belowHeight = window.innerHeight - rect.bottom - gap - padding
        const aboveHeight = rect.top - gap - padding
        const openAbove = belowHeight < preferredHeight && aboveHeight > belowHeight
        const maxHeight = Math.max(200, Math.min(window.innerHeight - padding * 2, openAbove ? aboveHeight : belowHeight))
        const width = Math.min(Math.max(rect.width, 260), window.innerWidth - padding * 2)
        const left = Math.max(padding, Math.min(rect.left, window.innerWidth - padding - width))
        const top = openAbove
          ? Math.max(padding, rect.top - gap - maxHeight)
          : Math.max(padding, Math.min(rect.bottom + gap, window.innerHeight - padding - maxHeight))

        setPosition({ top, left, width, maxHeight })
      }
    }

    updatePosition()

    const handlePointerDown = (event: PointerEvent) => {
      const target = event.target as Node
      if (containerRef.current?.contains(target)) return
      const dropdown = document.getElementById(dropdownId)
      if (dropdown && !dropdown.contains(target)) {
        cancelAndClose()
      }
    }

    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault()
        event.stopPropagation()
        cancelAndClose()
      }
    }

    const handleScroll = (event: Event) => {
      const dropdown = document.getElementById(dropdownId)
      if (dropdown && event.target instanceof Node && dropdown.contains(event.target)) return
      updatePosition()
    }

    document.addEventListener("pointerdown", handlePointerDown)
    document.addEventListener("keydown", handleKeyDown)
    window.addEventListener("resize", updatePosition)
    window.addEventListener("scroll", handleScroll, true)
    return () => {
      document.removeEventListener("pointerdown", handlePointerDown)
      document.removeEventListener("keydown", handleKeyDown)
      window.removeEventListener("resize", updatePosition)
      window.removeEventListener("scroll", handleScroll, true)
    }
  }, [cancelAndClose, dropdownId, open])

  const handleOpen = () => {
    if (browseDisabled) return
    const initialPath = value.trim().replace(/^\/+|\/+$/g, "")
    setCurrentPath(initialPath)
    setFolders([])
    setError("")
    setOpen(true)
    void loadFolders(initialPath)
  }

  const displayValue = activePath || "根目录"

  return (
    <div className="space-y-1">
      <div
        ref={containerRef}
        className="relative flex items-center rounded-lg border border-input bg-background shadow-sm transition-colors has-[input:focus-visible]:ring-2 has-[input:focus-visible]:ring-ring has-[input:focus-visible]:ring-offset-2"
      >
        <Input
          value={value}
          onChange={e => onChange(e.target.value)}
          placeholder={browseDisabledReason ? "可手动输入云端路径" : placeholder}
          disabled={disabled}
          className="border-none bg-transparent shadow-none h-8 text-xs focus-visible:ring-0 focus-visible:ring-offset-0"
        />
        <button
          type="button"
          disabled={browseDisabled}
          onClick={handleOpen}
          aria-label={browseDisabledReason || "浏览云端目录"}
          title={browseDisabledReason || "浏览云端目录"}
          className="flex h-8 w-8 shrink-0 items-center justify-center text-xs transition-colors hover:bg-accent disabled:cursor-not-allowed disabled:opacity-50 rounded-r-lg"
        >
          <Folder className="h-3.5 w-3.5 text-muted-foreground" />
        </button>
      </div>

      {browseDisabledReason && (
        <p className="text-xs leading-relaxed text-muted-foreground">{browseDisabledReason}</p>
      )}

      {open && position.width > 0 && createPortal(
        <div
          id={dropdownId}
          data-remote-folder-picker-dropdown
          style={{
            position: "fixed",
            top: position.top,
            left: position.left,
            width: position.width,
            maxHeight: position.maxHeight,
          }}
          className="pointer-events-auto z-[1050] flex flex-col overflow-hidden rounded-lg border border-border bg-card shadow-[0_10px_28px_rgb(15_23_42_/_0.16)]"
        >
          <div className="flex shrink-0 items-center gap-1 border-b border-border/70 px-2 py-2">
            <Button
              type="button"
              variant="ghost"
              size="icon-sm"
              className="shrink-0"
              onClick={() => loadFolders("")}
              title="根目录"
            >
              <Home className="h-3.5 w-3.5" />
            </Button>
            <div className="no-scrollbar flex min-w-0 flex-1 items-center gap-1 overflow-x-auto text-xs">
              {crumbs.map((crumb, index) => (
                <button
                  key={crumb.path || "root"}
                  type="button"
                  onClick={() => loadFolders(crumb.path)}
                  className="inline-flex shrink-0 items-center gap-1 rounded-md px-1.5 py-1 text-muted-foreground hover:bg-accent hover:text-foreground"
                >
                  {index > 0 && <ChevronRight className="h-3 w-3" />}
                  <span>{crumb.label}</span>
                </button>
              ))}
            </div>
            <Button
              type="button"
              variant="ghost"
              size="icon-sm"
              className="shrink-0"
              onClick={() => loadFolders(currentPath, true)}
              title="刷新"
            >
              <RefreshCw className="h-3.5 w-3.5" />
            </Button>
          </div>

          <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain p-2">
            {loading && (
              <div className="flex h-24 items-center justify-center text-xs text-muted-foreground">
                <Loader2 className="mr-2 h-3.5 w-3.5 animate-spin" />
                读取目录中
              </div>
            )}

            {!loading && error && (
              <div className="flex items-start gap-2 rounded-md bg-destructive/10 px-3 py-2 text-xs text-destructive">
                <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                <span className="min-w-0 break-words">{error}</span>
              </div>
            )}

            {!loading && !error && folders.length === 0 && (
              <button
                type="button"
                onClick={commitAndClose}
                className="flex h-20 w-full items-center justify-center rounded-md text-xs text-muted-foreground hover:bg-accent hover:text-foreground"
              >
                当前目录没有子文件夹
              </button>
            )}

            {!loading && !error && folders.length > 0 && (
              <div className="space-y-1">
                {folders.map(folder => (
                  <button
                    key={folder.id || folder.path}
                    type="button"
                    onClick={() => loadFolders(folder.path)}
                    className="flex min-h-9 sm:h-8 w-full items-center gap-2 rounded-md px-2 text-left text-xs hover:bg-accent"
                  >
                    <Folder className="h-3.5 w-3.5 shrink-0 text-primary" />
                    <span className="min-w-0 flex-1 truncate">{folder.name}</span>
                    <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
                  </button>
                ))}
              </div>
            )}
          </div>

          <div className="flex shrink-0 items-center justify-between gap-2 border-t border-border/70 px-3 py-2 text-xs">
            <span className="min-w-0 truncate text-muted-foreground">{displayValue}</span>
            <Button type="button" size="xs" className="shrink-0" onClick={commitAndClose}>
              选择当前目录
            </Button>
          </div>
        </div>,
        document.body
      )}
    </div>
  )
}
