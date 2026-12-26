import type { MediaSource, WebPlaybackPlan } from "../../lib/api/types";
import {
  clientDecodeFallbackDiagnostic,
  playbackFallbackDiagnostic,
  type ClientDecodeFallbackReason,
  type PlaybackFallbackOptions,
} from "./client-decode-fallback";
import {
  CLIENT_FIRST_SEGMENT_TIMEOUT_MS,
  DIRECT_FIRST_FRAME_TIMEOUT_MS,
  NATIVE_SILENT_POLL_MS,
  evaluateClientDecodeWatchdog,
  evaluateDirectPlayWatchdog,
  evaluateNativeSilentFailure,
  markClientDecodeFirstSegment,
  recordClientDecodeSpeedSample,
  sampleNativeSilentPlayback,
  startClientDecodeWatchdog,
  startNativeSilentPlaybackClock,
  type ClientDecodeWatchdog,
} from "./client-decode-watchdog";
import {
  DIRECT_CANDIDATE_TIMEOUT_MS,
  rememberCandidate,
  type DirectCandidate,
} from "./direct-candidates";
import type { PlaybackEngine, PlaybackPerformance } from "./playback-engine";
import {
  nativeAudioDecodedBytes,
  nativeAudioTrackCount,
  playbackFailureDetail,
} from "./playback-runtime-engine";
import {
  settleAutoStartPlaybackAfterFailure,
  type AutoStartPlaybackGate,
} from "./player-autostart";

type PlaybackWatchdogControllerOptions = {
  initialEngine: PlaybackEngine;
  getActiveEngine: () => PlaybackEngine;
  isCancelled: () => boolean;
  playbackPlan: WebPlaybackPlan | undefined;
  source: MediaSource | undefined;
  candidate: DirectCandidate | undefined;
  hasNextCandidate: boolean;
  remoteHttpSource: boolean;
  autoStartGate: AutoStartPlaybackGate;
  requestServerFallback: (
    reason?: unknown,
    clientDecodeFallback?: ClientDecodeFallbackReason,
    options?: PlaybackFallbackOptions,
  ) => Promise<boolean>;
  setFallbackSpeedX: (value: number | null) => void;
};

export type PlaybackWatchdogController = {
  hasRequestedFallback: () => boolean;
  requestDirectFallback: (
    cause: unknown,
    reason?: ClientDecodeFallbackReason,
    detail?: string,
    options?: PlaybackFallbackOptions,
  ) => Promise<boolean>;
  requestUnviableClientFallback: (rejected: string) => Promise<void>;
  startClientWatchdog: () => void;
  markFirstPlayableSegment: () => void;
  handlePerformance: (event: Event) => void;
  dispose: () => void;
};

/**
 * Coordinates Direct Play candidate timeouts, client decode first-segment/speed watchdogs,
 * native stall detection, and silent-video/silent-audio polling for a single engine load.
 */
export function createPlaybackWatchdogController({
  initialEngine,
  getActiveEngine,
  isCancelled,
  playbackPlan,
  source,
  candidate,
  hasNextCandidate,
  remoteHttpSource,
  autoStartGate,
  requestServerFallback,
  setFallbackSpeedX,
}: PlaybackWatchdogControllerOptions): PlaybackWatchdogController {
  // Only the native element can stall on an unreachable entry; the client engines read the origin
  // themselves and report their own failures.
  const ladderKind = playbackPlan?.type === "DIRECT" ? candidate?.kind : undefined;
  let metadataLoaded = false;
  // The silent-failure clock only counts playback after metadata, so a slow first byte cannot look
  // like a source the element fails to decode.
  let silentClock = startNativeSilentPlaybackClock();
  const shouldUseNativeStallWatchdog =
    playbackPlan?.type === "DIRECT" && !hasNextCandidate && !remoteHttpSource;
  let nativeWatchdog: ClientDecodeWatchdog | null = shouldUseNativeStallWatchdog
    ? startClientDecodeWatchdog(Date.now())
    : null;
  let nativeStallTimeout: number | undefined;

  const clearNativeStallTimeout = () => {
    if (nativeStallTimeout !== undefined) {
      window.clearTimeout(nativeStallTimeout);
      nativeStallTimeout = undefined;
    }
  };

  const armNativeStallTimeout = () => {
    clearNativeStallTimeout();
    if (!shouldUseNativeStallWatchdog || isCancelled() || fallbackRequested) return;
    if (initialEngine.element.readyState >= 2) return;
    const watchdog = startClientDecodeWatchdog(Date.now());
    nativeWatchdog = watchdog;
    nativeStallTimeout = window.setTimeout(() => {
      nativeStallTimeout = undefined;
      if (isCancelled() || fallbackRequested || getActiveEngine().kind !== "native") return;
      const element = initialEngine.element;
      if (element.readyState >= 2) return;
      // With `preload="metadata"`, a healthy local video loads metadata (`readyState === 1`) and
      // intentionally stops downloading frames until the user clicks Play. Never kick a paused
      // video into server transcoding; the `play` listener re-arms the watchdog once playback starts.
      if (element.paused && (metadataLoaded || element.readyState >= 1)) return;
      if (!nativeWatchdog || !evaluateDirectPlayWatchdog(nativeWatchdog, Date.now())) return;
      fallbackRequested = true;
      console.warn(clientDecodeFallbackDiagnostic("stalled", "direct play produced no frame"));
      requestAutoStartForFallback(element);
      void requestServerFallback(new Error("direct play produced no frame"), "stalled")
        .then((reloadPending) => {
          if (!isCancelled()) settleAutoStartPlaybackAfterFailure(autoStartGate, reloadPending);
        })
        .catch(() => undefined);
    }, DIRECT_FIRST_FRAME_TIMEOUT_MS);
  };

  const handleLoadedMetadata = () => {
    metadataLoaded = true;
    silentClock = startNativeSilentPlaybackClock();
    if (initialEngine.element.paused) {
      clearNativeStallTimeout();
    }
    if (!isCancelled() && ladderKind && getActiveEngine().kind === "native") {
      rememberCandidate(ladderKind);
    }
  };
  const handleNativePlay = () => {
    if (shouldUseNativeStallWatchdog && initialEngine.element.readyState < 2 && nativeStallTimeout === undefined) {
      armNativeStallTimeout();
    }
  };
  const handleNativePause = () => {
    if (metadataLoaded || initialEngine.element.readyState >= 1) {
      clearNativeStallTimeout();
    }
  };
  const handleNativeFrameReady = () => {
    clearNativeStallTimeout();
  };
  initialEngine.element.addEventListener("loadedmetadata", handleLoadedMetadata);
  initialEngine.element.addEventListener("play", handleNativePlay);
  initialEngine.element.addEventListener("pause", handleNativePause);
  initialEngine.element.addEventListener("loadeddata", handleNativeFrameReady);
  initialEngine.element.addEventListener("canplay", handleNativeFrameReady);
  initialEngine.element.addEventListener("playing", handleNativeFrameReady);

  const candidateTimeout = ladderKind && hasNextCandidate
    ? window.setTimeout(() => {
      if (!isCancelled() && !metadataLoaded && getActiveEngine().kind === "native") {
        void requestServerFallback("candidate timed out");
      }
    }, DIRECT_CANDIDATE_TIMEOUT_MS)
    : undefined;

  // The client engines await browser-owned steps with no timeout of their own (module Worker
  // readiness, the first remuxed segment, MSE `updateend`). Without a watchdog a Safari/Edge stall
  // stays on “正在准备客户端解码…” forever instead of reaching server transcoding.
  let clientWatchdog: ClientDecodeWatchdog | null = null;
  let firstSegmentTimeout: number | undefined;
  let fallbackRequested = false;

  /**
   * The watchdogs fire while the viewer is already watching, so the degraded session must start on
   * its own instead of landing on a paused surface. The one-shot gate keeps the request only when
   * the same episode really reloads (see `settleAutoStartPlaybackAfterFailure`).
   */
  const requestAutoStartForFallback = (element: HTMLVideoElement) => {
    if (element.paused || element.ended) return;
    autoStartGate.request();
  };

  /**
   * One server-side retry per load. Any engine failure on a `DIRECT` plan (native media error,
   * client MSE append rejection, remux worker error, first-segment timeout) asks the server for a
   * transcoding session; only a refused fallback ends in the engine-failure screen.
   */
  const requestDirectFallback = async (
    cause: unknown,
    reason?: ClientDecodeFallbackReason,
    detail?: string,
    options?: PlaybackFallbackOptions,
  ) => {
    if (isCancelled() || fallbackRequested) return false;
    fallbackRequested = true;
    window.clearTimeout(firstSegmentTimeout);
    clearNativeStallTimeout();
    const message = detail ?? playbackFailureDetail(cause);
    // Web Inspector has no other trace of this decision; the copy never carries media URLs. Remote
    // `.strm` sources only rotate Direct Play candidates, so they must not claim a transcode.
    if (!remoteHttpSource) {
      console.warn(
        reason
          ? clientDecodeFallbackDiagnostic(reason, message)
          : playbackFallbackDiagnostic(message),
      );
    }
    requestAutoStartForFallback(getActiveEngine().element);
    const reloadPending = await requestServerFallback(cause, reason, options);
    if (!isCancelled()) settleAutoStartPlaybackAfterFailure(autoStartGate, reloadPending);
    return reloadPending;
  };

  const requestClientDecodeFallback = (
    reason: ClientDecodeFallbackReason,
    detail?: string,
    options?: PlaybackFallbackOptions,
  ) => {
    void requestDirectFallback(
      new Error(`client decode fallback: ${reason}`),
      reason,
      detail,
      options,
    ).catch(() => undefined);
  };

  const requestUnviableClientFallback = async (rejected: string) => {
    if (isCancelled() || fallbackRequested) return;
    // The browser cannot decode what the server planned to send, so ask the server for a
    // transcoding session instead of waiting for an element that will never play.
    fallbackRequested = true;
    clearNativeStallTimeout();
    // Remote `.strm` sources are Direct-only and never fall back to server transcoding.
    if (!remoteHttpSource) {
      console.warn(clientDecodeFallbackDiagnostic("unviable", rejected));
    }
    const reloadPending = await requestServerFallback(
      new Error(`client decode unavailable: ${rejected}`),
      "unviable",
      { skipCandidateRotation: true },
    );
    if (!isCancelled()) settleAutoStartPlaybackAfterFailure(autoStartGate, reloadPending);
  };

  const startClientWatchdog = () => {
    clientWatchdog = startClientDecodeWatchdog(Date.now());
    firstSegmentTimeout = window.setTimeout(() => {
      if (isCancelled() || clientWatchdog === null) return;
      const verdict = evaluateClientDecodeWatchdog(clientWatchdog, Date.now());
      if (verdict.action === "fallback") requestClientDecodeFallback(verdict.reason);
    }, CLIENT_FIRST_SEGMENT_TIMEOUT_MS);
  };

  const markFirstPlayableSegment = () => {
    if (clientWatchdog === null) return;
    clientWatchdog = markClientDecodeFirstSegment(clientWatchdog, Date.now());
    window.clearTimeout(firstSegmentTimeout);
  };

  const handlePerformance = (event: Event) => {
    if (isCancelled()) return;
    const performance = (event as CustomEvent<PlaybackPerformance | null>).detail;
    setFallbackSpeedX(performance && !performance.realtime ? performance.speedX : null);
    if (clientWatchdog === null || !performance) return;
    clientWatchdog = recordClientDecodeSpeedSample(clientWatchdog, performance.speedX);
    const verdict = evaluateClientDecodeWatchdog(clientWatchdog, Date.now());
    // `slow` keeps the existing “客户端解码速度低于实时” banner above; only a clearly-too-slow
    // measurement (or a missing first segment) is worth an automatic server fallback.
    if (verdict.action === "fallback") {
      requestClientDecodeFallback(verdict.reason, `speedX ${performance.speedX.toFixed(2)}`);
    }
  };

  // A native Direct Play element that never reaches HAVE_CURRENT_DATA is stuck too: Chromium opens
  // Matroska whose video codec it cannot decode without firing `error` or `loadedmetadata`. Remote
  // `.strm` sources are exempt: they have no server transcoding to fall back to, so a slow download
  // must keep buffering instead of turning into a failure.
  if (shouldUseNativeStallWatchdog) {
    armNativeStallTimeout();
  }

  // Native playback can fail *silently*: a Chromium element opens a Matroska whose video codec it
  // cannot decode and plays only the audio track (`currentTime` advances, `readyState` reaches 4,
  // `videoWidth` stays 0), and an Edge without the Dolby extension claims AC-3 while decoding no
  // audio frame. Neither fires `error`, so without this poll the viewer keeps a silent black
  // surface and the session never asks for server transcoding.
  const hasVideoStream = (source?.streams ?? [])
    .some((stream) => (stream.type ?? "").toUpperCase() === "VIDEO");
  const hasAudioStream = (source?.streams ?? [])
    .some((stream) => (stream.type ?? "").toUpperCase() === "AUDIO");
  const silentWatchdogInterval = playbackPlan?.type === "DIRECT" && !remoteHttpSource
    ? window.setInterval(() => {
      if (isCancelled() || fallbackRequested || getActiveEngine().kind !== "native" || !metadataLoaded) return;
      const element = initialEngine.element;
      silentClock = sampleNativeSilentPlayback(silentClock, {
        nowMs: Date.now(),
        currentTime: element.currentTime,
        paused: element.paused,
        seeking: element.seeking,
      });
      const failure = evaluateNativeSilentFailure({
        hasVideoStream,
        hasAudioStream,
        playedMs: silentClock.playedMs,
        videoWidth: element.videoWidth,
        audioDecodedBytes: nativeAudioDecodedBytes(element),
        audioTrackCount: nativeAudioTrackCount(element),
      });
      if (failure === "silent-video") {
        requestClientDecodeFallback(failure, "native element produced no video frame");
      } else if (failure === "silent-audio") {
        // The element decoded no audio at all, so the retry must re-encode the audio track even
        // when the browser claims to support its codec.
        requestClientDecodeFallback(failure, "native element decoded no audio", {
          forceAudioTranscode: true,
        });
      }
    }, NATIVE_SILENT_POLL_MS)
    : undefined;

  return {
    hasRequestedFallback: () => fallbackRequested,
    requestDirectFallback,
    requestUnviableClientFallback,
    startClientWatchdog,
    markFirstPlayableSegment,
    handlePerformance,
    dispose: () => {
      window.clearTimeout(candidateTimeout);
      window.clearTimeout(firstSegmentTimeout);
      clearNativeStallTimeout();
      window.clearInterval(silentWatchdogInterval);
      initialEngine.element.removeEventListener("loadedmetadata", handleLoadedMetadata);
      initialEngine.element.removeEventListener("play", handleNativePlay);
      initialEngine.element.removeEventListener("pause", handleNativePause);
      initialEngine.element.removeEventListener("loadeddata", handleNativeFrameReady);
      initialEngine.element.removeEventListener("canplay", handleNativeFrameReady);
      initialEngine.element.removeEventListener("playing", handleNativeFrameReady);
    },
  };
}
