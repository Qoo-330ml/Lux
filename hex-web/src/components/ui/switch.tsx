import * as React from "react"
import { cn } from "@/lib/utils"

interface SwitchProps extends Omit<React.InputHTMLAttributes<HTMLInputElement>, "type"> {
  onCheckedChange?: (checked: boolean) => void
}

const Switch = React.forwardRef<HTMLInputElement, SwitchProps>(
  ({ className, checked, onCheckedChange, ...props }, ref) => {
    return (
      <label data-ui-slot="switch" className={cn("relative inline-flex shrink-0 cursor-pointer items-center", className)}>
        <input
          type="checkbox"
          className="peer sr-only"
          checked={checked}
          ref={ref}
          onChange={(e) => onCheckedChange?.(e.target.checked)}
          {...props}
        />
        <div
          data-ui-slot="switch-track"
          className="h-[24px] w-[42px] rounded-full bg-[var(--hg-switch-off)] transition-colors duration-200 peer-checked:bg-[var(--mdy-accent)] peer-disabled:opacity-45 peer-focus-visible:ring-2 peer-focus-visible:ring-ring after:absolute after:start-[3px] after:top-[3px] after:h-[18px] after:w-[18px] after:rounded-full after:bg-white after:shadow-[0_1px_4px_rgba(0,0,0,0.28)] after:transition-transform after:duration-200 peer-checked:after:translate-x-[18px]"
        />
      </label>
    )
  }
)
Switch.displayName = "Switch"
export { Switch }
