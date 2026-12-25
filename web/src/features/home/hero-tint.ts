export {
  cachedPosterTint as cachedHeroTint,
  clearPosterTintCache,
  interpolateTintPalette,
  lerpRgb,
  rememberPosterTint,
  resolveInterpolatedTintPalette,
  resolvePosterTintPalette as resolveHeroTintPalette,
  rgbToHex,
  sampleImageElementTint,
  sampleVividTintFromPixels,
  useDocumentTheme,
  type LuxColorScheme,
  type LuxRgb,
  type PosterTintBlend as HeroTintBlend,
  type PosterTintPalette as HeroTintPalette,
} from "../../lib/media/poster-tint";

const DOT_ACTIVE_DIAMETER_PX = 8;
const DOT_MINIMUM_DIAMETER_PX = 5;
const DOT_SHRINK_PER_STEP_PX = 0.8;

/**
 * Diameter of a carousel indicator dot based on its distance from the active slide,
 * matching lux-client PageDots (8 -> 7.2 -> 6.4 -> 5.6 -> 5px).
 */
export function heroDotDiameterPx(distance: number): number {
  const safeDistance = Math.max(0, Math.abs(distance));
  const raw = DOT_ACTIVE_DIAMETER_PX - DOT_SHRINK_PER_STEP_PX * safeDistance;
  return Math.max(DOT_MINIMUM_DIAMETER_PX, Math.round(raw * 10) / 10);
}
