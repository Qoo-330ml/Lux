import * as React from "react"
import { cva, type VariantProps } from "class-variance-authority"
import { cn } from "@/lib/utils"
import { uiStyles } from "@/lib/ui-style"

const badgeVariants = cva(uiStyles.badge, {
  variants: {
    variant: {
      default: "bg-secondary text-muted-foreground",
      primary: "bg-primary/14 text-primary",
      teal: "bg-secondary text-foreground",
      blue: "bg-info/14 text-info",
      success: "bg-success/14 text-success",
      warning: "bg-warning/15 text-warning",
      destructive: "bg-destructive/14 text-destructive",
      outline: "border border-border bg-transparent text-muted-foreground",
    },
  },
  defaultVariants: { variant: "default" },
})

export interface BadgeProps
  extends React.HTMLAttributes<HTMLSpanElement>,
    VariantProps<typeof badgeVariants> {}

const Badge = React.forwardRef<HTMLSpanElement, BadgeProps>(
  ({ className, variant, ...props }, ref) => (
    <span ref={ref} data-ui-slot="badge" className={cn(badgeVariants({ variant }), className)} {...props} />
  )
)
Badge.displayName = "Badge"

// eslint-disable-next-line react-refresh/only-export-components -- consumers reuse the variant contract
export { Badge, badgeVariants }
