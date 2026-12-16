import type { ReactNode } from "react";

export type BrowsePageHeaderProps = {
  title: ReactNode;
  meta?: ReactNode;
  leading?: ReactNode;
  actions?: ReactNode;
  children?: ReactNode;
  className?: string;
};

/**
 * 浏览类页面（媒体库、收藏、历史、搜索等）统一的极简单行顶栏：
 * 左侧标题 + 可选轻量元信息，右侧紧凑控件组，下方可挂已选筛选 Chip 或上下文批量操作条。
 */
export function BrowsePageHeader({
  title,
  meta,
  leading,
  actions,
  children,
  className = "",
}: BrowsePageHeaderProps) {
  return (
    <div className={`lux-browse-head-wrap ${className}`.trim()}>
      <header className="lux-page-heading lux-browse-header">
        <div className="lux-browse-title-group">
          {leading}
          <h1>{title}</h1>
          {meta ? <span className="lux-browse-meta">{meta}</span> : null}
        </div>
        {actions ? <div className="lux-browse-controls">{actions}</div> : null}
      </header>
      {children}
    </div>
  );
}
