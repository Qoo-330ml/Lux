/**
 * 「空间达量清理」双滑块（停止清理 / 开始清理阈值）。
 *
 * 拆分自 `Account.tsx` 的 `AdminAccountPage.renderGuestCleanupRange`：默认值 70/90、区间 10~95、
 * 百分比换算、禁用态透明度与全部类名（含滑块伪元素样式）逐字节保持原样。
 * 只接收条目与两个数值回调，index 绑定在页面侧的回调里（原 `updateGuestCleanupLow/High(index, value)`）。
 */
import { memo } from "react"
import { cn } from "@/lib/utils"
import { type CookieEntry } from "@/lib/config"

type GuestCleanupRangeProps = {
  entry: CookieEntry
  /** 原 `updateGuestCleanupLow(index, Number(e.target.value))` */
  onLowChange: (value: number) => void
  /** 原 `updateGuestCleanupHigh(index, Number(e.target.value))` */
  onHighChange: (value: number) => void
}

const GuestCleanupRange = memo(function GuestCleanupRange({ entry, onLowChange, onHighChange }: GuestCleanupRangeProps) {
  const cleanupLow = entry.guest_cleanup_low ?? 70
  const cleanupHigh = entry.guest_cleanup_high ?? 90
  const cleanupMin = 10
  const cleanupMax = 95
  const cleanupLowPct = ((cleanupLow - cleanupMin) / (cleanupMax - cleanupMin)) * 100
  const cleanupHighPct = ((cleanupHigh - cleanupMin) / (cleanupMax - cleanupMin)) * 100
  const enabled = Boolean(entry.guest_cleanup_enabled)

  return (
    <div className={cn("mt-4 space-y-2", enabled ? "" : "opacity-50")}>
      <div className="flex items-center justify-between text-xs text-muted-foreground">
        <span>停止清理：{cleanupLow}%</span>
        <span>开始清理：{cleanupHigh}%</span>
      </div>
      <div className="relative h-8 touch-none">
        <div className="absolute inset-x-0 top-1/2 h-1.5 -translate-y-1/2 rounded-full bg-muted" />
        <div
          className="absolute top-1/2 h-1.5 -translate-y-1/2 rounded-full bg-primary"
          style={{ left: `${cleanupLowPct}%`, right: `${100 - cleanupHighPct}%` }}
        />
        <input
          type="range"
          min={cleanupMin}
          max={cleanupMax}
          value={cleanupLow}
          disabled={!enabled}
          onChange={e => onLowChange(Number(e.target.value))}
          className="pointer-events-none absolute inset-x-0 top-1/2 h-0 w-full -translate-y-1/2 appearance-none bg-transparent [&::-moz-range-thumb]:pointer-events-auto [&::-moz-range-thumb]:h-5 [&::-moz-range-thumb]:w-5 sm:[&::-moz-range-thumb]:h-4 sm:[&::-moz-range-thumb]:w-4 [&::-moz-range-thumb]:rounded-full [&::-moz-range-thumb]:border-0 [&::-moz-range-thumb]:bg-primary [&::-webkit-slider-thumb]:pointer-events-auto [&::-webkit-slider-thumb]:h-5 [&::-webkit-slider-thumb]:w-5 sm:[&::-webkit-slider-thumb]:h-4 sm:[&::-webkit-slider-thumb]:w-4 [&::-webkit-slider-thumb]:appearance-none [&::-webkit-slider-thumb]:rounded-full [&::-webkit-slider-thumb]:bg-primary"
        />
        <input
          type="range"
          min={cleanupMin}
          max={cleanupMax}
          value={cleanupHigh}
          disabled={!enabled}
          onChange={e => onHighChange(Number(e.target.value))}
          className="pointer-events-none absolute inset-x-0 top-1/2 h-0 w-full -translate-y-1/2 appearance-none bg-transparent [&::-moz-range-thumb]:pointer-events-auto [&::-moz-range-thumb]:h-5 [&::-moz-range-thumb]:w-5 sm:[&::-moz-range-thumb]:h-4 sm:[&::-moz-range-thumb]:w-4 [&::-moz-range-thumb]:rounded-full [&::-moz-range-thumb]:border-0 [&::-moz-range-thumb]:bg-primary [&::-webkit-slider-thumb]:pointer-events-auto [&::-webkit-slider-thumb]:h-5 [&::-webkit-slider-thumb]:w-5 sm:[&::-webkit-slider-thumb]:h-4 sm:[&::-webkit-slider-thumb]:w-4 [&::-webkit-slider-thumb]:appearance-none [&::-webkit-slider-thumb]:rounded-full [&::-webkit-slider-thumb]:bg-primary"
        />
      </div>
    </div>
  )
})

export default GuestCleanupRange
