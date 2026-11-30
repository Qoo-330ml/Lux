import { useCallback, useEffect, useState } from "react";
import type { PlayerAspectRatio, PlayerFlip } from "./components/player-presentation";
import type { TrackMenu } from "./components/player-controls";
import type { PlayerSettingsTab } from "./components/player-settings-panel";

export function usePlayerPresentationState() {
  const [loopPlayback, setLoopPlayback] = useState(false);
  const [aspectRatio, setAspectRatio] = useState<PlayerAspectRatio>("default");
  const [flip, setFlip] = useState<PlayerFlip>("normal");
  const [showSettings, setShowSettings] = useState(false);
  const [settingsTab, setSettingsTab] = useState<PlayerSettingsTab>("quality");
  // Playback information is the settings drawer's 播放信息 tab, so "info is open" is derived from it.
  const showInfo = showSettings && settingsTab === "info";
  const setShowInfo = useCallback((value: boolean | ((visible: boolean) => boolean)) => {
    const next = typeof value === "function" ? value(showInfo) : value;
    if (next) {
      setSettingsTab("info");
      setShowSettings(true);
    } else if (showInfo) {
      setShowSettings(false);
    }
  }, [showInfo]);
  const [trackMenu, setTrackMenu] = useState<TrackMenu | null>(null);
  const [showShortcutHelp, setShowShortcutHelp] = useState(false);
  const [isRemainingTime, setIsRemainingTime] = useState(false);
  const [isPointerInteracting, setIsPointerInteracting] = useState(false);
  const [danmuVisible, setDanmuVisible] = useState(true);

  // A pointer press outside the settings panel closes it. The settings button toggles it itself, and
  // LuxSelect renders its option list into document.body, so both count as inside.
  useEffect(() => {
    if (!showSettings) return undefined;
    const closeOnOutside = (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof Element)) return;
      if (target.closest('.lux-player-settings-drawer, .lux-select-menu, button[aria-label="播放器设置"]')) return;
      setShowSettings(false);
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
