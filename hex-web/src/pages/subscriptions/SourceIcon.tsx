import { useState } from "react"
import { cn } from "@/lib/utils"
import { resolveSourceIconAsset, sourceTypeMeta } from "./sourcePluginUtils"
import type { PluginDescriptor } from "./types"

type SourceIconSize = "sm" | "md"

type Props = {
  type: string
  siteId?: string
  animeSite?: string
  baseUrl?: string
  manifest?: Pick<PluginDescriptor["manifest"], "display_name" | "capabilities" | "ui_entry"> | null
  fallbackText?: string
  size?: SourceIconSize
  lowPriority?: boolean
  className?: string
}

const SIZE_CLASSES: Record<SourceIconSize, { box: string; px: number; text: string }> = {
  sm: { box: "h-8 w-8 rounded-lg", px: 32, text: "text-[11px]" },
  md: { box: "h-9 w-9 rounded-xl", px: 36, text: "text-xs" },
}

export default function SourceIcon({
  type,
  siteId,
  animeSite,
  baseUrl,
  manifest,
  fallbackText,
  size = "md",
  lowPriority = false,
  className,
}: Props) {
  const [failedSrc, setFailedSrc] = useState<string | null>(null)
  const asset = resolveSourceIconAsset({ type, siteId, animeSite, baseUrl, manifest })
  const meta = sourceTypeMeta(type, manifest)
  const sizing = SIZE_CLASSES[size]

  const canRenderImage = Boolean(asset && asset.src !== failedSrc)

  if (canRenderImage && asset) {
    const isFull = asset.frame === "full"
    return (
      <div
        className={cn(
          "flex shrink-0 items-center justify-center overflow-hidden select-none",
          sizing.box,
          isFull
            ? "bg-muted/30 ring-1 ring-black/8 dark:ring-white/12"
            : "bg-white dark:bg-zinc-100 ring-1 ring-border/70 p-1",
          className,
        )}
      >
        <img
          src={asset.src}
          alt=""
          aria-hidden="true"
          width={sizing.px}
          height={sizing.px}
          loading="lazy"
          decoding="async"
          fetchPriority={lowPriority ? "low" : undefined}
          onError={() => setFailedSrc(asset.src)}
          className={cn(
            "h-full w-full",
            isFull ? "object-cover" : "object-contain",
          )}
        />
      </div>
    )
  }

  return (
    <div
      aria-hidden="true"
      className={cn(
        "flex shrink-0 items-center justify-center font-bold select-none",
        sizing.box,
        sizing.text,
        meta.iconClass,
        className,
      )}
    >
      {fallbackText || meta.short}
    </div>
  )
}
