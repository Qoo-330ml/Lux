import { AlertCircle, ArrowLeft } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import type {
  MouseEvent as ReactMouseEvent,
  PointerEvent as ReactPointerEvent,
  ReactNode,
  RefCallback,
  SyntheticEvent,
} from "react";
import type { PlayerFailure } from "./player-diagnostics";
import {
  PlayerPlaybackNoticeBanner,
  PlayerPlaybackNoticeLayer,
} from "./player-playback-notice";
import type { PlaybackNotice } from "../playback-notices";
import { usePlayerSurfaceGestures } from "./player-gestures";
import { PlayerCenterControl } from "./player-center-control";
import {
  readPlayerRuntimeCaptionTracks,
  type PlayerNativeCaptionTrack,
  type PlayerRuntimeCaptionTrack,
} from "./player-captions";
import { createNativeCaptionOffsetController } from "../caption-offset";
import {
  DEFAULT_VIDEO_PRESENTATION,
  playerVideoPresentationSize,
  playerVideoPresentationStyle,
  type PlayerVideoPresentation,
} from "./player-presentation";

type PlayerVideoSurfaceProps = {
  streamUrl: string;
  /** Keep the existing video element mounted while a replacement session loads. */
  keepVideoMounted?: boolean;
  deferNativeSource?: boolean;
  corsEnabled?: boolean;
  poster?: string | null;
  title: string;
  videoRef: RefCallback<HTMLVideoElement>;
  onClick: (event: ReactMouseEvent<HTMLVideoElement>) => void;
  onDoubleClick: (event: ReactMouseEvent<HTMLVideoElement>) => void;
  onError?: (event: SyntheticEvent<HTMLVideoElement>) => void;
  onLoadedMetadata?: () => void;
  onPlay?: () => void;
  onPause?: (event: SyntheticEvent<HTMLVideoElement>) => void;
  onTimeUpdate?: () => void;
  onEnded?: () => void;
  captionTrack?: PlayerNativeCaptionTrack | null;
  nativeCaptionTrackId?: string | null;
  onNativeCaptionTracksChange?: (tracks: PlayerRuntimeCaptionTrack[]) => void;
  onRuntimeCaptionCue?: (cue: { id: string; trackId: string; startMs: number; endMs: number; text: string; layer?: number; alignment?: number; position?: { x: number; y: number }; style?: { color?: string; bold?: boolean; italic?: boolean; marginL?: number; marginR?: number; marginV?: number }; runs?: readonly { text: string; color?: string; bold?: boolean; italic?: boolean }[] }) => void;
  captionOffset?: number;
  captionDuration?: number | null;
  captionLifecycleKey?: string;
  onCaptionTrackLoad?: () => void;
  onCaptionTrackError?: () => void;
  presentation?: PlayerVideoPresentation;
  playing?: boolean;
  buffering?: boolean;
  onTogglePlayback?: () => void;
  fallbackLoading: boolean;
  fallbackSpeedX: number | null;
  errorMessage: string | null;
  failure?: PlayerFailure | null;
  showError: boolean;
  /** Plan/reason/transcode state mapped by `playbackNoticeFor`; replaces the generic error layer. */
  notice?: PlaybackNotice | null;
  /** Changes per playback session so a dismissed banner does not leak into the next one. */
  noticeLifecycleKey?: string;
  /** Additional non-blocking status banners (e.g. danmaku load status) stacked with surface notices. */
  topBannerSlot?: ReactNode;
  onRetry: () => void;
  onBack: () => void;
  gestureOptions?: {
    currentTime: number;
    duration: number;
    volume: number;
    onSeekTo: (position: number) => void;
    onVolumeChange: (volume: number) => void;
    onSeekRelative: (seconds: number) => void;
    onSingleTap: () => void;
    onActivity: () => void;
    onInteractionChange: (interacting: boolean) => void;
  };
};

export function PlayerVideoSurface({
  streamUrl,
  keepVideoMounted = false,
  deferNativeSource = false,
  corsEnabled = true,
  poster,
  title,
  videoRef,
  onClick,
  onDoubleClick,
  onError,
  onLoadedMetadata,
  onPlay,
  onPause,
  onTimeUpdate,
  onEnded,
  captionTrack = null,
  nativeCaptionTrackId = null,
  onNativeCaptionTracksChange,
  onRuntimeCaptionCue,
  captionOffset = 0,
  captionDuration = null,
  captionLifecycleKey = "",
  onCaptionTrackLoad,
  onCaptionTrackError,
  presentation = DEFAULT_VIDEO_PRESENTATION,
  playing = false,
  buffering = false,
  onTogglePlayback = () => undefined,
  fallbackLoading,
  fallbackSpeedX,
  errorMessage,
  failure,
  showError,
  notice = null,
  noticeLifecycleKey = "",
  topBannerSlot = null,
  onRetry,
  onBack,
  gestureOptions,
}: PlayerVideoSurfaceProps) {
  const blockingNotice = notice?.blocking ? notice : null;
  const frameRef = useRef<HTMLDivElement>(null);
  const videoElementRef = useRef<HTMLVideoElement | null>(null);
  const captionTrackRef = useRef<HTMLTrackElement>(null);
  const captionOffsetControllerRef = useRef<ReturnType<typeof createNativeCaptionOffsetController> | null>(null);
  const inbandCaptionOffsetControllerRef = useRef<ReturnType<typeof createNativeCaptionOffsetController> | null>(null);
  const captionOffsetRef = useRef(captionOffset);
  captionOffsetRef.current = captionOffset;
  const captionDurationRef = useRef(captionDuration);
  captionDurationRef.current = captionDuration;
  const onNativeCaptionTracksChangeRef = useRef(onNativeCaptionTracksChange);
  onNativeCaptionTracksChangeRef.current = onNativeCaptionTracksChange;
  const onRuntimeCaptionCueRef = useRef(onRuntimeCaptionCue);
  onRuntimeCaptionCueRef.current = onRuntimeCaptionCue;
  const runtimeCaptionIdsRef = useRef(new Map<number, string>());
  const [inbandTracksVersion, setInbandTracksVersion] = useState(0);
  const [presentationSize, setPresentationSize] = useState<ReturnType<typeof playerVideoPresentationSize>>(null);
  // True from the moment a stream is set until the media element has data, and again whenever it
  // stalls; the centre control breathes while this holds.
  const [mediaBuffering, setMediaBuffering] = useState(true);
  useEffect(() => {
    setMediaBuffering(true);
  }, [streamUrl]);
  const gestures = usePlayerSurfaceGestures({
    enabled: Boolean(gestureOptions),
    currentTime: gestureOptions?.currentTime ?? 0,
    duration: gestureOptions?.duration ?? 0,
    volume: gestureOptions?.volume ?? 0,
    onSeekTo: gestureOptions?.onSeekTo ?? (() => undefined),
    onVolumeChange: gestureOptions?.onVolumeChange ?? (() => undefined),
    onSeekRelative: gestureOptions?.onSeekRelative ?? (() => undefined),
    onSingleTap: gestureOptions?.onSingleTap ?? (() => undefined),
    onActivity: gestureOptions?.onActivity ?? (() => undefined),
    onInteractionChange: gestureOptions?.onInteractionChange ?? (() => undefined),
  });

  const setVideoElementRef = useCallback((video: HTMLVideoElement | null) => {
    videoElementRef.current = video;
    videoRef(video);
  }, [videoRef]);

  useEffect(() => {
    const video = videoElementRef.current;
    if (!video) {
      onNativeCaptionTracksChangeRef.current?.([]);
      return;
    }
    const publishTracks = (event?: Event) => {
      const detail = event instanceof CustomEvent ? event.detail as { ordinal?: number; trackId?: string } | null : null;
      if (detail?.trackId && Number.isInteger(detail.ordinal)) runtimeCaptionIdsRef.current.set(detail.ordinal as number, detail.trackId);
      const tracks = readPlayerRuntimeCaptionTracks(video).map((track, ordinal) => ({
        ...track,
        id: runtimeCaptionIdsRef.current.get(ordinal) ?? track.id,
      }));
      onNativeCaptionTracksChangeRef.current?.(tracks);
      if (event) setInbandTracksVersion((version) => version + 1);
    };
    const textTracks = video.textTracks;
    publishTracks();
    video.addEventListener("loadedmetadata", publishTracks);
    video.addEventListener("lux:caption-track", publishTracks);
    const publishCue = (event: Event) => {
      const detail = event instanceof CustomEvent ? event.detail : null;
      if (detail?.trackId && Number.isFinite(detail.startMs) && Number.isFinite(detail.endMs)) onRuntimeCaptionCueRef.current?.(detail);
    };
    video.addEventListener("lux:caption", publishCue);
    const supportsTrackEvents = typeof textTracks.addEventListener === "function";
    if (supportsTrackEvents) {
      textTracks.addEventListener("addtrack", publishTracks);
      textTracks.addEventListener("removetrack", publishTracks);
    }
    return () => {
      video.removeEventListener("loadedmetadata", publishTracks);
      video.removeEventListener("lux:caption-track", publishTracks);
      video.removeEventListener("lux:caption", publishCue);
      if (supportsTrackEvents) {
        textTracks.removeEventListener("addtrack", publishTracks);
        textTracks.removeEventListener("removetrack", publishTracks);
      }
      onNativeCaptionTracksChangeRef.current?.([]);
      runtimeCaptionIdsRef.current.clear();
    };
  }, [captionLifecycleKey, streamUrl]);

  useEffect(() => {
    const video = videoElementRef.current;
    if (!video) return;
    let runtimeTracks: PlayerRuntimeCaptionTrack[];
    try {
      runtimeTracks = readPlayerRuntimeCaptionTracks(video);
    } catch {
      return;
    }
    let tracks: TextTrack[];
    try {
      const ownedTracks = new Set<TextTrack>();
      for (const element of Array.from(video.querySelectorAll("track"))) {
        const track = element.track;
        if (track) ownedTracks.add(track);
      }
      tracks = Array.from(video.textTracks).filter(
        (track) => (track.kind === "subtitles" || track.kind === "captions")
          && !ownedTracks.has(track),
      );
    } catch {
      return;
    }
    let activeTrack: TextTrack | null = null;
    tracks.forEach((track, index) => {
      const resolvedId = runtimeCaptionIdsRef.current.get(index) ?? runtimeTracks[index]?.id;
      const isSelected = Boolean(nativeCaptionTrackId) && resolvedId === nativeCaptionTrackId;
      if (isSelected) {
        activeTrack = track;
        track.mode = "showing";
      } else {
        track.mode = "disabled";
      }
    });
    let inbandController: ReturnType<typeof createNativeCaptionOffsetController> | null = null;
    let applyingInbandOffset = false;
    const applyInbandOffset = () => {
      if (!inbandController || applyingInbandOffset) return;
      applyingInbandOffset = true;
      try {
        inbandController.apply(captionOffsetRef.current, captionDurationRef.current);
      } finally {
        applyingInbandOffset = false;
      }
    };
    const selectedTrack = activeTrack as TextTrack | null;
    if (selectedTrack) {
      inbandController = createNativeCaptionOffsetController(selectedTrack);
      inbandCaptionOffsetControllerRef.current = inbandController;
      applyInbandOffset();
      if (typeof selectedTrack.addEventListener === "function") {
        selectedTrack.addEventListener("cuechange", applyInbandOffset);
      }
    }
    return () => {
      if (selectedTrack && typeof selectedTrack.removeEventListener === "function") {
        selectedTrack.removeEventListener("cuechange", applyInbandOffset);
      }
      if (inbandController) {
        inbandController.restore();
        if (inbandCaptionOffsetControllerRef.current === inbandController) {
          inbandCaptionOffsetControllerRef.current = null;
        }
      }
      tracks.forEach((track) => {
        track.mode = "disabled";
      });
    };
  }, [captionLifecycleKey, inbandTracksVersion, nativeCaptionTrackId, streamUrl]);

  useEffect(() => {
    if (presentation.aspectRatio === "default") {
      setPresentationSize(null);
      return;
    }
    const frame = frameRef.current;
    if (!frame) return;
    const updateSize = () => {
      const nextSize = playerVideoPresentationSize(
        presentation.aspectRatio,
        frame.clientWidth,
        frame.clientHeight,
      );
      setPresentationSize((previous) => (
        previous?.width === nextSize?.width && previous?.height === nextSize?.height
          ? previous
          : nextSize
      ));
    };
    updateSize();
    if (typeof ResizeObserver !== "undefined") {
      const observer = new ResizeObserver(updateSize);
      observer.observe(frame);
      return () => observer.disconnect();
    }
    window.addEventListener("resize", updateSize);
    return () => window.removeEventListener("resize", updateSize);
  }, [presentation.aspectRatio]);

  const handleClick = (event: ReactMouseEvent<HTMLVideoElement>) => {
    if (gestures.consumeSuppressedClick(event)) return;
    onClick(event);
  };

  const handlePointerDown = (event: ReactPointerEvent<HTMLVideoElement>) => {
    gestures.onPointerDown(event);
  };

  const handleDoubleClick = (event: ReactMouseEvent<HTMLVideoElement>) => {
    if (gestures.consumeSuppressedClick(event)) return;
    onDoubleClick(event);
  };

  useEffect(() => {
    const track = captionTrackRef.current;
    const nativeTrack = track?.track;
    if (!nativeTrack || !captionTrack) return;
    const controller = createNativeCaptionOffsetController(nativeTrack);
    captionOffsetControllerRef.current = controller;
    nativeTrack.mode = "showing";
    controller.apply(captionOffset, captionDuration);
    return () => {
      controller.restore();
      nativeTrack.mode = "disabled";
      if (captionOffsetControllerRef.current === controller) {
        captionOffsetControllerRef.current = null;
      }
    };
  }, [captionLifecycleKey, captionTrack?.id, captionTrack?.src, keepVideoMounted, streamUrl]);

  useEffect(() => {
    captionOffsetControllerRef.current?.apply(captionOffset, captionDuration);
    inbandCaptionOffsetControllerRef.current?.apply(captionOffset, captionDuration);
  }, [captionDuration, captionOffset]);

  const handleCaptionTrackLoad = () => {
    captionOffsetControllerRef.current?.apply(captionOffset, captionDuration);
    onCaptionTrackLoad?.();
  };

  return (
    <div ref={frameRef} className="lux-player-frame">
      {streamUrl || keepVideoMounted ? (
        <video
          ref={setVideoElementRef}
          className="lux-video"
          crossOrigin={corsEnabled ? "anonymous" : undefined}
          src={deferNativeSource ? undefined : streamUrl || undefined}
          poster={poster ?? undefined}
          preload="metadata"
          loop={presentation.loop}
          style={playerVideoPresentationStyle(presentation.aspectRatio, presentation.flip, presentationSize)}
          onClick={handleClick}
          onDoubleClick={handleDoubleClick}
          onPointerDown={handlePointerDown}
          onPointerMove={gestures.onPointerMove}
          onPointerUp={gestures.onPointerUp}
          onPointerCancel={gestures.onPointerCancel}
          onLostPointerCapture={gestures.onLostPointerCapture}
          onError={onError}
          onLoadStart={() => setMediaBuffering(true)}
          onWaiting={() => setMediaBuffering(true)}
          onLoadedMetadata={() => {
            setMediaBuffering(false);
            onLoadedMetadata?.();
          }}
          onLoadedData={() => setMediaBuffering(false)}
          onCanPlay={() => setMediaBuffering(false)}
          onPlaying={() => setMediaBuffering(false)}
          onPlay={onPlay}
          onPause={onPause}
          onTimeUpdate={onTimeUpdate}
          onEnded={onEnded}
          aria-label={`播放 ${title}`}
        >
          {captionTrack ? (
            <track
              key={`${captionTrack.src}:${captionLifecycleKey}`}
              ref={captionTrackRef}
              id={captionTrack.id}
              kind="subtitles"
              label={captionTrack.label}
              srcLang={captionTrack.language}
              src={captionTrack.src}
              onLoad={handleCaptionTrackLoad}
              onError={onCaptionTrackError}
            />
          ) : null}
        </video>
      ) : null}

      {streamUrl && !showError && !blockingNotice ? (
        <PlayerCenterControl
          playing={Boolean(playing)}
          loading={fallbackLoading || mediaBuffering || buffering}
          onClick={() => onTogglePlayback?.()}
        />
      ) : null}

      {fallbackLoading || fallbackSpeedX !== null || (!showError && notice && !notice.blocking) || topBannerSlot ? (
        <div className="lux-player-top-banners">
          {fallbackLoading ? (
            <div className="lux-player-status-badge" role="status">
              <span className="lux-player-status">正在准备客户端解码…</span>
            </div>
          ) : null}

          {fallbackSpeedX !== null ? (
            <div className="lux-player-speed-alert" role="status">
              <p className="lux-player-status">
                客户端解码速度低于实时（约 {fallbackSpeedX.toFixed(2)}×），当前已缓存后播放；建议使用原生客户端或降低清晰度。
              </p>
            </div>
          ) : null}

          {!showError && notice && !notice.blocking ? (
            <PlayerPlaybackNoticeBanner notice={notice} lifecycleKey={noticeLifecycleKey} />
          ) : null}

          {topBannerSlot}
        </div>
      ) : null}

      {blockingNotice ? (
        <PlayerPlaybackNoticeLayer notice={blockingNotice} onRetry={onRetry} onBack={onBack} />
      ) : showError ? (
        <div className="lux-player-error-modal" role="alert">
          <div className="lux-player-error-card">
            <AlertCircle size={36} className="lux-player-error-icon" aria-hidden="true" />
            {failure ? <h2>{failure.title}</h2> : null}
            <p className="lux-player-error">
              {failure?.message ?? errorMessage ?? "浏览器无法播放这个媒体源。请返回详情页选择其他版本或使用支持该格式的客户端。"}
            </p>
            <div className="lux-player-error-actions">
              <button
                className="lux-player-glass-btn"
                type="button"
                onClick={onRetry}
                aria-label="重试"
              >
                重试
              </button>
              <button
                className="lux-player-glass-btn lux-player-glass-btn-primary"
                type="button"
                onClick={onBack}
                aria-label="返回上一页"
              >
                <ArrowLeft size={16} aria-hidden="true" /> 返回
              </button>
            </div>
          </div>
        </div>
      ) : null}
    </div>
  );
}
