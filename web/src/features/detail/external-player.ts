import type { MediaSource } from "../../lib/api/types";

export type ExternalPlayerId = "infuse" | "iina" | "mpv" | "potplayer" | "vlc";

export type ExternalPlayerTarget = {
  id: ExternalPlayerId;
  label: string;
  description: string;
  href: string;
};

export function requiresSignedExternalPlayUrl(
  source?: Pick<MediaSource, "id" | "externalUrl">,
): boolean {
  const external = source?.externalUrl?.trim();
  if (!external) {
    return true;
  }
  return !/^https?:\/\//i.test(external);
}

export function toAbsoluteExternalPlayUrl(
  url: string,
  origin = typeof window !== "undefined" ? window.location.origin : "",
): string {
  const trimmed = url.trim();
  if (/^https?:\/\//i.test(trimmed)) {
    return trimmed;
  }
  if (trimmed.startsWith("/") && origin) {
    return `${origin.replace(/\/$/, "")}${trimmed}`;
  }
  return trimmed;
}

export function resolveExternalStreamUrl(
  itemId: string,
  source?: Pick<MediaSource, "id" | "externalUrl">,
  origin = typeof window !== "undefined" ? window.location.origin : "",
): string {
  const external = source?.externalUrl?.trim();
  if (external) {
    if (/^https?:\/\//i.test(external)) {
      return external;
    }
    if (external.startsWith("/") && origin) {
      return `${origin.replace(/\/$/, "")}${external}`;
    }
  }

  const base = origin ? origin.replace(/\/$/, "") : "";
  const query = source?.id ? `?sourceId=${encodeURIComponent(source.id)}` : "";
  return `${base}/api/v1/items/${encodeURIComponent(itemId)}/stream${query}`;
}

export function buildExternalPlayerTargets(streamUrl: string): ExternalPlayerTarget[] {
  const encoded = encodeURIComponent(streamUrl);
  return [
    {
      id: "infuse",
      label: "Infuse",
      description: "Apple / iOS / macOS / tvOS",
      href: `infuse://x-callback-url/play?url=${encoded}`,
    },
    {
      id: "iina",
      label: "IINA",
      description: "macOS",
      href: `iina://weblink?url=${encoded}`,
    },
    {
      id: "mpv",
      label: "MPV",
      description: "跨平台开源播放器",
      href: `mpv://${streamUrl}`,
    },
    {
      id: "potplayer",
      label: "PotPlayer",
      description: "Windows",
      href: `potplayer://${streamUrl}`,
    },
    {
      id: "vlc",
      label: "VLC",
      description: "跨平台播放器",
      href: `vlc://${streamUrl}`,
    },
  ];
}
