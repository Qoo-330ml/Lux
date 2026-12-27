import { Navigate, useSearchParams } from "react-router-dom"
import { Link2 } from "lucide-react"
import { Button } from "@/components/ui/button"
import { hexRoute } from "@/lib/utils"
import SubscriptionsPage from "@/pages/Subscriptions"

export default function DiscoverHub() {
  const [searchParams] = useSearchParams()

  if (searchParams.get("tab") === "hexpool") {
    return <Navigate to={hexRoute("/settings/hexpool")} replace />
  }

  const settingsAction = (
    <Button
      variant="secondary"
      size="sm"
      className="h-8 w-8 rounded-full p-0 text-xs sm:w-auto sm:px-3"
      onClick={() => window.dispatchEvent(new CustomEvent("hexgate:open-link-submit"))}
      title="链接提交（磁力 / ED2K / 种子 / 115 分享）"
      aria-label="链接提交（磁力 / ED2K / 种子 / 115 分享）"
    >
      <Link2 className="h-3.5 w-3.5 text-primary" />
      <span className="hidden sm:inline">链接提交</span>
    </Button>
  )

  return <SubscriptionsPage settingsAction={settingsAction} />
}
