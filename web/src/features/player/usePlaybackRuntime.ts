import { useCallback, useEffect, useRef } from "react";
import type { MediaSource, PlaybackState, WebPlaybackPlan } from "../../lib/api/types";
import {
  NativeVideoEngine,
  PLAYBACK_PERFORMANCE_EVENT,
  type PlaybackEngine,
} from "./playback-engine";
import type { DirectCandidate } from "./direct-candidates";
import type {
  ClientDecodeFallbackReason,
  PlaybackFallbackOptions,
} from "./client-decode-fallback";
import { LegacyPlaybackEngineAdapter } from "./core/legacy-engine-adapter";
import { LuxPlayerRuntime } from "./core/player-runtime";
import { classifyPlayerEngineFailure } from "./components/player-diagnostics";
import { createPlaybackTimelineScheduler } from "./player-timeline-scheduler";
import {
  attemptAutoStartPlayback,
  createAutoStartPlaybackGate,
  settleAutoStartPlaybackAfterFailure,
} from "./player-autostart";
import { TICKS_PER_SECOND, useClientEngine } from "./player-page-helpers";
import { resolvePlaybackEngine } from "./playback-runtime-engine";
import { createPlaybackWatchdogController } from "./playback-runtime-watchdogs";
import {
  capturePlaybackClockSnapshot,
  type PlaybackClockSnapshot,
  type PlaybackReporting,
} from "./usePlaybackReporting";
import type { PlaybackFallbackHandoff } from "./usePlayerFallbackState";

export const TIMELINE_UI_UPDATE_INTERVAL_MS = 100;

export type PlaybackEngineHandoff = {
  playbackKey: string;
  sourceId: string;
  currentTime: number;
  playing: boolean;
};

type Ref<T> = { current: T };

type PlaybackRuntimeOptions = {
  playbackKey: string;
  selectionKey?: string;
  source: MediaSource | undefined;
  playbackPlan: WebPlaybackPlan | undefined;
  streamUrl: string;
  poster: string | null | undefined;
  candidate: DirectCandidate | undefined;
  candidates: readonly DirectCandidate[];
  hasNextCandidate: boolean;
  remoteHttpSource: boolean;
  clientMkvSourceUrl: string | null;
  playbackData?: PlaybackState;
  playbackDataRef: Ref<PlaybackState | undefined>;
  hasRestoredPositionRef: Ref<boolean>;
  fallbackHandoffRef?: Ref<PlaybackFallbackHandoff | null>;
  videoRef: Ref<HTMLVideoElement | null>;
  lastPlaybackSnapshotRef?: Ref<PlaybackClockSnapshot | null>;
  /**
   * The mounted `<video>`, mirrored into React state (see `usePlayerVideoElement`).
   *
   * The page unmounts the surface while it renders a loading state — notably while the replacement
   * session of a Direct Play fallback is still pending — and mounts a fresh element afterwards. The
   * engine load must follow that element: without it the effect can run once with no element, bail,
   * and never run again because the plan and URL are then identical to the render that bailed.
   */
  videoElement: HTMLVideoElement | null;
  engineRef: Ref<PlaybackEngine | null>;
  runtimeRef: Ref<LuxPlayerRuntime | null>;
  currentTimeRef: Ref<number>;
  durationRef: Ref<number>;
  bufferedEndRef: Ref<number>;
  isDraggingScrubberRef: Ref<boolean>;
  playbackSessionIdRef: Ref<string | null>;
  reportPlayback: PlaybackReporting["reportPlayback"];
  stopActiveSession: PlaybackReporting["stopActiveSession"];
  markStarted: () => void;
  /** Playback reached the media end without looping; the page decides what is next. */
  onPlaybackEnded?: () => void;
  /** Called right as `ENDED` tears down a session so heartbeat & gate retire it immediately. */
  onSessionEnded?: (sessionId: string) => void;
  /** Viewer replayed or sought back after `ENDED` tore down the session. */
  onReplayAfterEnded?: (options: { currentTime: number; playing: boolean }) => void;
  /** One-shot request: start playing once this session finished loading. */
  autoStartPlayback?: boolean;
  /** The viewer resumed playback or moved the playhead inside this episode. */
  onPlaybackInterrupted?: () => void;
  /** True when this same episode reloads (server fallback or candidate retry). */
  requestServerFallback: (
    reason?: unknown,
    clientDecodeFallback?: ClientDecodeFallbackReason,
    options?: PlaybackFallbackOptions,
  ) => Promise<boolean>;
  setCurrentTime: (value: number) => void;
  setDuration: (value: number) => void;
  setBufferedEnd: (value: number) => void;
  setPlaying: (value: boolean) => void;
  setBuffering?: (value: boolean) => void;
  setControlsVisible: (value: boolean) => void;
  setControlActivity: (updater: (activity: number) => number) => void;
  setFailedStreamUrl: (value: string | null) => void;
  setPlaybackFailure: (value: ReturnType<typeof classifyPlayerEngineFailure> | null) => void;
  setFallbackLoading: (value: boolean) => void;
  setFallbackSpeedX: (value: number | null) => void;
  setClientEngineActive: (value: boolean) => void;
};

/**
 * Loads the stream into the playback runtime and mirrors runtime events into page
 * state. The resume position, engine handoff across source/candidate switches and
 * the candidate metadata timeout are all part of this one lifecycle, so they move
 * together from PlayerPage.
 */
export function usePlaybackRuntime({
  playbackKey,
  selectionKey,
  source,
  playbackPlan,
  streamUrl,
  poster,
  candidate,
  candidates,
  hasNextCandidate,
  remoteHttpSource,
  clientMkvSourceUrl,
  playbackData,
  playbackDataRef,
  hasRestoredPositionRef,
  fallbackHandoffRef,
  videoRef,
  lastPlaybackSnapshotRef,
  videoElement,
  engineRef,
  runtimeRef,
  currentTimeRef,
  durationRef,
  bufferedEndRef,
  isDraggingScrubberRef,
  playbackSessionIdRef,
  reportPlayback,
  stopActiveSession,
  markStarted,
  onPlaybackEnded,
  onSessionEnded,
  onReplayAfterEnded,
  autoStartPlayback,
  onPlaybackInterrupted,
  requestServerFallback,
  setCurrentTime,
  setDuration,
  setBufferedEnd,
  setPlaying,
  setBuffering,
  setControlsVisible,
  setControlActivity,
  setFailedStreamUrl,
  setPlaybackFailure,
  setFallbackLoading,
  setFallbackSpeedX,
  setClientEngineActive,
}: PlaybackRuntimeOptions) {
  const playbackEngineHandoffRef = useRef<PlaybackEngineHandoff | null>(null);
  // The ended callback is read through a ref so a changing page callback never
  // re-runs the engine loading effect below.
  const onPlaybackEndedRef = useRef(onPlaybackEnded);
  const onSessionEndedRef = useRef(onSessionEnded);
  const onReplayAfterEndedRef = useRef(onReplayAfterEnded);
  const onPlaybackInterruptedRef = useRef(onPlaybackInterrupted);
  const setBufferingRef = useRef(setBuffering);
  // The auto start request survives the page stripping the router marker right
  // after mount, and is consumed once so a source switch does not replay it.
  const autoStartGateRef = useRef(createAutoStartPlaybackGate(autoStartPlayback === true));

  useEffect(() => {
    onPlaybackEndedRef.current = onPlaybackEnded;
  }, [onPlaybackEnded]);

  useEffect(() => {
    onSessionEndedRef.current = onSessionEnded;
  }, [onSessionEnded]);

  useEffect(() => {
    onReplayAfterEndedRef.current = onReplayAfterEnded;
  }, [onReplayAfterEnded]);

  useEffect(() => {
    onPlaybackInterruptedRef.current = onPlaybackInterrupted;
  }, [onPlaybackInterrupted]);

  useEffect(() => {
    setBufferingRef.current = setBuffering;
  }, [setBuffering]);

  useEffect(() => {
    if (autoStartPlayback) autoStartGateRef.current.request();
  }, [autoStartPlayback]);

  const restorePlaybackPosition = useCallback(() => {
    if (hasRestoredPositionRef.current) return;
    const video = videoRef.current;
    const playbackData = playbackDataRef.current;
    if (!video || !playbackData) return;
    if (video.readyState < 1 && !Number.isFinite(video.duration)) return;
    hasRestoredPositionRef.current = true;
    const resumeTicks = playbackData.positionTicks ?? 0;
    if (playbackData.isPlayed || resumeTicks <= 0) return;
    const resumeSeconds = resumeTicks / TICKS_PER_SECOND;
    if (!Number.isFinite(video.duration) || resumeSeconds < video.duration) {
      video.currentTime = resumeSeconds;
    }
  }, [hasRestoredPositionRef, playbackDataRef, videoRef]);

  useEffect(() => {
    restorePlaybackPosition();
  }, [playbackData, restorePlaybackPosition]);

  useEffect(() => {
    // `videoElement` is the reactive copy of the mounted element. The fallback path unmounts the
    // surface while the replacement session is pending, so this effect can run with no element at
    // all; bailing is only safe because the same state value brings the effect back once the
    // element is mounted again, even when the plan and the stream URL are already final. The guard
    // must therefore test the element itself, not `engineRef` (which the ref callback fills in one
    // render earlier) so one plan is loaded exactly once.
    if (!videoElement || !streamUrl) return;
    if (lastPlaybackSnapshotRef) lastPlaybackSnapshotRef.current = null;
    const initialEngine = engineRef.current ?? new NativeVideoEngine(videoElement);
    const runtime = runtimeRef.current ?? new LuxPlayerRuntime();
    runtimeRef.current = runtime;
    engineRef.current = initialEngine;
    let activeEngine: PlaybackEngine = initialEngine;
    let performanceElement: HTMLVideoElement | null = null;
    let pendingHandoffSeekTime: number | null = null;
    let endedSessionTornDown = false;
    let waitingForBuffer = false;
    let waitingAtTime = 0;
    let cancelled = false;
    setBufferingRef.current?.(false);

    const timelineScheduler = createPlaybackTimelineScheduler(
      (snapshot) => {
        if (!isDraggingScrubberRef.current) setCurrentTime(snapshot.currentTime);
        setDuration(snapshot.duration);
        setBufferedEnd(snapshot.bufferedEnd);
      },
      undefined,
      undefined,
      { minIntervalMs: TIMELINE_UI_UPDATE_INTERVAL_MS },
    );

    const syncSnapshot = (
      snapshot: { currentTime: number; duration: number | null; bufferedEnd?: number },
      immediate = false,
    ) => {
      const ranges = activeEngine.element.buffered;
      const next = {
        currentTime: snapshot.currentTime,
        duration: snapshot.duration ?? 0,
        bufferedEnd: snapshot.bufferedEnd
          ?? (ranges.length > 0 ? ranges.end(ranges.length - 1) : snapshot.currentTime),
      };
      currentTimeRef.current = next.currentTime;
      durationRef.current = next.duration;
      bufferedEndRef.current = next.bufferedEnd;
      timelineScheduler.schedule(next, immediate);
    };

    const hasPendingEngineHandoff = () => {
      const sourceId = source?.id ?? "";
      const fallbackHandoff = fallbackHandoffRef?.current;
      if (
        fallbackHandoff
        && selectionKey !== undefined
        && fallbackHandoff.selectionKey === selectionKey
        && fallbackHandoff.sourceId === sourceId
      ) {
        return true;
      }
      const engineHandoff = playbackEngineHandoffRef.current;
      return Boolean(
        engineHandoff
        && engineHandoff.playbackKey === playbackKey
        && engineHandoff.sourceId === sourceId,
      );
    };

    const restoreEngineHandoff = async () => {
      const sourceId = source?.id ?? "";
      const fallbackHandoff = fallbackHandoffRef?.current;
      const matchedFallback = fallbackHandoff
        && selectionKey !== undefined
        && fallbackHandoff.selectionKey === selectionKey
        && fallbackHandoff.sourceId === sourceId
        ? fallbackHandoff
        : null;
      const engineHandoff = playbackEngineHandoffRef.current;
      const matchedEngine = engineHandoff
        && engineHandoff.playbackKey === playbackKey
        && engineHandoff.sourceId === sourceId
        ? engineHandoff
        : null;
      const handoff = matchedFallback ?? matchedEngine;
      if (!handoff) return;

      if (matchedFallback && fallbackHandoffRef) {
        fallbackHandoffRef.current = null;
      }
      if (matchedEngine) {
        playbackEngineHandoffRef.current = null;
      }

      if (Number.isFinite(handoff.currentTime) && handoff.currentTime >= 0) {
        hasRestoredPositionRef.current = true;
        currentTimeRef.current = handoff.currentTime;
        setCurrentTime(handoff.currentTime);
        activeEngine.seek(handoff.currentTime);
        if (
          handoff.currentTime > 0
          && activeEngine.element.readyState < 1
          && !Number.isFinite(activeEngine.element.duration)
        ) {
          pendingHandoffSeekTime = handoff.currentTime;
        }
      }
      if (handoff.playing) {
        autoStartGateRef.current.consume();
        await activeEngine.play().catch(() => undefined);
      } else if (!autoStartGateRef.current.peek()) {
        activeEngine.pause();
      }
    };

    const watchdogs = createPlaybackWatchdogController({
      initialEngine,
      getActiveEngine: () => activeEngine,
      isCancelled: () => cancelled,
      playbackPlan,
      source,
      candidate,
      hasNextCandidate,
      remoteHttpSource,
      autoStartGate: autoStartGateRef.current,
      requestServerFallback,
      setFallbackSpeedX,
    });

    const removeRuntimeSubscription = runtime.subscribeEvents((event) => {
      if (cancelled) return;
      switch (event.type) {
        case "SOURCE_READY":
          syncSnapshot(event.snapshot, true);
          if (pendingHandoffSeekTime !== null) {
            const targetTime = pendingHandoffSeekTime;
            pendingHandoffSeekTime = null;
            currentTimeRef.current = targetTime;
            setCurrentTime(targetTime);
            activeEngine.seek(targetTime);
          } else if (!hasPendingEngineHandoff()) {
            restorePlaybackPosition();
          }
          void restoreEngineHandoff();
          break;
        case "PLAYING":
          waitingForBuffer = false;
          setBufferingRef.current?.(false);
          onPlaybackInterruptedRef.current?.();
          if (endedSessionTornDown) {
            endedSessionTornDown = false;
            const video = initialEngine.element;
            const mediaDuration = Number.isFinite(video.duration) && video.duration > 0
              ? video.duration
              : durationRef.current;
            const rawPosition = Number.isFinite(video.currentTime) ? Math.max(0, video.currentTime) : 0;
            const replayPosition = mediaDuration > 0 && rawPosition >= mediaDuration - 0.5 ? 0 : rawPosition;
            onReplayAfterEndedRef.current?.({ currentTime: replayPosition, playing: true });
          }
          markStarted();
          setPlaying(true);
          setControlsVisible(true);
          setControlActivity((activity) => activity + 1);
          void reportPlayback("PLAYING", true, false, initialEngine.element);
          break;
        case "PAUSED":
          waitingForBuffer = false;
          setBufferingRef.current?.(false);
          if (event.snapshot) syncSnapshot(event.snapshot, true);
          setPlaying(false);
          setControlsVisible(true);
          if (!event.snapshot?.ended) {
            void reportPlayback("PAUSED", true, false, initialEngine.element);
          }
          break;
        case "WAITING": {
          const snapshot = activeEngine.snapshot();
          waitingForBuffer = true;
          waitingAtTime = snapshot.currentTime;
          syncSnapshot(snapshot, true);
          setBufferingRef.current?.(true);
          setControlsVisible(true);
          break;
        }
        case "SEEK_START":
          currentTimeRef.current = event.position;
          setCurrentTime(event.position);
          if (endedSessionTornDown) {
            endedSessionTornDown = false;
            onReplayAfterEndedRef.current?.({
              currentTime: Number.isFinite(event.position) ? Math.max(0, event.position) : 0,
              playing: !initialEngine.element.paused,
            });
          }
          break;
        case "SEEKED":
          syncSnapshot(event.snapshot, true);
          onPlaybackInterruptedRef.current?.();
          if (endedSessionTornDown) {
            endedSessionTornDown = false;
            onReplayAfterEndedRef.current?.({
              currentTime: event.snapshot.currentTime,
              playing: !initialEngine.element.paused,
            });
          }
          break;
        case "TIME_UPDATE":
          syncSnapshot(event.snapshot);
          if (waitingForBuffer && event.snapshot.currentTime > waitingAtTime + 0.01) {
            waitingForBuffer = false;
            setBufferingRef.current?.(false);
          }
          if (!initialEngine.element.ended) {
            void reportPlayback(
              initialEngine.element.paused ? "PAUSED" : "PLAYING",
              false,
              false,
              initialEngine.element,
            );
          }
          break;
        case "ENDED": {
          waitingForBuffer = false;
          setBufferingRef.current?.(false);
          syncSnapshot(event.snapshot, true);
          if (initialEngine.element.loop) {
            runtime.seek(0);
            currentTimeRef.current = 0;
            setCurrentTime(0);
            void runtime.play().catch((cause) => {
              if (!cancelled) {
                setFailedStreamUrl(streamUrl);
                setPlaybackFailure(classifyPlayerEngineFailure(cause));
              }
            });
            break;
          }
          setPlaying(false);
          const sessionId = playbackSessionIdRef.current;
          if (sessionId) {
            playbackSessionIdRef.current = null;
            endedSessionTornDown = true;
            onSessionEndedRef.current?.(sessionId);
            const stopEvent = reportPlayback("STOPPED", true, false, initialEngine.element, sessionId);
            if (stopEvent) {
              void stopEvent.finally(() => {
                void stopActiveSession(sessionId);
              });
            } else {
              void stopActiveSession(sessionId);
            }
          }
          onPlaybackEndedRef.current?.();
          break;
        }
        case "ERROR":
          waitingForBuffer = false;
          setBufferingRef.current?.(false);
          if (playbackPlan?.type === "DIRECT") {
            // Both engines land here: a native media error, and a client engine that reported a
            // failed MSE append or remux worker error after playback started.
            void watchdogs.requestDirectFallback(
              event.error,
              useClientEngine(activeEngine) ? "unviable" : undefined,
            ).catch(() => undefined);
          } else {
            setFailedStreamUrl(streamUrl);
            setPlaybackFailure(classifyPlayerEngineFailure(event.error));
          }
          break;
        case "CAN_PLAY":
          waitingForBuffer = false;
          setBufferingRef.current?.(false);
          syncSnapshot(activeEngine.snapshot(), true);
          break;
      }
    });

    const handleDurationChange = () => {
      if (!cancelled) syncSnapshot(activeEngine.snapshot(), true);
    };
    const handleNativePlaying = () => {
      if (cancelled) return;
      waitingForBuffer = false;
      setBufferingRef.current?.(false);
    };
    initialEngine.element.addEventListener("durationchange", handleDurationChange);
    initialEngine.element.addEventListener("playing", handleNativePlaying);

    const load = async () => {
      try {
        setClientEngineActive(false);
        const resolved = await resolvePlaybackEngine({
          playbackPlan,
          source,
          initialEngine,
          isCancelled: () => cancelled,
          onClientEngineLoading: () => {
            setFallbackLoading(true);
            setClientEngineActive(true);
          },
        });
        if (resolved.status === "cancelled") return;
        if (resolved.status === "server-fallback") {
          await watchdogs.requestUnviableClientFallback(resolved.rejected);
          return;
        }
        activeEngine = resolved.engine;
        engineRef.current = activeEngine;
        if (resolved.isClientEngine) {
          performanceElement = activeEngine.element;
          performanceElement.addEventListener(PLAYBACK_PERFORMANCE_EVENT, watchdogs.handlePerformance);
          watchdogs.startClientWatchdog();
        }

        if (cancelled) return;
        const engineSource = useClientEngine(activeEngine)
          ? clientMkvSourceUrl ?? streamUrl
          : streamUrl;
        await runtime.load(
          new LegacyPlaybackEngineAdapter(
            activeEngine,
            playbackPlan?.type === "SERVER_HLS" ? "hls" : undefined,
          ),
          {
            id: source?.id ?? "",
            url: engineSource,
            poster,
          },
        );
        if (!cancelled) watchdogs.markFirstPlayableSegment();
        if (!cancelled) await restoreEngineHandoff();
        if (!cancelled && autoStartGateRef.current.peek()) {
          // The viewer's one-shot request is finished once playback started or once
          // the browser policy rejected it. A real error propagates to the failure
          // handling below, which decides whether the request survives for a
          // same-episode reload (see settleAutoStartPlaybackAfterFailure). A policy
          // rejection leaves the player paused on the normal play affordance.
          await attemptAutoStartPlayback(() => runtime.play());
          autoStartGateRef.current.consume();
        }
        if (!cancelled && activeEngine.performance) {
          watchdogs.handlePerformance(
            new CustomEvent(PLAYBACK_PERFORMANCE_EVENT, {
              detail: activeEngine.performance,
            }),
          );
        }
      } catch (cause) {
        // A rejected engine (MSE append failure, `isTypeSupported` rejection, worker error) on a
        // Direct Play plan is retried once server-side instead of stopping on the engine-failure
        // screen. `requestDirectFallback` is idempotent, so a prior ERROR event or watchdog cannot
        // double-request; the fallback itself settles the one-shot auto start.
        if (playbackPlan?.type === "DIRECT") {
          await watchdogs.requestDirectFallback(
            cause,
            useClientEngine(activeEngine) ? "unviable" : undefined,
          );
        } else if (!cancelled) {
          settleAutoStartPlaybackAfterFailure(autoStartGateRef.current, false);
          if (!watchdogs.hasRequestedFallback()) {
            setFailedStreamUrl(streamUrl);
            setPlaybackFailure(classifyPlayerEngineFailure(cause));
          }
        }
      } finally {
        if (!cancelled) setFallbackLoading(false);
      }
    };

    void load();

    return () => {
      cancelled = true;
      watchdogs.dispose();
      if ((remoteHttpSource || candidates.length > 1) && source?.id) {
        const video = activeEngine.element;
        const currentTime = Number.isFinite(video.currentTime)
          ? Math.max(0, video.currentTime)
          : currentTimeRef.current;
        if (
          playbackEngineHandoffRef.current?.playbackKey !== playbackKey
          || playbackEngineHandoffRef.current?.sourceId !== source.id
        ) {
          playbackEngineHandoffRef.current = {
            playbackKey,
            sourceId: source.id,
            currentTime,
            playing: !video.paused && !video.ended,
          };
        }
      }
      timelineScheduler.dispose();
      setBufferingRef.current?.(false);
      initialEngine.element.removeEventListener("durationchange", handleDurationChange);
      initialEngine.element.removeEventListener("playing", handleNativePlaying);
      performanceElement?.removeEventListener(PLAYBACK_PERFORMANCE_EVENT, watchdogs.handlePerformance);
      removeRuntimeSubscription();
      if (lastPlaybackSnapshotRef && lastPlaybackSnapshotRef.current === null) {
        lastPlaybackSnapshotRef.current = capturePlaybackClockSnapshot(activeEngine.element);
      }
      runtime.destroy();
      if (runtimeRef.current === runtime) runtimeRef.current = null;
      if (engineRef.current === activeEngine) engineRef.current = null;
    };
  }, [candidate?.kind, candidates.length, fallbackHandoffRef, hasNextCandidate, playbackKey, playbackPlan?.type, poster, remoteHttpSource, requestServerFallback, selectionKey, source, streamUrl, videoElement]);
}
