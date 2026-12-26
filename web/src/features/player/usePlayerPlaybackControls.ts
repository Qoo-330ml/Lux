import { useCallback, useEffect, useRef, useState } from "react";
import type { LuxPlayerRuntime } from "./core/player-runtime";

type VideoRef = { current: HTMLVideoElement | null };

type WebKitFullscreenDocument = Document & {
  webkitFullscreenElement?: Element | null;
  webkitExitFullscreen?: () => Promise<void> | void;
};

type WebKitFullscreenContainer = HTMLDivElement & {
  webkitRequestFullscreen?: () => Promise<void> | void;
};

type WebKitFullscreenVideo = HTMLVideoElement & {
  webkitDisplayingFullscreen?: boolean;
  webkitEnterFullscreen?: () => void;
  webkitExitFullscreen?: () => void;
};

function normalizeVolume(value: number): number {
  if (!Number.isFinite(value)) return 0;
  const bounded = Math.max(0, Math.min(1, value));
  return Math.round(bounded * 1000) / 1000;
}

function readFullscreenState(video: HTMLVideoElement | null): boolean {
  const webkitDoc = document as WebKitFullscreenDocument;
  const webkitVideo = video as WebKitFullscreenVideo | null;
  return Boolean(
    document.fullscreenElement
    ?? webkitDoc.webkitFullscreenElement
    ?? webkitVideo?.webkitDisplayingFullscreen,
  );
}

export type PlayerPlaybackControls = {
  volume: number;
  isMuted: boolean;
  playbackRate: number;
  isFullscreen: boolean;
  togglePlayPause: () => void;
  seekTo: (seconds: number) => void;
  seekRelative: (seconds: number) => void;
  toggleMute: () => void;
  changeVolume: (newVol: number) => void;
  changePlaybackRate: (rate: number) => void;
  toggleFullscreen: () => void;
  togglePictureInPicture: () => void;
};

type PlayerPlaybackControlsOptions = {
  videoRef: VideoRef;
  videoElement?: HTMLVideoElement | null;
  playbackKey?: string;
  streamUrl?: string;
  runtimeRef: { current: LuxPlayerRuntime | null };
  playerContainerRef: { current: HTMLDivElement | null };
  duration: number;
  setCurrentTime: (seconds: number) => void;
};

/**
 * Transport controls shared by the on-screen chrome, gestures, the timeline and
 * keyboard shortcuts. Volume/rate/fullscreen state lives here so every trigger
 * observes the same values.
 */
export function usePlayerPlaybackControls({
  videoRef,
  videoElement,
  playbackKey,
  streamUrl,
  runtimeRef,
  playerContainerRef,
  duration,
  setCurrentTime,
}: PlayerPlaybackControlsOptions): PlayerPlaybackControls {
  const [volume, setVolume] = useState(1);
  const [isMuted, setIsMuted] = useState(false);
  const [playbackRate, setPlaybackRate] = useState(1.0);
  const [isFullscreen, setIsFullscreen] = useState(false);

  const volumeRef = useRef(volume);
  volumeRef.current = volume;
  const lastNonZeroVolumeRef = useRef(1);
  const isMutedRef = useRef(isMuted);
  isMutedRef.current = isMuted;
  const playbackRateRef = useRef(playbackRate);
  playbackRateRef.current = playbackRate;

  useEffect(() => {
    const video = videoElement ?? videoRef.current;
    if (!video) return undefined;
    const syncMediaSettings = () => {
      if (video.volume !== volumeRef.current) video.volume = volumeRef.current;
      if (video.muted !== isMutedRef.current) video.muted = isMutedRef.current;
      if (video.playbackRate !== playbackRateRef.current) {
        video.playbackRate = playbackRateRef.current;
      }
    };
    syncMediaSettings();
    video.addEventListener("loadedmetadata", syncMediaSettings);
    video.addEventListener("canplay", syncMediaSettings);
    return () => {
      video.removeEventListener("loadedmetadata", syncMediaSettings);
      video.removeEventListener("canplay", syncMediaSettings);
    };
  }, [playbackKey, streamUrl, videoElement, videoRef]);

  useEffect(() => {
    const video = videoElement ?? videoRef.current;
    const handleFullscreenChange = () => {
      setIsFullscreen(readFullscreenState(videoRef.current));
    };
    handleFullscreenChange();
    document.addEventListener("fullscreenchange", handleFullscreenChange);
    document.addEventListener("webkitfullscreenchange", handleFullscreenChange);
    video?.addEventListener("webkitbeginfullscreen", handleFullscreenChange);
    video?.addEventListener("webkitendfullscreen", handleFullscreenChange);
    return () => {
      document.removeEventListener("fullscreenchange", handleFullscreenChange);
      document.removeEventListener("webkitfullscreenchange", handleFullscreenChange);
      video?.removeEventListener("webkitbeginfullscreen", handleFullscreenChange);
      video?.removeEventListener("webkitendfullscreen", handleFullscreenChange);
    };
  }, [videoElement, videoRef]);

  const togglePlayPause = useCallback(() => {
    const video = videoRef.current;
    if (!video) return;
    if (video.paused) {
      void Promise.resolve(video.play()).catch(() => undefined);
    } else {
      video.pause();
    }
  }, [videoRef]);

  const seekTo = useCallback((seconds: number) => {
    const video = videoRef.current;
    if (!video || !Number.isFinite(seconds)) return;
    const videoDuration = Number.isFinite(video.duration) && video.duration > 0 ? video.duration : null;
    const fallbackDuration = Number.isFinite(duration) && duration > 0 ? duration : null;
    const maximum = videoDuration ?? fallbackDuration;
    if (maximum === null) return;
    const target = Math.max(0, Math.min(maximum, seconds));
    if (runtimeRef.current) runtimeRef.current.seek(target);
    else video.currentTime = target;
    setCurrentTime(target);
  }, [duration, runtimeRef, setCurrentTime, videoRef]);

  const seekRelative = useCallback((seconds: number) => {
    const video = videoRef.current;
    if (!video || !Number.isFinite(seconds)) return;
    const base = Number.isFinite(video.currentTime) ? video.currentTime : 0;
    seekTo(base + seconds);
  }, [seekTo, videoRef]);

  const toggleMute = useCallback(() => {
    const video = videoRef.current;
    if (!video) return;
    const currentlyMuted = video.muted || video.volume === 0;
    if (currentlyMuted) {
      const restored = lastNonZeroVolumeRef.current > 0 ? lastNonZeroVolumeRef.current : 1;
      video.volume = restored;
      video.muted = false;
      setVolume(restored);
      setIsMuted(false);
    } else {
      const currentVol = normalizeVolume(video.volume);
      if (currentVol > 0) lastNonZeroVolumeRef.current = currentVol;
      video.muted = true;
      setIsMuted(true);
    }
  }, [videoRef]);

  const changeVolume = useCallback((newVol: number) => {
    const video = videoRef.current;
    if (!video || !Number.isFinite(newVol)) return;
    const bounded = normalizeVolume(newVol);
    if (bounded > 0) lastNonZeroVolumeRef.current = bounded;
    video.volume = bounded;
    video.muted = bounded === 0;
    setVolume(bounded);
    setIsMuted(bounded === 0);
  }, [videoRef]);

  const toggleFullscreen = useCallback(() => {
    const container = playerContainerRef.current as WebKitFullscreenContainer | null;
    const video = videoRef.current as WebKitFullscreenVideo | null;
    const webkitDoc = document as WebKitFullscreenDocument;
    const inDocumentFullscreen = Boolean(
      document.fullscreenElement ?? webkitDoc.webkitFullscreenElement,
    );
    const inVideoFullscreen = Boolean(video?.webkitDisplayingFullscreen);

    if (inDocumentFullscreen) {
      if (typeof document.exitFullscreen === "function") {
        void Promise.resolve(document.exitFullscreen()).catch(() => undefined);
      } else if (typeof webkitDoc.webkitExitFullscreen === "function") {
        void Promise.resolve(webkitDoc.webkitExitFullscreen()).catch(() => undefined);
      }
      return;
    }

    if (inVideoFullscreen) {
      try {
        video?.webkitExitFullscreen?.();
      } catch {
        // iOS Safari may reject exit when native fullscreen is already dismissing.
      }
      return;
    }

    if (container && typeof container.requestFullscreen === "function") {
      void Promise.resolve(container.requestFullscreen()).catch(() => undefined);
    } else if (container && typeof container.webkitRequestFullscreen === "function") {
      void Promise.resolve(container.webkitRequestFullscreen()).catch(() => undefined);
    } else if (video && typeof video.webkitEnterFullscreen === "function") {
      try {
        video.webkitEnterFullscreen();
      } catch {
        // iOS Safari requires loaded media metadata before native fullscreen.
      }
    }
  }, [playerContainerRef, videoRef]);

  const togglePictureInPicture = useCallback(() => {
    const video = videoRef.current;
    if (!video) return;
    if (document.pictureInPictureElement) {
      void document.exitPictureInPicture().catch(() => undefined);
    } else if (document.pictureInPictureEnabled) {
      void video.requestPictureInPicture().catch(() => undefined);
    }
  }, [videoRef]);

  const changePlaybackRate = useCallback((rate: number) => {
    const video = videoRef.current;
    if (!video) return;
    video.playbackRate = rate;
    setPlaybackRate(rate);
  }, [videoRef]);

  return {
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
  };
}
