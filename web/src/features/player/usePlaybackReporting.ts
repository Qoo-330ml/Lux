import { useCallback, useEffect, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { PlaybackEventState } from "../../lib/api/types";
import { TICKS_PER_SECOND } from "./player-page-helpers";

export const PROGRESS_REPORT_INTERVAL_MS = 10_000;
export const PLAYBACK_HEARTBEAT_INTERVAL_MS = 60_000;

type VideoRef = { current: HTMLVideoElement | null };
type SessionIdRef = { current: string | null };

export type PlaybackClockSnapshot = {
  currentTime: number;
  duration: number | null;
};

type PlaybackClockSnapshotRef = { current: PlaybackClockSnapshot | null };

export function capturePlaybackClockSnapshot(
  video: HTMLVideoElement | null | undefined,
): PlaybackClockSnapshot | null {
  if (!video) return null;
  const currentTime = Number.isFinite(video.currentTime) ? Math.max(0, video.currentTime) : 0;
  const duration = Number.isFinite(video.duration) && video.duration >= 0 ? video.duration : null;
  return { currentTime, duration };
}

function matchesStoppedBootstrap(
  query: { queryKey: readonly unknown[]; state: { data?: unknown } },
  targetSessionId: string,
): boolean {
  return query.queryKey[0] === "playback-bootstrap"
    && (query.state.data as { session?: { sessionId?: string } } | undefined)?.session?.sessionId === targetSessionId;
}

function matchesStoppedSession(
  query: { queryKey: readonly unknown[]; state: { data?: unknown } },
  targetSessionId: string,
): boolean {
  return query.queryKey[0] === "web-playback-session"
    && (query.state.data as { sessionId?: string } | undefined)?.sessionId === targetSessionId;
}

export type StopActiveSessionOptions = {
  /** Reset inactive `playback-bootstrap` entries instead of only marking them stale. */
  resetBootstrap?: boolean;
};

export type PlaybackReporting = {
  reportPlayback: (
    state: PlaybackEventState,
    force?: boolean,
    keepalive?: boolean,
    videoOverride?: HTMLVideoElement | null,
    sessionIdOverride?: string | null,
  ) => Promise<unknown> | undefined;
  stopActiveSession: (
    sessionId: string | null,
    keepalive?: boolean,
    options?: StopActiveSessionOptions,
  ) => Promise<void>;
  stopSessionHeartbeat: (sessionId?: string | null) => void;
  resetStoppedBootstrapCache: (sessionId: string | null) => void;
  recoverRetiredSessionCache: (sessionId: string | null) => void;
  markStarted: () => void;
  resetReportingClock: () => void;
  resetSequence: () => void;
};

type PlaybackReportingOptions = {
  sessionIdRef: SessionIdRef;
  videoRef: VideoRef;
  lastVideoRef: VideoRef;
  /** Snapshot captured immediately before `runtime.destroy()` resets `<video>`. */
  lastPlaybackSnapshotRef?: PlaybackClockSnapshotRef;
  /** Current session id; only used to drive the 60s heartbeat. */
  sessionId: string | null;
  /** Monotonic query update timestamp so a newly recreated session restarts the heartbeat. */
  sessionUpdatedAt?: number;
};

/**
 * Owns the web playback telemetry surface: the throttled progress reporter, the
 * session stop request, the 60s heartbeat, and the pagehide/unmount flush.
 *
 * Sequencing and throttling semantics are load-bearing (the server rejects stale
 * sequences), so this hook keeps the exact same rules as the original inline
 * implementation in PlayerPage.
 */
export function usePlaybackReporting({
  sessionIdRef,
  videoRef,
  lastVideoRef,
  lastPlaybackSnapshotRef,
  sessionId,
  sessionUpdatedAt = 0,
}: PlaybackReportingOptions): PlaybackReporting {
  const queryClient = useQueryClient();
  const lastProgressReportRef = useRef(0);
  const hasStartedRef = useRef(false);
  const playbackSequenceRef = useRef(0);
  const heartbeatIntervalRef = useRef<number | null>(null);
  const stoppedHeartbeatRef = useRef<{ sessionId: string; updatedAt: number } | null>(null);
  const activeSessionRef = useRef({ sessionId, updatedAt: sessionUpdatedAt });
  activeSessionRef.current = { sessionId, updatedAt: sessionUpdatedAt };

  const stopSessionHeartbeat = useCallback((targetSessionId?: string | null) => {
    const active = activeSessionRef.current;
    const target = targetSessionId ?? active.sessionId;
    if (target && target === active.sessionId) {
      stoppedHeartbeatRef.current = { sessionId: target, updatedAt: active.updatedAt };
      if (heartbeatIntervalRef.current !== null) {
        window.clearInterval(heartbeatIntervalRef.current);
        heartbeatIntervalRef.current = null;
      }
    }
  }, []);

  const resetStoppedBootstrapCache = useCallback((targetSessionId: string | null) => {
    if (!targetSessionId) return;
    const inactiveBootstraps = queryClient.getQueryCache().findAll({
      predicate: (query) => matchesStoppedBootstrap(query, targetSessionId) && query.getObserversCount() === 0,
    });
    if (inactiveBootstraps.length === 0) return;
    // Inactive bootstrap entries stay registered in the cache (so variant
    // bookkeeping remains intact) while dropping the stopped session payload
    // so reopening the same item immediately creates a new session.
    void queryClient.resetQueries({
      predicate: (query) => matchesStoppedBootstrap(query, targetSessionId) && query.getObserversCount() === 0,
    });
  }, [queryClient]);

  const recoverRetiredSessionCache = useCallback((targetSessionId: string | null) => {
    if (!targetSessionId) return;
    queryClient.removeQueries({
      predicate: (query) => matchesStoppedSession(query, targetSessionId),
    });
    const matchingBootstraps = queryClient.getQueryCache().findAll({
      predicate: (query) => matchesStoppedBootstrap(query, targetSessionId),
    });
    if (matchingBootstraps.length > 0) {
      void queryClient.resetQueries({
        predicate: (query) => matchesStoppedBootstrap(query, targetSessionId),
      });
    }
  }, [queryClient]);

  const clearPlaybackSessionCaches = useCallback((targetSessionId: string, resetBootstrap = false) => {
    queryClient.removeQueries({
      predicate: (query) => matchesStoppedSession(query, targetSessionId),
    });
    const matchingBootstraps = queryClient.getQueryCache().findAll({
      predicate: (query) => matchesStoppedBootstrap(query, targetSessionId),
    });
    if (matchingBootstraps.length === 0) return;
    if (resetBootstrap && matchingBootstraps.some((query) => query.getObserversCount() === 0)) {
      resetStoppedBootstrapCache(targetSessionId);
    }
    const remainingToInvalidate = resetBootstrap
      ? matchingBootstraps.some((query) => query.getObserversCount() > 0)
      : true;
    if (remainingToInvalidate) {
      // Keep cached data intact while a mounted switch relies on `placeholderData`,
      // and avoid spawning a ghost session while sitting on ENDED or pagehide.
      void queryClient.invalidateQueries({
        predicate: (query) => matchesStoppedBootstrap(query, targetSessionId)
          && (!resetBootstrap || query.getObserversCount() > 0),
        refetchType: "none",
      });
    }
  }, [queryClient, resetStoppedBootstrapCache]);

  const reportPlayback = useCallback(
    (
      state: PlaybackEventState,
      force = false,
      keepalive = false,
      videoOverride?: HTMLVideoElement | null,
      sessionIdOverride?: string | null,
    ) => {
      const video = videoOverride ?? videoRef.current;
      const snapshot = state === "STOPPED" ? lastPlaybackSnapshotRef?.current ?? null : null;
      if ((!video && !snapshot) || (state === "STOPPED" && !hasStartedRef.current)) return undefined;
      const now = Date.now();
      if (!force && now - lastProgressReportRef.current < PROGRESS_REPORT_INTERVAL_MS) return undefined;
      const currentTimeSeconds = snapshot
        ? snapshot.currentTime
        : (video && Number.isFinite(video.currentTime) ? video.currentTime : 0);
      const durationSeconds = snapshot
        ? snapshot.duration
        : (video && Number.isFinite(video.duration) && video.duration >= 0 ? video.duration : null);
      const positionTicks = Math.max(0, Math.round(currentTimeSeconds * TICKS_PER_SECOND));
      const durationTicks = durationSeconds !== null ? Math.round(durationSeconds * TICKS_PER_SECOND) : null;
      lastProgressReportRef.current = now;
      const targetSessionId = sessionIdOverride ?? sessionIdRef.current;
      if (!targetSessionId) return undefined;
      const sequence = ++playbackSequenceRef.current;
      const request = api.webPlaybackEvent(
        targetSessionId,
        {
          eventId: `web-${targetSessionId}-${sequence}-${now}`,
          sequence,
          state,
          positionTicks,
          durationTicks,
        },
        keepalive,
      );
      if (state === "STOPPED") {
        return request
          .then(() => {
            clearPlaybackSessionCaches(targetSessionId);
            void queryClient.invalidateQueries({ queryKey: queryKeys.home });
            void queryClient.invalidateQueries({ queryKey: queryKeys.watchHistory });
          })
          .catch(() => undefined);
      } else {
        void request.catch(() => undefined);
        return request;
      }
    },
    [clearPlaybackSessionCaches, lastPlaybackSnapshotRef, queryClient, sessionIdRef, videoRef],
  );

  const stopActiveSession = useCallback((
    targetSessionId: string | null,
    keepalive = false,
    options?: StopActiveSessionOptions,
  ) => {
    if (!targetSessionId) return Promise.resolve();
    if (sessionIdRef.current === targetSessionId) {
      sessionIdRef.current = null;
    }
    stopSessionHeartbeat(targetSessionId);
    const resetBootstrap = options?.resetBootstrap === true;
    clearPlaybackSessionCaches(targetSessionId, resetBootstrap);
    return api.stopWebPlaybackSession(targetSessionId, keepalive)
      .then(() => {
        clearPlaybackSessionCaches(targetSessionId, resetBootstrap);
      })
      .catch(() => undefined);
  }, [clearPlaybackSessionCaches, sessionIdRef, stopSessionHeartbeat]);

  const markStarted = useCallback(() => {
    hasStartedRef.current = true;
  }, []);

  const resetReportingClock = useCallback(() => {
    lastProgressReportRef.current = 0;
    hasStartedRef.current = false;
  }, []);

  const resetSequence = useCallback(() => {
    playbackSequenceRef.current = 0;
  }, []);

  useEffect(() => {
    if (!sessionId) return undefined;
    const stopped = stoppedHeartbeatRef.current;
    if (stopped && stopped.sessionId === sessionId && stopped.updatedAt === sessionUpdatedAt) {
      return undefined;
    }
    stoppedHeartbeatRef.current = null;
    const heartbeat = window.setInterval(() => {
      if (sessionIdRef.current !== sessionId) {
        if (heartbeatIntervalRef.current === heartbeat) {
          window.clearInterval(heartbeat);
          heartbeatIntervalRef.current = null;
        }
        return;
      }
      void api.webPlaybackHeartbeat(sessionId).catch(() => undefined);
    }, PLAYBACK_HEARTBEAT_INTERVAL_MS);
    heartbeatIntervalRef.current = heartbeat;
    return () => {
      window.clearInterval(heartbeat);
      if (heartbeatIntervalRef.current === heartbeat) {
        heartbeatIntervalRef.current = null;
      }
    };
  }, [sessionId, sessionIdRef, sessionUpdatedAt]);

  useEffect(() => {
    const handlePageHide = () => {
      const currentSessionId = sessionIdRef.current;
      void reportPlayback("STOPPED", true, true, undefined, currentSessionId);
      void stopActiveSession(currentSessionId, true);
    };
    window.addEventListener("pagehide", handlePageHide);
    return () => {
      window.removeEventListener("pagehide", handlePageHide);
      const currentSessionId = sessionIdRef.current;
      void reportPlayback("STOPPED", true, false, lastVideoRef.current, currentSessionId);
      void stopActiveSession(currentSessionId, false, { resetBootstrap: true });
    };
  }, [lastVideoRef, reportPlayback, sessionIdRef, stopActiveSession]);

  return {
    reportPlayback,
    stopActiveSession,
    stopSessionHeartbeat,
    resetStoppedBootstrapCache,
    recoverRetiredSessionCache,
    markStarted,
    resetReportingClock,
    resetSequence,
  };
}
