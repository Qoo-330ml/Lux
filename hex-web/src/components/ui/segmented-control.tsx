import { useEffect, useRef, type ReactNode } from "react"
import { cn } from "@/lib/utils"
import { uiStyles } from "@/lib/ui-style"

interface SegmentedControlOption<T extends string> {
  value: T
  label: ReactNode
}

interface SegmentedControlProps<T extends string> {
  value: T
  options: SegmentedControlOption<T>[]
  onChange: (value: T) => void
  className?: string
}

function scrollActiveChildIntoView(container: HTMLElement | null) {
  if (!container) return
  const activeEl = container.querySelector<HTMLElement>('[data-active="true"]')
  if (!activeEl) return
  let scroller: HTMLElement | null = container
  while (scroller && scroller !== document.body) {
    if (scroller.scrollWidth > scroller.clientWidth + 2) {
      const style = window.getComputedStyle(scroller)
      if (style.overflowX === "auto" || style.overflowX === "scroll") {
        break
      }
    }
    scroller = scroller.parentElement
  }
  if (!scroller || scroller === document.body || scroller.scrollWidth <= scroller.clientWidth + 2) return
  const scrollerRect = scroller.getBoundingClientRect()
  const activeRect = activeEl.getBoundingClientRect()
  const targetLeft =
    scroller.scrollLeft + (activeRect.left - scrollerRect.left) - (scroller.clientWidth - activeRect.width) / 2
  const maxLeft = scroller.scrollWidth - scroller.clientWidth
  const clamped = Math.max(0, Math.min(maxLeft, targetLeft))
  if (typeof scroller.scrollTo === "function") {
    scroller.scrollTo({ left: clamped, behavior: "auto" })
  } else {
    scroller.scrollLeft = clamped
  }
}

export function SegmentedControl<T extends string>({ value, options, onChange, className }: SegmentedControlProps<T>) {
  const containerRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    const raf = window.requestAnimationFrame(() => {
      scrollActiveChildIntoView(containerRef.current)
    })
    return () => window.cancelAnimationFrame(raf)
  }, [value, options.length])

  return (
    <div ref={containerRef} data-ui-slot="segmented-control" className={cn(uiStyles.segmentShell, className)}>
      {options.map(option => {
        const active = option.value === value
        return (
          <button
            key={option.value}
            type="button"
            data-active={active ? "true" : undefined}
            aria-pressed={active}
            onClick={() => onChange(option.value)}
            className={cn(
              "inline-flex h-7 shrink-0 items-center justify-center whitespace-nowrap rounded-[7px] px-2.5 sm:px-3 text-[12.5px] font-medium transition-all duration-150 cursor-pointer",
              active
                ? "bg-white dark:bg-[#3a3a3c] text-foreground font-semibold shadow-[0_1px_3px_rgba(0,0,0,0.12)]"
                : "text-muted-foreground hover:text-foreground"
            )}
          >
            {option.label}
          </button>
        )
      })}
    </div>
  )
}
