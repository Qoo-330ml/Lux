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

export function MediaStills({ images, title }: { images: ItemImage[]; title: string }) {
  const { enabled } = useImageVariants();
  const [activeIndex, setActiveIndex] = useState<number | null>(null);
  const triggerRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const closeButtonRef = useRef<HTMLButtonElement>(null);
  const lastOpenedIndexRef = useRef<number | null>(null);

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
    ? Math.min(activeIndex, stills.length - 1)
    : null;

  useEffect(() => {
    if (clampedIndex == null) {
      if (lastOpenedIndexRef.current != null) {
        triggerRefs.current[lastOpenedIndexRef.current]?.focus();
        lastOpenedIndexRef.current = null;
      }
      return undefined;
    }

    lastOpenedIndexRef.current = clampedIndex;
    closeButtonRef.current?.focus();
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";

    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setActiveIndex(null);
      } else if (event.key === "ArrowLeft" && stills.length > 1) {
        setActiveIndex((current) => current == null ? null : (current - 1 + stills.length) % stills.length);
      } else if (event.key === "ArrowRight" && stills.length > 1) {
        setActiveIndex((current) => current == null ? null : (current + 1) % stills.length);
      }
    };
    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("keydown", handleKeyDown);
      document.body.style.overflow = previousOverflow;
    };
  }, [clampedIndex != null, stills.length]);

  if (stills.length === 0) return null;

  const activeStill = clampedIndex != null ? stills[clampedIndex] : undefined;

  return (
    <section className="lux-detail-stills" aria-labelledby="media-stills-heading">
      <div className="lux-media-stills-heading">
        <div className="lux-heading-lead">
          <h2 id="media-stills-heading">剧照</h2>
          <span className="lux-section-heading-sub">STILLS</span>
        </div>
        <span>{stills.length} 张</span>
      </div>
      <HorizontalScrollRail className="lux-media-stills-rail" ariaLabel="剧照列表">
        <ul className="lux-media-stills-list" role="list">
          {stills.map((image, index) => (
            <li className="lux-media-stills-card" key={image.id}>
              <button
                ref={(node) => { triggerRefs.current[index] = node; }}
                type="button"
                className="lux-media-stills-trigger"
                aria-label={`预览 ${title} 剧照 ${index + 1}`}
                aria-haspopup="dialog"
                onClick={() => setActiveIndex(index)}
              >
                <img
                  src={stillImageUrl(image.url, enabled ? 720 : undefined)}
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
                {title} · {clampedIndex + 1} / {stills.length}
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
                src={activeStill.url}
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
