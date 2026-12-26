import { useEffect, useRef } from "react";
import type { WebPlaybackSession } from "../../lib/api/types";
import type { PlaybackClockSnapshot, PlaybackReporting } from "./usePlaybackReporting";

type Ref<T> = { current: T };

type PlaybackSessionGateOptions = {
  playbackKey: string;
  sessionGateKey: string;
  setSessionGateKey: (key: string) => void;
  playbackSession: WebPlaybackSession | undefined;
  playbackSessionIdRef: Ref<string | null>;
  sessionStartedRef: Ref<boolean>;
  lastVideoRef: Ref<HTMLVideoElement | null>;
  lastPlaybackSnapshotRef?: Ref<PlaybackClockSnapshot | null>;
  reportPlayback: PlaybackReporting["reportPlayback"];
  stopActiveSession: PlaybackReporting["stopActiveSession"];
  resetStoppedBootstrapCache: PlaybackReporting["resetStoppedBootstrapCache"];
  resetSequence: () => void;
};

/**
 * Serializes session replacement. The previous session flushes its final
 * `STOPPED` event and stops through a promise chain before the gate key flips,
 * so the next session query can never start while the old session is still
 * shutting down. The gate key only opens for the transition that created it.
 */
export function usePlaybackSessionGate({
  playbackKey,
  sessionGateKey,
  setSessionGateKey,
  playbackSession,
  playbackSessionIdRef,
  sessionStartedRef,
  lastVideoRef,
  lastPlaybackSnapshotRef,
  reportPlayback,
  stopActiveSession,
  resetStoppedBootstrapCache,
  resetSequence,
}: PlaybackSessionGateOptions) {
  const sessionTransitionRef = useRef(Promise.resolve());
  const stoppedBootstrapSessionIdsRef = useRef<Set<string>>(new Set());

  useEffect(() => {
    if (sessionGateKey === playbackKey) return undefined;
    const previousSessionId = playbackSessionIdRef.current;
    playbackSessionIdRef.current = null;
    if (previousSessionId) stoppedBootstrapSessionIdsRef.current.add(previousSessionId);
    const stopEvent = previousSessionId
      ? reportPlayback("STOPPED", true, false, lastVideoRef.current, previousSessionId)
      : undefined;
    if (lastPlaybackSnapshotRef) lastPlaybackSnapshotRef.current = null;
    resetSequence();
    let active = true;
    sessionTransitionRef.current = sessionTransitionRef.current
      .catch(() => undefined)
      .then(() => Promise.resolve(stopEvent).catch(() => undefined))
      .then(() => previousSessionId ? stopActiveSession(previousSessionId) : undefined)
      .finally(() => {
        if (active) setSessionGateKey(playbackKey);
      });
    return () => {
      active = false;
    };
  }, [lastPlaybackSnapshotRef, lastVideoRef, playbackKey, playbackSessionIdRef, reportPlayback, resetSequence, sessionGateKey, setSessionGateKey, stopActiveSession]);

  useEffect(() => {
    if (sessionGateKey !== playbackKey) return;
    if (playbackSession?.sessionId) {
      sessionStartedRef.current = true;
      for (const stoppedId of Array.from(stoppedBootstrapSessionIdsRef.current)) {
        if (stoppedId !== playbackSession.sessionId) {
          resetStoppedBootstrapCache(stoppedId);
          stoppedBootstrapSessionIdsRef.current.delete(stoppedId);
        }
      }
    }
    playbackSessionIdRef.current = playbackSession?.sessionId ?? null;
    resetSequence();
  }, [playbackKey, playbackSession?.sessionId, playbackSessionIdRef, resetSequence, resetStoppedBootstrapCache, sessionGateKey, sessionStartedRef]);

  useEffect(() => () => {
    for (const stoppedId of stoppedBootstrapSessionIdsRef.current) {
      resetStoppedBootstrapCache(stoppedId);
    }
    stoppedBootstrapSessionIdsRef.current.clear();
  }, [resetStoppedBootstrapCache]);
}
