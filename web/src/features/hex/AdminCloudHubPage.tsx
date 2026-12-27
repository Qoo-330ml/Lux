import { Cloud, Download, FileVideo2, FolderOpen, HardDrive, Sparkles, UploadCloud } from "lucide-react";
import { lazy, Suspense, useEffect, useRef } from "react";
import { useNavigate, useParams, useSearchParams } from "react-router-dom";
import type { StoragePoolTab } from "@/pages/account/AccountPoolToolbar";
import type { PipelineTab } from "@/pages/PipelineHub";
import { HexStage } from "./HexStage";

const AccountPage = lazy(() => import("@/pages/Account"));
const PipelineHub = lazy(() => import("@/pages/PipelineHub"));
const DownloaderConsole = lazy(() => import("@/pages/DownloaderConsole"));

type CloudTab = "115" | "storages" | "files" | "strm" | "organizer" | "upload" | "downloaders";

const CLOUD_TABS: Array<{ id: CloudTab; label: string; icon: typeof Cloud }> = [
  { id: "115", label: "115 号池", icon: Cloud },
  { id: "storages", label: "网盘驱动", icon: HardDrive },
  { id: "files", label: "文件管理", icon: FolderOpen },
  { id: "strm", label: "STRM 生成", icon: FileVideo2 },
  { id: "organizer", label: "识别整理", icon: Sparkles },
  { id: "upload", label: "上传监控", icon: UploadCloud },
  { id: "downloaders", label: "下载器", icon: Download },
];

function resolveCloudTab(searchParams: URLSearchParams, hasInstanceId: boolean): CloudTab {
  if (hasInstanceId) return "downloaders";
  const tab = searchParams.get("tab");
  if (tab === "115" || tab === "storages" || tab === "files" || tab === "strm" || tab === "organizer" || tab === "upload" || tab === "downloaders") {
    return tab;
  }
  const section = searchParams.get("section");
  if (section === "downloaders") return "downloaders";
  if (section === "pipeline") return "strm";
  return "115";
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

  const activeTab = resolveCloudTab(searchParams, Boolean(instanceId));
  const tabsRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const raf = window.requestAnimationFrame(() => {
      const container = tabsRef.current;
      if (!container || container.scrollWidth <= container.clientWidth + 2) return;
      const activeEl = container.querySelector<HTMLElement>('[aria-selected="true"]');
      if (!activeEl) return;
      const cRect = container.getBoundingClientRect();
      const aRect = activeEl.getBoundingClientRect();
      const targetLeft =
        container.scrollLeft + (aRect.left - cRect.left) - (container.clientWidth - aRect.width) / 2;
      const clamped = Math.max(0, Math.min(container.scrollWidth - container.clientWidth, targetLeft));
      if (typeof container.scrollTo === "function") {
        container.scrollTo({ left: clamped, behavior: "auto" });
      } else {
        container.scrollLeft = clamped;
      }
    });
    return () => window.cancelAnimationFrame(raf);
  }, [activeTab]);

  const switchTab = (next: CloudTab) => {
    if (instanceId && next !== "downloaders") {
      navigate(next === "115" ? "/admin/cloud" : `/admin/cloud?tab=${next}`, { replace: true });
      return;
    }
    const nextParams = new URLSearchParams();
    if (next !== "115") {
      nextParams.set("tab", next);
    }
    setSearchParams(nextParams, { replace: true });
  };

  const isStorageGroup = activeTab === "115" || activeTab === "storages" || activeTab === "files";
  const isPipelineGroup = activeTab === "strm" || activeTab === "organizer" || activeTab === "upload";

  return (
    <div className="lux-admin-page">
      <header className="lux-admin-page-heading">
        <div>
          <h1>云盘与管线</h1>
          <p>统一管理 115 号池、网盘驱动、云端文件、STRM 管线与下载器任务。</p>
        </div>
      </header>

      <div ref={tabsRef} className="lux-admin-hex-subtabs" role="tablist" aria-label="云盘与管线功能视图">
        {CLOUD_TABS.map(({ id, label, icon: Icon }) => (
          <button
            key={id}
            type="button"
            role="tab"
            aria-selected={activeTab === id}
            className={activeTab === id ? "lux-admin-hex-subtab is-active" : "lux-admin-hex-subtab"}
            onClick={() => switchTab(id)}
          >
            <Icon size={14} aria-hidden="true" />
            <span>{label}</span>
          </button>
        ))}
      </div>

      <HexStage variant="grouped">
        <Suspense fallback={<CloudSectionFallback />}>
          {isStorageGroup ? (
            <AccountPage
              embedded
              forcedTab={activeTab as StoragePoolTab}
              onRequestTabChange={next => switchTab(next)}
            />
          ) : null}
          {isPipelineGroup ? (
            <PipelineHub embedded forcedTab={activeTab as PipelineTab} />
          ) : null}
          {activeTab === "downloaders" ? <DownloaderConsole embedded /> : null}
        </Suspense>
      </HexStage>
    </div>
  );
}
