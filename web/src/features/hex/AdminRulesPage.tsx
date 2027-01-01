import { lazy, Suspense } from "react";
import { HexStage } from "./HexStage";

const RulesPage = lazy(() => import("@/pages/Rules"));

function RulesFallback() {
  return (
    <div className="lux-admin-page-skeleton" role="status" aria-busy="true" aria-label="正在加载分类与命名规则">
      <span className="lux-skeleton-line lux-admin-page-skeleton-title" aria-hidden="true" />
      <div className="lux-skeleton-row lux-admin-page-skeleton-content" aria-hidden="true" />
    </div>
  );
}

export function AdminRulesPage() {
  return (
    <div className="lux-admin-page">
      <header className="lux-admin-page-heading">
        <div>
          <h1>分类与命名</h1>
          <p>自定义电影与剧集分类文件夹、精细匹配/排除条件、全局重命名结构与自定义路径模板，并实时预览落盘效果。</p>
        </div>
      </header>

      <HexStage variant="grouped">
        <Suspense fallback={<RulesFallback />}>
          <RulesPage embedded />
        </Suspense>
      </HexStage>
    </div>
  );
}
