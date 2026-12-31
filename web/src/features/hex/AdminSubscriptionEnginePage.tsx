import { Compass, Inbox, Rss, Share2, SlidersHorizontal } from "lucide-react";
import { lazy, Suspense, useCallback, useEffect, useRef, useState } from "react";
import { useSearchParams } from "react-router-dom";
import { getErrorMessage } from "@/lib/config";
import { useToast } from "@/lib/toast";
import { apiFetch } from "@/lib/utils";
import type { EvalPrefill } from "@/pages/subscriptions/StrategyAndEvalPanel";
import type { ResourceCandidate, RuleSetView, SmartMemoryView } from "@/pages/subscriptions/types";
import { HexStage } from "./HexStage";

const SourcePluginsPanel = lazy(() => import("@/pages/subscriptions/SourcePluginsPanel"));
const CandidatesPanel = lazy(() => import("@/pages/subscriptions/CandidatesPanel"));
const StrategyAndEvalPanel = lazy(() => import("@/pages/subscriptions/StrategyAndEvalPanel"));
const HexPoolPage = lazy(() => import("@/pages/HexPool"));
const VirtualCatalogSettingsPanel = lazy(
  () => import("@/pages/subscriptions/VirtualCatalogSettingsPanel"),
);

export type SubscriptionEngineTab = "sources" | "candidates" | "strategy" | "hexpool" | "virtual";

const ENGINE_TABS: Array<{ id: SubscriptionEngineTab; label: string; icon: typeof Rss }> = [
  { id: "sources", label: "资源源", icon: Rss },
  { id: "candidates", label: "候选池", icon: Inbox },
  { id: "strategy", label: "策略规则", icon: SlidersHorizontal },
  { id: "hexpool", label: "HexPool", icon: Share2 },
  { id: "virtual", label: "虚拟目录", icon: Compass },
];

export function resolveSubscriptionEngineTab(searchParams: URLSearchParams): SubscriptionEngineTab {
  const tab = searchParams.get("tab");
  if (tab === "requests" || tab === "virtual_catalog") {
    return "virtual";
  }
  if (
    tab === "sources" ||
    tab === "candidates" ||
    tab === "strategy" ||
    tab === "hexpool" ||
    tab === "virtual"
  ) {
    return tab;
  }
  return "sources";
}

function EngineSectionFallback() {
  return (
    <div className="lux-admin-page-skeleton" role="status" aria-busy="true" aria-label="正在加载订阅引擎">
      <span className="lux-skeleton-line lux-admin-page-skeleton-title" aria-hidden="true" />
      <div className="lux-skeleton-row lux-admin-page-skeleton-content" aria-hidden="true" />
    </div>
  );
}

export function AdminSubscriptionEnginePage() {
  const { toast } = useToast();
  const [searchParams, setSearchParams] = useSearchParams();
  const activeTab = resolveSubscriptionEngineTab(searchParams);
  const tabsRef = useRef<HTMLDivElement>(null);

  const [rules, setRules] = useState<RuleSetView[]>([]);
  const [memory, setMemory] = useState<SmartMemoryView | null>(null);
  const [schedulerEnabled, setSchedulerEnabled] = useState(true);
  const [schedulerSaving, setSchedulerSaving] = useState(false);
  const [evalPrefill, setEvalPrefill] = useState<EvalPrefill | null>(null);

  const loadStrategyBase = useCallback(async (signal?: AbortSignal) => {
    try {
      const [ruleRes, settingsRes] = await Promise.all([
        apiFetch("/api/subscription-rules", { signal }),
        apiFetch("/api/subscriptions/settings", { signal }),
      ]);
      if (signal?.aborted) return;
      if (ruleRes.ok) {
        const d = await ruleRes.json();
        if (!signal?.aborted) {
          setRules(Array.isArray(d.rules) ? d.rules : []);
        }
      }
      if (settingsRes.ok) {
        const d = await settingsRes.json();
        if (!signal?.aborted && typeof d?.data?.scheduler_enabled === "boolean") {
          setSchedulerEnabled(d.data.scheduler_enabled);
        }
      }
    } catch (err: unknown) {
      if (err instanceof DOMException && err.name === "AbortError") return;
      toast({ variant: "error", text: getErrorMessage(err) });
    }
  }, [toast]);

  useEffect(() => {
    const controller = new AbortController();
    void loadStrategyBase(controller.signal);
    return () => controller.abort();
  }, [loadStrategyBase]);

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

  const switchTab = useCallback(
    (next: SubscriptionEngineTab) => {
      const nextParams = new URLSearchParams();
      if (next !== "sources") {
        nextParams.set("tab", next);
      }
      setSearchParams(nextParams, { replace: true });
    },
    [setSearchParams],
  );

  const handleToggleScheduler = useCallback(
    async (nextEnabled: boolean) => {
      setSchedulerSaving(true);
      try {
        const res = await apiFetch("/api/subscriptions/settings", {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ scheduler_enabled: nextEnabled }),
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) throw new Error(data.error || "更新后台巡检状态失败");
        setSchedulerEnabled(Boolean(data?.data?.scheduler_enabled ?? nextEnabled));
        toast({
          variant: "success",
          text: nextEnabled
            ? "已开启后台自动巡检（PT 完成入云、RSS 轮询与定时补搜将在 1 分钟内生效）"
            : "已暂停后台自动巡检（仅保留手动触发）",
        });
      } catch (err: unknown) {
        toast({ variant: "error", text: getErrorMessage(err) });
      } finally {
        setSchedulerSaving(false);
      }
    },
    [toast],
  );

  const handleEvaluateCandidate = useCallback(
    (cand: ResourceCandidate) => {
      setEvalPrefill({
        title: cand.title,
        subtitle: cand.subtitle,
        source_kind: cand.source_kind,
        seq: Date.now(),
      });
      switchTab("strategy");
    },
    [switchTab],
  );

  return (
    <div className="lux-admin-page">
      <header className="lux-admin-page-heading">
        <div>
          <h1>订阅引擎</h1>
          <p>统一管理搜片资源源、候选池、追更策略规则、HexPool 与虚拟目录配置。</p>
        </div>
      </header>

      <div ref={tabsRef} className="lux-admin-hex-subtabs" role="tablist" aria-label="订阅引擎功能视图">
        {ENGINE_TABS.map(({ id, label, icon: Icon }) => (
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
        <Suspense fallback={<EngineSectionFallback />}>
          {activeTab === "sources" ? (
            <SourcePluginsPanel
              tabBar={
                <p className="text-[13px] text-muted-foreground">
                  管理 PanSou、TG、PT 与动漫资源源，拖拽调整搜片顺位。
                </p>
              }
              onChanged={() => void loadStrategyBase()}
            />
          ) : null}

          {activeTab === "candidates" ? (
            <CandidatesPanel onEvaluateCandidate={handleEvaluateCandidate} />
          ) : null}

          {activeTab === "strategy" ? (
            <StrategyAndEvalPanel
              rules={rules}
              memory={memory}
              onMemoryLoaded={setMemory}
              onRulesChanged={() => loadStrategyBase()}
              evalPrefill={evalPrefill}
              schedulerEnabled={schedulerEnabled}
              schedulerSaving={schedulerSaving}
              onToggleScheduler={(checked) => void handleToggleScheduler(checked)}
            />
          ) : null}

          {activeTab === "hexpool" ? (
            <HexPoolPage onStatusChanged={() => void loadStrategyBase()} />
          ) : null}

          {activeTab === "virtual" ? (
            <VirtualCatalogSettingsPanel />
          ) : null}
        </Suspense>
      </HexStage>
    </div>
  );
}
