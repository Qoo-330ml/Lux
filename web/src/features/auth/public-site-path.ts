const SAFE_SITE_PATH_PATTERN = /^(?:\/[^/?#\\\s]+)*$/;
const REFERENCE_ORIGIN = "https://lux.invalid";

export type PublicSitePaths = {
  sitePath: string;
  loginPath: string;
  registerPath: string;
};

/**
 * Extracts and validates a same-origin subpath prefix from a public auth route.
 * Rejects protocol-relative prefixes (e.g. `//evil.com`), dot segments,
 * backslashes, or non-origin-matching URLs by falling back to the root path.
 */
export function resolvePublicSitePaths(pathname: string, routeSuffixPattern: RegExp): PublicSitePaths {
  const normalizedPathname = pathname.replace(/\/+$/, "");
  const rawSitePath = normalizedPathname.replace(routeSuffixPattern, "");
  const sitePath = sanitizePublicSitePath(rawSitePath);
  return {
    sitePath,
    loginPath: sitePath ? `${sitePath}/` : "/",
    registerPath: `${sitePath}/register`,
  };
}

export function sanitizePublicSitePath(rawSitePath: string): string {
  if (!rawSitePath) return "";
  if (!SAFE_SITE_PATH_PATTERN.test(rawSitePath)) return "";
  const segments = rawSitePath.split("/").slice(1);
  if (segments.some((segment) => segment === "." || segment === "..")) return "";
  try {
    const resolved = new URL(rawSitePath, REFERENCE_ORIGIN);
    if (
      resolved.origin !== REFERENCE_ORIGIN
      || resolved.pathname !== rawSitePath
      || resolved.search
      || resolved.hash
    ) {
      return "";
    }
    return rawSitePath;
  } catch {
    return "";
  }
}
