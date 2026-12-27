import { type ReactNode, useEffect, useRef } from "react"
import { createPortal } from "react-dom"
import { X } from "lucide-react"
import { Button } from "@/components/ui/button"

type SlidePanelProps = {
  open: boolean
  onClose: () => void
  title: string
  description?: string
  solid?: boolean
  header?: ReactNode
  width?: string
  children: ReactNode
}

const TAILWIND_WIDTH_MAP: Record<string, string> = {
  "max-w-md": "448px",
  "max-w-lg": "512px",
  "max-w-xl": "576px",
  "max-w-2xl": "672px",
  "max-w-3xl": "768px",
  "max-w-4xl": "896px",
  "max-w-5xl": "1024px",
}

function resolvePanelWidth(width?: string): string {
  if (!width) return "min(640px, 100vw)"
  const normalized = TAILWIND_WIDTH_MAP[width.trim()] ?? width.trim()
  return `min(100vw, ${normalized})`
}

export default function SlidePanel({ open, onClose, title, description, header, width, children }: SlidePanelProps) {
  const panelRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (open) {
      document.body.style.overflow = "hidden"
    } else {
      document.body.style.overflow = ""
    }
    return () => {
      document.body.style.overflow = ""
    }
  }, [open])

  useEffect(() => {
    if (!open) return
    const handleMouseDown = (e: MouseEvent) => {
      const target = e.target as HTMLElement | null
      if (target?.closest('[data-ui-slot="select-content"], [data-ui-slot="dialog"], [data-ui-slot="dialog-overlay"], [data-remote-folder-picker-dropdown]')) {
        return
      }
      if (panelRef.current && !panelRef.current.contains(e.target as Node)) {
        onClose()
      }
    }
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose()
    }
    document.addEventListener("mousedown", handleMouseDown)
    document.addEventListener("keydown", handleKeyDown)
    return () => {
      document.removeEventListener("mousedown", handleMouseDown)
      document.removeEventListener("keydown", handleKeyDown)
    }
  }, [open, onClose])

  return createPortal(
    <>
      <div
        aria-hidden={!open}
        className={`fixed inset-0 z-[998] bg-black/32 backdrop-blur-xs transition-[opacity,visibility] duration-200 ${
          open ? "visible opacity-100" : "invisible pointer-events-none opacity-0"
        }`}
      />
      <div
        ref={panelRef}
        data-ui-slot="slide-panel"
        aria-hidden={!open}
        className={`hg-settings-stage fixed right-0 top-0 z-[999] flex h-dvh w-full max-w-full flex-col bg-[var(--hg-settings-canvas)] transition-[transform,opacity,visibility,box-shadow] duration-200 ease-out sm:max-w-[96vw] sm:rounded-l-2xl ${
          open
            ? "visible translate-x-0 border-l border-[var(--hg-hairline-strong)] opacity-100 shadow-[var(--hg-shadow-elevated)]"
            : "invisible pointer-events-none translate-x-full border-l-0 opacity-0 shadow-none"
        }`}
        style={{ width: resolvePanelWidth(width) }}
      >
        <div className="hg-glass pt-safe flex min-h-14 shrink-0 items-center justify-between gap-2 border-b border-border px-4 py-2 sm:px-6">
          {header || (
            <div className="min-w-0">
              <h2 className="truncate text-[15px] font-semibold tracking-[-0.015em] text-foreground">{title}</h2>
              {description && <p className="mt-0.5 truncate text-xs text-muted-foreground">{description}</p>}
            </div>
          )}
          <Button variant="secondary" size="icon-sm" className="shrink-0 rounded-full" onClick={() => onClose()} aria-label="关闭侧栏">
            <X className="h-4 w-4" />
          </Button>
        </div>
        <div className="min-w-0 flex-1 overflow-y-auto overflow-x-hidden p-4 pb-[calc(1rem+env(safe-area-inset-bottom,0px))] sm:p-6 sm:pb-[calc(1.5rem+env(safe-area-inset-bottom,0px))]">
          {children}
        </div>
      </div>
    </>,
    document.body
  )
}
