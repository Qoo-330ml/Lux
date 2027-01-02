import { Monitor, Pause, Play } from "lucide-react";
import { Link } from "react-router-dom";
import type { CSSProperties } from "react";
import type { AdminPlaybackSession } from "../../lib/api/types";
import { formatBitrate as formatMediaBitrate } from "../../lib/format/media";

export function AdminDashboardNowPlaying({ sessions }: { sessions: AdminPlaybackSession[] }) {
  if (sessions.length === 0) {
    return (
      <div className="lux-admin-dashboard-empty" role="status">
        <Monitor size={20} />
        <div>
          <strong>当前没有正在播放</strong>
          <span>当有账户开始播放时，会在这里看到实时会话。</span>
        </div>
      </div>
    );
  }

  return (
    <div className="lux-inset-group lux-now-playing-list">
      {sessions.map((session) => (
        <NowPlayingRow key={session.id} session={session} />
      ))}
    </div>
  );
}

function NowPlayingRow({ session }: { session: AdminPlaybackSession }) {
  const duration = session.durationTicks ?? 0;
  const percent = duration > 0 ? Math.min(100, Math.round((session.positionTicks / duration) * 100)) : 0;
  const source = session.source;
  const isEpisode = session.itemType === "EPISODE";
  const seriesTitle = session.seriesTitle?.trim();
  const cardTitle = isEpisode && seriesTitle ? seriesTitle : session.title;
  const subtitle = isEpisode
    ? [episodeLabel(session), seriesTitle ? session.title : undefined].filter(Boolean).join(" · ")
    : session.productionYear
      ? String(session.productionYear)
      : undefined;
  const detailItemId = isEpisode ? session.seriesId || session.itemId : session.itemId;
  const posterUrl = session.posterAvailable && session.posterItemId
    ? `/api/v1/items/${encodeURIComponent(session.posterItemId)}/images/poster`
    : undefined;

  const playMethod = playMethodLabel(session.playMethod);
  const playDetail = playMethodDetail(session);
  const isDirect = session.playMethod === "DirectPlay" || session.playMethod === "DirectStream";
  const isTranscode = session.playMethod === "Transcode";

  const clientLabel = [session.client, session.clientVersion ? `v${session.clientVersion}` : undefined]
    .filter(Boolean)
    .join(" ");
  const videoText = formatTrackSummary(videoLabel(session), videoDetail(session));
  const audioText = formatTrackSummary(audioLabel(session), audioDetail(session));
  const sourceText = formatTrackSummary(source?.qualityLabel ?? undefined, sourceDetail(source));
  const locationText = [session.remoteIpLocation?.location, locationDetail(session.remoteIpLocation)]
    .filter(Boolean)
    .join(" · ");

  const metaItems = [
    session.userName || "未知账户",
    session.deviceName || undefined,
    clientLabel || undefined,
    sourceText,
    videoText ? `视频 ${videoText}` : undefined,
    audioText ? `音频 ${audioText}` : undefined,
  ].filter((part): part is string => Boolean(part));

  return (
    <article className="lux-inset-row lux-now-playing-row">
      <div className="lux-now-playing-thumb">
        {posterUrl ? (
          <img src={posterUrl} alt={`${cardTitle} 海报`} width={66} height={98} loading="lazy" decoding="async" />
        ) : (
          <span aria-hidden="true"><Monitor size={22} /></span>
        )}
        <span
          className={`lux-now-playing-thumb-dot${session.isPaused ? " is-paused" : ""}`}
          title={session.isPaused ? "已暂停" : "正在播放"}
          aria-label={session.isPaused ? "已暂停" : "正在播放"}
        >
          {session.isPaused ? <Pause size={10} /> : <Play size={10} fill="currentColor" />}
        </span>
      </div>

      <div className="lux-now-playing-main">
        <div className="lux-now-playing-row-head">
          <div className="lux-now-playing-title-wrap">
            <Link className="lux-now-playing-title" to={`/items/${encodeURIComponent(detailItemId)}`}>
              {cardTitle}
            </Link>
            {subtitle ? <span className="lux-now-playing-sub-inline">{subtitle}</span> : null}
          </div>
          <div className="lux-now-playing-pills">
            {session.isPaused ? (
              <span className="lux-status-pill is-paused">已暂停</span>
            ) : null}
            {playMethod ? (
              <span
                className={`lux-status-pill${isDirect ? " is-direct" : isTranscode ? " is-transcode" : ""}`}
              >
                <i aria-hidden="true" />
                {playMethod}
                {playDetail ? ` · ${playDetail}` : ""}
              </span>
            ) : null}
          </div>
        </div>

        <div className="lux-now-playing-meta">
          {metaItems.map((item, idx) => (
            <span key={`${idx}-${item}`} className={idx === 0 ? "lux-now-playing-user" : undefined}>
              {idx > 0 ? "· " : ""}
              {item}
            </span>
          ))}
          {session.remoteIp ? (
            <span className="lux-now-playing-net" aria-label="IP 地址">
              · {session.remoteIp}
            </span>
          ) : null}
          {locationText ? (
            <span className="lux-now-playing-net" aria-label="IP 归属地">
              · {locationText}
            </span>
          ) : null}
        </div>

        <div className="lux-now-playing-progress-row">
          <span className="lux-now-playing-time">
            {formatDuration(session.positionTicks)} / {formatDuration(duration)}
          </span>
          <div
            className="lux-now-playing-progress"
            aria-label={`已播放 ${percent}%`}
            role="progressbar"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={percent}
          >
            <span style={{ "--lux-progress": `${percent}%` } as CSSProperties} />
          </div>
          <strong className="lux-now-playing-percent">{percent}%</strong>
        </div>
      </div>
    </article>
  );
}

function formatTrackSummary(primary?: string, detail?: string) {
  if (!primary && !detail) return undefined;
  if (primary && detail) return `${primary} (${detail})`;
  return primary || detail;
}

function locationDetail(location: AdminPlaybackSession["remoteIpLocation"]) {
  if (!location) return undefined;
  return [location.district, location.street, location.isp].filter(Boolean).join(" · ") || undefined;
}

function episodeLabel(session: AdminPlaybackSession) {
  const season = session.parentIndexNumber == null ? "" : `S${String(session.parentIndexNumber).padStart(2, "0")}`;
  const episode = session.indexNumber == null ? "" : `E${String(session.indexNumber).padStart(2, "0")}`;
  return season && episode ? `${season}${episode}` : season || episode || "单集";
}

function playMethodLabel(playMethod: AdminPlaybackSession["playMethod"]) {
  if (playMethod === "DirectPlay") return "直连播放";
  if (playMethod === "DirectStream") return "直流播放";
  if (playMethod === "Transcode") return "转码播放";
  return undefined;
}

function playMethodDetail(session: AdminPlaybackSession) {
  if (session.playMethod !== "Transcode" && session.playMethod !== "DirectStream") return undefined;
  const tier = session.serverTier == null ? undefined : serverTierLabel(session.serverTier);
  const container = session.output?.container?.toUpperCase();
  return ["服务端 HLS", tier, container].filter(Boolean).join(" · ") || undefined;
}

function serverTierLabel(tier: number) {
  if (tier === 1) return "封装转换";
  if (tier === 2) return "音频转码";
  if (tier === 3) return "硬件转码";
  if (tier === 4) return "软件转码";
  return undefined;
}

function videoLabel(session: AdminPlaybackSession) {
  return formatCodec(session.output?.videoCodec || session.source?.video?.codec);
}

function audioLabel(session: AdminPlaybackSession) {
  const source = session.source;
  const codec = formatCodec(session.output?.audioCodec || source?.audio?.codec);
  if (!codec) return undefined;
  return [codec, source?.audio?.language].filter(Boolean).join(" · ");
}

function videoDetail(session: AdminPlaybackSession) {
  const output = session.output;
  const source = session.source?.video;
  const original = source?.codec && output?.videoCodec && source.codec.toLowerCase() !== output.videoCodec.toLowerCase()
    ? `原始 ${formatCodec(source.codec)}`
    : undefined;
  return [original, source?.title, output?.videoBitrate ? formatTrackBitrate(output.videoBitrate) : undefined]
    .filter(Boolean)
    .join(" · ") || undefined;
}

function audioDetail(session: AdminPlaybackSession) {
  const output = session.output;
  const source = session.source?.audio;
  const original = source?.codec && output?.audioCodec && source.codec.toLowerCase() !== output.audioCodec.toLowerCase()
    ? `原始 ${formatCodec(source.codec)}`
    : undefined;
  return [original, source?.title, output?.audioBitrate ? formatTrackBitrate(output.audioBitrate) : undefined]
    .filter(Boolean)
    .join(" · ") || undefined;
}

function formatTrackBitrate(bitsPerSecond: number) {
  return formatMediaBitrate(bitsPerSecond) ?? formatBitrate(bitsPerSecond);
}

function formatCodec(codec: string | null | undefined) {
  if (!codec) return undefined;
  const normalized = codec.trim().toLowerCase();
  if (normalized === "h264" || normalized === "avc") return "H.264";
  if (normalized === "hevc" || normalized === "h265") return "HEVC";
  if (normalized === "aac") return "AAC";
  return codec.toUpperCase();
}

function sourceDetail(source: AdminPlaybackSession["source"]) {
  if (!source) return undefined;
  return [source.container?.toUpperCase(), source.bitrate ? formatBitrate(source.bitrate) : undefined]
    .filter(Boolean)
    .join(" · ") || source.editionName || undefined;
}

function formatBitrate(bitsPerSecond: number) {
  const megabits = bitsPerSecond / 1_000_000;
  return `${megabits >= 10 ? Math.round(megabits) : megabits.toFixed(1)} Mbps`;
}

function formatDuration(ticks: number) {
  if (!ticks) return "00:00";
  const seconds = Math.max(0, Math.round(ticks / 10_000_000));
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor((seconds % 3600) / 60).toString().padStart(2, "0");
  const remaining = (seconds % 60).toString().padStart(2, "0");
  return hours ? `${hours}:${minutes}:${remaining}` : `${minutes}:${remaining}`;
}
