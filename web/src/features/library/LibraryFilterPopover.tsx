import { useEffect, useLayoutEffect, useRef, useState, type CSSProperties } from "react";
import { SlidersHorizontal, X } from "lucide-react";
import { LuxButton, LuxTextField } from "../../components/ui";
import { LIBRARY_FILTER_YEAR_MAX, LIBRARY_FILTER_YEAR_MIN, type LibraryFilterState } from "./libraryFilters";

const TYPE_OPTIONS = [
  { value: "ALL", label: "全部类型" },
  { value: "MOVIE", label: "电影" },
  { value: "SERIES", label: "剧集" },
] as const;

const PLAYED_OPTIONS = [
  { value: "ALL", label: "全部" },
  { value: "UNPLAYED", label: "未看" },
  { value: "PLAYED", label: "已看" },
] as const;

const METADATA_OPTIONS = [
  { value: "ALL", label: "全部内容" },
  { value: "PENDING", label: "待确认" },
] as const;

function recentYearPresets(): string[] {
  const currentYear = Math.min(LIBRARY_FILTER_YEAR_MAX, Math.max(LIBRARY_FILTER_YEAR_MIN, new Date().getFullYear()));
  return [String(currentYear), String(currentYear - 1), String(currentYear - 2), String(currentYear - 3)];
}

export type ActiveFilterChip = {
  key: "type" | "year" | "played" | "favorite" | "metadata";
  label: string;
};

export function collectActiveLibraryFilterChips(
  filters: LibraryFilterState,
  metadataStatus?: "PENDING",
): ActiveFilterChip[] {
  const chips: ActiveFilterChip[] = [];
  if (filters.itemType === "MOVIE") chips.push({ key: "type", label: "电影" });
  else if (filters.itemType === "SERIES") chips.push({ key: "type", label: "剧集" });
  if (filters.year != null) chips.push({ key: "year", label: `${filters.year} 年` });
  if (filters.played === false) chips.push({ key: "played", label: "未看" });
  else if (filters.played === true) chips.push({ key: "played", label: "已看" });
  if (filters.favoriteOnly) chips.push({ key: "favorite", label: "仅收藏" });
  if (metadataStatus === "PENDING") chips.push({ key: "metadata", label: "待确认元数据" });
  return chips;
}

export type LibraryFilterPopoverProps = {
  showTypeFilter: boolean;
  showMetadataPending?: boolean;
  filters: LibraryFilterState;
  metadataStatus?: "PENDING";
  yearDraft: string;
  onYearDraftChange: (value: string) => void;
  onCommitYear: () => void;
  onSelectYearPreset: (year: string) => void;
  onChangeType: (value: string) => void;
  onChangePlayed: (value: string) => void;
  onChangeFavorite: (value: string) => void;
  onChangeMetadataStatus: (value: string) => void;
  onClearAll: () => void;
};

export function LibraryFilterPopover({
  showTypeFilter,
  showMetadataPending = true,
  filters,
  metadataStatus,
  yearDraft,
  onYearDraftChange,
  onCommitYear,
  onSelectYearPreset,
  onChangeType,
  onChangePlayed,
  onChangeFavorite,
  onChangeMetadataStatus,
  onClearAll,
}: LibraryFilterPopoverProps) {
  const [open, setOpen] = useState(false);
  const [popoverStyle, setPopoverStyle] = useState<CSSProperties | undefined>(undefined);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const popoverRef = useRef<HTMLDivElement>(null);
  const skipYearCommitOnBlurRef = useRef(false);
  const activeCount = collectActiveLibraryFilterChips(filters, metadataStatus).length;
  const playedValue = filters.played === true ? "PLAYED" : filters.played === false ? "UNPLAYED" : "ALL";
  const currentYearValue = filters.year != null ? String(filters.year) : "";
  const yearPresets = recentYearPresets();

  useLayoutEffect(() => {
    if (!open) {
      setPopoverStyle(undefined);
      return;
    }
    skipYearCommitOnBlurRef.current = false;

    const updatePosition = () => {
      const root = rootRef.current;
      const popover = popoverRef.current;
      if (!root || !popover || typeof window === "undefined") return;
      if (getComputedStyle(root).position === "static") {
        setPopoverStyle(undefined);
        return;
      }
      const rootRect = root.getBoundingClientRect();
      const popoverRect = popover.getBoundingClientRect();
      if (!(popoverRect.width > 0)) return;
      const edge = 16;
      const viewportWidth = window.innerWidth || 0;
      const viewportHeight = window.innerHeight || 0;
      const nextStyle: CSSProperties = {};

      if (viewportWidth > 0) {
        const sidebar = document.querySelector<HTMLElement>(".lux-sidebar");
        const sidebarVisible = sidebar
          && sidebar.getAttribute("aria-hidden") !== "true"
          && getComputedStyle(sidebar).display !== "none";
        const sidebarRight = sidebarVisible ? sidebar.getBoundingClientRect().right : 0;
        const preferredMinLeft = sidebarRight > 0 && viewportWidth - sidebarRight - edge * 2 >= popoverRect.width
          ? sidebarRight + edge
          : edge;
        const defaultLeft = rootRect.right - popoverRect.width;
        const maxLeft = Math.max(edge, viewportWidth - popoverRect.width - edge);
        if (defaultLeft < preferredMinLeft || rootRect.right > viewportWidth - edge) {
          const desiredLeft = rootRect.left >= preferredMinLeft && rootRect.left + popoverRect.width <= viewportWidth - edge
            ? rootRect.left
            : Math.min(Math.max(preferredMinLeft, rootRect.left), maxLeft);
          nextStyle.left = `${Math.round(desiredLeft - rootRect.left)}px`;
          nextStyle.right = "auto";
        }
      }

      if (viewportHeight > 0 && popoverRect.top > 0) {
        const availableHeight = Math.floor(viewportHeight - popoverRect.top - edge);
        if (availableHeight > 0) {
          nextStyle.maxHeight = `${Math.max(180, availableHeight)}px`;
        }
      }

      setPopoverStyle(Object.keys(nextStyle).length > 0 ? nextStyle : undefined);
    };

    updatePosition();
    window.addEventListener("resize", updatePosition);
    return () => window.removeEventListener("resize", updatePosition);
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const handlePointerDown = (event: PointerEvent) => {
      const target = event.target as Node | null;
      if (target && rootRef.current?.contains(target)) return;
      setOpen(false);
    };
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      skipYearCommitOnBlurRef.current = true;
      onYearDraftChange(currentYearValue);
      setOpen(false);
      triggerRef.current?.focus();
    };
    document.addEventListener("pointerdown", handlePointerDown);
    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("pointerdown", handlePointerDown);
      document.removeEventListener("keydown", handleKeyDown);
    };
  }, [currentYearValue, onYearDraftChange, open]);

  return (
    <div ref={rootRef} className="lux-filter-anchor">
      <button
        ref={triggerRef}
        type="button"
        className={`lux-browse-pill${open || activeCount > 0 ? " is-active" : ""}`}
        data-action="toggle-library-filters"
        aria-label="媒体库筛选"
        aria-haspopup="dialog"
        aria-expanded={open}
        onClick={() => setOpen((value) => !value)}
      >
        <SlidersHorizontal size={15} aria-hidden="true" />
        <span>筛选</span>
        {activeCount > 0 ? <span className="lux-browse-pill-badge">{activeCount}</span> : null}
      </button>

      {open ? (
        <div
          ref={popoverRef}
          className="lux-library-filter-toolbar"
          role="dialog"
          aria-label="媒体库筛选"
          style={popoverStyle}
        >
          {showTypeFilter ? (
            <div className="lux-filter-group">
              <span className="lux-filter-group-label">媒体类型</span>
              <div className="lux-filter-chips" role="group" aria-label="媒体类型">
                {TYPE_OPTIONS.map((option) => {
                  const active = (filters.itemType ?? "ALL") === option.value;
                  return (
                    <button
                      key={option.value}
                      type="button"
                      className={`lux-filter-chip${active ? " is-active" : ""}`}
                      data-filter-group="type"
                      data-value={option.value}
                      aria-pressed={active}
                      onClick={() => onChangeType(option.value)}
                    >
                      {option.label}
                    </button>
                  );
                })}
              </div>
            </div>
          ) : null}

          <div className="lux-filter-group">
            <span className="lux-filter-group-label">观看与收藏</span>
            <div className="lux-filter-chips" role="group" aria-label="观看状态">
              {PLAYED_OPTIONS.map((option) => {
                const active = playedValue === option.value;
                return (
                  <button
                    key={option.value}
                    type="button"
                    className={`lux-filter-chip${active ? " is-active" : ""}`}
                    data-filter-group="played"
                    data-value={option.value}
                    aria-pressed={active}
                    onClick={() => onChangePlayed(option.value)}
                  >
                    {option.label}
                  </button>
                );
              })}
              <button
                type="button"
                className={`lux-filter-chip${filters.favoriteOnly ? " is-active" : ""}`}
                data-filter-group="favorite"
                data-value="ONLY"
                aria-label="收藏筛选"
                aria-pressed={Boolean(filters.favoriteOnly)}
                onClick={() => onChangeFavorite(filters.favoriteOnly ? "ALL" : "ONLY")}
              >
                仅收藏
              </button>
            </div>
          </div>

          <div className="lux-filter-group">
            <span className="lux-filter-group-label">年份</span>
            <div className="lux-filter-chips">
              <button
                type="button"
                className={`lux-filter-chip${!currentYearValue ? " is-active" : ""}`}
                data-filter-group="year"
                data-value=""
                aria-pressed={!currentYearValue}
                onClick={() => onSelectYearPreset("")}
              >
                全部
              </button>
              {yearPresets.map((year) => {
                const active = currentYearValue === year;
                return (
                  <button
                    key={year}
                    type="button"
                    className={`lux-filter-chip${active ? " is-active" : ""}`}
                    data-filter-group="year"
                    data-value={year}
                    aria-pressed={active}
                    onClick={() => onSelectYearPreset(year)}
                  >
                    {year}
                  </button>
                );
              })}
              <LuxTextField
                className="lux-library-filter-year"
                type="text"
                inputMode="numeric"
                maxLength={4}
                placeholder="自定义年份"
                aria-label="年份"
                value={yearDraft}
                onFocus={() => {
                  skipYearCommitOnBlurRef.current = false;
                }}
                onChange={(event) => onYearDraftChange(event.target.value)}
                onBlur={() => {
                  if (skipYearCommitOnBlurRef.current) {
                    skipYearCommitOnBlurRef.current = false;
                    return;
                  }
                  onCommitYear();
                }}
                onKeyDown={(event) => {
                  if (event.key !== "Enter") return;
                  event.preventDefault();
                  onCommitYear();
                }}
              />
            </div>
          </div>

          {showMetadataPending ? (
            <div className="lux-filter-group">
              <span className="lux-filter-group-label">元数据状态</span>
              <div className="lux-filter-chips" role="group" aria-label="元数据状态">
                {METADATA_OPTIONS.map((option) => {
                  const active = (metadataStatus ?? "ALL") === option.value;
                  return (
                    <button
                      key={option.value}
                      type="button"
                      className={`lux-filter-chip${active ? " is-active" : ""}`}
                      data-filter-group="metadata"
                      data-value={option.value}
                      aria-pressed={active}
                      onClick={() => onChangeMetadataStatus(option.value)}
                    >
                      {option.label}
                    </button>
                  );
                })}
              </div>
            </div>
          ) : null}

          <div className="lux-filter-popover-footer">
            {activeCount > 0 ? (
              <button
                type="button"
                className="lux-filter-reset-link"
                data-action="clear-library-filters"
                onClick={onClearAll}
              >
                重置筛选
              </button>
            ) : <span />}
            <LuxButton tone="primary" size="compact" type="button" onClick={() => setOpen(false)}>
              完成
            </LuxButton>
          </div>
        </div>
      ) : null}
    </div>
  );
}

export type LibraryActiveFilterChipsProps = {
  chips: readonly ActiveFilterChip[];
  onRemove: (key: ActiveFilterChip["key"]) => void;
  onClearAll: () => void;
};

export function LibraryActiveFilterChips({ chips, onRemove, onClearAll }: LibraryActiveFilterChipsProps) {
  if (chips.length === 0) return null;
  return (
    <div className="lux-active-filters" aria-label="已启用的筛选条件">
      {chips.map((chip) => (
        <span key={chip.key} className="lux-active-chip">
          <span>{chip.label}</span>
          <button
            type="button"
            aria-label={`移除筛选 ${chip.label}`}
            data-remove-filter={chip.key}
            onClick={() => onRemove(chip.key)}
          >
            <X size={13} aria-hidden="true" />
          </button>
        </span>
      ))}
      <button
        type="button"
        className="lux-filter-reset-link"
        data-action="clear-library-filters"
        onClick={onClearAll}
      >
        清除筛选
      </button>
    </div>
  );
}
