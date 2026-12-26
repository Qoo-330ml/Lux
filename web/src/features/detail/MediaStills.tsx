import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { ChevronLeft, ChevronRight, Expand, X } from "lucide-react";
import type { ItemImage } from "../../lib/api/types";
import { HorizontalScrollRail } from "../../components/layout/HorizontalScrollRail";
import { stillImageUrl } from "../../lib/media/display";
import { useImageVariants } from "../../lib/media/image-variants";

const stillImageTypeOrder: Record<string, number> = {
  FANART: 0,
  THUMB: 1,
  WALLPAPER: 2,
};

function versionedStillUrl(image: ItemImage): string {
  const tag = image.contentTag?.trim();
  if (!tag || /[?&]tag=/.test(image.url)) return image.url;
  const separator = image.url.includes("?") ? "&" : "?";
  return `${image.url}${separator}tag=${encodeURIComponent(tag)}`;
}

export function MediaStills({ images, title }: { images: ItemImage[]; title: string }) {
  const { enabled } = useImageVariants();
  const [activeIndex, setActiveIndex] = useState<number | null>(null);
  const triggerRefsById = useRef<Map<string, HTMLButtonElement>>(new Map());
  const closeButtonRef = useRef<HTMLButtonElement>(null);
  const lastViewedRef = useRef<{ id: string; index: number } | null>(null);
  const wasOpenRef = useRef(false);

  const stills = images
    .filter((image) => Object.hasOwn(stillImageTypeOrder, image.imageType.trim().toUpperCase()))
    .sort((left, right) => {
      const typeOrder = stillImageTypeOrder[left.imageType.trim().toUpperCase()]
        - stillImageTypeOrder[right.imageType.trim().toUpperCase()];
      if (typeOrder !== 0) return typeOrder;
      if (left.imageIndex !== right.imageIndex) return left.imageIndex - right.imageIndex;
      return left.id === right.id ? 0 : left.id < right.id ? -1 : 1;
    });

  const clampedIndex = activeIndex != null && stills.length > 0
    ? Math.min(Math.max(0, activeIndex), stills.length - 1)
    : null;
  const activeStill = clampedIndex != null ? stills[clampedIndex] : undefined;
  const isOpen = clampedIndex != null;

  useEffect(() => {
    if (activeIndex == null) return;
    if (stills.length === 0) {
      setActiveIndex(null);
    } else if (activeIndex >= stills.length) {
      setActiveIndex(stills.length - 1);
    }
  }, [activeIndex, stills.length]);

  useEffect(() => {
    if (activeStill && clampedIndex != null) {
      lastViewedRef.current = { id: activeStill.id, index: clampedIndex };
    }
  }, [activeStill, clampedIndex]);

  useEffect(() => {
    if (!isOpen) {
      if (wasOpenRef.current && lastViewedRef.current) {
        const lastViewed = lastViewedRef.current;
        const exactButton = triggerRefsById.current.get(lastViewed.id);
        const fallbackStill = stills.length > 0
          ? stills[Math.min(lastViewed.index, stills.length - 1)]
          : undefined;
        const fallbackButton = fallbackStill
          ? triggerRefsById.current.get(fallbackStill.id)
          : undefined;
        const target = exactButton?.isConnected ? exactButton : fallbackButton;
        if (target?.isConnected) {
          target.focus();
        }
      }
      wasOpenRef.current = false;
      lastViewedRef.current = null;
      return undefined;
    }

    if (!wasOpenRef.current) {
      closeButtonRef.current?.focus();
    }
    wasOpenRef.current = true;
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";

    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setActiveIndex(null);
      } else if (event.key === "ArrowLeft" && stills.length > 1) {
        setActiveIndex((current) => {
          if (current == null) return null;
          const base = Math.min(Math.max(0, current), stills.length - 1);
          return (base - 1 + stills.length) % stills.length;
        });
      } else if (event.key === "ArrowRight" && stills.length > 1) {
        setActiveIndex((current) => {
          if (current == null) return null;
          const base = Math.min(Math.max(0, current), stills.length - 1);
          return (base + 1) % stills.length;
        });
      }
    };
    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("keydown", handleKeyDown);
      document.body.style.overflow = previousOverflow;
    };
  }, [isOpen, stills.length]);

  if (stills.length === 0) return null;

  return (
    <section className="lux-detail-stills" aria-labelledby="media-stills-heading">
      <div className="lux-media-stills-heading">
        <div className="lux-heading-lead">
          <h2 id="media-stills-heading">剧照</h2>
        </div>
        <span>{stills.length} 张</span>
      </div>
      <HorizontalScrollRail className="lux-media-stills-rail" ariaLabel="剧照列表">
        <ul className="lux-media-stills-list" role="list">
          {stills.map((image, index) => (
            <li className="lux-media-stills-card" key={image.id}>
              <button
                ref={(node) => {
                  if (node) triggerRefsById.current.set(image.id, node);
                  else triggerRefsById.current.delete(image.id);
                }}
                type="button"
                className="lux-media-stills-trigger"
                aria-label={`预览 ${title} 剧照 ${index + 1}`}
                aria-haspopup="dialog"
                onClick={() => setActiveIndex(index)}
              >
                <img
                  src={stillImageUrl(versionedStillUrl(image), enabled ? 720 : undefined)}
                  alt={`${title} 剧照 ${index + 1}`}
                  loading="lazy"
                  decoding="async"
                />
                <span className="lux-media-stills-zoom-badge" aria-hidden="true">
                  <Expand size={14} />
                </span>
              </button>
            </li>
          ))}
        </ul>
      </HorizontalScrollRail>
      {activeStill && clampedIndex != null ? createPortal(
        <div
          className="lux-stills-lightbox-backdrop"
          onMouseDown={(event) => {
            if (event.target === event.currentTarget) setActiveIndex(null);
          }}
        >
          <div
            className="lux-stills-lightbox"
            role="dialog"
            aria-modal="true"
            aria-label={`${title} 剧照预览`}
          >
            <header className="lux-stills-lightbox-bar">
              <span className="lux-stills-lightbox-counter">
                <span className="lux-stills-lightbox-title">{title}</span>
                <span className="lux-stills-lightbox-index"> · {clampedIndex + 1} / {stills.length}</span>
              </span>
              <button
                ref={closeButtonRef}
                type="button"
                className="lux-stills-lightbox-close"
                aria-label="关闭剧照预览"
                onClick={() => setActiveIndex(null)}
              >
                <X size={20} />
              </button>
            </header>
            <div className="lux-stills-lightbox-stage">
              {stills.length > 1 ? (
                <button
                  type="button"
                  className="lux-stills-lightbox-nav is-prev"
                  aria-label="上一张剧照"
                  onClick={() => setActiveIndex((clampedIndex - 1 + stills.length) % stills.length)}
                >
                  <ChevronLeft size={24} />
                </button>
              ) : null}
              <img
                className="lux-stills-lightbox-image"
                src={versionedStillUrl(activeStill)}
                alt={`${title} 剧照 ${clampedIndex + 1}`}
              />
              {stills.length > 1 ? (
                <button
                  type="button"
                  className="lux-stills-lightbox-nav is-next"
                  aria-label="下一张剧照"
                  onClick={() => setActiveIndex((clampedIndex + 1) % stills.length)}
                >
                  <ChevronRight size={24} />
                </button>
              ) : null}
            </div>
          </div>
        </div>,
        document.body,
      ) : null}
    </section>
  );
}
