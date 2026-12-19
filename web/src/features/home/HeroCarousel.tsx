import { ChevronLeft, ChevronRight } from "lucide-react";
import { Link } from "react-router-dom";
import { memo, useEffect, useMemo, useRef, useState, type CSSProperties, type MouseEvent, type PointerEvent } from "react";
import type { MediaItem } from "../../lib/api/types";
import { useImageVariants } from "../../lib/media/image-variants";
import { heroTitleScale } from "./carousel";
import { nextCarouselIndex, useDocumentHidden, useHeroCarouselAutoplay } from "./hero-carousel-autoplay";
import { useHeroOrientation } from "./hero-orientation";
import { heroBackdropUrl, useHeroBackdropPreload } from "./hero-preload";
import {
  cachedHeroTint,
  heroDotDiameterPx,
  sampleImageElementTint,
  type LuxRgb,
} from "./hero-tint";
import { imageUrl, mediaTitle, mediaTypeLabel, runtimeLabel } from "./media";

const HERO_SWIPE_THRESHOLD_PX = 48;

export const HeroCarousel = memo(function HeroCarousel({ items, isLoading, showEmptyState, onTintChange }: {
  items: MediaItem[];
  isLoading: boolean;
  showEmptyState: boolean;
  onTintChange: (tint: LuxRgb | undefined) => void;
}) {
  const [activeIndex, setActiveIndex] = useState(0);
  const { enabled } = useImageVariants();
  const [hovered, setHovered] = useState(false);
  const [focusWithin, setFocusWithin] = useState(false);
  const [pausedByDot, setPausedByDot] = useState(false);
  const [failedLogos, setFailedLogos] = useState<ReadonlySet<string>>(() => new Set());
  const documentHidden = useDocumentHidden();
  const slideKey = useMemo(() => items.map((item) => item.id).join("|"), [items]);
  const [slideKeyState, setSlideKeyState] = useState(slideKey);
  // Adjust the index during render when the slide list changes: React re-renders before
  // committing, so the commit that carries the new list already shows its first slide and no
  // remount is needed (focus and entrance animations survive).
  if (slideKeyState !== slideKey) {
    setSlideKeyState(slideKey);
    setActiveIndex(0);
    setPausedByDot(false);
  }
  // WCAG 2.2.2: moving content stops while the user points at it, reads it with the keyboard,
  // pauses on the active dot, or switches to another tab. Resuming keeps the remaining time.
  const paused = hovered || focusWithin || documentHidden || pausedByDot;

  useHeroCarouselAutoplay({
    slideCount: items.length,
    paused,
    restartToken: activeIndex,
    onAdvance: () => setActiveIndex((index) => nextCarouselIndex(index, items.length)),
  });

  const safeIndex = items.length ? activeIndex % items.length : 0;
  const item = items[safeIndex];
  const rawLogo = item ? imageUrl(item, "logo") : undefined;
  const logo = rawLogo && !failedLogos.has(rawLogo) ? rawLogo : undefined;
  // The artwork follows the shape of the hero box: poster in a tall box, fanart in a wide one.
  const heroRef = useRef<HTMLElement>(null);
  const backdropRef = useRef<HTMLImageElement>(null);
  const dragStartXRef = useRef<number | null>(null);
  const suppressCardClickRef = useRef(false);
  const orientation = useHeroOrientation(heroRef);
  const image = orientation ? heroBackdropUrl(item, enabled, orientation) : undefined;
  useHeroBackdropPreload({ items, activeIndex: safeIndex, variantsEnabled: enabled, orientation });

  useEffect(() => {
    if (!image) {
      onTintChange(undefined);
      return;
    }
    const cached = cachedHeroTint(image);
    if (cached !== undefined) {
      onTintChange(cached);
      return;
    }
    const element = backdropRef.current;
    if (element && element.complete && element.naturalWidth > 0) {
      onTintChange(sampleImageElementTint(element, image));
    }
  }, [image, onTintChange]);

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

  const goTo = (index: number) => {
    if (!items.length) return;
    setPausedByDot(false);
    setActiveIndex((index + items.length) % items.length);
  };

  const handlePointerDown = (event: PointerEvent<HTMLElement>) => {
    if (items.length < 2) return;
    if (event.target instanceof Element && event.target.closest("button")) return;
    dragStartXRef.current = event.clientX;
    suppressCardClickRef.current = false;
  };

  const handlePointerUp = (event: PointerEvent<HTMLElement>) => {
    const startX = dragStartXRef.current;
    dragStartXRef.current = null;
    if (startX === null || items.length < 2) return;
    const deltaX = event.clientX - startX;
    if (Math.abs(deltaX) >= HERO_SWIPE_THRESHOLD_PX) {
      suppressCardClickRef.current = true;
      goTo(deltaX < 0 ? safeIndex + 1 : safeIndex - 1);
    }
  };

  const handleCardLinkClick = (event: MouseEvent<HTMLAnchorElement>) => {
    if (suppressCardClickRef.current) {
      suppressCardClickRef.current = false;
      event.preventDefault();
    }
  };

  return (
    <section
      ref={heroRef}
      className="lux-hero"
      aria-label="精选媒体轮播"
      aria-roledescription="carousel"
      aria-busy={isLoading}
      onPointerDown={handlePointerDown}
      onPointerUp={handlePointerUp}
      onPointerCancel={() => {
        dragStartXRef.current = null;
      }}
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
      {image ? (
        <img
          ref={backdropRef}
          key={`backdrop-${item?.id}`}
          className={orientation === "portrait" ? "lux-hero-backdrop lux-hero-backdrop-animated lux-hero-backdrop-portrait" : "lux-hero-backdrop lux-hero-backdrop-animated"}
          src={image}
          alt=""
          decoding="async"
          fetchPriority="high"
          onLoad={(event) => onTintChange(sampleImageElementTint(event.currentTarget, image))}
        />
      ) : <div className="lux-hero-backdrop lux-hero-backdrop-empty" />}
      <div className="lux-hero-overlay" />
      {item || showEmptyState ? (
        <Link
          className="lux-hero-card-link"
          to={detailHref}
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
            onClick={() => goTo(safeIndex - 1)}
          >
            <ChevronLeft size={20} aria-hidden="true" />
          </button>
          <button
            type="button"
            className="lux-hero-arrow lux-hero-arrow--next"
            aria-label="下一条精选"
            onClick={() => goTo(safeIndex + 1)}
          >
            <ChevronRight size={20} aria-hidden="true" />
          </button>
        </div>
      ) : null}
      {item || showEmptyState ? (
        <div
          key={item?.id ?? "empty"}
          className="lux-hero-copy lux-hero-copy-animated"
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
            {ratingText ? <span className="lux-hero-rating"><i className="lux-hero-rating-star" aria-hidden="true">★</i>{ratingText}</span> : null}
          </div>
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
