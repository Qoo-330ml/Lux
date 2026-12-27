import * as React from "react"
import { cn } from "@/lib/utils"

const Textarea = React.forwardRef<HTMLTextAreaElement, React.TextareaHTMLAttributes<HTMLTextAreaElement>>(
  ({ className, ...props }, ref) => {
    return (
      <textarea
        data-ui-slot="textarea"
        className={cn(
          "flex min-h-[80px] w-full rounded-[10px] border border-input bg-[hsl(var(--bg-input))] px-3 py-2 text-[13px] text-foreground transition-all placeholder:text-muted-foreground hover:border-[var(--hg-hairline-strong)] focus-visible:outline-none focus-visible:border-primary focus-visible:bg-[hsl(var(--bg-card-elevated))] focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-45",
          className
        )}
        ref={ref}
        {...props}
      />
    )
  }
)
Textarea.displayName = "Textarea"
export { Textarea }
