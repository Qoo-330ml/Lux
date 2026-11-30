import "./player.css";
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { useLocation, useNavigate, useParams, useSearchParams } from "react-router-dom";
import { imageUrl, mediaTitle } from "../home/media";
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
import { usePlaybackSessionGate } from "./usePlaybackSessionGate";
import { usePlayerControlsVisibility } from "./usePlayerControlsVisibility";
import { usePlayerPresentationState } from "./usePlayerPresentationState";
import { usePlayerFallbackState } from "./usePlayerFallbackState";
import { legacySessionErrorPresentation, resolveSurfaceStatus } from "./player-session-status";
import type { PlaybackEngine } from "./playback-engine";
import { canUseRemoteMkvCaptionSidecar, isRemoteHttpStrmSource } from "./playback-selection";
import { LuxPlayerRuntime } from "./core/player-runtime";
import { PlayerControls } from "./components/player-controls";
import { PlayerSettingsPanel } from "./components/player-settings-panel";
import { PlayerSubtitleMenu } from "./components/player-subtitle-menu";
import { PlayerAudioTrackSelector } from "./components/player-audio-track-selector";
import { shouldShowAudioTrackSelector } from "./audio-track-selection";
import { PlayerShortcutHelp } from "./components/player-shortcut-help";
import { playerInfoCopyText } from "./player-stats";
import { PlayerErrorState, PlayerLoadingState } from "./components/player-state";
import { LuxPlayer } from "./components/lux-player";
import { PlayerTopBar } from "./components/player-top-bar";
import { PlayerVideoSurface } from "./components/player-video-surface";
import { PlayerCaptionOverlay } from "./components/player-caption-overlay";
import { PlayerDanmakuOverlay } from "./components/player-danmaku-overlay";
import { useDanmakuSettings } from "./danmaku/useDanmakuSettings";
import { usePlayerAirPlay } from "./components/player-airplay";
import { PlayerMiniProgressBar } from "./components/player-mini-progress";
import { PlayerAutoNextCard } from "./components/player-auto-next-card";
import { normalizePlayerChapters } from "./player-chapters";
import { creditsSkipAction, creditsStartSeconds } from "./player-autoplay";
import { requestsAutoStartPlayback } from "./player-autostart";
import { usePlayerPlatform } from "./components/player-platform";
import { usePlaybackReporting } from "./usePlaybackReporting";
import { useCaptionSelection } from "./useCaptionSelection";
import { useRuntimeCaptionReader } from "./useRuntimeCaptionReader";
import { usePlaybackRuntime } from "./usePlaybackRuntime";
import { useAutoPlayNextPreference } from "./useAutoPlayNextPreference";
import { useAutoPlayNext } from "./useAutoPlayNext";
import {
  getSubtitleInfo,
  isMatroskaSource,
} from "./player-page-helpers";

// Order matters: the control-bar speed button cycles through these in turn.
const PLAYBACK_SPEEDS = [1.0, 1.25, 1.5, 2.0, 0.75];

export function PlayerPage() {
  const { itemId = "" } = useParams();
  const [searchParams, setSearchParams] = useSearchParams();
  const navigate = useNavigate();
  const location = useLocation();

  const [playing, setPlaying] = useState(false);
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

  // Browser-local danmaku preferences (opacity, scale, area, blocks, keywords, offset). The overlay
  // applies them live and the settings panel edits the same store; nothing is uploaded.
  const {
    settings: danmakuSettings,
    updateSettings: updateDanmakuSettings,
    resetSettings: resetDanmakuSettings,
  } = useDanmakuSettings();
  // Danmaku load outcome (“加载失败” / “已截断” / “内容为空”), shown next to the player like the
  // caption status; the overlay clears it whenever it starts a new load or is hidden.
  const [danmakuStatus, setDanmakuStatus] = useState<string | null>(null);
  const [airPlayVideo, setAirPlayVideo] = useState<HTMLVideoElement | null>(null);
  const currentTimeRef = useRef(0);
  const durationRef = useRef(0);
  const bufferedEndRef = useRef(0);
  const engineRef = useRef<PlaybackEngine | null>(null);
  const playerContainerRef = useRef<HTMLDivElement>(null);
  const videoRef = useRef<HTMLVideoElement>(null);
  const lastVideoRef = useRef<HTMLVideoElement | null>(null);
  const runtimeRef = useRef<LuxPlayerRuntime | null>(null);
  const hasRestoredPositionRef = useRef(false);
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

  const [playbackAttempt, setPlaybackAttempt] = useState(0);
  // Set when the native element decoded no audio frame: the fallback session must re-encode audio.
  const [forceAudioTranscode, setForceAudioTranscode] = useState(false);

  const {
    playbackBootstrap,
    item,
    webPlaybackSession,
    playbackDataRef,
    media,
    source,
    episodeNavigation,
    playbackSession,
    playbackPlan,
    playbackSessionId,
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
    markStarted,
    resetReportingClock,
    resetSequence,
  } = usePlaybackReporting({
    sessionIdRef: playbackSessionIdRef,
    videoRef,
    lastVideoRef,
    sessionId: playbackSession?.sessionId ?? null,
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
  });

  const sessionFailed = Boolean(playbackBootstrap.error || webPlaybackSession.error);
  const nativeCaptionTracksSupported = typeof HTMLTrackElement !== "undefined";
  const {
    controlsVisible,
    setControlsVisible,
    setControlActivity,
    resetControlsTimeout,
  } = usePlayerControlsVisibility({ playing, showSettings, isPointerInteracting });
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
    source,
    requestedAudioStreamIndex,
    playbackPlan,
    searchParams,
    setSearchParams,
    streamUrl,
    playing,
    playbackRate,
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
    source,
    requestedMaxHeight,
    playbackResolution: playbackSession?.resolution,
    searchParams,
    setSearchParams,
    streamUrl,
    playing,
    playbackRate,
    sessionFailed: sessionFailed || playbackPlan?.type === "UNSUPPORTED",
    videoRef,
    reportPlayback,
    resetControlsTimeout,
  });
  // Both selectors rebuild the session, so each is locked while either switch
  // is in flight; otherwise the two URL rewrites could drop one another.
  const switchingSession = switchingAudioTrack || switchingQuality;

  const nextEpisodeId = episodeNavigation?.nextEpisodeId ?? null;
  const { autoPlayEnabled, setAutoPlayEnabled } = useAutoPlayNextPreference();
  const { handleBack, navigateToEpisode } = usePlayerNavigation({
    itemId,
    navigate: (to, options) => navigate(to as never, options as never),
    setShowSettings,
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
    setShowInfo,
    setShowSettings,
    navigate: (to) => navigate(to as never),
    shortcutHelpOpen: showShortcutHelp,
    setShortcutHelpOpen: setShowShortcutHelp,
  });

  const { setVideoRef, videoElement } = usePlayerVideoElement({
    videoRef,
    lastVideoRef,
    engineRef,
    runtimeRef,
    setAirPlayVideo,
    setNativeCaptionTracks,
  });

  usePlaybackSessionGate({
    playbackKey,
    sessionGateKey,
    setSessionGateKey,
    playbackSession,
    playbackSessionIdRef,
    sessionStartedRef,
    stopActiveSession,
    resetSequence,
  });

  usePlaybackRuntime({
    playbackKey,
    source,
    playbackPlan,
    streamUrl,
    poster,
    candidate,
    candidates,
    hasNextCandidate,
    remoteHttpSource,
    clientMkvSourceUrl,
    playbackDataRef,
    hasRestoredPositionRef,
    videoRef,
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
    onPlaybackInterrupted: interruptAutoPlayNext,
    autoStartPlayback,
    requestServerFallback,
    setCurrentTime,
    setDuration,
    setBufferedEnd,
    setPlaying,
    setControlsVisible,
    setControlActivity,
    setFailedStreamUrl,
    setPlaybackFailure,
    setFallbackLoading,
    setFallbackSpeedX,
    setClientEngineActive,
  });

  usePlayerPlatform({
    enabled: Boolean(streamUrl),
    title: media?.title ?? media?.name ?? "Lux",
    artist: getSubtitleInfo(media) ?? "Lux",
    playing,
    currentTime,
    duration,
    onPlay: () => {
      const video = videoRef.current;
      if (video?.paused) void video.play();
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

  if (playbackBootstrap.isPending || (useLegacyPlaybackQueries && item.isPending)) {
    return <PlayerLoadingState message="正在准备播放器…" />;
  }

  if (useLegacyPlaybackQueries && item.error) {
    return (
      <PlayerErrorState
        title="播放器加载失败"
        message={item.error.message}
        onBack={handleBack}
      />
    );
  }

  if (!media) {
    return (
      <PlayerErrorState title="播放器加载失败" message="媒体条目为空。" onBack={handleBack} />
    );
  }

  if (useLegacyPlaybackQueries && webPlaybackSession.isPending) {
    return <PlayerLoadingState message="正在创建播放会话…" />;
  }

  if (useLegacyPlaybackQueries && webPlaybackSession.error) {
    const presentation = legacySessionErrorPresentation(webPlaybackSession.error);
    return (
      <PlayerErrorState
        title={presentation.title}
        message={presentation.message}
        onBack={handleBack}
        onRetry={() => window.location.reload()}
      />
    );
  }

  const subtitleInfo = getSubtitleInfo(media);
  const { playbackNotice, surfaceFailure } = resolveSurfaceStatus({
    switchingSession,
    playbackPlan,
    playbackSession,
    bootstrapError: playbackBootstrap.error,
    sessionQueryError: webPlaybackSession.error,
    playbackAttempt,
    clientDecodeFallback,
    playbackFailure,
    streamUrl,
  });

  return (
    <LuxPlayer
      containerRef={playerContainerRef}
      controlsVisible={controlsVisible}
      onActivity={resetControlsTimeout}
      onContextMenu={(event) => {
        const target = event.target as HTMLElement | null;
        // Text inputs keep their own context menu (paste).
        if (target?.closest("input, textarea, select, [contenteditable='true']")) return;
        event.preventDefault();
        setShowInfo((visible) => !visible);
      }}
    >
      <PlayerVideoSurface
        streamUrl={streamUrl}
        keepVideoMounted={switchingSession}
        deferNativeSource={isMatroskaSource(source) && !remoteHttpSource}
        corsEnabled={source?.sourceKind !== "STRM_URL"}
        poster={poster}
        title={mediaTitle(media)}
        videoRef={setVideoRef}
        presentation={{ loop: loopPlayback, aspectRatio, flip }}
        onClick={(event) => {
          event.stopPropagation();
          togglePlayPause();
        }}
        onDoubleClick={(event) => {
          event.stopPropagation();
          toggleFullscreen();
        }}
        playing={playing}
        onTogglePlayback={togglePlayPause}
        gestureOptions={{
          currentTime,
          duration,
          volume,
          onSeekTo: seekTo,
          onVolumeChange: changeVolume,
          onSeekRelative: seekRelative,
          onSingleTap: togglePlayPause,
          onActivity: resetControlsTimeout,
          onInteractionChange: setIsPointerInteracting,
        }}
        fallbackLoading={fallbackLoading}
        fallbackSpeedX={fallbackSpeedX}
        captionTrack={captionTrack}
        nativeCaptionTrackId={nativeCaptionTrackId}
        onNativeCaptionTracksChange={setNativeCaptionTracks}
        onRuntimeCaptionCue={handleRuntimeCaptionCue}
        captionOffset={captionOffset}
        captionDuration={duration}
        captionLifecycleKey={playbackKey}
        onCaptionTrackLoad={() => setCaptionStatus(null)}
        onCaptionTrackError={() => setCaptionStatus("字幕加载失败")}
        errorMessage={null}
        failure={surfaceFailure}
        notice={playbackNotice}
        noticeLifecycleKey={playbackKey}
        showError={!switchingSession && (failedStreamUrl === streamUrl || !streamUrl)}
        onRetry={() => window.location.reload()}
        onBack={handleBack}
      />
      <PlayerCaptionOverlay
        source={captionOverlaySource}
        currentTime={currentTime}
        captionOffset={captionOffset}
        captionDuration={duration}
        lifecycleKey={playbackKey}
        runtimeCues={runtimeCaptionOverlayCues}
        onStatusChange={setCaptionStatus}
      />
      <PlayerDanmakuOverlay
        itemId={itemId}
        sourceId={source?.id ?? ""}
        visible={danmuVisible}
        currentTime={currentTime}
        playbackRate={playbackRate}
        lifecycleKey={playbackKey}
        playing={playing}
        settings={danmakuSettings}
        onStatusChange={setDanmakuStatus}
      />
      {danmakuStatus ? (
        <p className="lux-player-danmaku-status" role="status">{danmakuStatus}</p>
      ) : null}
      <PlayerMiniProgressBar
        controlsVisible={controlsVisible}
        currentTime={currentTime}
        duration={duration}
        bufferedEnd={bufferedEnd}
      />

      {/* Floating Vignette Shadows */}
      <div className="lux-player-vignette-top" aria-hidden="true" />
      <div className="lux-player-vignette-bottom" aria-hidden="true" />

      <PlayerTopBar
        title={mediaTitle(media)}
        logoUrl={titleLogoUrl}
        subtitle={subtitleInfo}
        onBack={handleBack}
        airPlayAvailable={airPlay.available}
        onAirPlay={airPlay.showPicker}
        pictureInPictureEnabled={Boolean(document.pictureInPictureEnabled)}
        onTogglePictureInPicture={togglePictureInPicture}
      />

      {showSettings ? (
        <PlayerSettingsPanel
          tab={settingsTab}
          onTabChange={setSettingsTab}
          info={{ groups: infoGroups, copyText: playerInfoCopyText(infoGroups) }}
          quality={{
            options: qualityOptions,
            selectedValue: selectedQualityValue,
            switching: switchingQuality,
            disabled: switchingAudioTrack,
            notice: qualityNotice,
            status: qualityStatus,
            onSelect: switchQuality,
          }}
          presentation={{
            loop: loopPlayback,
            aspectRatio,
            flip,
            onToggleLoop: () => setLoopPlayback((enabled) => !enabled),
            onChangeAspectRatio: setAspectRatio,
            onChangeFlip: setFlip,
          }}
          autoPlay={{
            enabled: autoPlayEnabled,
            onToggle: () => setAutoPlayEnabled(!autoPlayEnabled),
          }}
          danmaku={{
            settings: danmakuSettings,
            onChange: updateDanmakuSettings,
            onReset: resetDanmakuSettings,
          }}
          onClose={() => setShowSettings(false)}
        />
      ) : null}

      {showShortcutHelp ? (
        <PlayerShortcutHelp onClose={() => setShowShortcutHelp(false)} />
      ) : null}

      {autoPlayNextCountdown ? (
        <PlayerAutoNextCard
          secondsLeft={autoPlayNextCountdown.secondsLeft}
          onPlayNow={playNextEpisodeNow}
          onCancel={cancelAutoPlayNext}
        />
      ) : null}

      <PlayerControls
        playing={playing}
        currentTime={currentTime}
        duration={duration}
        bufferedEnd={bufferedEnd}
        volume={volume}
        muted={isMuted}
        fullscreen={isFullscreen}
        danmuVisible={danmuVisible}
        episodeNavigation={episodeNavigation}
        airPlayAvailable={airPlay.available}
        chapters={chapterTimeline.segments}
        introSkip={activeIntroRange}
        creditsStart={creditsStart}
        hasNextEpisode={Boolean(nextEpisodeId)}
        settingsOpen={showSettings}
        trackMenu={trackMenu}
        onTrackMenuChange={setTrackMenu}
        subtitleMenu={(
          <PlayerSubtitleMenu
            captions={captionOptions}
            selectedCaptionId={captionSourceId === source?.id ? selectedCaptionId : null}
            captionStatus={captionStatus}
            onSelectCaption={selectCaption}
            captionOffset={captionOffset}
            onChangeCaptionOffset={changeCaptionOffset}
          />
        )}
        subtitleActive={captionSourceId === source?.id && selectedCaptionId !== null}
        audioMenu={shouldShowAudioTrackSelector(audioTracks) ? (
          <PlayerAudioTrackSelector
            tracks={audioTracks}
            selectedIndex={selectedAudioStreamIndex}
            switching={switchingAudioTrack}
            disabled={switchingQuality}
            notice={audioTrackNotice}
            onSelect={switchAudioTrack}
          />
        ) : undefined}
        playbackRate={playbackRate}
        playbackRates={PLAYBACK_SPEEDS}
        onChangeRate={changePlaybackRate}
        onSeekBy={(delta) => seekTo(currentTime + delta)}
        remainingTime={isRemainingTime}
        hoverTime={hoverTime}
        hoverPercent={hoverPercent}
        progressBarRef={progressBarRef}
        onTimelinePointerDown={handleScrubberPointerDown}
        onTimelinePointerMove={handleScrubberPointerMove}
        onTimelinePointerUp={(event) => finishScrubberPointer(event, true)}
        onTimelinePointerCancel={(event) => finishScrubberPointer(event, false)}
        onTimelineMouseMove={handleScrubberMouseMove}
        onTimelineMouseLeave={handleScrubberMouseLeave}
        onTimelineKeyDown={handleTimelineKeyDown}
        onTogglePlayPause={togglePlayPause}
        onNavigateToEpisode={navigateToEpisode}
        onToggleMute={toggleMute}
        onVolumeChange={changeVolume}
        onToggleRemainingTime={() => setIsRemainingTime((remaining) => !remaining)}
        onToggleDanmu={() => {
          setDanmuVisible((visible) => !visible);
          resetControlsTimeout();
        }}
        onAirPlay={airPlay.showPicker}
        onChapterSeek={seekTo}
        onSkipIntro={seekTo}
        onSkipCredits={handleSkipCredits}
        onToggleSettings={() => setShowSettings((visible) => !visible)}
        onToggleFullscreen={toggleFullscreen}
      />
    </LuxPlayer>
  );
}
