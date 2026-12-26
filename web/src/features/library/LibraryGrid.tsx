import { defaultRangeExtractor, useWindowVirtualizer } from "@tanstack/react-virtual";
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type Key,
  type ReactNode,
} from "react";
import type { MediaItem } from "../../lib/api/types";

type LibraryGridProps = {
  items: MediaItem[];
  renderItem: (item: MediaItem) => ReactNode;
  /** Changes whenever external content above the grid shifts height so scrollMargin recalculates. */
  layoutKey?: string | number;
};

type SetCardKeepAlive = (itemId: string, pinned: boolean) => void;

const LibraryGridKeepAliveContext = createContext<SetCardKeepAlive | null>(null);

const PORTAL_OVERLAY_SELECTOR = '[role="dialog"], [role="alertdialog"], [role="menu"]';

/**
 * Pins a virtualized card inside `LibraryGrid` while it owns an open portaled dialog or menu,
 * preventing viewport resizes or scrolling from unmounting the card and losing unsaved modal drafts.
 */
export function useLibraryGridKeepAlive(itemId: string, pinned: boolean) {
  const setKeepAlive = useContext(LibraryGridKeepAliveContext);

  useEffect(() => {
    if (!setKeepAlive || !pinned) return undefined;
    setKeepAlive(itemId, true);
    return () => setKeepAlive(itemId, false);
  }, [itemId, pinned, setKeepAlive]);
}

export function LibraryGrid({ items, renderItem, layoutKey }: LibraryGridProps) {
  const gridRef = useRef<HTMLDivElement>(null);
  const mountedRowKeysRef = useRef(new Map<string, Key>());
  const [layout, setLayout] = useState({ columns: 2, width: 0, gap: 34, margin: 0 });
  const [focusedCard, setFocusedCard] = useState<{ id: string; rowKey: Key }>();
  const [pinnedCards, setPinnedCards] = useState<ReadonlyMap<string, Key>>(() => new Map());

  const setCardKeepAlive = useCallback<SetCardKeepAlive>((itemId, pinned) => {
    setPinnedCards((current) => {
      if (pinned) {
        if (current.has(itemId)) return current;
        const next = new Map(current);
        next.set(itemId, mountedRowKeysRef.current.get(itemId) ?? itemId);
        return next;
      }
      if (!current.has(itemId)) return current;
      const next = new Map(current);
      next.delete(itemId);
      return next;
    });
    if (!pinned && typeof document !== "undefined" && !gridRef.current?.contains(document.activeElement)) {
      setFocusedCard((current) => (current?.id === itemId ? undefined : current));
    }
  }, []);

  const itemIndexById = useMemo(() => {
    const map = new Map<string, number>();
    items.forEach((item, index) => {
      if (!map.has(item.id)) map.set(item.id, index);
    });
    return map;
  }, [items]);

  const { keptRows, rowKeyOverrides, reservedRowKeys } = useMemo(() => {
    const kept = new Set<number>();
    const overrides = new Map<number, Key>();
    const reserved = new Set<Key>();

    const register = (id: string, rowKey: Key) => {
      const index = itemIndexById.get(id);
      if (index === undefined) return;
      const rowIndex = Math.floor(index / layout.columns);
      kept.add(rowIndex);
      if (!overrides.has(rowIndex)) {
        overrides.set(rowIndex, rowKey);
        reserved.add(rowKey);
      }
    };

    if (focusedCard) {
      register(focusedCard.id, focusedCard.rowKey);
    }
    for (const [id, rowKey] of pinnedCards) {
      register(id, rowKey);
    }

    return {
      keptRows: [...kept],
      rowKeyOverrides: overrides,
      reservedRowKeys: reserved,
    };
  }, [focusedCard, itemIndexById, layout.columns, pinnedCards]);

  const estimatedHeight = layout.width ? layout.width * 1.5 + 90 : 360;
  const getItemKey = useCallback((index: number) => {
    // Preserve an active or portaled card's parent row when a resize moves it into a new row.
    const override = rowKeyOverrides.get(index);
    if (override !== undefined) return override;
    const key = items[index * layout.columns]?.id ?? index;
    return reservedRowKeys.has(key) ? `unfocused:${key}` : key;
  }, [items, layout.columns, reservedRowKeys, rowKeyOverrides]);

  const virtualizer = useWindowVirtualizer<HTMLDivElement>({
    count: Math.ceil(items.length / layout.columns),
    estimateSize: () => estimatedHeight,
    getItemKey,
    overscan: 2,
    gap: layout.gap,
    scrollMargin: layout.margin,
    initialRect: { width: 0, height: typeof window === "undefined" ? 768 : window.innerHeight },
    // Keep keyboard focus and any card with an open portaled dialog/menu mounted while scrolling.
    rangeExtractor: (range) => {
      const rows = defaultRangeExtractor(range);
      let added = false;
      for (const keptRow of keptRows) {
        if (keptRow < range.count && !rows.includes(keptRow)) {
          rows.push(keptRow);
          added = true;
        }
      }
      if (added) rows.sort((a, b) => a - b);
      return rows;
    },
    measureElement: (element) => element.getBoundingClientRect().height || estimatedHeight,
  });

  useLayoutEffect(() => {
    const grid = gridRef.current;
    if (!grid) return;
    const update = () => {
      const style = getComputedStyle(grid);
      const tracks = style.gridTemplateColumns.split(/\s+/).filter((track) => /^\d/.test(track));
      const columns = tracks.length || 2;
      const rect = grid.getBoundingClientRect();
      const columnGap = parseFloat(style.columnGap) || 0;
      const next = {
        columns,
        width: Math.max(0, (rect.width - columnGap * (columns - 1)) / columns),
        gap: parseFloat(style.rowGap) || 34,
        margin: rect.top + window.scrollY,
      };
      setLayout((current) => Object.keys(next).every((key) => current[key as keyof typeof next] === next[key as keyof typeof next]) ? current : next);
    };
    update();
    const observer = typeof ResizeObserver === "undefined" ? undefined : new ResizeObserver(update);
    observer?.observe(grid);
    if (grid.parentElement) observer?.observe(grid.parentElement);
    window.addEventListener("resize", update);
    return () => {
      observer?.disconnect();
      window.removeEventListener("resize", update);
    };
  }, [layoutKey]);

  useLayoutEffect(() => {
    virtualizer.measure();
  }, [virtualizer, layout.columns, layout.width, layout.margin]);

  const virtualRows = virtualizer.getVirtualItems();
  const nextRowKeys = new Map<string, Key>();
  for (const row of virtualRows) {
    const slice = items.slice(row.index * layout.columns, (row.index + 1) * layout.columns);
    for (const item of slice) {
      nextRowKeys.set(item.id, row.key);
    }
  }
  mountedRowKeysRef.current = nextRowKeys;

  return (
    <LibraryGridKeepAliveContext.Provider value={setCardKeepAlive}>
      <div
        ref={gridRef}
        className="lux-poster-grid lux-library-virtual-grid"
        role="list"
        aria-label="媒体库内容"
        style={{ height: virtualizer.getTotalSize() }}
        onBlurCapture={(event) => {
          const relatedTarget = event.relatedTarget as Node | null;
          if (event.currentTarget.contains(relatedTarget)) return;
          // Focus moved into a portaled menu or editor dialog rendered under document.body.
          if (relatedTarget instanceof Element && relatedTarget.closest(PORTAL_OVERLAY_SELECTOR)) return;
          // Clicking non-focusable copy inside an active portal blurs to null while the portal stays open.
          if (
            relatedTarget === null
            && event.target instanceof Element
            && event.target.isConnected
            && event.target.closest(PORTAL_OVERLAY_SELECTOR)
          ) {
            return;
          }
          setFocusedCard(undefined);
        }}
      >
        {virtualRows.map((row) => (
          <div
            key={row.key}
            ref={virtualizer.measureElement}
            data-index={row.index}
            className="lux-library-virtual-row"
            role="presentation"
            // top preserves viewport positioning of the cards' fixed dialogs.
            style={{ top: row.start - layout.margin }}
          >
            {items.slice(row.index * layout.columns, (row.index + 1) * layout.columns).map((item, column) => (
              <div
                key={item.id}
                role="listitem"
                aria-posinset={row.index * layout.columns + column + 1}
                aria-setsize={items.length}
                onFocusCapture={() => setFocusedCard((current) => current?.id === item.id && current.rowKey === row.key ? current : { id: item.id, rowKey: row.key })}
              >
                {renderItem(item)}
              </div>
            ))}
          </div>
        ))}
      </div>
    </LibraryGridKeepAliveContext.Provider>
  );
}
