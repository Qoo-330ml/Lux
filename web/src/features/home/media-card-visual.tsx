import { Heart, Play } from "lucide-react";
import { memo, useState, type ReactNode } from "react";
import { Link } from "react-router-dom";
import type { MediaItem } from "../../lib/api/types";
import { EpisodeCount, MediaPlaceholder, Rating, imageUrl, mediaTitle, mediaTypeLabel, playbackProgress } from "../../lib/media/display";
import { useImageVariants } from "../../lib/media/image-variants";

type MediaCardSelectionToggle = { selected: boolean; onToggle: () => void };

type MediaCardLinkProps = {
  item: MediaItem;
  href?: string;
  onActivate?: () => void;
  selectionToggle?: MediaCardSelectionToggle;
  children: ReactNode;
};

function MediaCardLink({ item, href, onActivate, selectionToggle, children }: MediaCardLinkProps) {
  if (selectionToggle) {
    return (
      <button
        className="lux-media-card-link lux-media-card-select-toggle"
        type="button"
        aria-label={selectionToggle.selected ? `取消勾选 ${mediaTitle(item)} 海报` : `勾选 ${mediaTitle(item)} 海报`}
        aria-pressed={selectionToggle.selected}
        onClick={selectionToggle.onToggle}
      >
        {children}
      </button>
    );
  }
  if (onActivate) return <button className="lux-media-card-link" type="button" aria-label={`查看 ${mediaTitle(item)} 详情`} aria-haspopup="dialog" onClick={onActivate}>{children}</button>;
  const isFolder = item.itemType === "FOLDER";
  if (isFolder && !href) return <div className="lux-media-card-link">{children}</div>;
  return (
    <Link className="lux-media-card-link" to={href ?? `/items/${item.id}`} draggable={false} aria-label={isFolder ? `打开文件夹 ${mediaTitle(item)}` : `查看 ${mediaTitle(item)} 详情`}>
      {children}
    </Link>
  );
}

export const MediaCardVisual = memo(function MediaCardVisual({
  item,
  landscape,
  href,
  onActivate,
  selectionToggle,
}: {
  item: MediaItem;
  landscape: boolean;
  href?: string;
  onActivate?: () => void;
  selectionToggle?: MediaCardSelectionToggle;
}) {
  const { enabled } = useImageVariants();
  const image = imageUrl(item, landscape ? "fanart" : "poster", enabled ? 360 : undefined)
    ?? imageUrl(item, "poster", enabled ? 360 : undefined);
  const [failedImageUrl, setFailedImageUrl] = useState<string | null>(null);
  const showImage = Boolean(image) && failedImageUrl !== image;
  const progress = playbackProgress(item);
  const isFolder = item.itemType === "FOLDER";
  const isFavorite = Boolean(item.userData?.isFavorite);
  return (
    <MediaCardLink item={item} href={href} onActivate={onActivate} selectionToggle={selectionToggle}>
      <div className="lux-media-art">
        {showImage ? (
          <img
            src={image}
            alt=""
            draggable={false}
            loading="lazy"
            decoding="async"
            onError={() => setFailedImageUrl(image ?? null)}
          />
        ) : <MediaPlaceholder item={item} />}
        {!isFolder ? <Rating value={item.rating} placement="card" /> : null}
        {!isFolder && isFavorite ? (
          <span className="lux-card-favorite-badge" aria-label="已收藏">
            <Heart size={10} fill="currentColor" aria-hidden="true" />
          </span>
        ) : null}
        <EpisodeCount item={item} />
        {!isFolder ? <span className="lux-media-hover-play" aria-hidden="true"><Play size={22} fill="currentColor" /></span> : null}
        {!isFolder && progress > 0 && progress < 90 ? <span className="lux-progress"><span style={{ width: `${progress}%` }} /></span> : null}
      </div>
    </MediaCardLink>
  );
});

export const MediaCardCopy = memo(function MediaCardCopy({ item, metadataAttention, href, onActivate }: { item: MediaItem; metadataAttention: boolean; href?: string; onActivate?: () => void }) {
  return (
    <MediaCardLink item={item} href={href} onActivate={onActivate}>
      <div className="lux-media-copy">
        <strong>{mediaTitle(item)}</strong>
        <span>{[item.productionYear, mediaTypeLabel(item.itemType)].filter(Boolean).join(" · ")}</span>
        {metadataAttention && item.itemType !== "FOLDER" ? <span className="lux-metadata-attention-badge">待确认</span> : null}
      </div>
    </MediaCardLink>
  );
});
