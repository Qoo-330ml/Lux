import { Cloud, Download, Workflow } from "lucide-react";
import { lazy, Suspense } from "react";
import { useNavigate, useParams, useSearchParams } from "react-router-dom";
import { HexStage } from "./HexStage";

const AccountPage = lazy(() => import("@/pages/Account"));
const PipelineHub = lazy(() => import("@/pages/PipelineHub"));
const DownloaderConsole = lazy(() => import("@/pages/DownloaderConsole"));

type CloudSection = "storage" | "pipeline" | "downloaders";

function resolveCloudSection(raw: string | null, hasInstanceId: boolean): CloudSection {
  if (hasInstanceId || raw === "downloaders") return "downloaders";
  if (raw === "pipeline") return "pipeline";
  return "storage";
}

function CloudSectionFallback() {
  return (
    <div className="lux-admin-page-skeleton" role="status" aria-busy="true" aria-label="正在加载云盘与管线">
      <span className="lux-skeleton-line lux-admin-page-skeleton-title" aria-hidden="true" />
      <div className="lux-skeleton-row lux-admin-page-skeleton-content" aria-hidden="true" />
    </div>
  );
}

export function AdminCloudHubPage() {
  const { instanceId } = useParams<{ instanceId?: string }>();
  const [searchParams, setSearchParams] = useSearchParams();
  const navigate = useNavigate();

  const section = resolveCloudSection(searchParams.get("section"), Boolean(instanceId));

  const switchSection = (next: CloudSection) => {
    if (instanceId && next !== "downloaders") {
      navigate(`/admin/cloud?section=${next}`, { replace: true });
      return;
    }
    const nextParams = new URLSearchParams();
    if (next !== "storage") {
      nextParams.set("section", next);
    }
    setSearchParams(nextParams, { replace: true });
  };

  return (
    <div className="lux-admin-page">
      <header className="lux-admin-page-heading">
        <div>
          <h1>云盘与管线</h1>
          <p>管理 115 号池与网盘存储、STRM 生成、识别整理及下载器任务。</p>
        </div>
      </header>

      <div className="lux-admin-hex-switch" role="tablist" aria-label="云盘与管线分区">
        <button
          type="button"
          role="tab"
          aria-selected={section === "storage"}
          className={section === "storage" ? "lux-admin-hex-switch-btn is-active" : "lux-admin-hex-switch-btn"}
          onClick={() => switchSection("storage")}
        >
          <Cloud size={14} aria-hidden="true" />
          <span>存储与文件</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={section === "pipeline"}
          className={section === "pipeline" ? "lux-admin-hex-switch-btn is-active" : "lux-admin-hex-switch-btn"}
          onClick={() => switchSection("pipeline")}
        >
          <Workflow size={14} aria-hidden="true" />
          <span>媒体管线</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={section === "downloaders"}
          className={section === "downloaders" ? "lux-admin-hex-switch-btn is-active" : "lux-admin-hex-switch-btn"}
          onClick={() => switchSection("downloaders")}
        >
          <Download size={14} aria-hidden="true" />
          <span>下载器</span>
        </button>
      </div>

      <HexStage variant="grouped">
        <Suspense fallback={<CloudSectionFallback />}>
          {section === "storage" ? <AccountPage embedded /> : null}
          {section === "pipeline" ? <PipelineHub embedded /> : null}
          {section === "downloaders" ? <DownloaderConsole embedded /> : null}
        </Suspense>
      </HexStage>
    </div>
  );
}
