import { memo } from "react";
import { useQuery } from "@tanstack/react-query";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import type { MediaActor, MediaItem, MediaSource, MediaStream } from "../../lib/api/types";
import { useRealtimeConnectionState } from "../../lib/realtime/connection-context";
import { detailAddedAt, useSeriesContext } from "./MediaDetailHero";
import { mediaTitle } from "../../lib/media/display";
import { MediaCast } from "./MediaCast";
import { MediaNfoPanel } from "./MediaNfoPanel";
import { MediaStills } from "./MediaStills";
import { languageLabel } from "./MediaInfoPanel";

const emptyActors: MediaActor[] = [];

export const MediaCastSection = memo(function MediaCastSection({ actors }: { actors?: MediaActor[] | null }) {
  return <MediaCast actors={actors ?? emptyActors} />;
});

function formatSpecBytes(bytes?: number | null) {
  if (!bytes || !Number.isFinite(bytes) || bytes <= 0) return undefined;
  if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(1).replace(/\.0$/, "")} GB`;
  if (bytes >= 1024 ** 2) return `${Math.round(bytes / 1024 ** 2)} MB`;
  return undefined;
}

function formatSpecBitrate(bitrate?: number | null) {
  if (!bitrate || !Number.isFinite(bitrate) || bitrate <= 0) return undefined;
  if (bitrate >= 1_000_000) return `${(bitrate / 1_000_000).toFixed(1).replace(/\.0$/, "")} Mbps`;
  if (bitrate >= 1_000) return `${Math.round(bitrate / 1_000)} kbps`;
  return undefined;
}

function summarizeVideoStream(source?: MediaSource, video?: MediaStream) {
  const details = video?.details ?? {};
  const height = Number(details.Height);
  const res = Number.isFinite(height) && height > 0
    ? (height >= 2000 ? "4K" : height >= 1000 ? "1080p" : `${height}p`)
    : source?.qualityLabel;
  const codec = video?.codec ? video.codec.toUpperCase() : undefined;
  const bitDepth = Number(details.BitDepth);
  const depthText = Number.isFinite(bitDepth) && bitDepth > 0 ? `${bitDepth}bit` : undefined;
  const primary = [res, codec].filter(Boolean).join(" · ") || source?.container?.toUpperCase() || "标准视频";
  const subParts = [depthText, source?.container ? source.container.toUpperCase() : undefined].filter(Boolean);
  return { primary, sub: subParts.join(" · ") || "视频媒体轨" };
}

function summarizeAudioStreams(audios: MediaStream[]) {
  const lead = audios.find((stream) => stream.isDefault) ?? audios[0];
  if (!lead) return { primary: "默认音轨", sub: "未检测到音轨详情" };
  const details = lead.details ?? {};
  const codec = lead.codec ? lead.codec.toUpperCase() : "AUDIO";
  const channels = Number(details.Channels);
  const layout = typeof details.ChannelLayout === "string" && details.ChannelLayout.trim()
    ? details.ChannelLayout.trim()
    : channels === 8 ? "7.1" : channels === 6 ? "5.1" : channels === 2 ? "2.0" : undefined;
  const primary = [codec, layout].filter(Boolean).join(" ");
  const lang = lead.language ? languageLabel(lead.language) : undefined;
  const count = audios.length > 1 ? `共 ${audios.length} 条音轨` : undefined;
  return { primary, sub: [lang, count].filter(Boolean).join(" · ") || "主音频轨" };
}

function summarizeSubtitles(subtitles: MediaStream[], originalLanguage?: string | null) {
  if (subtitles.length > 0) {
    const langs = Array.from(new Set(
      subtitles.map((stream) => (stream.language ? languageLabel(stream.language) : "字幕")).filter(Boolean),
    )).slice(0, 3);
    const hasExternal = subtitles.some((stream) => stream.isExternal);
    return {
      primary: langs.join(" / "),
      sub: `${subtitles.length} 条字幕${hasExternal ? " · 含外挂" : ""}`,
    };
  }
  const orig = originalLanguage ? languageLabel(originalLanguage) : "原声";
  return { primary: orig, sub: "暂无内嵌字幕" };
}

export const MediaSpecStrip = memo(function MediaSpecStrip({
  item,
  source,
}: {
  item: MediaItem;
  source?: MediaSource;
}) {
  if (!source) return null;
  const streams = source.streams ?? [];
  const video = streams.find((stream) => stream.type?.toUpperCase() === "VIDEO");
  const audios = streams.filter((stream) => stream.type?.toUpperCase() === "AUDIO");
  const subtitles = streams.filter((stream) => stream.type?.toUpperCase() === "SUBTITLE");
  const videoSpec = summarizeVideoStream(source, video);
  const audioSpec = summarizeAudioStreams(audios);
  const subSpec = summarizeSubtitles(subtitles, item.originalLanguage ?? item.nfo?.originalLanguage);
  const storagePrimary = source.sourceKind === "STRM_URL" ? "STRM 直连" : "本地文件";
  const storageSub = [formatSpecBytes(source.size), formatSpecBitrate(source.bitrate)].filter(Boolean).join(" · ") || (source.container?.toUpperCase() ?? "直接播放");

  return (
    <section className="lux-detail-spec-strip-section" aria-labelledby="detail-spec-strip-heading">
      <div className="lux-section-heading">
        <div className="lux-heading-lead">
          <h2 id="detail-spec-strip-heading">媒体规格</h2>
        </div>
        <span>{streams.length ? `${streams.length} 条轨道` : storagePrimary}</span>
      </div>
      <dl className="lux-detail-spec-strip">
        <div className="lux-detail-spec-cell">
          <dt>视频轨</dt>
          <dd><strong>{videoSpec.primary}</strong><span>{videoSpec.sub}</span></dd>
        </div>
        <div className="lux-detail-spec-cell">
          <dt>音频轨</dt>
          <dd><strong>{audioSpec.primary}</strong><span>{audioSpec.sub}</span></dd>
        </div>
        <div className="lux-detail-spec-cell">
          <dt>字幕与语言</dt>
          <dd><strong>{subSpec.primary}</strong><span>{subSpec.sub}</span></dd>
        </div>
        <div className="lux-detail-spec-cell">
          <dt>存储与来源</dt>
          <dd><strong>{storagePrimary}</strong><span>{storageSub}</span></dd>
        </div>
      </dl>
    </section>
  );
});

export const MediaStillsSection = memo(function MediaStillsSection({ itemId, title }: { itemId: string; title: string }) {
  const realtimeState = useRealtimeConnectionState();
  const images = useQuery({
    queryKey: queryKeys.itemImages(itemId),
    queryFn: () => api.itemImages(itemId),
    refetchInterval: realtimeState === "connected" ? false : queryRefreshIntervals.mediaSurface,
    refetchIntervalInBackground: false,
  });
  return <MediaStills images={images.data?.images ?? []} title={title} />;
});

export const MediaNfoSection = memo(function MediaNfoSection({ item, source, collectionId }: {
  item: MediaItem;
  source?: MediaSource;
  collectionId?: string;
}) {
  const originalTitle = item.originalTitle?.trim();
  const series = useSeriesContext();
  const detailTitle = item.itemType === "SEASON" || item.itemType === "EPISODE" ? mediaTitle(series ?? item) : mediaTitle(item);
  const { addedAtLabel } = detailAddedAt(item);
  return <MediaNfoPanel
    details={item.nfo}
    itemType={item.itemType}
    collectionId={collectionId}
    originalTitle={originalTitle !== detailTitle ? originalTitle : undefined}
    productionYear={item.productionYear}
    addedAtLabel={addedAtLabel}
    mediaInfo={source ? {
      source,
      itemType: item.itemType,
      lastAirDate: item.lastAirDate,
      status: item.status ?? item.nfo?.status,
      originalLanguage: item.originalLanguage ?? item.nfo?.originalLanguage,
    } : undefined}
  />;
});
