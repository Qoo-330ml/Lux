import { useEffect, useRef, useState } from "react"
import { cn } from "@/lib/utils"

interface PayQRCodeProps {
  value: string
  size?: number
  className?: string
  label?: string
}

export function PayQRCode({ value, size = 216, className, label = "支付宝付款二维码" }: PayQRCodeProps) {
  const canvasRef = useRef<HTMLCanvasElement>(null)
  const [failed, setFailed] = useState(false)

  useEffect(() => {
    const canvas = canvasRef.current
    if (!canvas || !value.trim()) return
    let cancelled = false
    setFailed(false)
    import("qrcode")
      .then(mod => {
        if (cancelled) return
        const QRCode = mod.default
        QRCode.toCanvas(
          canvas,
          value,
          {
            width: size,
            margin: 2,
            errorCorrectionLevel: "M",
            color: {
              dark: "#111114",
              light: "#ffffff",
            },
          },
          err => {
            if (!cancelled) setFailed(Boolean(err))
          }
        )
      })
      .catch(() => {
        if (!cancelled) setFailed(true)
      })
    return () => {
      cancelled = true
    }
  }, [value, size])

  if (!value.trim() || failed) {
    return (
      <div
        className={cn(
          "flex items-center justify-center rounded-2xl border border-border bg-white text-xs text-neutral-500",
          className
        )}
        style={{ width: size + 24, height: size + 24 }}
      >
        二维码生成中…
      </div>
    )
  }

  return (
    <div
      className={cn(
        "inline-flex items-center justify-center rounded-2xl bg-white p-3 shadow-sm ring-1 ring-black/8",
        className
      )}
    >
      <canvas
        ref={canvasRef}
        width={size}
        height={size}
        role="img"
        aria-label={label}
        className="block rounded-lg"
      />
    </div>
  )
}
