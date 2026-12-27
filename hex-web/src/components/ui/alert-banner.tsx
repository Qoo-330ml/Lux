import * as React from "react"
import { cva, type VariantProps } from "class-variance-authority"
import { cn } from "@/lib/utils"
import { uiStyles } from "@/lib/ui-style"

const alertBannerVariants = cva(uiStyles.alert, {
  variants: {
    variant: {
      info: "border-info/25 bg-info/8 text-info",
      success: "border-success/25 bg-success/8 text-success",
      warning: "border-warning/25 bg-warning/8 text-warning",
      destructive: "border-destructive/25 bg-destructive/8 text-destructive",
    },
  },
  defaultVariants: { variant: "info" },
})

export interface AlertBannerProps
  extends React.HTMLAttributes<HTMLDivElement>,
    VariantProps<typeof alertBannerVariants> {}

const AlertBanner = React.forwardRef<HTMLDivElement, AlertBannerProps>(
  ({ className, variant, ...props }, ref) => (
    <div ref={ref} data-ui-slot="alert-banner" className={cn(alertBannerVariants({ variant }), className)} {...props} />
  )
)
AlertBanner.displayName = "AlertBanner"

export { AlertBanner }
