import { useCallback, useEffect, useState } from "react";

const AUTO_HIDE_DELAY_MS = 3_000;

type PlayerControlsVisibilityOptions = {
  playing: boolean;
  buffering?: boolean;
  showSettings: boolean;
  trackMenuOpen?: boolean;
  showShortcutHelp?: boolean;
  isPointerInteracting: boolean;
  containerRef?: { current: HTMLElement | null };
};

/**
 * Controls auto-hide bookkeeping. Callers only request "show again"; a single
 * effect owns the timer so concurrent mouse, touch and keyboard events cannot
 * leave stale timers behind.
 */
export function usePlayerControlsVisibility({
  playing,
  buffering = false,
  showSettings,
  trackMenuOpen = false,
  showShortcutHelp = false,
  isPointerInteracting,
  containerRef,
}: PlayerControlsVisibilityOptions) {
  const [controlsVisible, setControlsVisible] = useState(true);
  const [controlActivity, setControlActivity] = useState(0);

  const resetControlsTimeout = useCallback(() => {
    setControlsVisible(true);
    setControlActivity((activity) => activity + 1);
  }, []);

  useEffect(() => {
    if (controlsVisible) return;
    const container = containerRef?.current;
    const active = document.activeElement;
    if (
      container
      && active instanceof HTMLElement
      && active !== container
      && container.contains(active)
    ) {
      active.blur();
    }
  }, [containerRef, controlsVisible]);

  useEffect(() => {
    if (
      !playing
      || buffering
      || !controlsVisible
      || showSettings
      || trackMenuOpen
      || showShortcutHelp
      || isPointerInteracting
    ) {
      return undefined;
    }
    const timeout = window.setTimeout(() => setControlsVisible(false), AUTO_HIDE_DELAY_MS);
    return () => window.clearTimeout(timeout);
  }, [buffering, controlActivity, controlsVisible, isPointerInteracting, playing, showSettings, showShortcutHelp, trackMenuOpen]);

  return {
    controlsVisible,
    setControlsVisible,
    controlActivity,
    setControlActivity,
    resetControlsTimeout,
  };
}
