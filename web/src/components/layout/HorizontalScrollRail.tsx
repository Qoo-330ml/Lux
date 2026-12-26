import { ChevronLeft, ChevronRight } from "lucide-react";
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";

type HorizontalScrollRailProps = {
  ariaLabel: string;
  children: ReactNode;
  className?: string;
};

type ScrollState = {
  canScrollLeft: boolean;
  canScrollRight: boolean;
};

function scrollStateFromMetrics(rail: HTMLDivElement): ScrollState {
  const maxScrollLeft = Math.max(0, rail.scrollWidth - rail.clientWidth);
  return {
    canScrollLeft: rail.scrollLeft > 1,
    canScrollRight: maxScrollLeft - rail.scrollLeft > 1,
  };
}

function edgeItemsFor(rail: HTMLDivElement) {
  const firstContent = rail.firstElementChild;
  const lastContent = rail.lastElementChild;
  return {
    first: firstContent?.firstElementChild ?? firstContent,
    last: lastContent?.lastElementChild ?? lastContent,
  };
}

function maxScrollLeftFor(rail: HTMLDivElement) {
  const measuredMax = Math.max(0, rail.scrollWidth - rail.clientWidth);
  const { last } = edgeItemsFor(rail);
  const railRect = rail.getBoundingClientRect();
  if (!last || railRect.width <= 1) return measuredMax;

  const lastRect = last.getBoundingClientRect();
  if (lastRect.width <= 0) return measuredMax;
  return Math.max(measuredMax, rail.scrollLeft + Math.max(0, lastRect.right - railRect.right));
}

function sameScrollState(left: ScrollState, right: ScrollState) {
  return left.canScrollLeft === right.canScrollLeft && left.canScrollRight === right.canScrollRight;
}

export function HorizontalScrollRail({ ariaLabel, children, className }: HorizontalScrollRailProps) {
  const railRef = useRef<HTMLDivElement>(null);
  const [scrollState, setScrollState] = useState<ScrollState>({ canScrollLeft: false, canScrollRight: false });

  const setScrollStateIfChanged = useCallback((nextState: ScrollState) => {
    setScrollState((current) => (sameScrollState(current, nextState) ? current : nextState));
  }, []);

  useEffect(() => {
    const rail = railRef.current;
    if (!rail) return undefined;

    let animationFrame = 0;
    let firstTarget: Element | null = null;
    let lastTarget: Element | null = null;
    let firstIsWide = false;
    let lastIsWide = false;
    let scrollListenerAttached = false;
    const resizeTargets = new Set<Element>();
    let intersectionObserver: IntersectionObserver | undefined;
    let resizeObserver: ResizeObserver | undefined;
    let mutationObserver: MutationObserver | undefined;

    const requestFrame = window.requestAnimationFrame?.bind(window)
      ?? ((callback: FrameRequestCallback) => window.setTimeout(() => callback(performance.now()), 16));
    const cancelFrame = window.cancelAnimationFrame?.bind(window) ?? window.clearTimeout.bind(window);

    const scheduleMetricUpdate = () => {
      if (animationFrame) return;
      animationFrame = requestFrame(() => {
        animationFrame = 0;
        if (intersectionObserver && rail.clientWidth === 0 && rail.scrollWidth === 0 && (firstTarget || lastTarget)) {
          return;
        }
        setScrollStateIfChanged(scrollStateFromMetrics(rail));
      });
    };

    const syncScrollListener = () => {
      const needsScrollFallback = !intersectionObserver || firstIsWide || lastIsWide;
      if (needsScrollFallback && !scrollListenerAttached) {
        rail.addEventListener("scroll", scheduleMetricUpdate, { passive: true });
        scrollListenerAttached = true;
      } else if (!needsScrollFallback && scrollListenerAttached) {
        rail.removeEventListener("scroll", scheduleMetricUpdate);
        scrollListenerAttached = false;
      }
    };

    const syncResizeTargets = () => {
      if (!resizeObserver) return;
      const desired = new Set<Element>([rail]);
      for (const child of rail.children) desired.add(child);
      const edges = edgeItemsFor(rail);
      if (edges.first) desired.add(edges.first);
      if (edges.last) desired.add(edges.last);

      for (const existing of resizeTargets) {
        if (!desired.has(existing)) {
          resizeObserver.unobserve(existing);
          resizeTargets.delete(existing);
        }
      }
      for (const target of desired) {
        if (!resizeTargets.has(target)) {
          resizeObserver.observe(target);
          resizeTargets.add(target);
        }
      }
    };

    const observeEdges = (refresh = false) => {
      const previousFirst = firstTarget;
      const previousLast = lastTarget;
      const next = edgeItemsFor(rail);
      if (intersectionObserver) {
        if (previousFirst && (refresh || previousFirst !== next.first)) intersectionObserver.unobserve(previousFirst);
        if (previousLast && previousLast !== previousFirst && (refresh || previousLast !== next.last)) {
          intersectionObserver.unobserve(previousLast);
        }

        firstTarget = next.first;
        lastTarget = next.last;
        if (firstTarget !== previousFirst) firstIsWide = false;
        if (lastTarget !== previousLast) lastIsWide = false;
        if (firstTarget) intersectionObserver.observe(firstTarget);
        if (lastTarget && lastTarget !== firstTarget) intersectionObserver.observe(lastTarget);
        syncScrollListener();
      }

      if (!firstTarget && !lastTarget) scheduleMetricUpdate();
    };

    if (typeof IntersectionObserver !== "undefined") {
      intersectionObserver = new IntersectionObserver((entries) => {
        setScrollState((current) => {
          const next = { ...current };
          for (const entry of entries) {
            if (entry.target !== firstTarget && entry.target !== lastTarget) continue;

            if (!entry.rootBounds) {
              Object.assign(next, scrollStateFromMetrics(rail));
              continue;
            }

            const isWide = entry.boundingClientRect.width >= entry.rootBounds.width - 1;
            if (entry.target === firstTarget) {
              firstIsWide = isWide;
              next.canScrollLeft = entry.boundingClientRect.left < entry.rootBounds.left - 1;
            }
            if (entry.target === lastTarget) {
              lastIsWide = isWide;
              next.canScrollRight = entry.boundingClientRect.right > entry.rootBounds.right + 1;
            }
          }
          syncScrollListener();
          return sameScrollState(current, next) ? current : next;
        });
      }, { root: rail, threshold: [0, 1] });
    } else {
      syncScrollListener();
    }

    if (typeof ResizeObserver !== "undefined") {
      resizeObserver = new ResizeObserver(() => {
        syncResizeTargets();
        if (intersectionObserver) {
          observeEdges(true);
          if (rail.clientWidth > 0 && (firstIsWide || lastIsWide || (firstTarget !== null && firstTarget === lastTarget))) {
            scheduleMetricUpdate();
          }
        } else {
          scheduleMetricUpdate();
        }
      });
      syncResizeTargets();
    }

    if (typeof MutationObserver !== "undefined") {
      mutationObserver = new MutationObserver(() => {
        syncResizeTargets();
        if (intersectionObserver) observeEdges(true);
        else scheduleMetricUpdate();
      });
      mutationObserver.observe(rail, { childList: true, subtree: true });
    }

    observeEdges();
    if (!intersectionObserver) scheduleMetricUpdate();

    return () => {
      if (animationFrame) cancelFrame(animationFrame);
      if (scrollListenerAttached) rail.removeEventListener("scroll", scheduleMetricUpdate);
      intersectionObserver?.disconnect();
      resizeObserver?.disconnect();
      mutationObserver?.disconnect();
      resizeTargets.clear();
    };
  }, [setScrollStateIfChanged]);

  function scrollByPage(direction: -1 | 1) {
    const rail = railRef.current;
    if (!rail) return;

    const maxScrollLeft = maxScrollLeftFor(rail);
    const targetScrollLeft = Math.min(
      maxScrollLeft,
      Math.max(0, rail.scrollLeft + direction * rail.clientWidth * 0.8),
    );
    if (targetScrollLeft <= 1 || maxScrollLeft - targetScrollLeft <= 1) {
      rail.scrollLeft = targetScrollLeft;
      setScrollStateIfChanged({
        canScrollLeft: targetScrollLeft > 1,
        canScrollRight: maxScrollLeft - targetScrollLeft > 1,
      });
    } else {
      rail.scrollTo({ left: targetScrollLeft, behavior: "smooth" });
    }
  }

  return (
    <div className={`lux-horizontal-scroll-rail${className ? ` ${className}` : ""}`}>
      {scrollState.canScrollLeft ? (
        <button
          className="lux-horizontal-scroll-arrow is-left"
          type="button"
          aria-label={`向左滚动${ariaLabel}`}
          onClick={() => scrollByPage(-1)}
        >
          <ChevronLeft size={18} aria-hidden="true" />
        </button>
      ) : null}
      <div ref={railRef} className="lux-horizontal-scroll-viewport">
        {children}
      </div>
      {scrollState.canScrollRight ? (
        <button
          className="lux-horizontal-scroll-arrow is-right"
          type="button"
          aria-label={`向右滚动${ariaLabel}`}
          onClick={() => scrollByPage(1)}
        >
          <ChevronRight size={18} aria-hidden="true" />
        </button>
      ) : null}
    </div>
  );
}
