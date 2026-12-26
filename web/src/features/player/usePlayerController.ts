import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent,
} from "react";
import { useLocation, useNavigate, useParams, useSearchParams } from "react-router-dom";
import { imageUrl } from "../home/media";
import { usePlayerPlaybackControls } from "./usePlayerPlaybackControls";
import { usePlayerTitleLogo } from "./usePlayerTitleLogo";
import { usePlayerTimelineScrubber } from "./usePlayerTimelineScrubber";
import { usePlayerKeyboardShortcuts } from "./usePlayerKeyboardShortcuts";
import { usePlayerInfoPanel } from "./usePlayerInfoPanel";
import { usePlayerPlaybackSession } from "./usePlayerPlaybackSession";
import { useAudioTrackSwitch } from "./useAudioTrackSwitch";
import { useQualitySwitch } from "./useQualitySwitch";
import { usePlayerVideoElement } from "./usePlayerVideoElement";
import { usePlayerNavigation } from "./usePlayerNavigation";
import { usePlaybackSessionGate, type RetiredSessionMarker } from "./usePlaybackSessionGate";
import { shouldShowAudioTrackSelector } from "./audio-track-selection";
import { usePlayerControlsVisibility } from "./usePlayerControlsVisibility";
import { usePlayerPresentationState } from "./usePlayerPresentationState";
import { usePlayerFallbackState, type PlaybackFallbackHandoff } from "./usePlayerFallbackState";
import { parseMaxHeightParam } from "./playback-quality";
import { resolveSurfaceStatus } from "./player-session-status";
import type { PlaybackEngine } from "./playback-engine";
import { canUseRemoteMkvCaptionSidecar, isRemoteHttpStrmSource } from "./playback-selection";
import { LuxPlayerRuntime } from "./core/player-runtime";
import { usePlayerAirPlay } from "./components/player-airplay";
import { normalizePlayerChapters } from "./player-chapters";
import { creditsSkipAction, creditsStartSeconds } from "./player-autoplay";
import { requestsAutoStartPlayback } from "./player-autostart";
import { usePlayerPlatform } from "./components/player-platform";
import { usePlaybackReporting, type PlaybackClockSnapshot } from "./usePlaybackReporting";
import { useCaptionSelection } from "./useCaptionSelection";
import { useRuntimeCaptionReader } from "./useRuntimeCaptionReader";
import { usePlaybackRuntime } from "./usePlaybackRuntime";
import { useAutoPlayNextPreference } from "./useAutoPlayNextPreference";
import { useAutoPlayNext } from "./useAutoPlayNext";
import { getSubtitleInfo } from "./player-page-helpers";

/**
 * Coordinates the playback session, media runtime, track switches, captions,
 * timeline scrubber, shortcuts, and platform integrations for `PlayerPage`.
 */
export function usePlayerController() {
  const { itemId = "" } = useParams();
  const [searchParams, setSearchParams] = useSearchParams();
  const navigate = useNavigate();
  const location = useLocation();

  const [playing, setPlaying] = useState(false);
  const [buffering, setBuffering] = useState(false);
  const [currentTime, setCurrentTime] = useState(0);
  const [duration, setDuration] = useState(0);
  const [bufferedEnd, setBufferedEnd] = useState(0);

  const {
    loopPlayback,
    setLoopPlayback,
    aspectRatio,
    setAspectRatio,
    flip,
    setFlip,
    showSettings,
    setShowSettings,
    settingsTab,
    setSettingsTab,
    showInfo,
    setShowInfo,
    trackMenu,
    setTrackMenu,
    showShortcutHelp,
    setShowShortcutHelp,
    isRemainingTime,
    setIsRemainingTime,
    isPointerInteracting,
    setIsPointerInteracting,
    danmuVisible,
    setDanmuVisible,
  } = usePlayerPresentationState();

  const [airPlayVideo, setAirPlayVideo] = useState<HTMLVideoElement | null>(null);
  const currentTimeRef = useRef(0);
  const durationRef = useRef(0);
  const bufferedEndRef = useRef(0);
  const engineRef = useRef<PlaybackEngine | null>(null);
  const playerContainerRef = useRef<HTMLDivElement>(null);
  const videoRef = useRef<HTMLVideoElement>(null);
  const lastVideoRef = useRef<HTMLVideoElement | null>(null);
  const lastPlaybackSnapshotRef = useRef<PlaybackClockSnapshot | null>(null);
  const runtimeRef = useRef<LuxPlayerRuntime | null>(null);
  const hasRestoredPositionRef = useRef(false);
  const fallbackHandoffRef = useRef<PlaybackFallbackHandoff | null>(null);
  const endedRetiredSessionRef = useRef<RetiredSessionMarker | null>(null);
  const progressBarRef = useRef<HTMLDivElement>(null);

  // The automatic episode jumps carry a one-shot marker. It is stripped right
  // after mount so a refresh or a later source switch cannot replay it.
  const autoStartPlayback = requestsAutoStartPlayback(location.state);
  useEffect(() => {
    if (!autoStartPlayback) return;
    navigate(`${location.pathname}${location.search}`, { replace: true, state: null });
  }, [autoStartPlayback, location.pathname, location.search, navigate]);

  const requestedSourceId = searchParams.get("sourceId");
  const requestedAudioStreamIndex = searchParams.get("audioStreamIndex");
  const requestedSubtitleStreamIndex = searchParams.get("subtitleStreamIndex");
  const requestedMaxHeight = searchParams.get("maxHeight");
  const variantSelectionKey = `${itemId}:${requestedSourceId ?? ""}:${requestedAudioStreamIndex?.trim() ?? ""}:${parseMaxHeightParam(requestedMaxHeight) ?? ""}`;

  // Scope attempt/audio-transcode fallback flags to the current variant selection so switching
  // audio tracks or quality from a fallen-back session (`attempt === 1`) immediately renders with
  // `attempt === 0` instead of leaking one stale `attempt === 1` frame into the new selection.
  const [attemptState, setAttemptState] = useState(() => ({
    key: variantSelectionKey,
    attempt: 0,
    forceAudioTranscode: false,
  }));
  const playbackAttempt = attemptState.key === variantSelectionKey ? attemptState.attempt : 0;
  // Set when the native element decoded no audio frame: the fallback session must re-encode audio.
  const forceAudioTranscode = attemptState.key === variantSelectionKey
    ? attemptState.forceAudioTranscode
    : false;
  const setPlaybackAttempt = useCallback((value: number) => {
    setAttemptState((current) => {
      const nextForce = current.key === variantSelectionKey ? current.forceAudioTranscode : false;
      if (current.key === variantSelectionKey && current.attempt === value) return current;
      return { key: variantSelectionKey, attempt: value, forceAudioTranscode: nextForce };
    });
  }, [variantSelectionKey]);
  const setForceAudioTranscode = useCallback((value: boolean) => {
    setAttemptState((current) => {
      const nextAttempt = current.key === variantSelectionKey ? current.attempt : 0;
      if (current.key === variantSelectionKey && current.forceAudioTranscode === value) return current;
      return { key: variantSelectionKey, attempt: nextAttempt, forceAudioTranscode: value };
    });
  }, [variantSelectionKey]);

  const {
    playbackBootstrap,
    item,
    webPlaybackSession,
    playbackData,
    playbackDataRef,
    media,
    source,
    episodeNavigation,
    playbackSession,
    playbackPlan,
    playbackSessionId,
    playbackSessionUpdatedAt,
    sessionLoading,
    playbackKey,
    sessionGateKey,
    setSessionGateKey,
    sessionStartedRef,
    playbackSessionIdRef,
    useLegacyPlaybackQueries,
  } = usePlayerPlaybackSession({
    itemId,
    requestedSourceId,
    requestedAudioStreamIndex,
    requestedSubtitleStreamIndex,
    requestedMaxHeight,
    playbackAttempt,
    forceAudioTranscode,
  });

  const {
    reportPlayback,
    stopActiveSession,
    stopSessionHeartbeat,
    resetStoppedBootstrapCache,
    recoverRetiredSessionCache,
    markStarted,
    resetReportingClock,
    resetSequence,
  } = usePlaybackReporting({
    sessionIdRef: playbackSessionIdRef,
    videoRef,
    lastVideoRef,
    lastPlaybackSnapshotRef,
    sessionId: playbackSession?.sessionId ?? null,
    sessionUpdatedAt: playbackSessionUpdatedAt,
  });

  // Must run before `usePlayerFallbackState`, which clears `hasStartedRef` when
  // switching items/sources, so session replacement still flushes `STOPPED`.
  usePlaybackSessionGate({
    playbackKey,
    sessionGateKey,
    setSessionGateKey,
    playbackSession,
    sessionUpdatedAt: playbackSessionUpdatedAt,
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
  });

  const remoteHttpSource = Boolean(source && isRemoteHttpStrmSource(source));
  const {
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
  } = usePlayerFallbackState({
    itemId,
    requestedSourceId,
    requestedAudioStreamIndex,
    requestedMaxHeight,
    selectionKey: variantSelectionKey,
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
  });

  const sessionFailed = Boolean(playbackBootstrap.error || webPlaybackSession.error);
  const nativeCaptionTracksSupported = typeof HTMLTrackElement !== "undefined";
  const {
    controlsVisible,
    setControlsVisible,
    setControlActivity,
    resetControlsTimeout,
  } = usePlayerControlsVisibility({
    playing,
    buffering: buffering || fallbackLoading,
    showSettings,
    trackMenuOpen: trackMenu !== null,
    showShortcutHelp,
    isPointerInteracting,
    containerRef: playerContainerRef,
  });
  const {
    captionOptions,
    selectedCaptionOption,
    selectedCaptionId,
    captionSourceId,
    captionStatus,
    captionOffset,
    runtimeCaptionOverlayCues,
    captionTrack,
    captionOverlaySource,
    nativeCaptionTrackId,
    selectCaption,
    handleRuntimeCaptionCue,
    changeCaptionOffset,
    clearRuntimeCaptionCues,
    setCaptionStatus,
    setNativeCaptionTracks,
  } = useCaptionSelection({
    itemId,
    source,
    nativeCaptionTracksSupported,
    requestedSubtitleStreamIndex,
    resetControlsTimeout,
    engineRef,
  });

  const remoteDirectUrl = remoteHttpSource ? source?.externalUrl ?? null : null;
  const remoteCaptionRequested = remoteHttpSource
    && Boolean(selectedCaptionOption && selectedCaptionOption.renderMode === "runtime-overlay");
  const clientMkvSourceUrl = playbackPlan?.type === "DIRECT"
    ? remoteDirectUrl ?? playbackPlan.rangeUrl ?? null
    : null;
  const remoteCaptionSidecarRequested = remoteCaptionRequested
    && !clientEngineActive
    && canUseRemoteMkvCaptionSidecar(source)
    && Boolean(clientMkvSourceUrl);
  const poster = media ? imageUrl(media, "fanart") ?? imageUrl(media) : null;
  const titleLogoUrl = usePlayerTitleLogo(media);
  const chapterTimeline = useMemo(
    () => normalizePlayerChapters(source?.chapters, duration),
    [duration, source?.chapters],
  );
  const activeIntroRange = chapterTimeline.introRanges.find(
    (range) => currentTime >= range.start && currentTime < range.end,
  ) ?? null;
  const creditsStart = useMemo(
    () => creditsStartSeconds(chapterTimeline.segments),
    [chapterTimeline.segments],
  );
  const airPlay = usePlayerAirPlay(airPlayVideo, playbackKey);

  const { setVideoRef, videoElement } = usePlayerVideoElement({
    videoRef,
    lastVideoRef,
    lastPlaybackSnapshotRef,
    engineRef,
    runtimeRef,
    setAirPlayVideo,
    setNativeCaptionTracks,
  });

  const {
    volume,
    isMuted,
    playbackRate,
    isFullscreen,
    togglePlayPause,
    seekTo,
    seekRelative,
    toggleMute,
    changeVolume,
    changePlaybackRate,
    toggleFullscreen,
    togglePictureInPicture,
  } = usePlayerPlaybackControls({
    videoRef,
    videoElement,
    playbackKey,
    streamUrl,
    runtimeRef,
    playerContainerRef,
    duration,
    setCurrentTime,
  });

  const {
    hoverTime,
    hoverPercent,
    isDraggingScrubberRef,
    handleScrubberPointerDown,
    handleScrubberPointerMove,
    finishScrubberPointer,
    handleScrubberMouseMove,
    handleScrubberMouseLeave,
    handleTimelineKeyDown,
  } = usePlayerTimelineScrubber({
    progressBarRef,
    duration,
    seekTo,
    seekRelative,
    setIsPointerInteracting,
    resetControlsTimeout,
  });

  const {
    audioTracks,
    selectedAudioStreamIndex,
    switching: switchingAudioTrack,
    notice: audioTrackNotice,
    switchAudioTrack,
  } = useAudioTrackSwitch({
    itemId,
    playbackKey,
    selectionKey: variantSelectionKey,
    source,
    requestedAudioStreamIndex,
    playbackPlan,
    searchParams,
    setSearchParams,
    streamUrl,
    playing,
    playbackRate,
    volume,
    muted: isMuted,
    sessionFailed: sessionFailed || playbackPlan?.type === "UNSUPPORTED",
    videoRef,
    reportPlayback,
    resetControlsTimeout,
  });
  const {
    options: qualityOptions,
    selectedValue: selectedQualityValue,
    status: qualityStatus,
    switching: switchingQuality,
    notice: qualityNotice,
    switchQuality,
  } = useQualitySwitch({
    itemId,
    playbackKey,
    selectionKey: variantSelectionKey,
    source,
    requestedMaxHeight,
    playbackResolution: playbackSession?.resolution,
    searchParams,
    setSearchParams,
    streamUrl,
    playing,
    playbackRate,
    volume,
    muted: isMuted,
    sessionFailed: sessionFailed || playbackPlan?.type === "UNSUPPORTED",
    videoRef,
    reportPlayback,
    resetControlsTimeout,
  });
  // Both selectors rebuild the session, so each is locked while either switch
  // is in flight; otherwise the two URL rewrites could drop one another.
  const switchingSession = switchingAudioTrack || switchingQuality;
  const audioMenuAvailable = shouldShowAudioTrackSelector(audioTracks);
  useEffect(() => {
    if (trackMenu === "audio" && !sessionLoading && !switchingSession && source && !audioMenuAvailable) {
      setTrackMenu(null);
    }
  }, [audioMenuAvailable, sessionLoading, setTrackMenu, source, switchingSession, trackMenu]);

  const navigatePlayer = useCallback(
    (to: number | string, options?: { replace?: boolean; state?: unknown }) => {
      navigate(to as never, options as never);
    },
    [navigate],
  );

  const nextEpisodeId = episodeNavigation?.nextEpisodeId ?? null;
  const { autoPlayEnabled, setAutoPlayEnabled } = useAutoPlayNextPreference();
  const { handleBack, navigateToEpisode } = usePlayerNavigation({
    itemId,
    navigate: navigatePlayer,
    setShowSettings,
    setTrackMenu,
    setShowShortcutHelp,
  });
  const {
    countdown: autoPlayNextCountdown,
    handleEnded: handlePlaybackEnded,
    playNow: playNextEpisodeNow,
    cancel: cancelAutoPlayNext,
    interrupt: interruptAutoPlayNext,
  } = useAutoPlayNext({
    playbackKey,
    nextEpisodeId,
    enabled: autoPlayEnabled,
    onNavigateNextEpisode: (episodeId) => navigateToEpisode(episodeId, { autoStart: true }),
  });

  const handleSkipCredits = useCallback(() => {
    const action = creditsSkipAction({
      creditsStart,
      duration,
      hasNextEpisode: Boolean(nextEpisodeId),
    });
    if (!action) return;
    if (action.kind === "next-episode") {
      if (nextEpisodeId) navigateToEpisode(nextEpisodeId, { autoStart: true });
      return;
    }
    seekTo(action.seconds);
  }, [creditsStart, duration, navigateToEpisode, nextEpisodeId, seekTo]);

  const { infoGroups } = usePlayerInfoPanel({
    playbackSessionId,
    showInfo,
    playbackKey,
    playbackPlan,
    tier: playbackSession?.tier ?? null,
    source,
    engineRef,
    videoRef,
    lastVideoRef,
    currentTime,
    duration,
    playbackRate,
    volume,
    isMuted,
    playing,
  });

  const closeTrackMenu = useCallback(() => setTrackMenu(null), [setTrackMenu]);

  usePlayerKeyboardShortcuts({
    itemId,
    volume,
    changeVolume,
    seekRelative,
    togglePlayPause,
    toggleMute,
    toggleFullscreen,
    resetControlsTimeout,
    showInfo,
    showSettings,
    trackMenuOpen: trackMenu !== null,
    autoPlayNextOpen: autoPlayNextCountdown !== null,
    setShowInfo,
    setShowSettings,
    closeTrackMenu,
    cancelAutoPlayNext,
    navigate: navigatePlayer,
    shortcutHelpOpen: showShortcutHelp,
    setShortcutHelpOpen: setShowShortcutHelp,
  });

  const playbackSessionUpdatedAtRef = useRef(playbackSessionUpdatedAt);
  playbackSessionUpdatedAtRef.current = playbackSessionUpdatedAt;

  const handleSessionEnded = useCallback((endedSessionId: string) => {
    endedRetiredSessionRef.current = {
      sessionId: endedSessionId,
      updatedAt: playbackSessionUpdatedAtRef.current,
    };
    stopSessionHeartbeat(endedSessionId);
  }, [stopSessionHeartbeat]);

  const handleReplayAfterEnded = useCallback(({
    currentTime: targetTime,
    playing: shouldPlay,
  }: { currentTime: number; playing: boolean }) => {
    if (source?.id) {
      fallbackHandoffRef.current = {
        selectionKey: variantSelectionKey,
        sourceId: source.id,
        currentTime: targetTime,
        playing: shouldPlay,
      };
    }
    resetReportingClock();
    resetSequence();
    if (useLegacyPlaybackQueries) {
      void webPlaybackSession.refetch();
    } else {
      void playbackBootstrap.refetch();
    }
  }, [
    playbackBootstrap,
    resetReportingClock,
    resetSequence,
    source?.id,
    useLegacyPlaybackQueries,
    variantSelectionKey,
    webPlaybackSession,
  ]);

  usePlaybackRuntime({
    playbackKey,
    selectionKey: variantSelectionKey,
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
    onPlaybackEnded: handlePlaybackEnded,
    onSessionEnded: handleSessionEnded,
    onReplayAfterEnded: handleReplayAfterEnded,
    onPlaybackInterrupted: interruptAutoPlayNext,
    autoStartPlayback,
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
  });

  const subtitleInfo = getSubtitleInfo(media);
  usePlayerPlatform({
    enabled: Boolean(streamUrl),
    title: media?.title ?? media?.name ?? "Lux",
    artist: subtitleInfo ?? "Lux",
    playing,
    currentTime,
    duration,
    onPlay: () => {
      const video = videoRef.current;
      if (video?.paused) void Promise.resolve(video.play()).catch(() => undefined);
    },
    onPause: () => videoRef.current?.pause(),
    onSeekRelative: seekRelative,
    onSeekTo: seekTo,
    onVisible: resetControlsTimeout,
  });

  useEffect(() => {
    const showControlsAfterLayoutChange = () => resetControlsTimeout();
    window.addEventListener("orientationchange", showControlsAfterLayoutChange);
    screen.orientation?.addEventListener("change", showControlsAfterLayoutChange);
    return () => {
      window.removeEventListener("orientationchange", showControlsAfterLayoutChange);
      screen.orientation?.removeEventListener("change", showControlsAfterLayoutChange);
    };
  }, [resetControlsTimeout]);

  useRuntimeCaptionReader({
    clientEngineActive,
    clientMkvSourceUrl,
    remoteCaptionSidecarRequested,
    playbackKey,
    currentTime,
    selectedCaptionOption,
    videoRef,
    currentTimeRef,
    onCue: handleRuntimeCaptionCue,
    onStatusChange: setCaptionStatus,
    clearCues: clearRuntimeCaptionCues,
  });

  const { playbackNotice, surfaceFailure } = resolveSurfaceStatus({
    switchingSession,
    sessionLoading,
    playbackPlan,
    playbackSession,
    bootstrapError: playbackBootstrap.error,
    sessionQueryError: webPlaybackSession.error,
    playbackAttempt,
    clientDecodeFallback,
    playbackFailure,
    streamUrl,
  });

  const surfacePresentation = useMemo(
    () => ({ loop: loopPlayback, aspectRatio, flip }),
    [aspectRatio, flip, loopPlayback],
  );

  const handleContextMenu = useCallback((event: MouseEvent<HTMLElement>) => {
    const target = event.target as HTMLElement | null;
    // Text inputs and selectable playback diagnostics keep the browser context menu (copy/paste).
    if (target?.closest("input, textarea, select, [contenteditable='true'], .lux-player-info-section")) return;
    event.preventDefault();
    setShowInfo((visible) => !visible);
  }, [setShowInfo]);

  const handleVideoClick = useCallback((event: MouseEvent<HTMLVideoElement>) => {
    event.stopPropagation();
    if (showSettings || trackMenu !== null) {
      setShowSettings(false);
      setTrackMenu(null);
      return;
    }
    togglePlayPause();
  }, [setShowSettings, setTrackMenu, showSettings, togglePlayPause, trackMenu]);

  const handleVideoDoubleClick = useCallback((event: MouseEvent<HTMLVideoElement>) => {
    event.stopPropagation();
    toggleFullscreen();
  }, [toggleFullscreen]);

  const handleCaptionTrackLoad = useCallback(() => setCaptionStatus(null), [setCaptionStatus]);
  const handleCaptionTrackError = useCallback(() => setCaptionStatus("字幕加载失败"), [setCaptionStatus]);
  const handleReload = useCallback(() => window.location.reload(), []);
  const handleToggleLoop = useCallback(() => setLoopPlayback((enabled) => !enabled), [setLoopPlayback]);
  const handleToggleAutoPlay = useCallback(
    () => setAutoPlayEnabled(!autoPlayEnabled),
    [autoPlayEnabled, setAutoPlayEnabled],
  );
  const handleCloseSettings = useCallback(() => setShowSettings(false), [setShowSettings]);
  const handleToggleSettings = useCallback(() => setShowSettings((visible) => !visible), [setShowSettings]);
  const handleCloseShortcutHelp = useCallback(() => setShowShortcutHelp(false), [setShowShortcutHelp]);
  const handleToggleRemainingTime = useCallback(
    () => setIsRemainingTime((remaining) => !remaining),
    [setIsRemainingTime],
  );
  const handleToggleDanmu = useCallback(() => {
    setDanmuVisible((visible) => !visible);
    resetControlsTimeout();
  }, [resetControlsTimeout, setDanmuVisible]);

  return {
    itemId,
    playbackBootstrap,
    item,
    webPlaybackSession,
    useLegacyPlaybackQueries,
    sessionLoading,
    media,
    source,
    episodeNavigation,
    playbackKey,
    remoteHttpSource,
    streamUrl,
    failedStreamUrl,
    fallbackLoading,
    fallbackSpeedX,
    poster,
    titleLogoUrl,
    subtitleInfo,
    playbackNotice,
    surfaceFailure,
    playerContainerRef,
    progressBarRef,
    setVideoRef,
    playing,
    buffering,
    currentTime,
    duration,
    bufferedEnd,
    volume,
    isMuted,
    playbackRate,
    isFullscreen,
    controlsVisible,
    resetControlsTimeout,
    setIsPointerInteracting,
    surfacePresentation,
    loopPlayback,
    aspectRatio,
    setAspectRatio,
    flip,
    setFlip,
    showSettings,
    settingsTab,
    setSettingsTab,
    trackMenu,
    setTrackMenu,
    showShortcutHelp,
    isRemainingTime,
    danmuVisible,
    captionOptions,
    selectedCaptionId,
    captionSourceId,
    captionStatus,
    captionOffset,
    runtimeCaptionOverlayCues,
    captionTrack,
    captionOverlaySource,
    nativeCaptionTrackId,
    selectCaption,
    handleRuntimeCaptionCue,
    changeCaptionOffset,
    setCaptionStatus,
    setNativeCaptionTracks,
    chapterTimeline,
    activeIntroRange,
    creditsStart,
    airPlay,
    hoverTime,
    hoverPercent,
    handleScrubberPointerDown,
    handleScrubberPointerMove,
    finishScrubberPointer,
    handleScrubberMouseMove,
    handleScrubberMouseLeave,
    handleTimelineKeyDown,
    audioTracks,
    selectedAudioStreamIndex,
    switchingAudioTrack,
    audioTrackNotice,
    switchAudioTrack,
    qualityOptions,
    selectedQualityValue,
    qualityStatus,
    switchingQuality,
    qualityNotice,
    switchQuality,
    switchingSession,
    nextEpisodeId,
    autoPlayEnabled,
    autoPlayNextCountdown,
    playNextEpisodeNow,
    cancelAutoPlayNext,
    handleBack,
    navigateToEpisode,
    handleSkipCredits,
    infoGroups,
    togglePlayPause,
    seekTo,
    seekRelative,
    toggleMute,
    changeVolume,
    changePlaybackRate,
    toggleFullscreen,
    togglePictureInPicture,
    handleContextMenu,
    handleVideoClick,
    handleVideoDoubleClick,
    handleCaptionTrackLoad,
    handleCaptionTrackError,
    handleReload,
    handleToggleLoop,
    handleToggleAutoPlay,
    handleCloseSettings,
    handleToggleSettings,
    handleCloseShortcutHelp,
    handleToggleRemainingTime,
    handleToggleDanmu,
  };
}
