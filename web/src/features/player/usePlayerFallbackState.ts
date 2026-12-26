import { useCallback, useEffect, useMemo, useRef, useState, type MutableRefObject } from "react";
import type { MediaSource, WebPlaybackPlan } from "../../lib/api/types";
import type { ClientDecodeFallbackReason, PlaybackFallbackOptions } from "./client-decode-fallback";
import { classifyPlayerEngineFailure, type PlayerFailure } from "./components/player-diagnostics";
import {
  clearRememberedCandidate,
  directCandidates,
  orderCandidates,
  rememberedCandidate,
  type DirectCandidateKind,
} from "./direct-candidates";

export type PlaybackFallbackHandoff = {
  selectionKey: string;
  sourceId: string;
  currentTime: number;
  playing: boolean;
};

export function usePlayerFallbackState({
  itemId,
  requestedSourceId,
  requestedAudioStreamIndex,
  requestedMaxHeight,
  selectionKey,
  playbackAttempt,
  setPlaybackAttempt,
  setForceAudioTranscode,
  playbackPlan,
  source,
  remoteHttpSource,
  videoRef,
  fallbackHandoffRef,
  playbackSessionIdRef,
  hasRestoredPositionRef,
  currentTimeRef,
  durationRef,
  bufferedEndRef,
  resetReportingClock,
  resetSequence,
  stopActiveSession,
  setCurrentTime,
  setDuration,
  setBufferedEnd,
}: {
  itemId: string;
  requestedSourceId: string | null;
  requestedAudioStreamIndex: string | null;
  requestedMaxHeight: string | null;
  selectionKey?: string;
  playbackAttempt: number;
  setPlaybackAttempt: (value: number) => void;
  setForceAudioTranscode: (value: boolean) => void;
  playbackPlan: WebPlaybackPlan | undefined;
  source: MediaSource | undefined;
  remoteHttpSource: boolean;
  videoRef?: MutableRefObject<HTMLVideoElement | null>;
  fallbackHandoffRef?: MutableRefObject<PlaybackFallbackHandoff | null>;
  playbackSessionIdRef: MutableRefObject<string | null>;
  hasRestoredPositionRef: MutableRefObject<boolean>;
  currentTimeRef: MutableRefObject<number>;
  durationRef: MutableRefObject<number>;
  bufferedEndRef: MutableRefObject<number>;
  resetReportingClock: () => void;
  resetSequence: () => void;
  stopActiveSession: (sessionId: string | null, keepalive?: boolean) => Promise<void>;
  setCurrentTime: (value: number) => void;
  setDuration: (value: number) => void;
  setBufferedEnd: (value: number) => void;
}) {
  const effectiveSelectionKey = selectionKey
    ?? `${itemId}:${requestedSourceId ?? ""}:${requestedAudioStreamIndex ?? ""}:${requestedMaxHeight ?? ""}`;
  const [failedCandidates, setFailedCandidates] = useState<{
    kinds: readonly DirectCandidateKind[];
    urls: readonly string[];
  }>({ kinds: [], urls: [] });
  const [failedStreamUrl, setFailedStreamUrl] = useState<string | null>(null);
  const [playbackFailure, setPlaybackFailure] = useState<PlayerFailure | null>(null);
  const [fallbackLoading, setFallbackLoading] = useState(false);
  const [fallbackSpeedX, setFallbackSpeedX] = useState<number | null>(null);
  const [clientEngineActive, setClientEngineActive] = useState(false);
  const [clientDecodeFallback, setClientDecodeFallback] = useState<ClientDecodeFallbackReason | null>(null);
  const fallbackRequestedRef = useRef(false);
  const fallbackGenerationRef = useRef(0);

  // The remembered kind is read once per plan so recording a success below cannot reorder a ladder
  // that is already being walked. Already-failed candidates are tracked by kind and URL so clearing
  // the remembered kind or recomputing the ladder never re-visits a checked candidate.
  const candidates = useMemo(
    () => orderCandidates(directCandidates(playbackPlan, source), rememberedCandidate()),
    [playbackPlan, source],
  );
  const remainingCandidates = useMemo(
    () => candidates.filter(
      (entry) => !failedCandidates.kinds.includes(entry.kind) && !failedCandidates.urls.includes(entry.url),
    ),
    [candidates, failedCandidates],
  );
  const candidate = remainingCandidates[0] ?? candidates[candidates.length - 1];
  const hasNextCandidate = remainingCandidates.length > 1;
  const streamUrl = playbackPlan?.type === "DIRECT"
    ? candidate?.url ?? playbackPlan.url
    : playbackPlan?.type === "SERVER_HLS"
      ? playbackPlan.manifestUrl
      : "";

  const captureFallbackPosition = useCallback(() => {
    // Allow the replacement session to restore either the captured live position or the server
    // resume offset if Direct Play failed before the initial restore ever ran.
    hasRestoredPositionRef.current = false;
    if (!fallbackHandoffRef || !source?.id) return;
    const video = videoRef?.current;
    const videoCurrentTime = video && Number.isFinite(video.currentTime) && video.currentTime > 0
      ? video.currentTime
      : 0;
    const livePosition = videoCurrentTime > 0
      ? videoCurrentTime
      : (Number.isFinite(currentTimeRef.current) && currentTimeRef.current > 0
        ? currentTimeRef.current
        : 0);
    if (livePosition <= 0) {
      fallbackHandoffRef.current = null;
      return;
    }
    fallbackHandoffRef.current = {
      selectionKey: effectiveSelectionKey,
      sourceId: source.id,
      currentTime: livePosition,
      playing: Boolean(video && !video.paused && !video.ended),
    };
  }, [currentTimeRef, effectiveSelectionKey, fallbackHandoffRef, hasRestoredPositionRef, source?.id, videoRef]);

  /**
   * Reacts to a failed Direct Play attempt. Returns true only when this same
   * episode is reloaded (next candidate, or the server fallback session); every
   * terminal path shows the failure instead and returns false, so callers can drop
   * state that must not leak into a later session.
   */
  const requestServerFallback = useCallback(async (
    reason?: unknown,
    clientDecodeFallbackReason?: ClientDecodeFallbackReason,
    options?: PlaybackFallbackOptions,
  ): Promise<boolean> => {
    if (clientDecodeFallbackReason && !remoteHttpSource) {
      setClientDecodeFallback(clientDecodeFallbackReason);
    }
    // A silent native audio track is not a container/codec guess any more: the retry must re-encode
    // the audio track even when the browser claims to decode it.
    if (options?.forceAudioTranscode) setForceAudioTranscode(true);
    const skipRotation = options?.skipCandidateRotation === true || clientDecodeFallbackReason === "unviable";
    if (playbackPlan?.type === "DIRECT" && hasNextCandidate && !skipRotation) {
      captureFallbackPosition();
      if (candidate) {
        if (candidate.kind === rememberedCandidate()) clearRememberedCandidate();
        const failedKind = candidate.kind;
        const failedUrl = candidate.url;
        setFailedCandidates((current) => ({
          kinds: current.kinds.includes(failedKind) ? current.kinds : [...current.kinds, failedKind],
          urls: current.urls.includes(failedUrl) ? current.urls : [...current.urls, failedUrl],
        }));
      }
      setFailedStreamUrl(null);
      setPlaybackFailure(null);
      return true;
    }
    if (remoteHttpSource) {
      setFailedStreamUrl(streamUrl || null);
      setPlaybackFailure(classifyPlayerEngineFailure(reason));
      return false;
    }
    if (
      playbackAttempt !== 0 ||
      playbackPlan?.type !== "DIRECT" ||
      fallbackRequestedRef.current
    ) {
      setFailedStreamUrl(streamUrl || null);
      setPlaybackFailure(classifyPlayerEngineFailure(reason));
      return false;
    }
    fallbackRequestedRef.current = true;
    captureFallbackPosition();
    const sessionId = playbackSessionIdRef.current;
    const fallbackGeneration = fallbackGenerationRef.current;
    if (sessionId) await stopActiveSession(sessionId);
    if (fallbackGeneration !== fallbackGenerationRef.current) return false;
    if (playbackSessionIdRef.current === sessionId) {
      playbackSessionIdRef.current = null;
      resetSequence();
    }
    setPlaybackFailure(null);
    setFailedStreamUrl(null);
    setPlaybackAttempt(1);
    return true;
  }, [candidate, captureFallbackPosition, hasNextCandidate, playbackAttempt, playbackPlan?.type, playbackSessionIdRef, remoteHttpSource, resetSequence, setForceAudioTranscode, setPlaybackAttempt, stopActiveSession, streamUrl]);

  useEffect(() => {
    fallbackGenerationRef.current += 1;
    resetReportingClock();
    hasRestoredPositionRef.current = false;
    if (fallbackHandoffRef) fallbackHandoffRef.current = null;
    fallbackRequestedRef.current = false;
    setPlaybackAttempt(0);
    setFailedCandidates({ kinds: [], urls: [] });
    setFailedStreamUrl(null);
    setPlaybackFailure(null);
    setFallbackLoading(false);
    setClientEngineActive(false);
    setFallbackSpeedX(null);
    setClientDecodeFallback(null);
    setForceAudioTranscode(false);
    currentTimeRef.current = 0;
    durationRef.current = 0;
    bufferedEndRef.current = 0;
    setCurrentTime(0);
    setDuration(0);
    setBufferedEnd(0);
  }, [bufferedEndRef, currentTimeRef, durationRef, fallbackHandoffRef, hasRestoredPositionRef, itemId, requestedAudioStreamIndex, requestedMaxHeight, requestedSourceId, resetReportingClock, setBufferedEnd, setCurrentTime, setDuration, setForceAudioTranscode, setPlaybackAttempt]);

  return {
    candidates,
    candidate,
    hasNextCandidate,
    streamUrl,
    failedStreamUrl,
    setFailedStreamUrl,
    playbackFailure,
    setPlaybackFailure,
    fallbackLoading,
    setFallbackLoading,
    fallbackSpeedX,
    setFallbackSpeedX,
    clientEngineActive,
    setClientEngineActive,
    clientDecodeFallback,
    requestServerFallback,
  };
}
