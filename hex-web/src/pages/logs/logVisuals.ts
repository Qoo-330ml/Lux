import { AlertTriangle, CheckCircle2, Info, XCircle } from "lucide-react"
import type { InlinePill } from "../logsView"

export const levelVisuals: Record<
  "info" | "success" | "warn" | "error",
  {
    icon: typeof Info
    label: string
    dot: string
    dotRing: string
    badge: string
    rowTint: string
    headline: string
  }
> = {
  error: {
    icon: XCircle,
    label: "错误",
    dot: "bg-destructive",
    dotRing: "ring-destructive/20",
    badge: "bg-destructive/12 text-destructive border-destructive/25",
    rowTint: "bg-destructive/[0.03] hover:bg-destructive/[0.06]",
    headline: "text-destructive",
  },
  warn: {
    icon: AlertTriangle,
    label: "警告",
    dot: "bg-warning",
    dotRing: "ring-warning/25",
    badge: "bg-warning/12 text-warning border-warning/25",
    rowTint: "bg-warning/[0.03] hover:bg-warning/[0.06]",
    headline: "text-foreground",
  },
  success: {
    icon: CheckCircle2,
    label: "完成",
    dot: "bg-success",
    dotRing: "ring-success/20",
    badge: "bg-success/12 text-success border-success/25",
    rowTint: "hover:bg-[var(--color-surface-hover)]",
    headline: "text-foreground",
  },
  info: {
    icon: Info,
    label: "动态",
    dot: "bg-info/80",
    dotRing: "ring-info/20",
    badge: "bg-info/10 text-info border-info/20",
    rowTint: "hover:bg-[var(--color-surface-hover)]",
    headline: "text-foreground/95",
  },
}

export function pillToneClass(tone?: InlinePill["tone"]): string {
  switch (tone) {
    case "good":
      return "bg-success/12 text-success border border-success/20"
    case "warn":
      return "bg-warning/12 text-warning border border-warning/25"
    case "bad":
      return "bg-destructive/12 text-destructive border border-destructive/25"
    default:
      return "bg-muted/70 text-foreground/80 border border-border/60"
  }
}
