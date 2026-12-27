import { Suspense, lazy, useState } from "react"
import { useSearchParams } from "react-router-dom"
import { SlidersHorizontal } from "lucide-react"
import { Button } from "@/components/ui/button"
import { SegmentedControl } from "@/components/ui/segmented-control"

const PipelineDefaultsDrawer = lazy(() => import("@/components/PipelineDefaultsDrawer"))
const StrmTaskPage = lazy(() => import("@/pages/StrmTask"))
const OrganizerPage = lazy(() => import("@/pages/Organizer"))
const UploadPage = lazy(() => import("@/pages/Upload"))

function PipelineTabFallback() {
  return (
    <div className="animate-pulse space-y-4">
      <div className="h-24 rounded-[18px] border border-border bg-card" />
      <div className="h-56 rounded-[18px] border border-border bg-card" />
    </div>
  )
}

type PipelineTab = "strm" | "organizer" | "upload"

function parseTab(raw: string | null): PipelineTab {
  if (raw === "organizer" || raw === "upload") return raw
  return "strm"
}

interface PipelineHubProps {
  embedded?: boolean
}

export default function PipelineHub({ embedded = false }: PipelineHubProps) {
  const [searchParams, setSearchParams] = useSearchParams()
  const [defaultsOpen, setDefaultsOpen] = useState(false)
  const [configVersion, setConfigVersion] = useState(0)
  const tab = parseTab(searchParams.get("tab"))

  const setTab = (next: PipelineTab) => {
    setSearchParams(
      prev => {
        const nextParams = new URLSearchParams(prev)
        nextParams.set("tab", next)
        return nextParams
      },
      { replace: true },
    )
  }

  return (
    <div className="space-y-5">
      <header className="space-y-3.5">
        {!embedded && (
          <div className="flex items-center justify-between gap-3">
            <h1 className="hg-page-title shrink-0">媒体管线</h1>
            <Button variant="secondary" size="sm" className="shrink-0 rounded-full" onClick={() => setDefaultsOpen(true)}>
              <SlidersHorizontal className="h-3.5 w-3.5 text-primary" />
              全局规则
            </Button>
          </div>
        )}
        <div className="flex items-center justify-between gap-2 min-w-0">
          <div className="min-w-0 max-w-full flex-1 overflow-x-auto no-scrollbar">
            <SegmentedControl<PipelineTab>
              value={tab}
              onChange={setTab}
              className="w-max min-w-full sm:w-fit sm:min-w-0"
              options={[
                { value: "strm", label: "STRM 生成" },
                { value: "organizer", label: "识别整理" },
                { value: "upload", label: "上传监控" },
              ]}
            />
          </div>
          {embedded && (
            <Button variant="secondary" size="sm" className="shrink-0 rounded-full" onClick={() => setDefaultsOpen(true)}>
              <SlidersHorizontal className="h-3.5 w-3.5 text-primary" />
              全局规则
            </Button>
          )}
        </div>
      </header>

      <Suspense fallback={<PipelineTabFallback />}>
        {tab === "strm" && <StrmTaskPage embedded configVersion={configVersion} />}
        {tab === "organizer" && <OrganizerPage embedded configVersion={configVersion} />}
        {tab === "upload" && <UploadPage embedded />}
      </Suspense>

      {defaultsOpen && (
        <Suspense fallback={null}>
          <PipelineDefaultsDrawer
            open={defaultsOpen}
            onClose={() => setDefaultsOpen(false)}
            onSaved={() => setConfigVersion(v => v + 1)}
          />
        </Suspense>
      )}
    </div>
  )
}
