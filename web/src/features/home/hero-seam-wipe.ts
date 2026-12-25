export type SeamDirection = "next" | "prev";
export type DragAxisLock = "horizontal" | "vertical" | "undecided";

export const HERO_SWIPE_THRESHOLD_PX = 48;
export const HERO_DRAG_LOCK_PX = 10;
export const HERO_SNAP_DURATION_MS = 340;
const HERO_SWIPE_COMMIT_RATIO = 0.18;
const HERO_SWIPE_FLICK_VELOCITY_PX_MS = 0.45;
const HERO_SWIPE_FLICK_MIN_PX = 20;

/**
 * Classifies pointer movement intent so horizontal hero swipes never hijack
 * vertical touch scrolling on mobile screens.
 */
export function shouldLockHorizontalDrag(deltaX: number, deltaY: number): DragAxisLock {
  const distance = Math.hypot(deltaX, deltaY);
  if (!Number.isFinite(distance) || distance < HERO_DRAG_LOCK_PX) return "undecided";
  return Math.abs(deltaX) >= Math.abs(deltaY) * 1.15 ? "horizontal" : "vertical";
}

/** Normalized drag progress in [0, 1] for the active horizontal swipe distance. */
export function clampSeamProgress(absDeltaX: number, stageWidth: number): number {
  if (!Number.isFinite(absDeltaX) || absDeltaX <= 0) return 0;
  const safeWidth = Number.isFinite(stageWidth) && stageWidth > 0 ? Math.max(stageWidth, 320) : 800;
  return Math.min(1, Math.max(0, absDeltaX / safeWidth));
}

/**
 * HorizontalSeamClip-compatible clip-path for the incoming artwork layer:
 * - "next" (swiping left / advancing): seam sweeps right -> left, revealing the right edge.
 * - "prev" (swiping right / going back): seam sweeps left -> right, revealing the left edge.
 */
export function seamIncomingClipPath(direction: SeamDirection, progress: number): string {
  const clamped = Number.isFinite(progress) ? Math.min(1, Math.max(0, progress)) : 0;
  const hiddenPct = ((1 - clamped) * 100).toFixed(2);
  return direction === "next"
    ? `inset(0 0 0 ${hiddenPct}%)`
    : `inset(0 ${hiddenPct}% 0 0)`;
}

/** Horizontal percentage position (0..100) of the vertical seam edge inside the hero stage. */
export function seamLinePositionPercent(direction: SeamDirection, progress: number): number {
  const clamped = Number.isFinite(progress) ? Math.min(1, Math.max(0, progress)) : 0;
  return direction === "next" ? (1 - clamped) * 100 : clamped * 100;
}

/**
 * Decides whether releasing a horizontal drag commits the slide change or snaps back.
 */
export function shouldCommitSeamSwipe(deltaX: number, stageWidth: number, velocityPxPerMs = 0): boolean {
  const absDelta = Math.abs(deltaX);
  if (!Number.isFinite(absDelta) || absDelta === 0) return false;
  if (absDelta >= HERO_SWIPE_THRESHOLD_PX) return true;
  if (Number.isFinite(stageWidth) && stageWidth > 0 && absDelta >= stageWidth * HERO_SWIPE_COMMIT_RATIO) {
    return true;
  }
  return Math.abs(velocityPxPerMs) >= HERO_SWIPE_FLICK_VELOCITY_PX_MS && absDelta >= HERO_SWIPE_FLICK_MIN_PX;
}
