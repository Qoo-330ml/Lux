import { useCallback, useEffect, useRef, useState } from "react";
import type { PlayerAspectRatio, PlayerFlip } from "./components/player-presentation";
import type { TrackMenu } from "./components/player-controls";
import type { PlayerSettingsTab } from "./components/player-settings-panel";

export function usePlayerPresentationState() {
  const [loopPlayback, setLoopPlayback] = useState(false);
  const [aspectRatio, setAspectRatio] = useState<PlayerAspectRatio>("default");
  const [flip, setFlip] = useState<PlayerFlip>("normal");
  const [showSettings, setShowSettingsState] = useState(false);
  const [settingsTab, setSettingsTab] = useState<PlayerSettingsTab>("quality");
  const [trackMenu, setTrackMenuState] = useState<TrackMenu | null>(null);
  const [showShortcutHelp, setShowShortcutHelpState] = useState(false);
  const [isRemainingTime, setIsRemainingTime] = useState(false);
  const [isPointerInteracting, setIsPointerInteracting] = useState(false);
  const [danmuVisible, setDanmuVisible] = useState(true);

  const showSettingsRef = useRef(showSettings);
  showSettingsRef.current = showSettings;
  const trackMenuRef = useRef(trackMenu);
  trackMenuRef.current = trackMenu;
  const showShortcutHelpRef = useRef(showShortcutHelp);
  showShortcutHelpRef.current = showShortcutHelp;

  const setShowSettings = useCallback((value: boolean | ((visible: boolean) => boolean)) => {
    const next = typeof value === "function" ? value(showSettingsRef.current) : value;
    setShowSettingsState(next);
    if (next) {
      setTrackMenuState(null);
      setShowShortcutHelpState(false);
    }
  }, []);

  // Playback information is the settings drawer's 播放信息 tab, so "info is open" is derived from it.
  const showInfo = showSettings && settingsTab === "info";
  const setShowInfo = useCallback((value: boolean | ((visible: boolean) => boolean)) => {
    const next = typeof value === "function" ? value(showInfo) : value;
    if (next) {
      setSettingsTab("info");
      setShowSettingsState(true);
      setTrackMenuState(null);
      setShowShortcutHelpState(false);
    } else if (showInfo) {
      setShowSettingsState(false);
    }
  }, [showInfo]);

  const setTrackMenu = useCallback((value: TrackMenu | null | ((current: TrackMenu | null) => TrackMenu | null)) => {
    const next = typeof value === "function" ? value(trackMenuRef.current) : value;
    setTrackMenuState(next);
    if (next !== null) {
      setShowSettingsState(false);
      setShowShortcutHelpState(false);
    }
  }, []);

  const setShowShortcutHelp = useCallback((value: boolean | ((open: boolean) => boolean)) => {
    const next = typeof value === "function" ? value(showShortcutHelpRef.current) : value;
    setShowShortcutHelpState(next);
    if (next) {
      setShowSettingsState(false);
      setTrackMenuState(null);
    }
  }, []);

  // A pointer press outside the settings panel closes it. The settings button toggles it itself, and
  // LuxSelect renders its option list into document.body, so both count as inside.
  useEffect(() => {
    if (!showSettings) return undefined;
    const closeOnOutside = (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof Element)) return;
      if (target.closest('.lux-player-settings-drawer, .lux-select-menu, button[aria-label="播放器设置"]')) return;
      setShowSettingsState(false);
    };
    document.addEventListener("pointerdown", closeOnOutside);
    return () => document.removeEventListener("pointerdown", closeOnOutside);
  }, [showSettings]);

  return {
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
  };
}
