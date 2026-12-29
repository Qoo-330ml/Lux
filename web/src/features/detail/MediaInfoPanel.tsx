import { useCallback, useEffect, useRef, useState } from "react";
import type { MediaSource, MediaStream } from "../../lib/api/types";
import { HorizontalScrollRail } from "../../components/layout/HorizontalScrollRail";
import { mediaTypeLabel, runtimeLabel } from "../../lib/media/display";

const LANGUAGE_NAMES: Record<string, string> = {
  en: "英语",
  chi: "中文",
  zho: "中文",
  eng: "英语",
  jpn: "日语",
  kor: "韩语",
  zh: "中文",
  "zh-cn": "简体中文",
  "zh-sg": "简体中文",
  "zh-hans": "简体中文",
  "zh-hk": "繁体中文",
  "zh-mo": "繁体中文",
  "zh-tw": "繁体中文",
  "zh-hant": "繁体中文",
  fre: "法语",
  fra: "法语",
  spa: "西班牙语",
  und: "未知语言",
};

const LOSSLESS_AUDIO_CODECS = new Set([
  "truehd",
  "mlp",
  "flac",
  "alac",
  "wav",
  "ape",
  "tta",
  "wv",
  "wavpack",
  "tak",
  "lpcm",
]);

export type MediaInfoPanelProps = {
  source: MediaSource;
  itemType?: string | null;
  lastAirDate?: string | null;
  status?: string | null;
  originalLanguage?: string | null;
  addedAtLabel?: string | null;
  includeMetadataRows?: boolean;
  includeOriginalLanguage?: boolean;
  includeSourceRow?: boolean;
  compactSummary?: boolean;
  collapseTechnicalDetails?: boolean;
  showHeader?: boolean;
};

export function MediaInfoPanel(props: MediaInfoPanelProps) {
  return (
    <section className="lux-media-info" aria-labelledby="media-info-heading">
      <MediaInfoContent {...props} showHeader />
    </section>
  );
}

export function MediaInfoContent({
  source,
  itemType,
  lastAirDate,
  status,
  originalLanguage,
  addedAtLabel,
  includeMetadataRows = true,
  includeOriginalLanguage = true,
  includeSourceRow = true,
  collapseTechnicalDetails = false,
  showHeader = true,
}: MediaInfoPanelProps) {
  const [showAddress, setShowAddress] = useState(false);
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const copyResetTimerRef = useRef<number | null>(null);

  const scheduleCopyReset = useCallback(() => {
    if (copyResetTimerRef.current !== null) {
      window.clearTimeout(copyResetTimerRef.current);
    }
    copyResetTimerRef.current = window.setTimeout(() => {
      copyResetTimerRef.current = null;
      setCopyState("idle");
    }, 2000);
  }, []);

  useEffect(() => () => {
    if (copyResetTimerRef.current !== null) {
      window.clearTimeout(copyResetTimerRef.current);
      copyResetTimerRef.current = null;
    }
  }, []);

  useEffect(() => {
    setCopyState("idle");
    if (copyResetTimerRef.current !== null) {
      window.clearTimeout(copyResetTimerRef.current);
      copyResetTimerRef.current = null;
    }
  }, [source.externalUrl]);

  const streams = source.streams ?? [];
  const displayUrl = source.externalUrl ? formatMediaAddressForDisplay(source.externalUrl) : undefined;
  const compactSummaryValues = [
    mediaTypeLabel(itemType),
    includeSourceRow ? (source.sourceKind === "STRM_URL" ? "STRM 网络媒体" : "本地媒体文件") : undefined,
    source.qualityLabel || source.editionName || undefined,
    addedAtLabel,
  ].filter((value): value is string => Boolean(value));

  const handleCopyUrl = async () => {
    if (!source.externalUrl) return;
    let ok = false;
    if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
      try {
        await navigator.clipboard.writeText(source.externalUrl);
        ok = true;
      } catch {
        ok = false;
      }
    }
    if (!ok) {
      ok = fallbackCopyText(source.externalUrl);
    }
    setCopyState(ok ? "copied" : "failed");
    scheduleCopyReset();
  };

  return (
    <div className="lux-media-info-body">
      {showHeader ? (
        <div className="lux-media-info-header">
          <div className="lux-media-info-header-lead">
            <div className="lux-media-nfo-media-heading">
              <h3 id="media-file-heading">媒体文件</h3>
            </div>
            <span className="lux-section-heading-sub">MEDIA FILES</span>
            {compactSummaryValues.length || (includeMetadataRows && (lastAirDate || status || (includeOriginalLanguage && originalLanguage))) ? (
              <div id="media-source-pill" className="lux-media-file-summary is-compact">
                {compactSummaryValues.map((value, index) => (
                  <span key={`${value}-${index}`}>{value}</span>
                ))}
                {includeMetadataRows ? (
                  <>
                    <InfoRow label="最后播出" value={lastAirDate ?? undefined} />
                    <InfoRow label="状态" value={status ?? undefined} />
                    {includeOriginalLanguage ? <InfoRow label="原始语言" value={originalLanguage ? languageLabel(originalLanguage) : undefined} /> : null}
                  </>
                ) : null}
              </div>
            ) : null}
          </div>
          <span id="media-stream-count-badge" className="lux-media-info-stream-count">
            {streams.length ? `${streams.length} 条媒体轨` : "暂无轨道信息"}
          </span>
        </div>
      ) : null}

      {/* Quick Specs & File Facts Ribbon */}
      <div className="lux-surface-panel lux-media-file-facts">
        <div className="lux-media-file-facts-summary">
          <div className="lux-media-file-facts-list">
            {source.container ? (
              <span id="fact-container" className="lux-media-file-fact-container">
                {source.container.toUpperCase()}
              </span>
            ) : null}
            {formatBytes(source.size) ? (
              <>
                <span id="fact-size" className="lux-media-file-fact-value">{formatBytes(source.size)}</span>
                <span className="lux-media-file-fact-sep">·</span>
              </>
            ) : null}
            {formatBitrate(source.bitrate) ? (
              <>
                <span id="fact-bitrate" className="lux-media-file-fact-value">{formatBitrate(source.bitrate)}</span>
                <span className="lux-media-file-fact-sep">·</span>
              </>
            ) : null}
            {runtimeLabel(source.durationTicks) ? (
              <>
                <span id="fact-runtime" className="lux-media-file-fact-value">{runtimeLabel(source.durationTicks)}</span>
                <span className="lux-media-file-fact-sep">·</span>
              </>
            ) : null}
            {source.sourceKind ? (
              <span id="fact-source-kind" className="lux-media-file-fact-value">
                {source.sourceKind === "STRM_URL" ? "STRM 远程播放源" : "本地媒体文件"}
              </span>
            ) : null}
          </div>
          {source.externalUrl && !collapseTechnicalDetails ? (
            <button
              type="button"
              onClick={() => setShowAddress((prev) => !prev)}
              aria-expanded={showAddress}
              aria-controls="media-url-drawer"
              className="lux-media-details-toggle"
            >
              <span>媒体源地址与技术详情</span>
              <span id="url-drawer-chevron" className="lux-media-details-chevron">
                {showAddress ? "▲" : "▼"}
              </span>
            </button>
          ) : null}
        </div>

        {source.externalUrl && !collapseTechnicalDetails ? (
          <div
            id="media-url-drawer"
            hidden={!showAddress}
            className="lux-media-address-row"
          >
            <code
              id="media-url-display"
              className="lux-media-address-value"
            >
              {displayUrl}
            </code>
            <button
              type="button"
              onClick={() => void handleCopyUrl()}
              className="lux-media-address-copy"
            >
              {copyState === "copied" ? "已复制" : copyState === "failed" ? "复制失败" : "复制地址"}
            </button>
          </div>
        ) : null}
      </div>

      {/* Optional native disclosure variant for compact embedding contexts. */}
      {source.externalUrl && collapseTechnicalDetails ? (
        <details className="lux-media-info-address">
          <summary>媒体地址</summary>
          <code>{displayUrl}</code>
        </details>
      ) : null}

      {/* LUX NATIVE HORIZONTAL SCROLL RAIL (精修版横向排列) */}
      {streams.length ? (
        <div className="lux-media-stream-rail-wrap">
          <HorizontalScrollRail className="lux-media-stream-rail" ariaLabel="媒体轨道">
            <div id="lux-stream-rail" className="lux-media-stream-grid">
              {streams.map((stream, idx) => (
                <MediaStreamCard
                  key={`${stream.type ?? "stream"}-${stream.index}`}
                  stream={stream}
                  index={idx}
                  sourceBitrate={source.bitrate}
                />
              ))}
            </div>
          </HorizontalScrollRail>
        </div>
      ) : null}
    </div>
  );
}

function MediaStreamCard({
  stream,
  index,
  sourceBitrate,
}: {
  stream: MediaStream;
  index: number;
  sourceBitrate?: number | null;
}) {
  const kind = stream.type?.toUpperCase() ?? "UNKNOWN";
  const typeLabel = streamTypeLabel(kind);
  const title = stream.title || streamLabel(stream, kind);
  const rows = streamDetailRows(stream, kind, sourceBitrate, index);
  const language = stream.language ? languageLabel(stream.language) : undefined;
  const codec = stream.codec ? codecLabel(stream.codec, stream) : undefined;

  const badges: Array<{ label: string; accent?: boolean }> = [];
  if (codec) badges.push({ label: codec });
  if (language) badges.push({ label: kind === "SUBTITLE" ? `${language}字幕` : language });
  if (stream.isDefault) badges.push({ label: "默认", accent: true });
  if (stream.isForced) badges.push({ label: "强制", accent: true });
  if (stream.isExternal) badges.push({ label: "外挂" });

  return (
    <article className="lux-media-stream-card" aria-label={`${typeLabel}轨道 ${index + 1}`}>
      {/* Card Top: Heading & Badges */}
      <div className="lux-media-stream-heading">
        <div className="lux-media-stream-heading-top">
          <span className="lux-media-stream-type">
            {typeLabel}
          </span>
          <span className="lux-media-stream-index">
            #{index + 1}
          </span>
        </div>

        <h3 title={title}>
          {title}
        </h3>

        <div className="lux-media-stream-badges">
          {badges.map((b) => (
            <span
              key={b.label}
              className={`lux-badge-pill lux-media-stream-badge ${b.accent ? "lux-badge-accent is-default" : ""}`}
            >
              {b.label}
            </span>
          ))}
        </div>
      </div>

      {/* Card Bottom: Balanced Key-Value Rows */}
      {rows.length ? (
        <div className="lux-media-stream-details">
          {rows.map(([label, value]) => (
            <div key={label} className="lux-media-nfo-row">
              <span>{label}</span>
              <strong>{value}</strong>
            </div>
          ))}
        </div>
      ) : null}
    </article>
  );
}

function streamDetailRows(
  stream: MediaStream,
  kind: string,
  sourceBitrate?: number | null,
  index?: number,
): Array<[string, string]> {
  const details = stream.details ?? {};
  const rows: Array<[string, string]> = [];
  const add = (label: string, value: string | undefined) => {
    if (value) rows.push([label, value]);
  };

  if (kind === "VIDEO") {
    const width = numberValue(details.Width);
    const height = numberValue(details.Height);
    add("分辨率", width && height ? `${width} × ${height}` : undefined);
    add("画幅比例", formatAspectRatio(details.AspectRatio));
    add("帧率", formatFrameRate(details.RealFrameRate ?? details.AverageFrameRate));
    add("码率", formatBitrate(details.BitRate ?? sourceBitrate));
    add("配置", textValue(details.Profile));
    add("等级", formatCodecLevel(details.Level));
    add("色深", withUnit(details.BitDepth, "bit"));
    add("像素格式", textValue(details.PixelFormat));
    add("色域", textValue(details.ColorSpace ?? details.ColorRange));
    add("色彩转换", textValue(details.ColorTransfer));
    add("色彩基元", textValue(details.ColorPrimaries));
  }
  if (kind === "AUDIO") {
    add("布局", channelLayout(details.ChannelLayout, details.Channels));
    add("声道", withUnit(details.Channels, "ch"));
    add("采样率", formatSampleRate(details.SampleRate));
    add("配置", textValue(details.Profile));
    add("码率", formatBitrate(details.BitRate));
    const audioLang = stream.language ? (
      isChineseLanguage(stream.language)
        ? "中文 (Chinese)"
        : languageLabel(stream.language)
    ) : undefined;
    add("语言", audioLang);
    if (isLosslessAudio(stream)) {
      add("音质", "无损高清");
    }
  }
  if (kind === "SUBTITLE") {
    add("格式", stream.codec ? (codecLabel(stream.codec, stream) === "PGSSUB" ? "图形位图 (PGS)" : codecLabel(stream.codec, stream)) : undefined);
    const subLang = stream.language ? subtitleLanguageLabel(stream) : undefined;
    add("语言", subLang);
    if (stream.language) {
      add("语言代码", stream.language === "chi" ? "chi / zho" : stream.language);
    }
    add("来源", stream.isExternal ? "同目录外挂" : "内嵌字幕轨");
    if (index !== undefined) {
      add("轨道序号", `#${index + 1}`);
    }
    add("默认", stream.isDefault ? "是" : "否");
    add("强制字幕", stream.isForced ? "是" : "否");
  }
  return rows;
}

function streamLabel(stream: MediaStream, kind: string) {
  return `${streamTypeLabel(kind)}轨道 ${stream.index + 1}`;
}

function streamTypeLabel(type: string) {
  switch (type) {
    case "VIDEO": return "视频";
    case "AUDIO": return "音频";
    case "SUBTITLE": return "字幕";
    default: return "媒体";
  }
}

export function languageLabel(language: string) {
  const normalized = language.trim().toLowerCase().replace(/_/g, "-");
  return LANGUAGE_NAMES[normalized] ?? language;
}

function isChineseLanguage(language: string) {
  const normalized = language.trim().toLowerCase().replace(/_/g, "-");
  return normalized === "zh" || normalized.startsWith("zh-") || normalized === "chi" || normalized === "zho";
}

function chineseScriptVariant(language?: string | null, title?: string | null): "simplified" | "traditional" | undefined {
  const normalized = language?.trim().toLowerCase().replace(/_/g, "-") ?? "";
  if (normalized === "zh-tw" || normalized === "zh-hk" || normalized === "zh-mo" || normalized.includes("hant")) {
    return "traditional";
  }
  if (normalized === "zh-cn" || normalized === "zh-sg" || normalized.includes("hans")) {
    return "simplified";
  }
  const hint = title?.toLowerCase() ?? "";
  if (/繁体|繁體|正體|\btraditional\b|\bcht\b|\bhant\b/.test(hint)) {
    return "traditional";
  }
  if (/简体|簡體|\bsimplified\b|\bchs\b|\bhans\b/.test(hint)) {
    return "simplified";
  }
  return undefined;
}

function subtitleLanguageLabel(stream: MediaStream): string {
  const lang = stream.language ?? "";
  if (isChineseLanguage(lang)) {
    const variant = chineseScriptVariant(lang, stream.title);
    if (variant === "traditional") return "中文 (繁体)";
    if (variant === "simplified") return "中文 (简体)";
    return "中文";
  }
  if (lang.trim().toLowerCase().startsWith("en")) {
    return "英语 (English)";
  }
  return languageLabel(lang);
}

function isLosslessAudio(stream: MediaStream): boolean {
  const codec = stream.codec?.trim().toLowerCase() ?? "";
  if (LOSSLESS_AUDIO_CODECS.has(codec) || codec.startsWith("pcm")) return true;
  const profile = textValue(stream.details?.Profile)?.toLowerCase() ?? "";
  const title = stream.title?.toLowerCase() ?? "";
  const combined = `${codec} ${profile} ${title}`;
  if (codec === "dts" || codec === "dca" || codec.includes("dts")) {
    return /dts[\s_-]*hd[\s_-]*(?:ma|master)|master\s+audio|dts\s*:\s*x|\bdtsx\b/.test(combined);
  }
  return false;
}

function codecLabel(codec: string, stream?: MediaStream) {
  const normalized = codec.trim().toLowerCase();
  if (normalized === "h264" || normalized === "avc") return "H264";
  if (normalized === "hevc" || normalized === "h265") return "HEVC";
  if (normalized === "subrip") return "SubRip";
  if (normalized === "hdmv_pgs_subtitle" || normalized === "pgssub") return "PGSSUB";
  if (normalized === "truehd") return "TrueHD";
  if (normalized === "dts" || normalized === "dca" || normalized.includes("dts")) {
    const profile = textValue(stream?.details?.Profile)?.toLowerCase() ?? "";
    const title = stream?.title?.toLowerCase() ?? "";
    const combined = `${normalized} ${profile} ${title}`;
    if (/dts\s*:\s*x|\bdtsx\b/.test(combined)) return "DTS:X";
    if (/dts[\s_-]*hd[\s_-]*(?:ma|master)|master\s+audio/.test(combined)) return "DTS-HD MA";
    if (/dts[\s_-]*hd[\s_-]*hra|high\s+resolution/.test(combined)) return "DTS-HD HRA";
    if (/dts[\s_-]*hd|dtshd/.test(combined)) return "DTS-HD";
    return "DTS";
  }
  return codec.toUpperCase();
}

function fallbackCopyText(text: string): boolean {
  if (typeof document === "undefined" || typeof document.execCommand !== "function") return false;
  const textarea = document.createElement("textarea");
  textarea.value = text;
  textarea.setAttribute("readonly", "");
  textarea.style.position = "fixed";
  textarea.style.top = "-9999px";
  textarea.style.opacity = "0";
  document.body.appendChild(textarea);
  try {
    textarea.focus();
    textarea.select();
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    textarea.remove();
  }
}

function textValue(value: unknown) {
  return typeof value === "string" || typeof value === "number" ? String(value) : undefined;
}

function numberValue(value: unknown) {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string" && value.trim() && Number.isFinite(Number(value))) return Number(value);
  return undefined;
}

function withUnit(value: unknown, unit: string) {
  const number = numberValue(value);
  return number === undefined ? undefined : `${number} ${unit}`;
}

function formatFrameRate(value: unknown) {
  const number = ratioValue(value) ?? numberValue(value);
  return number === undefined ? undefined : `${number} fps`;
}

function formatAspectRatio(value: unknown) {
  const text = textValue(value);
  if (!text) return undefined;
  const match = text.trim().match(/^(\d+(?:\.\d+)?)\s*:\s*(\d+(?:\.\d+)?)$/);
  if (!match) return text;
  const w = Number(match[1]);
  const h = Number(match[2]);
  if (!w || !h || !Number.isFinite(w) || !Number.isFinite(h)) return text;
  if (text === "16:9" || text === "4:3") return text;
  const ratio = (w / h).toFixed(2).replace(/\.00$/, "");
  if (ratio === "2.55" || ratio === "2.40" || ratio === "2.35") {
    return `${ratio}:1 (超宽银幕)`;
  }
  return `${ratio}:1`;
}

function formatCodecLevel(value: unknown) {
  const text = textValue(value);
  if (!text) return undefined;
  const num = Number(text);
  if (Number.isFinite(num) && num >= 10 && num <= 70 && !text.includes(".")) {
    return (num / 10).toFixed(1).replace(/\.0$/, "");
  }
  return text;
}

function ratioValue(value: unknown) {
  if (typeof value !== "string") return undefined;
  const match = value.trim().match(/^(\d+(?:\.\d+)?)\s*\/\s*(\d+(?:\.\d+)?)$/);
  if (!match) return undefined;
  const numerator = Number(match[1]);
  const denominator = Number(match[2]);
  if (!Number.isFinite(numerator) || !Number.isFinite(denominator) || denominator === 0) return undefined;
  return Number(stripTrailingZeros(numerator / denominator));
}

function channelLayout(layout: unknown, channels: unknown) {
  const text = textValue(layout);
  if (text) {
    if (text === "5.1") return "5.1 环绕声";
    if (text === "7.1") return "7.1 环绕声";
    return text;
  }
  const count = numberValue(channels);
  if (count === undefined) return undefined;
  const knownLayouts: Record<number, string> = {
    1: "1.0",
    2: "2.0",
    3: "2.1",
    4: "4.0",
    5: "5.0",
    6: "5.1 环绕声",
    7: "6.1 环绕声",
    8: "7.1 环绕声",
  };
  return knownLayouts[count] ?? `${count} ch`;
}

function formatSampleRate(value: unknown) {
  const number = numberValue(value);
  return number === undefined ? undefined : `${stripTrailingZeros(number / 1000)} kHz`;
}

function formatBitrate(value: unknown) {
  const number = numberValue(value);
  if (number === undefined) return undefined;
  if (number >= 1_000_000) return `${stripTrailingZeros(number / 1_000_000)} Mbps`;
  if (number >= 1_000) return `${stripTrailingZeros(number / 1_000)} kbps`;
  return `${number} bps`;
}

function formatBytes(value: number | null | undefined) {
  if (!value || value < 0) return undefined;
  if (value >= 1024 ** 3) return `${stripTrailingZeros(value / 1024 ** 3)} GB`;
  if (value >= 1024 ** 2) return `${stripTrailingZeros(value / 1024 ** 2)} MB`;
  if (value >= 1024) return `${stripTrailingZeros(value / 1024)} KB`;
  return `${value} B`;
}

function stripTrailingZeros(value: number) {
  return value.toFixed(2).replace(/(\.\d*?)0+$/, "$1").replace(/\.$/, "");
}

function InfoRow({ label, value }: { label: string; value?: string }) {
  if (!value) return null;
  return <span className="lux-media-nfo-row lux-media-file-summary-meta"><span>{label}</span><strong>{value}</strong></span>;
}

function safeDecodeURIComponent(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

function formatMediaAddressForDisplay(rawUrl: string): string {
  const queryIndex = rawUrl.indexOf("?");
  if (queryIndex === -1) {
    return safeDecodeURIComponent(rawUrl);
  }

  const base = safeDecodeURIComponent(rawUrl.slice(0, queryIndex));
  const afterQuery = rawUrl.slice(queryIndex + 1);
  const hashIndex = afterQuery.indexOf("#");
  const query = hashIndex === -1 ? afterQuery : afterQuery.slice(0, hashIndex);
  const hash = hashIndex === -1 ? "" : afterQuery.slice(hashIndex);

  const decodedQuery = query
    .split("&")
    .map((part) => {
      const eqIndex = part.indexOf("=");
      if (eqIndex === -1) {
        return part;
      }
      const key = part.slice(0, eqIndex);
      const value = part.slice(eqIndex + 1);
      if (safeDecodeURIComponent(key).toLowerCase() === "path") {
        return `${key}=${safeDecodeURIComponent(value)}`;
      }
      return part;
    })
    .join("&");

  return `${base}?${decodedQuery}${hash}`;
}
