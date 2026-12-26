import { useCallback, useEffect, useRef, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import type { PlaybackReporting } from "./usePlaybackReporting";

const RESUME_TIMEOUT_MS = 15_000;
const PLAYBACK_QUERY_PREFIXES = new Set(["playback-bootstrap", "web-playback-session"]);

type PendingResume = {
  /** Identifies the switch so delayed callbacks from a stale attempt are ignored. */
  sequence: number;
  itemId: string;
  /** URL value that should appear once the new session has been requested. */
  targetParam: string | null;
  position: number;
  originVideo: HTMLVideoElement | null;
  originPlaybackRate: number;
  originVolume: number;
  originMuted: boolean;
  initialPropPlaybackRate: number;
  initialPropVolume: number | undefined;
  initialPropMuted: boolean | undefined;
  livePlaybackRate: number;
  liveVolume: number;
  liveMuted: boolean;
  userUpdatedRate: boolean;
  userUpdatedVolume: boolean;
  playing: boolean;
  /** URL value to restore when the new session cannot be created. */
  previousParam: string | null;
  /** Stream URL when the switch started; used to ignore the old media. */
  originStreamUrl: string;
  /** Set once the URL has switched to the target; later selection changes cancel. */
  appliedSelectionKey: string | null;
};

type PendingRollback = {
  sequence: number;
  itemId: string;
  targetParam: string | null;
  position: number;
  playing: boolean;
};

/** Copy shown to the user when a switch is abandoned; supplied per variant. */
export type PlaybackVariantSwitchMessages = {
  timeout: string;
  failure: string;
  autoplayBlocked: string;
};

export type PlaybackVariantSwitchOptions = {
  itemId: string;
  playbackKey: string;
  /**
   * Stable URL-selection key independent of `playbackAttempt`, so resetting from
   * a fallen-back attempt (`1 -> 0`) or falling back (`0 -> 1`) while switching
   * does not self-cancel the pending resume/rollback.
   */
  selectionKey?: string;
  /** URL parameter selecting this variant, e.g. `audioStreamIndex` or `maxHeight`. */
  param: string;
  /** Current URL value of `param` (raw, may be whitespace); `null` when absent. */
  requestedValue: string | null;
  /**
   * Reduces a raw URL value to the exact form the playback query keys store, so
   * cache predicates compare like with like. Variants stored verbatim after a
   * trim (stream indexes) keep the default; variants stored as a parsed number
   * (the resolution ceiling) pass their own canonicalizer, otherwise a URL such
   * as `maxHeight=1.08e3` would look like "another variant" and evict the
   * session currently on screen.
   */
  canonicalValue?: (value: string | null) => string | null;
  /** Reads the same variant from a playback query key, used for cache invalidation. */
  queryVariant: (key: readonly unknown[]) => string;
  searchParams: URLSearchParams;
  setSearchParams: (next: URLSearchParams) => void;
  streamUrl: string;
  playing: boolean;
  playbackRate: number;
  volume?: number;
  muted?: boolean;
  sessionFailed: boolean;
  videoRef: { current: HTMLVideoElement | null };
  reportPlayback: PlaybackReporting["reportPlayback"];
  resetControlsTimeout: () => void;
  messages: PlaybackVariantSwitchMessages;
};

export type PlaybackVariantSwitch = {
  switching: boolean;
  notice: string | null;
  /**
   * Rebuilds the playback session for the variant encoded in `nextParams`.
   * Callers validate the target first; this only runs the shared choreography:
   * persist the live position, rewrite the URL, restore position/speed/paused
   * state on the replacement media without unmounting `<video>`, and roll back
   * when the new session fails or times out.
   */
  beginSwitch: (nextParams: URLSearchParams) => void;
};

function normalizeParam(value: string | null | undefined): string | null {
  return value?.trim() || null;
}

function isPlaybackQueryFor(
  queryKey: readonly unknown[],
  itemId: string,
  variant: string,
  queryVariant: (key: readonly unknown[]) => string,
): boolean {
  const [prefix, queryItemId] = queryKey;
  return queryItemId === itemId
    && PLAYBACK_QUERY_PREFIXES.has(String(prefix))
    && queryVariant(queryKey) === variant;
}

/**
 * Shared "rebuild the session for another variant" machinery used by the audio
 * track and quality switches. Both variants are ordinary URL parameters, so the
 * player keeps a single source of truth: the URL. A switch therefore survives a
 * refresh, and the session gate keeps stopping the replaced session.
 */
export function usePlaybackVariantSwitch({
  itemId,
  playbackKey,
  selectionKey,
  param,
  requestedValue,
  canonicalValue,
  queryVariant,
  searchParams,
  setSearchParams,
  streamUrl,
  playing,
  playbackRate,
  volume,
  muted,
  sessionFailed,
  videoRef,
  reportPlayback,
  resetControlsTimeout,
  messages,
}: PlaybackVariantSwitchOptions): PlaybackVariantSwitch {
  const effectiveSelectionKey = selectionKey ?? playbackKey;
  const queryClient = useQueryClient();
  const canonicalize = canonicalValue ?? normalizeParam;
  const [switching, setSwitching] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [rollbackVersion, setRollbackVersion] = useState(0);
  const pendingRef = useRef<PendingResume | null>(null);
  const rollbackRef = useRef<PendingRollback | null>(null);
  const switchSequenceRef = useRef(0);
  const cancelSwitch = useCallback(() => {
    switchSequenceRef.current += 1;
    pendingRef.current = null;
    rollbackRef.current = null;
    setSwitching(false);
    setNotice(null);
  }, []);
  const revertSwitch = useCallback((pending: PendingResume, message: string) => {
    const rollbackSequence = switchSequenceRef.current + 1;
    switchSequenceRef.current = rollbackSequence;
    pendingRef.current = null;
    rollbackRef.current = {
      sequence: rollbackSequence,
      itemId: pending.itemId,
      targetParam: pending.previousParam,
      position: pending.position,
      playing: pending.playing,
    };
    setRollbackVersion((version) => version + 1);
    setSwitching(false);
    setNotice(message);
    const reverted = new URLSearchParams(searchParams);
    if (pending.previousParam) reverted.set(param, pending.previousParam);
    else reverted.delete(param);
    setSearchParams(reverted);
    // Stop an in-flight replacement fetch without letting the observer refetch
    // it, then refresh only the previous variant for this item. Removing the
    // failed target here would immediately create its session again; the next
    // switch already drops stale variants before starting.
    void queryClient.cancelQueries({
      predicate: (query) => isPlaybackQueryFor(
        query.queryKey,
        pending.itemId,
        pending.targetParam ?? "default",
        queryVariant,
      ),
    });
    void queryClient.resetQueries({
      predicate: (query) => isPlaybackQueryFor(
        query.queryKey,
        pending.itemId,
        pending.previousParam ?? "default",
        queryVariant,
      ),
    });
  }, [param, queryClient, queryVariant, searchParams, setSearchParams]);
  const beginSwitch = useCallback((nextParams: URLSearchParams) => {
    if (switching) return;
    rollbackRef.current = null;
    const currentParam = canonicalize(searchParams.get(param));
    // Cached bootstrap/session entries for other variants reference sessions
    // that were stopped when this player left them. Dropping them forces a
    // fresh session when the user later switches back.
    const currentVariant = currentParam ?? "default";
    queryClient.removeQueries({
      predicate: (query) => {
        const [prefix, queryItemId] = query.queryKey;
        if (queryItemId !== itemId) return false;
        if (!PLAYBACK_QUERY_PREFIXES.has(String(prefix))) return false;
        return queryVariant(query.queryKey) !== currentVariant;
      },
    });
    const video = videoRef.current;
    const position = video && Number.isFinite(video.currentTime) ? Math.max(0, video.currentTime) : 0;
    const capturedVolume = video && Number.isFinite(video.volume) ? Math.max(0, Math.min(1, video.volume)) : 1;
    const capturedMuted = video ? video.muted : false;
    const sequence = switchSequenceRef.current + 1;
    switchSequenceRef.current = sequence;
    pendingRef.current = {
      sequence,
      itemId,
      targetParam: canonicalize(nextParams.get(param)),
      position,
      originVideo: video,
      originPlaybackRate: playbackRate,
      originVolume: capturedVolume,
      originMuted: capturedMuted,
      initialPropPlaybackRate: playbackRate,
      initialPropVolume: volume,
      initialPropMuted: muted,
      livePlaybackRate: playbackRate,
      liveVolume: capturedVolume,
      liveMuted: capturedMuted,
      userUpdatedRate: false,
      userUpdatedVolume: false,
      playing,
      previousParam: currentParam,
      originStreamUrl: streamUrl,
      appliedSelectionKey: null,
    };
    setNotice(null);
    setSwitching(true);
    resetControlsTimeout();
    // Persist the live position before the bootstrap request reads it back, so
    // a refresh and the fallback resume path agree on where playback was.
    const report = reportPlayback(playing ? "PLAYING" : "PAUSED", true);
    const apply = () => {
      // A timed-out/failed switch can leave this report in flight; never let it
      // resurrect the abandoned target URL.
      if (switchSequenceRef.current !== sequence || pendingRef.current?.sequence !== sequence) return;
      setSearchParams(nextParams);
    };
    if (report && typeof (report as Promise<unknown>).finally === "function") {
      void (report as Promise<unknown>).catch(() => undefined).finally(apply);
    } else {
      apply();
    }
  }, [
    canonicalize,
    itemId,
    muted,
    param,
    playbackRate,
    playing,
    queryClient,
    queryVariant,
    reportPlayback,
    resetControlsTimeout,
    searchParams,
    setSearchParams,
    streamUrl,
    switching,
    videoRef,
    volume,
  ]);

  // Keep live user volume/mute/speed edits made while a switch is in flight so
  // `apply()` never overwrites them with the outdated pre-switch snapshot.
  useEffect(() => {
    const pending = pendingRef.current;
    if (!pending) return;
    if (playbackRate !== pending.initialPropPlaybackRate) {
      pending.livePlaybackRate = playbackRate;
      pending.userUpdatedRate = true;
    }
    if (volume !== undefined && volume !== pending.initialPropVolume) {
      pending.liveVolume = Math.max(0, Math.min(1, volume));
      pending.userUpdatedVolume = true;
    }
    if (muted !== undefined && muted !== pending.initialPropMuted) {
      pending.liveMuted = muted;
      pending.userUpdatedVolume = true;
    }
  }, [muted, playbackRate, volume]);

  useEffect(() => {
    if (!switching) return undefined;
    const video = videoRef.current;
    if (!video) return undefined;
    const handleVolumeChange = () => {
      const pending = pendingRef.current;
      if (!pending) return;
      // Ignore `usePlayerPlaybackControls` re-syncing its unchanged initial prop values
      // onto `<video>` when `playbackKey`/`streamUrl` changes during a switch.
      if (
        !pending.userUpdatedVolume
        && pending.initialPropVolume !== undefined
        && pending.initialPropMuted !== undefined
      ) {
        const volumeMatchesInitialProp = video.volume === pending.initialPropVolume;
        const mutedMatchesInitialProp = video.muted === pending.initialPropMuted;
        const volumeChangedToInitialProp = volumeMatchesInitialProp && video.volume !== pending.originVolume;
        const mutedChangedToInitialProp = mutedMatchesInitialProp && video.muted !== pending.originMuted;
        if (
          (volumeChangedToInitialProp && (mutedMatchesInitialProp || video.muted === pending.originMuted))
          || (mutedChangedToInitialProp && (volumeMatchesInitialProp || video.volume === pending.originVolume))
        ) {
          return;
        }
      }
      if (Number.isFinite(video.volume)) {
        pending.liveVolume = Math.max(0, Math.min(1, video.volume));
      }
      pending.liveMuted = video.muted;
      pending.userUpdatedVolume = true;
    };
    const handleRateChange = () => {
      const pending = pendingRef.current;
      if (!pending) return;
      if (
        !pending.userUpdatedRate
        && video.playbackRate === pending.initialPropPlaybackRate
        && video.playbackRate !== pending.originPlaybackRate
      ) {
        return;
      }
      if (Number.isFinite(video.playbackRate) && video.playbackRate > 0) {
        pending.livePlaybackRate = video.playbackRate;
        pending.userUpdatedRate = true;
      }
    };
    video.addEventListener("volumechange", handleVolumeChange);
    video.addEventListener("ratechange", handleRateChange);
    return () => {
      video.removeEventListener("volumechange", handleVolumeChange);
      video.removeEventListener("ratechange", handleRateChange);
    };
  }, [switching, videoRef]);

  useEffect(() => {
    const rollback = rollbackRef.current;
    if (rollback && rollback.itemId !== itemId) {
      rollbackRef.current = null;
    }
    const pending = pendingRef.current;
    if (!pending) return;
    if (pending.itemId !== itemId) {
      cancelSwitch();
      return;
    }
    const currentRequested = canonicalize(requestedValue);
    if (pending.appliedSelectionKey === null) {
      if (currentRequested === pending.targetParam) {
        pending.appliedSelectionKey = effectiveSelectionKey;
      } else if (currentRequested !== pending.previousParam) {
        cancelSwitch();
      }
      return;
    }
    if (currentRequested !== pending.targetParam || pending.appliedSelectionKey !== effectiveSelectionKey) {
      // The URL moved away from this switch (source/episode/other-variant change),
      // so the captured position and rollback parameters belong to another media.
      cancelSwitch();
    }
  }, [cancelSwitch, canonicalize, effectiveSelectionKey, itemId, requestedValue]);

  useEffect(() => {
    const pending = pendingRef.current;
    if (!pending || sessionFailed) return undefined;
    if (pending.itemId !== itemId) return undefined;
    if (pending.appliedSelectionKey !== effectiveSelectionKey) return undefined;
    if (canonicalize(requestedValue) !== pending.targetParam) return undefined;
    // Wait until the replacement session actually produced a different stream;
    // a legacy placeholder can still expose the previous URL for one render.
    if (!streamUrl || streamUrl === pending.originStreamUrl) return undefined;
    const video = videoRef.current;
    if (!video) return undefined;

    let cancelled = false;
    let applied = false;
    const apply = () => {
      if (cancelled || applied) return;
      if (pendingRef.current !== pending || switchSequenceRef.current !== pending.sequence) return;
      applied = true;
      if (Number.isFinite(pending.position) && pending.position > 0) {
        const maximum = Number.isFinite(video.duration) && video.duration > 0
          ? Math.max(0, video.duration - 0.25)
          : pending.position;
        const target = Math.min(pending.position, maximum);
        if (Math.abs(video.currentTime - target) > 0.25) video.currentTime = target;
      }
      const targetRate = pending.userUpdatedRate
        ? pending.livePlaybackRate
        : (video === pending.originVideo
            && Number.isFinite(video.playbackRate)
            && video.playbackRate > 0
            && video.playbackRate !== pending.originPlaybackRate
            && video.playbackRate !== 1)
          ? video.playbackRate
          : pending.livePlaybackRate;
      const targetVolume = pending.userUpdatedVolume
        ? pending.liveVolume
        : (video === pending.originVideo
            && Number.isFinite(video.volume)
            && video.volume !== pending.originVolume
            && video.volume !== 1)
          ? Math.max(0, Math.min(1, video.volume))
          : pending.liveVolume;
      const targetMuted = pending.userUpdatedVolume
        ? pending.liveMuted
        : (video === pending.originVideo
            && video.muted !== pending.originMuted
            && video.muted !== false)
          ? video.muted
          : pending.liveMuted;
      if (video.playbackRate !== targetRate) video.playbackRate = targetRate;
      if (video.volume !== targetVolume) video.volume = targetVolume;
      if (video.muted !== targetMuted) video.muted = targetMuted;
      if (pending.playing) {
        void video.play().catch(() => {
          if (!cancelled) setNotice(messages.autoplayBlocked);
        });
      } else {
        video.pause();
      }
      pendingRef.current = null;
      setSwitching(false);
    };
    const applyWhenReady = () => {
      // `loadedmetadata` already ran the runtime's server-position restore;
      // wait for media data so this correction is applied afterwards.
      if (video.readyState >= 3) apply();
    };

    video.addEventListener("canplay", apply);
    video.addEventListener("loadeddata", apply);
    applyWhenReady();

    return () => {
      cancelled = true;
      video.removeEventListener("canplay", apply);
      video.removeEventListener("loadeddata", apply);
    };
  }, [
    canonicalize,
    effectiveSelectionKey,
    itemId,
    messages.autoplayBlocked,
    requestedValue,
    sessionFailed,
    streamUrl,
    videoRef,
  ]);

  // Restore position and playing/paused state after a failed or timed-out switch rolls back.
  useEffect(() => {
    const rollback = rollbackRef.current;
    if (!rollback || sessionFailed) return undefined;
    if (rollback.itemId !== itemId) return undefined;
    if (canonicalize(requestedValue) !== rollback.targetParam) return undefined;
    if (!streamUrl) return undefined;
    const video = videoRef.current;
    if (!video) return undefined;

    let cancelled = false;
    let applied = false;
    const restoreRollbackState = () => {
      if (cancelled || applied) return;
      if (rollbackRef.current !== rollback || switchSequenceRef.current !== rollback.sequence) return;
      applied = true;
      if (Number.isFinite(rollback.position) && rollback.position > 0) {
        const maximum = Number.isFinite(video.duration) && video.duration > 0
          ? Math.max(0, video.duration - 0.25)
          : rollback.position;
        const target = Math.min(rollback.position, maximum);
        if (Math.abs(video.currentTime - target) > 0.25) video.currentTime = target;
      }
      if (rollback.playing) {
        void video.play().catch(() => {
          if (!cancelled) setNotice(messages.autoplayBlocked);
        });
      } else {
        video.pause();
      }
      rollbackRef.current = null;
    };

    video.addEventListener("canplay", restoreRollbackState);
    video.addEventListener("loadeddata", restoreRollbackState);
    if (video.readyState >= 3) restoreRollbackState();

    return () => {
      cancelled = true;
      video.removeEventListener("canplay", restoreRollbackState);
      video.removeEventListener("loadeddata", restoreRollbackState);
    };
  }, [
    canonicalize,
    itemId,
    messages.autoplayBlocked,
    requestedValue,
    rollbackVersion,
    sessionFailed,
    streamUrl,
    videoRef,
  ]);

  useEffect(() => {
    if (!switching) return undefined;
    // The replacement plan can be UNSUPPORTED and never produce a stream URL,
    // so the timeout must not depend on `streamUrl` changing.
    const timeout = window.setTimeout(() => {
      const pending = pendingRef.current;
      if (!pending) return;
      revertSwitch(pending, messages.timeout);
    }, RESUME_TIMEOUT_MS);
    return () => window.clearTimeout(timeout);
  }, [messages.timeout, revertSwitch, switching]);

  useEffect(() => {
    const pending = pendingRef.current;
    if (!pending || !sessionFailed) return;
    revertSwitch(pending, messages.failure);
  }, [messages.failure, revertSwitch, sessionFailed]);

  return { switching, notice, beginSwitch };
}
