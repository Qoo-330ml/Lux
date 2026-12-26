import "./player.css";
import { useState } from "react";
import { mediaTitle } from "../home/media";
import { legacySessionErrorPresentation } from "./player-session-status";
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
import { PlayerMiniProgressBar } from "./components/player-mini-progress";
import { PlayerAutoNextCard } from "./components/player-auto-next-card";
import { isMatroskaSource } from "./player-page-helpers";
import { usePlayerController } from "./usePlayerController";

// Order matters: the control-bar speed button cycles through these in turn.
const PLAYBACK_SPEEDS = [1.0, 1.25, 1.5, 2.0, 0.75];

export function PlayerPage() {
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

  const {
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
  } = usePlayerController();

  if (
    (!useLegacyPlaybackQueries && playbackBootstrap.isPending)
    || (useLegacyPlaybackQueries && item.isPending)
    || (!switchingSession && sessionLoading && !useLegacyPlaybackQueries)
  ) {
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

  if (useLegacyPlaybackQueries && (webPlaybackSession.isPending || (!switchingSession && sessionLoading))) {
    return <PlayerLoadingState message="正在创建播放会话…" />;
  }

  if (useLegacyPlaybackQueries && webPlaybackSession.error) {
    const presentation = legacySessionErrorPresentation(webPlaybackSession.error);
    return (
      <PlayerErrorState
        title={presentation.title}
        message={presentation.message}
        onBack={handleBack}
        onRetry={handleReload}
      />
    );
  }

  return (
    <LuxPlayer
      containerRef={playerContainerRef}
      controlsVisible={controlsVisible}
      onActivity={resetControlsTimeout}
      onContextMenu={handleContextMenu}
    >
      <PlayerVideoSurface
        streamUrl={streamUrl}
        keepVideoMounted={switchingSession}
        deferNativeSource={isMatroskaSource(source) && !remoteHttpSource}
        corsEnabled={source?.sourceKind !== "STRM_URL"}
        poster={poster}
        title={mediaTitle(media)}
        videoRef={setVideoRef}
        presentation={surfacePresentation}
        onClick={handleVideoClick}
        onDoubleClick={handleVideoDoubleClick}
        playing={playing}
        buffering={buffering}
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
        onCaptionTrackLoad={handleCaptionTrackLoad}
        onCaptionTrackError={handleCaptionTrackError}
        errorMessage={null}
        failure={surfaceFailure}
        notice={playbackNotice}
        noticeLifecycleKey={playbackKey}
        topBannerSlot={danmakuStatus ? (
          <p className="lux-player-danmaku-status" role="status">{danmakuStatus}</p>
        ) : null}
        showError={!switchingSession && !sessionLoading && (failedStreamUrl === streamUrl || !streamUrl)}
        onRetry={handleReload}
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
        buffering={buffering || fallbackLoading}
        settings={danmakuSettings}
        onStatusChange={setDanmakuStatus}
      />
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
          info={{
            groups: infoGroups,
            copyText: playerInfoCopyText(infoGroups),
            lifecycleKey: playbackKey,
          }}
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
            onToggleLoop: handleToggleLoop,
            onChangeAspectRatio: setAspectRatio,
            onChangeFlip: setFlip,
          }}
          autoPlay={{
            enabled: autoPlayEnabled,
            onToggle: handleToggleAutoPlay,
          }}
          danmaku={{
            settings: danmakuSettings,
            onChange: updateDanmakuSettings,
            onReset: resetDanmakuSettings,
          }}
          onClose={handleCloseSettings}
        />
      ) : null}

      {showShortcutHelp ? (
        <PlayerShortcutHelp onClose={handleCloseShortcutHelp} />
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
        onTimelineLostPointerCapture={(event) => finishScrubberPointer(event, false)}
        onTimelineMouseMove={handleScrubberMouseMove}
        onTimelineMouseLeave={handleScrubberMouseLeave}
        onTimelineKeyDown={handleTimelineKeyDown}
        onTogglePlayPause={togglePlayPause}
        onNavigateToEpisode={navigateToEpisode}
        onToggleMute={toggleMute}
        onVolumeChange={changeVolume}
        onToggleRemainingTime={handleToggleRemainingTime}
        onToggleDanmu={handleToggleDanmu}
        onChapterSeek={seekTo}
        onSkipIntro={seekTo}
        onSkipCredits={handleSkipCredits}
        onToggleSettings={handleToggleSettings}
        onToggleFullscreen={toggleFullscreen}
      />
    </LuxPlayer>
  );
}
