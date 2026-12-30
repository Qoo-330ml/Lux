import {
  ArrowRightLeft,
  Bell,
  BellRing,
  Captions,
  Clapperboard,
  Compass,
  Download,
  Film,
  Globe,
  HardDrive,
  Image,
  Link2,
  Mail,
  Plug,
  Puzzle,
  Search,
  Send,
  Sparkles,
  Tv,
  Webhook,
  Workflow,
  Wrench,
} from "lucide-react";
import { useState, type ReactNode } from "react";
import type { AdminHexPluginPackage, AdminPlugin } from "../../../lib/api/types";

export type PluginIconTone =
  | "teal"
  | "emerald"
  | "sky"
  | "blue"
  | "indigo"
  | "violet"
  | "cyan"
  | "amber"
  | "rose"
  | "crimson"
  | "slate";

export type PluginIconFrame = "full" | "padded";

export type ResolvedPluginIconSpec = {
  /** Stable identifier for styling/testing (e.g. "custom", "tmdb", "115", "category:scraper"). */
  key: string;
  /** Optional same-origin image URL (plugin-provided icon or bundled /source-icons asset). */
  imageUrl?: string;
  /** Image framing mode when `imageUrl` is rendered. */
  frame: PluginIconFrame;
  /** Visual color tone for the icon tile when displaying a vector mark or padded asset. */
  tone: PluginIconTone;
  /** Whether `imageUrl` came directly from the plugin manifest / API rather than built-in mapping. */
  isCustomImage: boolean;
};

/**
 * Validates and normalizes an icon URL so it can be rendered safely under Lux's CSP (`img-src 'self'`).
 * Only same-origin `/` paths without protocol-relative `//`, traversal segments, or control chars are accepted.
 */
export function normalizeSafePluginIconUrl(raw?: string | null): string | null {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > 512) return null;
  if (/[\u0000-\u001f\u007f\s]/.test(trimmed)) return null;
  if (!trimmed.startsWith("/") || trimmed.startsWith("//") || trimmed.includes("\\")) {
    return null;
  }
  const pathPart = trimmed.split("?")[0] ?? trimmed;
  if (pathPart.split("/").some((segment) => segment === "..")) {
    return null;
  }
  if (trimmed.startsWith("/api/plugins/")) {
    return `/api/hex/plugins/${trimmed.slice("/api/plugins/".length)}`;
  }
  return trimmed;
}

function monogramMark(text: string, fontSize = 10.5): ReactNode {
  return (
    <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
      <rect x="2.5" y="4.5" width="19" height="15" rx="4.2" stroke="currentColor" strokeWidth="1.65" opacity="0.9" />
      <text
        x="12"
        y="15.2"
        textAnchor="middle"
        fill="currentColor"
        fontSize={fontSize}
        fontWeight="750"
        fontFamily="ui-sans-serif, system-ui, -apple-system, sans-serif"
        letterSpacing="-0.03em"
      >
        {text}
      </text>
    </svg>
  );
}

function cloudMonogramMark(label: string, fontSize = 7.4): ReactNode {
  return (
    <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
      <path
        d="M6.8 18.2h10.8a4 4 0 0 0 .8-7.92A5.5 5.5 0 0 0 7.7 8.4a4.2 4.2 0 0 0-.9 9.8Z"
        stroke="currentColor"
        strokeWidth="1.65"
        strokeLinejoin="round"
      />
      <text
        x="12.2"
        y="15.5"
        textAnchor="middle"
        fill="currentColor"
        fontSize={fontSize}
        fontWeight="780"
        fontFamily="ui-sans-serif, system-ui, -apple-system, sans-serif"
        letterSpacing="-0.04em"
      >
        {label}
      </text>
    </svg>
  );
}

function renderBuiltInVector(key: string): ReactNode {
  switch (key) {
    case "tmdb":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <rect x="2.5" y="4" width="19" height="16" rx="4" stroke="currentColor" strokeWidth="1.65" />
          <path d="M5.8 9.2h4.4M8 9.2v5.8" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
          <path d="M12.5 15V9.3l2.4 3.4 2.4-3.4V15" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      );
    case "douban":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <path d="M5.5 6.2h13" stroke="currentColor" strokeWidth="1.85" strokeLinecap="round" />
          <rect x="6.8" y="9.2" width="10.4" height="5.2" rx="1.6" stroke="currentColor" strokeWidth="1.75" />
          <path d="M8.8 14.6l-1 3.2M15.2 14.6l1 3.2M4.8 18.2h14.4" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
        </svg>
      );
    case "trakt":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <circle cx="12" cy="12" r="8.8" stroke="currentColor" strokeWidth="1.7" />
          <path d="M8.2 12.2l2.5 2.5 5.4-5.4" stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" strokeLinejoin="round" />
          <path d="M12 6.8l3.5 3.5" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" opacity="0.55" />
        </svg>
      );
    case "strm-media-info":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <rect x="3" y="4.5" width="18" height="15" rx="3.2" stroke="currentColor" strokeWidth="1.65" />
          <path d="M7.5 14.5v-3M10.5 14.5V9.2M13.5 14.5v-4.2M16.5 14.5v-2" stroke="currentColor" strokeWidth="1.85" strokeLinecap="round" />
        </svg>
      );
    case "intro-outro":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <path d="M5 7.2l6.2 4.8L5 16.8V7.2Z" stroke="currentColor" strokeWidth="1.7" strokeLinejoin="round" />
          <path d="M12.5 7.2l6.2 4.8-6.2 4.8V7.2Z" stroke="currentColor" strokeWidth="1.7" strokeLinejoin="round" />
          <path d="M19.5 7v10" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
        </svg>
      );
    case "chapter-source":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <path d="M4 12h16" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
          <circle cx="7.5" cy="12" r="2.1" fill="currentColor" />
          <circle cx="15.5" cy="12" r="2.1" fill="currentColor" />
          <path d="M7.5 6.2v3.3M15.5 14.5v3.3" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" />
        </svg>
      );
    case "danmaku":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <rect x="3" y="4.5" width="18" height="15" rx="3.2" stroke="currentColor" strokeWidth="1.65" />
          <path d="M6.2 9h6.2M14.8 9h3M7.8 12.2h8.4M6.2 15.4h4.2M12.8 15.4h5" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" />
        </svg>
      );
    case "ip-location":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <path d="M12 20.2s5.8-4.7 5.8-9.7a5.8 5.8 0 1 0-11.6 0c0 5 5.8 9.7 5.8 9.7Z" stroke="currentColor" strokeWidth="1.7" strokeLinejoin="round" />
          <circle cx="12" cy="10.5" r="2.1" stroke="currentColor" strokeWidth="1.65" />
        </svg>
      );
    case "emby-migration":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <path d="M12 3.2l8.2 8.2-8.2 8.2-8.2-8.2L12 3.2Z" stroke="currentColor" strokeWidth="1.65" strokeLinejoin="round" />
          <path d="M10.2 8.8l5 3.2-5 3.2V8.8Z" fill="currentColor" />
        </svg>
      );
    case "login-background":
      return <Image size={20} strokeWidth={1.85} />;
    case "notify-telegram":
      return <Send size={19} strokeWidth={1.85} />;
    case "notify-bark":
    case "notify-push":
      return <BellRing size={20} strokeWidth={1.85} />;
    case "notify-wecom":
    case "notify-dingtalk":
    case "notify-feishu":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <path d="M5.2 6.5h13.6a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H10l-4.2 3v-3H5.2a2 2 0 0 1-2-2v-7a2 2 0 0 1 2-2Z" stroke="currentColor" strokeWidth="1.7" strokeLinejoin="round" />
          <circle cx="9" cy="12" r="1.15" fill="currentColor" />
          <circle cx="12.2" cy="12" r="1.15" fill="currentColor" />
          <circle cx="15.4" cy="12" r="1.15" fill="currentColor" />
        </svg>
      );
    case "notify-email":
      return <Mail size={20} strokeWidth={1.85} />;
    case "notify-webhook":
      return <Webhook size={20} strokeWidth={1.85} />;
    case "subtitle":
      return <Captions size={20} strokeWidth={1.85} />;
    case "strm-resolver":
      return <Link2 size={20} strokeWidth={1.85} />;
    // HexGate built-in bespoke vectors
    case "hex:115":
      return cloudMonogramMark("115", 7.3);
    case "hex:123pan":
      return cloudMonogramMark("123", 7.3);
    case "hex:cloud189":
      return cloudMonogramMark("189", 7.3);
    case "hex:alipan":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <path
            d="M12 4.4 4.4 17.6a1.4 1.4 0 0 0 1.2 2.1h12.8a1.4 1.4 0 0 0 1.2-2.1L12 4.4Z"
            stroke="currentColor"
            strokeWidth="1.7"
            strokeLinejoin="round"
          />
          <path d="M9.4 15.2 12 10.6l2.6 4.6" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      );
    case "hex:guangyapan":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <circle cx="12" cy="12" r="7.5" stroke="currentColor" strokeWidth="1.7" />
          <path d="M12 7.5v9M7.5 12h9" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" />
          <circle cx="12" cy="12" r="2.2" fill="currentColor" />
        </svg>
      );
    case "hex:webdav":
      return monogramMark("DAV", 8.2);
    case "hex:openlist":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <rect x="4" y="4.8" width="16" height="4.2" rx="1.6" stroke="currentColor" strokeWidth="1.65" />
          <rect x="4" y="10.2" width="16" height="4.2" rx="1.6" stroke="currentColor" strokeWidth="1.65" />
          <rect x="4" y="15.6" width="11" height="3.8" rx="1.5" stroke="currentColor" strokeWidth="1.65" />
        </svg>
      );
    case "hex:local":
      return <HardDrive size={20} strokeWidth={1.85} />;
    case "hex:pt":
      return monogramMark("PT", 9.6);
    case "hex:pansou":
      return <Search size={20} strokeWidth={1.85} />;
    case "hex:dian115":
      return <Sparkles size={20} strokeWidth={1.85} />;
    case "hex:tg":
      return <Send size={19} strokeWidth={1.85} />;
    case "hex:anime":
      return <Tv size={20} strokeWidth={1.85} />;
    case "hex:hdhaven":
      return <Film size={20} strokeWidth={1.85} />;
    case "hex:qbittorrent":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <circle cx="12" cy="12" r="8.6" stroke="currentColor" strokeWidth="1.7" />
          <text
            x="12"
            y="15.2"
            textAnchor="middle"
            fill="currentColor"
            fontSize="9.2"
            fontWeight="780"
            fontFamily="ui-sans-serif, system-ui, -apple-system, sans-serif"
            letterSpacing="-0.03em"
          >
            qB
          </text>
        </svg>
      );
    case "hex:transmission":
      return (
        <svg className="lux-admin-plugin-icon-svg" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <path d="M7.5 6.2h9M12 6.2v11.6" stroke="currentColor" strokeWidth="2.1" strokeLinecap="round" />
          <path d="M6.4 17.8h11.2l-1.5-4.4H7.9l-1.5 4.4Z" stroke="currentColor" strokeWidth="1.65" strokeLinejoin="round" />
        </svg>
      );
    // Category fallbacks
    case "category:scraper":
      return <Clapperboard size={20} strokeWidth={1.85} />;
    case "category:media":
      return <Film size={20} strokeWidth={1.85} />;
    case "category:network":
      return <Globe size={20} strokeWidth={1.85} />;
    case "category:notification":
      return <Bell size={20} strokeWidth={1.85} />;
    case "category:migration":
      return <ArrowRightLeft size={20} strokeWidth={1.85} />;
    case "category:automation":
      return <Workflow size={20} strokeWidth={1.85} />;
    case "category:integration":
      return <Plug size={20} strokeWidth={1.85} />;
    case "category:utility":
      return <Wrench size={20} strokeWidth={1.85} />;
    case "hex-category:storage":
      return <HardDrive size={20} strokeWidth={1.85} />;
    case "hex-category:source":
      return <Compass size={20} strokeWidth={1.85} />;
    case "hex-category:downloader":
      return <Download size={20} strokeWidth={1.85} />;
    default:
      return <Puzzle size={20} strokeWidth={1.85} />;
  }
}

function resolveLuxBuiltInSpec(plugin: Pick<AdminPlugin, "id" | "name" | "category" | "capabilities">): Omit<ResolvedPluginIconSpec, "isCustomImage"> {
  const id = plugin.id.trim().toLowerCase();
  const name = plugin.name.trim().toLowerCase();
  const category = plugin.category.trim().toUpperCase();
  const caps = new Set((plugin.capabilities ?? []).map((cap) => cap.trim().toLowerCase()));

  if (id === "org.lux.tmdb" || id.includes("tmdb")) {
    return { key: "tmdb", frame: "padded", tone: "teal" };
  }
  if (id === "org.lux.douban" || id.includes("douban")) {
    return { key: "douban", frame: "padded", tone: "emerald" };
  }
  if (id === "org.lux.trakt-ratings" || id.includes("trakt")) {
    return { key: "trakt", frame: "padded", tone: "crimson" };
  }
  if (id === "org.lux.strm-media-info" || id === "org.lux.media-info" || caps.has("media.probe") || caps.has("strm.probe")) {
    return { key: "strm-media-info", frame: "padded", tone: "sky" };
  }
  if (id === "org.lux.intro-outro-detector" || id.includes("intro-outro")) {
    return { key: "intro-outro", frame: "padded", tone: "indigo" };
  }
  if (id === "org.lux.theintrodb-chapter-source" || id.includes("introdb") || caps.has("chapter.lookup")) {
    return { key: "chapter-source", frame: "padded", tone: "amber" };
  }
  if (id === "org.lux.danmaku" || id.includes("danmaku")) {
    return { key: "danmaku", frame: "padded", tone: "rose" };
  }
  if (id === "org.lux.ip-hiofd" || id === "org.lux.qoo-ip138" || id.includes("ip138") || id.includes("hiofd") || caps.has("ip.lookup")) {
    return { key: "ip-location", frame: "padded", tone: "cyan" };
  }
  if (id === "org.lux.emby-migration" || caps.has("migration.emby")) {
    return { key: "emby-migration", frame: "padded", tone: "emerald" };
  }
  if (id === "org.lux.login-background" || id.includes("login-background")) {
    return { key: "login-background", frame: "padded", tone: "violet" };
  }

  // Notification provider plugins
  if (category === "NOTIFICATION" || caps.has("notification.send")) {
    if (id.includes("telegram") || name.includes("telegram")) {
      return { key: "notify-telegram", imageUrl: "/source-icons/tg.svg", frame: "padded", tone: "sky" };
    }
    if (id.includes("bark") || name.includes("bark")) {
      return { key: "notify-bark", frame: "padded", tone: "rose" };
    }
    if (id.includes("wecom") || id.includes("qywx") || id.includes("wechat") || name.includes("企业微信")) {
      return { key: "notify-wecom", frame: "padded", tone: "emerald" };
    }
    if (id.includes("dingtalk") || name.includes("钉钉")) {
      return { key: "notify-dingtalk", frame: "padded", tone: "blue" };
    }
    if (id.includes("feishu") || id.includes("lark") || name.includes("飞书")) {
      return { key: "notify-feishu", frame: "padded", tone: "teal" };
    }
    if (id.includes("email") || id.includes("smtp") || name.includes("邮件")) {
      return { key: "notify-email", frame: "padded", tone: "indigo" };
    }
    if (id.includes("webhook") || name.includes("webhook")) {
      return { key: "notify-webhook", frame: "padded", tone: "amber" };
    }
    if (id.includes("gotify") || id.includes("ntfy") || id.includes("push") || id.includes("serverchan")) {
      return { key: "notify-push", frame: "padded", tone: "amber" };
    }
  }

  if (caps.has("subtitle.search")) {
    return { key: "subtitle", frame: "padded", tone: "violet" };
  }
  if (caps.has("strm.resolve")) {
    return { key: "strm-resolver", frame: "padded", tone: "cyan" };
  }

  switch (category) {
    case "SCRAPER":
      return { key: "category:scraper", frame: "padded", tone: "teal" };
    case "MEDIA":
      return { key: "category:media", frame: "padded", tone: "sky" };
    case "NETWORK":
      return { key: "category:network", frame: "padded", tone: "cyan" };
    case "NOTIFICATION":
      return { key: "category:notification", frame: "padded", tone: "amber" };
    case "MIGRATION":
      return { key: "category:migration", frame: "padded", tone: "emerald" };
    case "AUTOMATION":
      return { key: "category:automation", frame: "padded", tone: "violet" };
    case "INTEGRATION":
      return { key: "category:integration", frame: "padded", tone: "indigo" };
    case "UTILITY":
      return { key: "category:utility", frame: "padded", tone: "slate" };
    default:
      return { key: "category:default", frame: "padded", tone: "slate" };
  }
}

export function resolveLuxPluginIconSpec(
  plugin: Pick<AdminPlugin, "id" | "name" | "category" | "capabilities" | "iconUrl">,
): ResolvedPluginIconSpec {
  const builtin = resolveLuxBuiltInSpec(plugin);
  const customUrl = normalizeSafePluginIconUrl(plugin.iconUrl);
  if (customUrl) {
    return {
      ...builtin,
      key: `custom:${builtin.key}`,
      imageUrl: customUrl,
      frame: "padded",
      isCustomImage: true,
    };
  }
  return {
    ...builtin,
    isCustomImage: false,
  };
}

function resolveHexBuiltInSpec(
  pkg: Pick<AdminHexPluginPackage, "id" | "category">,
): Omit<ResolvedPluginIconSpec, "isCustomImage"> {
  const id = pkg.id.trim().toLowerCase();
  const category = pkg.category.trim().toLowerCase();

  switch (id) {
    case "pansou":
      return { key: "hex:pansou", imageUrl: "/source-icons/pansou.png", frame: "full", tone: "blue" };
    case "dian115":
    case "nullbr":
      return { key: "hex:dian115", imageUrl: "/source-icons/dian115.svg", frame: "full", tone: "indigo" };
    case "tg":
      return { key: "hex:tg", imageUrl: "/source-icons/tg.svg", frame: "padded", tone: "sky" };
    case "anime":
      return { key: "hex:anime", imageUrl: "/source-icons/mikan.png", frame: "padded", tone: "amber" };
    case "hdhaven":
    case "hdhive":
      return { key: "hex:hdhaven", imageUrl: "/source-icons/hdhaven.png", frame: "padded", tone: "indigo" };
    case "hexpool":
    case "hexpool_rapid":
      return { key: "hex:pansou", imageUrl: "/icons.png", frame: "full", tone: "blue" };
    case "115":
      return { key: "hex:115", frame: "padded", tone: "blue" };
    case "alipan":
      return { key: "hex:alipan", frame: "padded", tone: "indigo" };
    case "123pan":
      return { key: "hex:123pan", frame: "padded", tone: "sky" };
    case "cloud189":
      return { key: "hex:cloud189", frame: "padded", tone: "amber" };
    case "guangyapan":
      return { key: "hex:guangyapan", frame: "padded", tone: "cyan" };
    case "webdav":
      return { key: "hex:webdav", frame: "padded", tone: "teal" };
    case "openlist":
    case "alist":
      return { key: "hex:openlist", frame: "padded", tone: "violet" };
    case "local":
      return { key: "hex:local", frame: "padded", tone: "slate" };
    case "pt":
      return { key: "hex:pt", frame: "padded", tone: "rose" };
    case "qbittorrent":
      return { key: "hex:qbittorrent", frame: "padded", tone: "blue" };
    case "transmission":
      return { key: "hex:transmission", frame: "padded", tone: "crimson" };
    default:
      break;
  }

  if (category === "storage") {
    return { key: "hex-category:storage", frame: "padded", tone: "blue" };
  }
  if (category === "source") {
    return { key: "hex-category:source", frame: "padded", tone: "emerald" };
  }
  if (category === "downloader") {
    return { key: "hex-category:downloader", frame: "padded", tone: "amber" };
  }
  return { key: "category:default", frame: "padded", tone: "slate" };
}

export function resolveHexPluginIconSpec(
  pkg: Pick<AdminHexPluginPackage, "id" | "category" | "icon_url" | "manifest">,
): ResolvedPluginIconSpec {
  const builtin = resolveHexBuiltInSpec(pkg);
  const rawCustom =
    pkg.icon_url ??
    pkg.manifest?.icon_url ??
    pkg.manifest?.icon ??
    pkg.manifest?.ui_entry?.icon ??
    null;
  const customUrl = normalizeSafePluginIconUrl(rawCustom);
  if (customUrl) {
    return {
      ...builtin,
      key: `custom:${builtin.key}`,
      imageUrl: customUrl,
      frame: "padded",
      isCustomImage: true,
    };
  }
  return {
    ...builtin,
    isCustomImage: false,
  };
}

function PluginIconFrameView({
  spec,
  fallbackKey,
}: {
  spec: ResolvedPluginIconSpec;
  fallbackKey: string;
}) {
  const [failedUrl, setFailedUrl] = useState<string | null>(null);
  const showImage = Boolean(spec.imageUrl && failedUrl !== spec.imageUrl);
  const classNames = [
    "lux-admin-plugin-icon",
    `is-tone-${spec.tone}`,
    showImage ? "has-image" : "",
    showImage && spec.frame === "full" ? "is-frame-full" : "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <div
      className={classNames}
      data-plugin-icon={spec.key}
      data-icon-tone={spec.tone}
      aria-hidden="true"
    >
      {showImage ? (
        <img
          className="lux-admin-plugin-icon-img"
          src={spec.imageUrl}
          alt=""
          loading="lazy"
          decoding="async"
          onError={() => setFailedUrl(spec.imageUrl ?? null)}
        />
      ) : (
        renderBuiltInVector(fallbackKey)
      )}
    </div>
  );
}

export function LuxPluginIcon({
  plugin,
}: {
  plugin: Pick<AdminPlugin, "id" | "name" | "category" | "capabilities" | "iconUrl">;
}) {
  const builtin = resolveLuxBuiltInSpec(plugin);
  const spec = resolveLuxPluginIconSpec(plugin);
  return <PluginIconFrameView spec={spec} fallbackKey={builtin.key} />;
}

export function HexPluginIcon({
  pkg,
}: {
  pkg: Pick<AdminHexPluginPackage, "id" | "category" | "icon_url" | "manifest">;
}) {
  const builtin = resolveHexBuiltInSpec(pkg);
  const spec = resolveHexPluginIconSpec(pkg);
  return <PluginIconFrameView spec={spec} fallbackKey={builtin.key} />;
}
