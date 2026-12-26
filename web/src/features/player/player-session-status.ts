import { ApiError } from "../../lib/api/client";
import type { WebPlaybackPlan, WebPlaybackSession } from "../../lib/api/types";
import type { ClientDecodeFallbackReason } from "./client-decode-fallback";
import { playerFailure, type PlayerFailure } from "./components/player-diagnostics";
import { playbackNoticeFor, playbackNoticeSummary } from "./playback-notices";

export function legacySessionErrorPresentation(error: unknown) {
  const sessionNotice = error instanceof ApiError
    ? playbackNoticeFor({ status: error.status, errorCode: error.code })
    : null;
  const sessionFailure = sessionNotice ? null : playerFailure("SERVER_PLAN_FAILED");
  return {
    title: sessionNotice?.title ?? sessionFailure?.title ?? "",
    message: sessionNotice ? playbackNoticeSummary(sessionNotice) : sessionFailure?.message ?? "",
  };
}

export function resolveSurfaceStatus({
  switchingSession,
  sessionLoading = false,
  playbackPlan,
  playbackSession,
  bootstrapError,
  sessionQueryError,
  playbackAttempt,
  clientDecodeFallback,
  playbackFailure,
  streamUrl,
}: {
  switchingSession: boolean;
  sessionLoading?: boolean;
  playbackPlan: WebPlaybackPlan | null | undefined;
  playbackSession: WebPlaybackSession | null | undefined;
  bootstrapError: unknown;
  sessionQueryError: unknown;
  playbackAttempt: number;
  clientDecodeFallback: ClientDecodeFallbackReason | null;
  playbackFailure: PlayerFailure | null;
  streamUrl: string;
}) {
  const suppressTransientFailure = switchingSession || sessionLoading;
  // A failed bootstrap or session only describes the current playback when no plan won; otherwise
  // a recovered second request would show a stale failure over a playable stream.
  const sessionError = playbackPlan ? null : bootstrapError ?? sessionQueryError;
  // One mapping for the plan, its UNSUPPORTED reason, the transcode tier and a rejected session;
  // a track/quality switch or active transition clears the plan on purpose, so it must not flash a notice.
  const playbackNotice = suppressTransientFailure
    ? null
    : playbackNoticeFor({
      planType: playbackPlan?.type ?? null,
      reason: playbackPlan?.type === "UNSUPPORTED" ? playbackPlan.reason : null,
      tier: playbackSession?.tier ?? null,
      status: sessionError instanceof ApiError ? sessionError.status : null,
      errorCode: sessionError instanceof ApiError ? sessionError.code : null,
      degraded: playbackAttempt !== 0,
      clientDecodeFallback,
    });
  // A track/source/episode switch intentionally clears the session plan while the replacement
  // session starts; keep the surface free of a spurious SERVER_PLAN_FAILED flash.
  const surfaceFailure = suppressTransientFailure
    ? null
    : playbackFailure
      ?? (!streamUrl && !playbackNotice?.blocking ? playerFailure("SERVER_PLAN_FAILED") : null);

  return { playbackNotice, surfaceFailure };
}
