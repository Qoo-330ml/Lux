/**
 * 管理员页扫码弹窗外壳（共享 `QRCodeModal`）。
 */
import { useImperativeHandle, useState, type Ref } from "react"
import QRCodeModal from "@/components/QRCodeModal"
import type { CookieTarget } from "./types"

export type QrScanModalHandle = {
  open: (target: CookieTarget) => void
}

type QrScanModalProps = {
  onCookieReady: (target: CookieTarget, cookie: string, appName: string, accountName?: string) => void
  ref?: Ref<QrScanModalHandle>
}

export default function QrScanModal({ onCookieReady, ref }: QrScanModalProps) {
  const [open, setOpen] = useState(false)
  const [target, setTarget] = useState<CookieTarget | null>(null)

  useImperativeHandle(ref, () => ({
    open: (next: CookieTarget) => {
      setTarget(next)
      setOpen(true)
    },
  }), [])

  return (
    <QRCodeModal
      open={open}
      title={target?.title}
      usedApps={target?.usedApps}
      onClose={() => setOpen(false)}
      onCookieReady={(cookie, appName, accountName) => {
        if (!target) return
        onCookieReady(target, cookie, appName, accountName)
      }}
    />
  )
}
