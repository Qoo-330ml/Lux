import { useCallback, useEffect, useMemo, useRef, useState, type MutableRefObject } from "react";
import type { MediaSource, WebPlaybackPlan } from "../../lib/api/types";
import type { ClientDecodeFallbackReason, PlaybackFallbackOptions } from "./client-decode-fallback";
import { classifyPlayerEngineFailure, type PlayerFailure } from "./components/player-diagnostics";
import {
  clearRememberedCandidate,
  directCandidates,
  orderCandidates,
  rememberedCandidate,
} from "./direct-candidates";

export function usePlayerFallbackState({
  itemId,
  requestedSourceId,
  requestedAudioStreamIndex,
  requestedMaxHeight,
  playbackAttempt,
  setPlaybackAttempt,
  setForceAudioTranscode,
  playbackPlan,
  source,
  remoteHttpSource,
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
  playbackAttempt: number;
  setPlaybackAttempt: (value: number) => void;
  setForceAudioTranscode: (value: boolean) => void;
  playbackPlan: WebPlaybackPlan | undefined;
  source: MediaSource | undefined;
  remoteHttpSource: boolean;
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
  const [candidateOffset, setCandidateOffset] = useState(0);
  const [failedStreamUrl, setFailedStreamUrl] = useState<string | null>(null);
  const [playbackFailure, setPlaybackFailure] = useState<PlayerFailure | null>(null);
  const [fallbackLoading, setFallbackLoading] = useState(false);
  const [fallbackSpeedX, setFallbackSpeedX] = useState<number | null>(null);
  const [clientEngineActive, setClientEngineActive] = useState(false);
  const [clientDecodeFallback, setClientDecodeFallback] = useState<ClientDecodeFallbackReason | null>(null);
  const fallbackRequestedRef = useRef(false);
  const fallbackGenerationRef = useRef(0);

  // The remembered kind is read once per plan so recording a success below cannot reorder a ladder
  // that is already being walked.
  const candidates = useMemo(
    () => orderCandidates(directCandidates(playbackPlan, source), rememberedCandidate()),
    [playbackPlan, source],
  );
  const candidate = candidates[Math.min(candidateOffset, candidates.length - 1)];
  const hasNextCandidate = candidateOffset + 1 < candidates.length;
  const streamUrl = playbackPlan?.type === "DIRECT"
    ? candidate?.url ?? playbackPlan.url
    : playbackPlan?.type === "SERVER_HLS"
      ? playbackPlan.manifestUrl
      : "";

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
    if (clientDecodeFallbackReason) setClientDecodeFallback(clientDecodeFallbackReason);
    // A silent native audio track is not a container/codec guess any more: the retry must re-encode
    // the audio track even when the browser claims to decode it.
    if (options?.forceAudioTranscode) setForceAudioTranscode(true);
    if (playbackPlan?.type === "DIRECT" && hasNextCandidate) {
      if (candidate && candidate.kind === rememberedCandidate()) clearRememberedCandidate();
      setCandidateOffset((offset) => offset + 1);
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
  }, [candidate, hasNextCandidate, playbackAttempt, playbackPlan?.type, playbackSessionIdRef, remoteHttpSource, resetSequence, stopActiveSession, streamUrl]);

  useEffect(() => {
    fallbackGenerationRef.current += 1;
    resetReportingClock();
    hasRestoredPositionRef.current = false;
    fallbackRequestedRef.current = false;
    setPlaybackAttempt(0);
    setCandidateOffset(0);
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
  }, [bufferedEndRef, currentTimeRef, durationRef, hasRestoredPositionRef, itemId, requestedAudioStreamIndex, requestedMaxHeight, requestedSourceId, resetReportingClock, setBufferedEnd, setCurrentTime, setDuration]);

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
