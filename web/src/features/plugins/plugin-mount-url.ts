import type { PluginUiMountView } from "../../lib/api/types";

export type PluginMountUrlOptions = {
  subPath?: string;
  query?: Record<string, string | null | undefined>;
  extraSearch?: string;
};

/**
 * Builds a validated same-origin proxy URL for an active plugin UI mount.
 * Returns `null` if the mount's `proxyBasePath` is not a Lux `/api/v1/` path.
 */
export function buildPluginMountFrameUrl(
  mount: Pick<PluginUiMountView, "proxyBasePath" | "entryPath">,
  options: PluginMountUrlOptions = {},
): string | null {
  const base = mount.proxyBasePath.trim().replace(/\/+$/, "");
  if (!base.startsWith("/api/v1/")) {
    return null;
  }
  const rawEntry = mount.entryPath.trim() || "/";
  const normalizedEntry = rawEntry.startsWith("/") ? rawEntry : `/${rawEntry}`;

  let path = `${base}${normalizedEntry}`;
  const subPath = options.subPath?.trim().replace(/^\/+/, "");
  if (subPath && !subPath.includes("..") && !subPath.includes("\\")) {
    path = `${path.replace(/\/+$/, "")}/${subPath}`;
  }

  const params = new URLSearchParams(options.extraSearch ? options.extraSearch.replace(/^\?/, "") : "");
  if (options.query) {
    for (const [key, value] of Object.entries(options.query)) {
      if (value !== undefined && value !== null && value !== "") {
        params.set(key, value);
      }
    }
  }
  const qs = params.toString();
  return qs ? `${path}?${qs}` : path;
}

export function adminPluginMountRoute(pluginId: string, mountId: string): string {
  return `/admin/p/${encodeURIComponent(pluginId)}/${encodeURIComponent(mountId)}`;
}

export function userPluginMountRoute(pluginId: string, mountId: string): string {
  return `/portal/p/${encodeURIComponent(pluginId)}/${encodeURIComponent(mountId)}`;
}

export function publicPluginMountRoute(pluginId: string, slug: string): string {
  return `/p/${encodeURIComponent(pluginId)}/${encodeURIComponent(slug)}`;
}
