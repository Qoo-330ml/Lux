import { useEffect, useRef } from "react";
import type { WebPlaybackSession } from "../../lib/api/types";
import type { PlaybackClockSnapshot, PlaybackReporting } from "./usePlaybackReporting";

type Ref<T> = { current: T };

export type RetiredSessionMarker = {
  sessionId: string;
  updatedAt: number;
};

type PlaybackSessionGateOptions = {
  playbackKey: string;
  sessionGateKey: string;
  setSessionGateKey: (key: string) => void;
  playbackSession: WebPlaybackSession | undefined;
  sessionUpdatedAt?: number;
  playbackSessionIdRef: Ref<string | null>;
  sessionStartedRef: Ref<boolean>;
  endedRetiredSessionRef?: Ref<RetiredSessionMarker | null>;
  lastVideoRef: Ref<HTMLVideoElement | null>;
  lastPlaybackSnapshotRef?: Ref<PlaybackClockSnapshot | null>;
  reportPlayback: PlaybackReporting["reportPlayback"];
  stopActiveSession: PlaybackReporting["stopActiveSession"];
  resetStoppedBootstrapCache: PlaybackReporting["resetStoppedBootstrapCache"];
  recoverRetiredSessionCache?: PlaybackReporting["recoverRetiredSessionCache"];
  resetSequence: () => void;
};

/**
 * Serializes session replacement. The previous session flushes its final
 * `STOPPED` event and stops through a promise chain before the gate key flips,
 * so the next session query can never start while the old session is still
 * shutting down. Retired/stopping session IDs are tracked so a rapid `A -> B -> A`
 * switch never re-activates a session currently being `DELETE`d.
 */
export function usePlaybackSessionGate({
  playbackKey,
  sessionGateKey,
  setSessionGateKey,
  playbackSession,
  sessionUpdatedAt = 0,
  playbackSessionIdRef,
  sessionStartedRef,
  endedRetiredSessionRef,
  lastVideoRef,
  lastPlaybackSnapshotRef,
  reportPlayback,
  stopActiveSession,
  resetStoppedBootstrapCache,
  recoverRetiredSessionCache,
  resetSequence,
}: PlaybackSessionGateOptions) {
  const sessionTransitionRef = useRef(Promise.resolve());
  const stoppedBootstrapSessionIdsRef = useRef<Set<string>>(new Set());
  const gateRetiredSessionsRef = useRef<Map<string, number>>(new Map());
  const sessionUpdatedAtRef = useRef(sessionUpdatedAt);
  sessionUpdatedAtRef.current = sessionUpdatedAt;

  useEffect(() => {
    if (sessionGateKey === playbackKey) return undefined;
    const previousSessionId = playbackSessionIdRef.current;
    playbackSessionIdRef.current = null;
    if (previousSessionId) {
      stoppedBootstrapSessionIdsRef.current.add(previousSessionId);
      gateRetiredSessionsRef.current.set(previousSessionId, sessionUpdatedAtRef.current);
    }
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
    if (sessionGateKey !== playbackKey) return undefined;
    const candidateSessionId = playbackSession?.sessionId ?? null;
    const endedMarker = endedRetiredSessionRef?.current ?? null;
    if (
      candidateSessionId
      && endedMarker
      && endedMarker.sessionId === candidateSessionId
      && endedMarker.updatedAt === sessionUpdatedAt
    ) {
      playbackSessionIdRef.current = null;
      return undefined;
    }

    const retiredUpdatedAt = candidateSessionId
      ? gateRetiredSessionsRef.current.get(candidateSessionId)
      : undefined;
    if (candidateSessionId && retiredUpdatedAt !== undefined && retiredUpdatedAt === sessionUpdatedAt) {
      // A fast `A -> B -> A` returned to key A while A's previous session is being torn down.
      // Never re-activate the dying session; wait for its DELETE to settle and then recreate A.
      playbackSessionIdRef.current = null;
      let active = true;
      void sessionTransitionRef.current
        .catch(() => undefined)
        .finally(() => {
          if (!active) return;
          recoverRetiredSessionCache?.(candidateSessionId);
        });
      return () => {
        active = false;
      };
    }

    if (candidateSessionId) {
      if (endedRetiredSessionRef) endedRetiredSessionRef.current = null;
      gateRetiredSessionsRef.current.delete(candidateSessionId);
      sessionStartedRef.current = true;
      for (const stoppedId of Array.from(stoppedBootstrapSessionIdsRef.current)) {
        if (stoppedId !== candidateSessionId) {
          resetStoppedBootstrapCache(stoppedId);
          stoppedBootstrapSessionIdsRef.current.delete(stoppedId);
        }
      }
    }
    playbackSessionIdRef.current = candidateSessionId;
    resetSequence();
    return undefined;
  }, [
    endedRetiredSessionRef,
    playbackKey,
    playbackSession?.sessionId,
    playbackSessionIdRef,
    recoverRetiredSessionCache,
    resetSequence,
    resetStoppedBootstrapCache,
    sessionGateKey,
    sessionStartedRef,
    sessionUpdatedAt,
  ]);

  useEffect(() => () => {
    for (const stoppedId of stoppedBootstrapSessionIdsRef.current) {
      resetStoppedBootstrapCache(stoppedId);
    }
    stoppedBootstrapSessionIdsRef.current.clear();
    gateRetiredSessionsRef.current.clear();
  }, [resetStoppedBootstrapCache]);
}
