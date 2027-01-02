import { ChevronLeft, ChevronRight } from "lucide-react";
import { Link } from "react-router-dom";
import {
  memo,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type MouseEvent,
  type PointerEvent,
} from "react";
import type { MediaItem } from "../../lib/api/types";
import { useImageVariants } from "../../lib/media/image-variants";
import { heroTitleScale } from "./carousel";
import { nextCarouselIndex, useDocumentHidden, useHeroCarouselAutoplay, usePrefersReducedMotion } from "./hero-carousel-autoplay";
import { useHeroOrientation } from "./hero-orientation";
import { heroBackdropUrl, useHeroBackdropPreload } from "./hero-preload";
import {
  clampSeamProgress,
  HERO_SNAP_DURATION_MS,
  seamIncomingClipPath,
  seamLinePositionPercent,
  shouldCommitSeamSwipe,
  shouldLockHorizontalDrag,
  type DragAxisLock,
  type SeamDirection,
} from "./hero-seam-wipe";
import {
  cachedHeroTint,
  heroDotDiameterPx,
  resolveHeroTintPalette,
  rgbToHex,
  sampleImageElementTint,
  useDocumentTheme,
  type HeroTintBlend,
  type LuxRgb,
} from "./hero-tint";
import { imageUrl, mediaTitle, mediaTypeLabel, runtimeLabel } from "./media";

interface DragTracker {
  pointerId: number;
  startX: number;
  startY: number;
  lastX: number;
  lastTime: number;
  velocity: number;
  width: number;
  lock: DragAxisLock;
}

interface DragSeamState {
  direction: SeamDirection;
  targetIndex: number;
  progress: number;
  offsetPx: number;
}

interface SeamWipeTransition {
  fromId: string;
  fromImage: string;
  direction: SeamDirection;
  startProgress: number;
  token: number;
}

export const HeroCarousel = memo(function HeroCarousel({
  items,
  isLoading,
  showEmptyState,
  onTintChange,
  onTintBlendChange,
}: {
  items: MediaItem[];
  isLoading: boolean;
  showEmptyState: boolean;
  onTintChange: (tint: LuxRgb | undefined) => void;
  onTintBlendChange?: (blend: HeroTintBlend | undefined) => void;
}) {
  const [activeIndex, setActiveIndex] = useState(0);
  const { enabled } = useImageVariants();
  const [hovered, setHovered] = useState(false);
  const [focusWithin, setFocusWithin] = useState(false);
  const [pausedByDot, setPausedByDot] = useState(false);
  const [failedLogos, setFailedLogos] = useState<ReadonlySet<string>>(() => new Set());
  const [failedBackdrops, setFailedBackdrops] = useState<ReadonlySet<string>>(() => new Set());
  const [activeTint, setActiveTint] = useState<LuxRgb | undefined>(undefined);
  const [incomingTint, setIncomingTint] = useState<LuxRgb | undefined>(undefined);
  const [dragSeam, setDragSeam] = useState<DragSeamState | null>(null);
  const [wipeTransition, setWipeTransition] = useState<SeamWipeTransition | null>(null);
  const [settledBackdropId, setSettledBackdropId] = useState<string | null>(null);
  const [settledCopyId, setSettledCopyId] = useState<string | null>(null);
  const documentHidden = useDocumentHidden();
  const reducedMotion = usePrefersReducedMotion();
  const theme = useDocumentTheme();
  const slideKey = useMemo(() => items.map((item) => item.id).join("|"), [items]);
  const [slideKeyState, setSlideKeyState] = useState(slideKey);
  // Adjust the index during render when the slide list changes: React re-renders before
  // committing, so the commit that carries the new list already shows its first slide and no
  // remount is needed (focus and entrance animations survive).
  if (slideKeyState !== slideKey) {
    setSlideKeyState(slideKey);
    setActiveIndex(0);
    setPausedByDot(false);
    setDragSeam(null);
    setWipeTransition(null);
    setSettledBackdropId(items[0]?.id && items[0].id === settledBackdropId ? settledBackdropId : null);
    setSettledCopyId(items[0]?.id && items[0].id === settledCopyId ? settledCopyId : null);
  }

  const safeIndex = items.length ? activeIndex % items.length : 0;
  const item = items[safeIndex];
  const rawLogo = item ? imageUrl(item, "logo") : undefined;
  const logo = rawLogo && !failedLogos.has(rawLogo) ? rawLogo : undefined;
  // The artwork follows the shape of the hero box: poster in a tall box, fanart in a wide one.
  const heroRef = useRef<HTMLElement>(null);
  const backdropRef = useRef<HTMLImageElement>(null);
  const dragRef = useRef<DragTracker | null>(null);
  const suppressCardClickRef = useRef(false);
  const suppressClickTimerRef = useRef<number | null>(null);
  const wipeTokenRef = useRef(0);
  const orientation = useHeroOrientation(heroRef);
  const rawImage = orientation ? heroBackdropUrl(item, enabled, orientation) : undefined;
  const image = rawImage && !failedBackdrops.has(rawImage) ? rawImage : undefined;
  const incomingItem = dragSeam && items.length > 1 ? items[dragSeam.targetIndex] : undefined;
  const rawIncomingImage = incomingItem && orientation ? heroBackdropUrl(incomingItem, enabled, orientation) : undefined;
  const incomingImage = rawIncomingImage && !failedBackdrops.has(rawIncomingImage) ? rawIncomingImage : undefined;
  useHeroBackdropPreload({ items, activeIndex: safeIndex, variantsEnabled: enabled, orientation });

  const markBackdropFailed = useCallback((url: string) => {
    setFailedBackdrops((current) => {
      if (current.has(url)) return current;
      const next = new Set(current);
      next.add(url);
      return next;
    });
  }, []);

  const clearSuppressClickTimer = useCallback(() => {
    if (suppressClickTimerRef.current !== null) {
      window.clearTimeout(suppressClickTimerRef.current);
      suppressClickTimerRef.current = null;
    }
  }, []);

  const scheduleClearSuppressClick = useCallback(() => {
    clearSuppressClickTimer();
    suppressClickTimerRef.current = window.setTimeout(() => {
      suppressClickTimerRef.current = null;
      suppressCardClickRef.current = false;
    }, 0);
  }, [clearSuppressClickTimer]);

  useEffect(() => clearSuppressClickTimer, [clearSuppressClickTimer]);

  const commitSlideChange = useCallback((targetIndex: number, direction: SeamDirection, startProgress = 0) => {
    if (!items.length) return;
    const wrappedIndex = (targetIndex + items.length) % items.length;
    if (wrappedIndex === safeIndex) return;
    const targetItem = items[wrappedIndex];
    if (image && targetItem && targetItem.id !== item?.id) {
      wipeTokenRef.current += 1;
      setWipeTransition({
        fromId: item?.id ?? "prev",
        fromImage: image,
        direction,
        startProgress,
        token: wipeTokenRef.current,
      });
      setSettledBackdropId(targetItem.id);
    } else {
      setWipeTransition(null);
      setSettledBackdropId(null);
    }
    setSettledCopyId(null);
    setPausedByDot(false);
    setActiveIndex(wrappedIndex);
  }, [image, item?.id, items, safeIndex]);

  // WCAG 2.2.2: moving content stops while the user points at it, reads it with the keyboard,
  // pauses on the active dot, prefers reduced motion, drags a slide, or switches to another tab.
  const paused = hovered || focusWithin || documentHidden || pausedByDot || reducedMotion || dragSeam !== null;

  useHeroCarouselAutoplay({
    slideCount: items.length,
    paused,
    restartToken: activeIndex,
    onAdvance: () => {
      if (items.length < 2) return;
      commitSlideChange(nextCarouselIndex(safeIndex, items.length), "next", 0);
    },
  });

  useEffect(() => {
    if (!wipeTransition) return undefined;
    const timer = window.setTimeout(() => {
      setWipeTransition((current) => (current?.token === wipeTransition.token ? null : current));
    }, HERO_SNAP_DURATION_MS + 60);
    return () => window.clearTimeout(timer);
  }, [wipeTransition]);

  useEffect(() => {
    if (!image) {
      setActiveTint(undefined);
      onTintChange(undefined);
      return;
    }
    const cached = cachedHeroTint(image);
    if (cached !== undefined) {
      setActiveTint(cached);
      onTintChange(cached);
      return;
    }
    const element = backdropRef.current;
    if (element && element.complete && element.naturalWidth > 0 && imageElementMatchesUrl(element, image)) {
      const sampled = sampleImageElementTint(element, image);
      setActiveTint(sampled);
      onTintChange(sampled);
      return;
    }
    setActiveTint(undefined);
  }, [image, onTintChange]);

  useEffect(() => {
    if (!incomingImage) {
      setIncomingTint(undefined);
      return;
    }
    setIncomingTint(cachedHeroTint(incomingImage));
  }, [incomingImage]);

  useEffect(() => {
    const heroEl = heroRef.current;
    if (!heroEl) return;
    const palette = resolveHeroTintPalette(activeTint, theme);
    heroEl.style.setProperty("--lux-hero-tint-top", rgbToHex(palette.top));
    heroEl.style.setProperty("--lux-hero-tint-glow", rgbToHex(palette.glow));
  }, [activeTint, theme]);

  useEffect(() => {
    if (!dragSeam) {
      onTintBlendChange?.(undefined);
      return;
    }
    onTintBlendChange?.({
      from: activeTint,
      to: incomingTint,
      progress: dragSeam.progress,
      dragging: true,
    });
  }, [activeTint, dragSeam, incomingTint, onTintBlendChange]);

  const title = item ? mediaTitle(item) : "你的私人影院";
  const titleClassName = logo
    ? "lux-hero-title has-logo"
    : `lux-hero-title lux-hero-title--${heroTitleScale(title)}`;
  const detailHref = item ? `/items/${item.id}` : "/libraries";
  const genreSummary = item?.genres?.filter(Boolean).slice(0, 2).join(" / ");
  const typeWithGenres = item?.itemType
    ? (genreSummary ? `${mediaTypeLabel(item.itemType)} · ${genreSummary}` : mediaTypeLabel(item.itemType))
    : genreSummary;
  const ratingText = typeof item?.rating === "number" && Number.isFinite(item.rating) && item.rating > 0
    ? item.rating.toFixed(1)
    : undefined;
  const ratingSourceLabel = item?.ratingSource?.trim()
    ? item.ratingSource.trim().toUpperCase()
    : (item?.providerIds?.imdb || item?.nfo?.providerIds?.imdb ? "IMDb" : "TMDb");

  const goTo = (index: number, direction?: SeamDirection) => {
    if (!items.length) return;
    const resolvedDirection: SeamDirection = direction ?? (index < safeIndex ? "prev" : "next");
    commitSlideChange(index, resolvedDirection, 0);
  };

  const releaseDrag = (target: HTMLElement | null, pointerId: number) => {
    if (!target) return;
    try {
      if (target.hasPointerCapture?.(pointerId)) {
        target.releasePointerCapture(pointerId);
      }
    } catch {
      // Ignore synthetic/jsdom pointer capture errors.
    }
  };

  const cancelActiveDrag = (target: HTMLElement | null, pointerId: number, hadHorizontalDrag: boolean) => {
    dragRef.current = null;
    releaseDrag(target, pointerId);
    setDragSeam(null);
    if (hadHorizontalDrag || suppressCardClickRef.current) {
      scheduleClearSuppressClick();
    }
  };

  const handlePointerDown = (event: PointerEvent<HTMLElement>) => {
    if (items.length < 2) return;
    if (event.pointerType === "mouse" && event.button !== 0) return;
    if (event.target instanceof Element && event.target.closest("button")) return;
    const rectWidth = heroRef.current?.getBoundingClientRect().width || 800;
    dragRef.current = {
      pointerId: event.pointerId,
      startX: event.clientX,
      startY: event.clientY,
      lastX: event.clientX,
      lastTime: event.timeStamp || Date.now(),
      velocity: 0,
      width: rectWidth,
      lock: "undecided",
    };
    clearSuppressClickTimer();
    suppressCardClickRef.current = false;
  };

  const handlePointerMove = (event: PointerEvent<HTMLElement>) => {
    const tracker = dragRef.current;
    if (!tracker || tracker.pointerId !== event.pointerId || items.length < 2) return;
    if (event.pointerType === "mouse" && (event.buttons & 1) === 0) {
      cancelActiveDrag(event.currentTarget, event.pointerId, tracker.lock === "horizontal");
      return;
    }
    const deltaX = event.clientX - tracker.startX;
    const deltaY = event.clientY - tracker.startY;

    if (tracker.lock === "undecided") {
      const lock = shouldLockHorizontalDrag(deltaX, deltaY);
      if (lock === "vertical") {
        dragRef.current = null;
        return;
      }
      if (lock === "undecided") return;
      tracker.lock = "horizontal";
      suppressCardClickRef.current = true;
      setSettledCopyId(item?.id ?? null);
      setWipeTransition(null);
      try {
        event.currentTarget.setPointerCapture?.(event.pointerId);
      } catch {
        // Ignore jsdom / unsupported pointer capture.
      }
    }

    const now = event.timeStamp || Date.now();
    const dt = now - tracker.lastTime;
    if (dt >= 8) {
      tracker.velocity = (event.clientX - tracker.lastX) / dt;
      tracker.lastX = event.clientX;
      tracker.lastTime = now;
    }

    const direction: SeamDirection = deltaX < 0 ? "next" : "prev";
    const targetIndex = (safeIndex + (direction === "next" ? 1 : -1) + items.length) % items.length;
    const progress = clampSeamProgress(Math.abs(deltaX), tracker.width);
    setDragSeam({ direction, targetIndex, progress, offsetPx: deltaX });
  };

  const handlePointerUp = (event: PointerEvent<HTMLElement>) => {
    const tracker = dragRef.current;
    if (!tracker || tracker.pointerId !== event.pointerId) return;
    dragRef.current = null;
    releaseDrag(event.currentTarget, event.pointerId);
    if (items.length < 2) {
      setDragSeam(null);
      if (suppressCardClickRef.current) scheduleClearSuppressClick();
      return;
    }

    const deltaX = event.clientX - tracker.startX;
    const deltaY = event.clientY - tracker.startY;
    const now = event.timeStamp || Date.now();
    const effectiveVelocity = now - tracker.lastTime > 100 ? 0 : tracker.velocity;
    const isHorizontal = tracker.lock === "horizontal" || shouldLockHorizontalDrag(deltaX, deltaY) === "horizontal";
    const committed = isHorizontal && shouldCommitSeamSwipe(deltaX, tracker.width, effectiveVelocity);
    setDragSeam(null);

    if (committed) {
      suppressCardClickRef.current = true;
      const direction: SeamDirection = deltaX < 0 ? "next" : "prev";
      const targetIndex = (safeIndex + (direction === "next" ? 1 : -1) + items.length) % items.length;
      const startProgress = tracker.lock === "horizontal" ? clampSeamProgress(Math.abs(deltaX), tracker.width) : 0;
      commitSlideChange(targetIndex, direction, startProgress);
      scheduleClearSuppressClick();
    } else if (tracker.lock === "horizontal") {
      scheduleClearSuppressClick();
    }
  };

  const handlePointerCancel = (event: PointerEvent<HTMLElement>) => {
    const tracker = dragRef.current;
    if (!tracker || tracker.pointerId !== event.pointerId) return;
    cancelActiveDrag(event.currentTarget, event.pointerId, tracker.lock === "horizontal");
  };

  const handleLostPointerCapture = (event: PointerEvent<HTMLElement>) => {
    const tracker = dragRef.current;
    if (!tracker || tracker.pointerId !== event.pointerId) return;
    cancelActiveDrag(event.currentTarget, event.pointerId, tracker.lock === "horizontal");
  };

  const handleKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    if (items.length < 2) return;
    if (event.target instanceof Element && event.target.closest("input, textarea, select")) return;
    if (event.key === "ArrowLeft") {
      event.preventDefault();
      goTo(safeIndex - 1, "prev");
    } else if (event.key === "ArrowRight") {
      event.preventDefault();
      goTo(safeIndex + 1, "next");
    }
  };

  const handleCardLinkClick = (event: MouseEvent<HTMLAnchorElement>) => {
    if (suppressCardClickRef.current) {
      clearSuppressClickTimer();
      suppressCardClickRef.current = false;
      event.preventDefault();
    }
  };

  const isPortrait = orientation === "portrait";
  const heroClassName = [
    "lux-hero",
    isPortrait ? "is-portrait" : "",
    dragSeam ? "is-dragging" : "",
  ].filter(Boolean).join(" ");

  const activeSeamMode = !dragSeam && wipeTransition ? wipeTransition : null;
  const activeBackdropClassName = [
    "lux-hero-backdrop",
    activeSeamMode
      ? `lux-hero-backdrop-seam lux-hero-backdrop-seam--${activeSeamMode.direction}`
      : settledBackdropId === item?.id
        ? ""
        : "lux-hero-backdrop-animated",
    isPortrait ? "lux-hero-backdrop-portrait" : "",
  ].filter(Boolean).join(" ");
  const activeBackdropStyle = activeSeamMode
    ? ({
      "--lux-seam-from": `${((1 - activeSeamMode.startProgress) * 100).toFixed(2)}%`,
    } as CSSProperties)
    : undefined;

  const incomingBackdropClassName = [
    "lux-hero-backdrop",
    "lux-hero-backdrop-incoming",
    isPortrait ? "lux-hero-backdrop-portrait" : "",
  ].filter(Boolean).join(" ");

  const previousBackdropClassName = [
    "lux-hero-backdrop",
    "lux-hero-backdrop-previous",
    isPortrait ? "lux-hero-backdrop-portrait" : "",
  ].filter(Boolean).join(" ");

  const copyDragStyle = dragSeam
    ? ({
      transform: `translate3d(${(dragSeam.offsetPx * 0.24).toFixed(1)}px, 0, 0)`,
      opacity: Math.max(0.35, Number((1 - dragSeam.progress * 0.65).toFixed(3))),
    } as CSSProperties)
    : undefined;

  return (
    <section
      ref={heroRef}
      className={heroClassName}
      aria-label="精选媒体轮播"
      aria-roledescription="carousel"
      aria-busy={isLoading}
      onPointerDown={handlePointerDown}
      onPointerMove={handlePointerMove}
      onPointerUp={handlePointerUp}
      onPointerCancel={handlePointerCancel}
      onLostPointerCapture={handleLostPointerCapture}
      onKeyDown={handleKeyDown}
      onPointerEnter={(event) => {
        if (event.pointerType === "mouse") setHovered(true);
      }}
      onPointerLeave={(event) => {
        if (event.pointerType === "mouse") setHovered(false);
      }}
      onFocus={(event) => {
        // A mouse click focuses the dot but leaves no way out of the hero, so only keyboard
        // focus pauses; anything unrecognised stays conservative and pauses. The flag follows
        // every focus change, otherwise a keyboard pause would survive a later mouse click.
        setFocusWithin(isKeyboardFocus(event.target));
      }}
      onBlur={(event) => {
        const nextFocus = event.relatedTarget;
        if (!(nextFocus instanceof Node) || !event.currentTarget.contains(nextFocus)) setFocusWithin(false);
      }}
    >
      <div className="lux-hero-art-stage" aria-hidden="true">
        {activeSeamMode ? (
          !failedBackdrops.has(activeSeamMode.fromImage) ? (
            <img
              key={`prev-${activeSeamMode.fromId}-${activeSeamMode.token}`}
              className={previousBackdropClassName}
              src={activeSeamMode.fromImage}
              alt=""
              aria-hidden="true"
              decoding="async"
              onError={() => markBackdropFailed(activeSeamMode.fromImage)}
            />
          ) : (
            <div className={`${previousBackdropClassName} lux-hero-backdrop-empty`} aria-hidden="true" />
          )
        ) : null}
        {image ? (
          <img
            ref={backdropRef}
            key={`backdrop-${item?.id ?? "empty"}-${image}`}
            className={activeBackdropClassName}
            style={activeBackdropStyle}
            src={image}
            alt=""
            decoding="async"
            fetchPriority="high"
            onAnimationEnd={() => {
              if (activeSeamMode) {
                setWipeTransition((current) => (current?.token === activeSeamMode.token ? null : current));
              }
            }}
            onLoad={(event) => {
              if (!imageElementMatchesUrl(event.currentTarget, image)) return;
              const sampled = sampleImageElementTint(event.currentTarget, image);
              setActiveTint(sampled);
              onTintChange(sampled);
            }}
            onError={() => {
              markBackdropFailed(image);
              setActiveTint(undefined);
              onTintChange(undefined);
            }}
          />
        ) : <div className="lux-hero-backdrop lux-hero-backdrop-empty" />}
        {dragSeam ? (
          incomingImage ? (
            <img
              key={`incoming-${incomingItem?.id ?? dragSeam.targetIndex}-${incomingImage}`}
              className={incomingBackdropClassName}
              style={{ clipPath: seamIncomingClipPath(dragSeam.direction, dragSeam.progress) }}
              src={incomingImage}
              alt=""
              aria-hidden="true"
              decoding="async"
              onLoad={(event) => {
                if (!imageElementMatchesUrl(event.currentTarget, incomingImage)) return;
                const sampled = sampleImageElementTint(event.currentTarget, incomingImage);
                setIncomingTint(sampled);
              }}
              onError={() => {
                markBackdropFailed(incomingImage);
                setIncomingTint(undefined);
              }}
            />
          ) : (
            <div
              className={`${incomingBackdropClassName} lux-hero-backdrop-empty`}
              style={{ clipPath: seamIncomingClipPath(dragSeam.direction, dragSeam.progress) }}
              aria-hidden="true"
            />
          )
        ) : null}
        {dragSeam ? (
          <div
            className="lux-hero-seam-divider"
            aria-hidden="true"
            style={{ left: `${seamLinePositionPercent(dragSeam.direction, dragSeam.progress).toFixed(2)}%` }}
          />
        ) : null}
      </div>
      <div className="lux-hero-overlay" />
      {item || showEmptyState ? (
        <Link
          className="lux-hero-card-link"
          to={detailHref}
          draggable={false}
          aria-label={item ? `查看 ${title} 详情` : "浏览媒体库"}
          onClick={handleCardLinkClick}
        />
      ) : null}
      {items.length > 1 ? (
        <div className="lux-hero-arrows">
          <button
            type="button"
            className="lux-hero-arrow lux-hero-arrow--prev"
            aria-label="上一条精选"
            onClick={() => goTo(safeIndex - 1, "prev")}
          >
            <ChevronLeft size={20} aria-hidden="true" />
          </button>
          <button
            type="button"
            className="lux-hero-arrow lux-hero-arrow--next"
            aria-label="下一条精选"
            onClick={() => goTo(safeIndex + 1, "next")}
          >
            <ChevronRight size={20} aria-hidden="true" />
          </button>
        </div>
      ) : null}
      {item || showEmptyState ? (
        <div
          key={item?.id ?? "empty"}
          className={dragSeam
            ? "lux-hero-copy is-dragging"
            : settledCopyId === item?.id
              ? "lux-hero-copy"
              : "lux-hero-copy lux-hero-copy-animated"}
          style={copyDragStyle}
          role="group"
          aria-roledescription="slide"
          aria-label={item ? `第 ${safeIndex + 1} 条精选，共 ${items.length} 条：${mediaTitle(item)}` : "Lux 精选内容"}
        >
          <h1 className={titleClassName}>
            {logo ? (
              <img
                className="lux-hero-logo"
                src={logo}
                alt={item ? mediaTitle(item) : "Lux 精选内容"}
                decoding="async"
                onError={() => {
                  setFailedLogos((current) => {
                    if (current.has(logo)) return current;
                    const next = new Set(current);
                    next.add(logo);
                    return next;
                  });
                }}
              />
            ) : <span className="lux-hero-title-text">{title}</span>}
          </h1>
          <div className="lux-hero-meta">
            {item?.productionYear ? <span>{item.productionYear}</span> : null}
            {typeWithGenres ? <span>{typeWithGenres}</span> : null}
            {runtimeLabel(item?.runtimeTicks) ? <span>{runtimeLabel(item?.runtimeTicks)}</span> : null}
          </div>
          {ratingText ? (
            <div className="lux-hero-ratings" aria-label={`评分 ${ratingText}`}>
              <span className="lux-rating-badge">
                <i className="lux-hero-rating-star" aria-hidden="true">★</i>
                <strong>{ratingText}</strong>
                <small>{ratingSourceLabel}</small>
              </span>
            </div>
          ) : null}
          <p>{item?.overview || "在属于你的空间里，继续观看收藏的电影与剧集。"}</p>
        </div>
      ) : null}
      {items.length > 1 ? (
        <div className="lux-hero-carousel-controls" aria-label="选择精选媒体">
          <div className="lux-hero-dots">
            {items.map((slide, index) => {
              const isActive = index === safeIndex;
              const dotSize = `${heroDotDiameterPx(index - safeIndex)}px`;
              return (
                <button
                  key={slide.id}
                  className={isActive ? (paused ? "lux-hero-dot is-active is-paused" : "lux-hero-dot is-active") : "lux-hero-dot"}
                  type="button"
                  style={{ "--lux-hero-dot-size": dotSize } as CSSProperties}
                  aria-label={`显示第 ${index + 1} 条精选：${mediaTitle(slide)}`}
                  aria-current={isActive ? "true" : undefined}
                  aria-pressed={isActive ? pausedByDot : undefined}
                  onClick={() => {
                    if (isActive) {
                      setPausedByDot((current) => !current);
                    } else {
                      goTo(index);
                    }
                  }}
                >
                  <span className="lux-hero-dot-circle" aria-hidden="true" />
                </button>
              );
            })}
          </div>
        </div>
      ) : null}
    </section>
  );
});

/** True for keyboard focus; mouse clicks on a dot must not pause the carousel forever. */
function isKeyboardFocus(target: EventTarget | null) {
  if (!(target instanceof Element)) return true;
  try {
    return target.matches(":focus-visible");
  } catch {
    return true;
  }
}

/** Ensures a loaded image element actually corresponds to `expectedUrl` before caching its tint. */
function imageElementMatchesUrl(element: HTMLImageElement, expectedUrl: string): boolean {
  if (element.getAttribute("src") !== expectedUrl) return false;
  const currentSrc = element.currentSrc;
  if (!currentSrc) return true;
  if (currentSrc === expectedUrl || currentSrc === element.src) return true;
  try {
    return currentSrc === new URL(expectedUrl, window.location.href).href;
  } catch {
    return false;
  }
}
