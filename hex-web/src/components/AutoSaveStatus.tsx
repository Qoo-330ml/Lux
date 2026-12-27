import { AlertCircle, Check, Clock, Loader2 } from "lucide-react"
import { cn } from "@/lib/utils"
import type { AutoSaveStatus as AutoSaveState } from "@/lib/autoSave"

const statusText: Record<AutoSaveState, string> = {
  idle: "",
  pending: "待保存",
  saving: "正在保存...",
  saved: "已自动保存",
  error: "保存失败，修改未保存",
}

export function AutoSaveStatus({ status, className }: { status: AutoSaveState; className?: string }) {
  if (status === "idle") return null

  const Icon =
    status === "saving"
      ? Loader2
      : status === "error"
        ? AlertCircle
        : status === "saved"
          ? Check
          : Clock

  return (
    <span
      role="status"
      className={cn(
        "inline-flex items-center gap-1.5 rounded-full border border-border bg-card px-2.5 py-1 text-[11.5px] font-medium text-muted-foreground shadow-[var(--hg-shadow-card)]",
        status === "pending" && "border-warning/30 bg-warning/10 text-warning",
        status === "saving" && "border-primary/30 bg-primary/10 text-primary",
        status === "error" && "border-destructive/30 bg-destructive/12 text-destructive",
        status === "saved" && "border-success/30 bg-success/12 text-success",
        className,
      )}
    >
      <Icon className={cn("h-3 w-3", status === "saving" && "animate-spin")} />
      {statusText[status]}
    </span>
  )
}
