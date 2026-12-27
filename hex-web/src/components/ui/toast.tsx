import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react"
import { createPortal } from "react-dom"
import { X } from "lucide-react"
import { ToastContext, type ToastInput, type ToastVariant } from "@/lib/toast"
import { cn } from "@/lib/utils"

type ToastItem = {
  id: number
  text: string
  variant: ToastVariant
}

export function ToastProvider({ children }: { children: ReactNode }) {
  const [items, setItems] = useState<ToastItem[]>([])
  const [mounted, setMounted] = useState(false)
  const nextID = useRef(1)

  useEffect(() => {
    setMounted(true)
  }, [])

  const remove = useCallback((id: number) => {
    setItems(current => current.filter(item => item.id !== id))
  }, [])

  const toast = useCallback((input: ToastInput) => {
    const text = typeof input === "string" ? input : input.text
    if (!text) return

    const id = nextID.current
    nextID.current += 1
    const variant = typeof input === "string" ? "info" : input.variant || "info"
    setItems(current => [...current.slice(-3), { id, text, variant }])
    window.setTimeout(() => remove(id), 3400)
  }, [remove])

  const value = useMemo(() => ({ toast }), [toast])

  return (
    <ToastContext.Provider value={value}>
      {children}
      {mounted && createPortal(
        <div className="pointer-events-none fixed top-[calc(1rem+env(safe-area-inset-top,0px))] left-1/2 z-[2147483647] flex -translate-x-1/2 flex-col items-center gap-2">
          {items.map(item => (
            <div
              key={item.id}
              className="hg-glass pointer-events-auto flex max-w-[min(440px,calc(100vw-1.5rem))] items-center gap-2.5 rounded-2xl sm:rounded-full border border-[var(--hg-hairline-strong)] px-4 py-2.5 text-[13px] font-medium text-foreground shadow-[var(--hg-shadow-elevated)]"
              role="status"
            >
              <span
                className={cn(
                  "h-2 w-2 shrink-0 rounded-full",
                  item.variant === "success" && "bg-success",
                  item.variant === "error" && "bg-destructive",
                  item.variant === "info" && "bg-info"
                )}
              />
              <span className="min-w-0 flex-1 leading-snug">{item.text}</span>
              <button
                type="button"
                className="rounded-full p-0.5 text-muted-foreground transition-colors hover:bg-[var(--color-surface-hover)] hover:text-foreground"
                onClick={() => remove(item.id)}
                aria-label="关闭提示"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            </div>
          ))}
        </div>,
        document.body
      )}
    </ToastContext.Provider>
  )
}
