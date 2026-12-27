import type { ReactNode } from "react"
import { ChevronDown } from "lucide-react"
import { cn } from "@/lib/utils"

type AdvancedSectionProps = {
  title: string
  summary?: string
  defaultOpen?: boolean
  className?: string
  contentClassName?: string
  children: ReactNode
}

export function AdvancedSection({
  title,
  summary,
  defaultOpen = false,
  className,
  contentClassName,
  children,
}: AdvancedSectionProps) {
  return (
    <details
      open={defaultOpen}
      className={cn(
        "group overflow-hidden rounded-2xl border border-border bg-secondary/28 transition-colors",
        className
      )}
    >
      <summary className="flex cursor-pointer list-none items-center justify-between gap-3 px-4 py-3 text-[13px] font-medium text-muted-foreground select-none transition-colors hover:text-foreground [&::-webkit-details-marker]:hidden">
        <div className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-0.5">
          <span className="text-foreground/85">{title}</span>
          {summary && <span className="truncate text-xs font-normal text-muted-foreground">{summary}</span>}
        </div>
        <ChevronDown className="h-4 w-4 shrink-0 text-muted-foreground transition-transform duration-150 group-open:rotate-180" />
      </summary>
      <div className={cn("border-t border-border bg-card/70 p-4", contentClassName)}>
        {children}
      </div>
    </details>
  )
}
