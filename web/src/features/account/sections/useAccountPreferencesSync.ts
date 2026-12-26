import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { ApiError, api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";
import type { AccountPreferences, AccountPreferencesUpdate } from "../../../lib/api/types";
import {
  applyAccountAccent,
  applyAccountTheme,
  readAccountSettings,
  readStoredAccountSettings,
  saveAccountSettings,
  type AccountSettings,
} from "../account-settings";

function accountPreferencesUpdateFor(settings: AccountSettings, expectedVersion: number): AccountPreferencesUpdate {
  return {
    expectedVersion,
    theme: settings.theme,
    accentColor: settings.accentColor,
    showMediaLibraries: settings.showMediaLibraries,
    showContinueWatching: settings.showContinueWatching,
    audioLanguage: settings.audioLanguage,
    subtitleLanguage: settings.subtitleLanguage,
    autoPlayNextEpisode: settings.autoPlayNextEpisode,
    libraryOrder: settings.libraryOrder,
    playedPercent: settings.playedPercent,
  };
}

function accountSettingsFromPreferences(preferences: AccountPreferences): AccountSettings {
  return {
    theme: preferences.theme,
    accentColor: preferences.accentColor,
    libraryOrder: preferences.libraryOrder,
    showMediaLibraries: preferences.showMediaLibraries,
    showContinueWatching: preferences.showContinueWatching,
    audioLanguage: preferences.audioLanguage,
    subtitleLanguage: preferences.subtitleLanguage,
    autoPlayNextEpisode: preferences.autoPlayNextEpisode,
    playedPercent: preferences.playedPercent,
  };
}

export function useAccountPreferencesSync(
  userId: string,
  onSyncedPlayedPercent: (playedPercent: string) => void,
) {
  const queryClient = useQueryClient();
  const accountPreferences = useQuery({
    queryKey: queryKeys.accountPreferences(userId),
    queryFn: () => api.accountPreferences(),
  });
  const [settings, setSettings] = useState<AccountSettings>(() => readAccountSettings(userId));
  const settingsRef = useRef(settings);
  const accountPreferencesVersion = useRef<number | null>(null);
  const accountPreferencesInitialized = useRef(false);
  const accountPreferencesWriteBlocked = useRef(false);
  const accountPreferencesWriteQueue = useRef<Promise<void>>(Promise.resolve());
  const pendingAccountPreferenceWrites = useRef(0);
  const [accountPreferencesReady, setAccountPreferencesReady] = useState(false);
  const [accountPreferencesSaving, setAccountPreferencesSaving] = useState(false);
  const [accountPreferencesBlocked, setAccountPreferencesBlocked] = useState(false);
  const [accountPreferencesNotice, setAccountPreferencesNotice] = useState<string | null>(null);

  const queueAccountPreferencesSave = (snapshot: AccountSettings): Promise<AccountPreferences | null> => {
    pendingAccountPreferenceWrites.current += 1;
    setAccountPreferencesSaving(true);
    setAccountPreferencesNotice(null);
    const queuedWrite = accountPreferencesWriteQueue.current
      .catch(() => undefined)
      .then(async () => {
        if (accountPreferencesWriteBlocked.current) return null;
        const expectedVersion = accountPreferencesVersion.current;
        if (expectedVersion === null) throw new Error("账户偏好尚未加载");
        const saved = await api.updateAccountPreferences(accountPreferencesUpdateFor(snapshot, expectedVersion));
        accountPreferencesVersion.current = saved.version;
        queryClient.setQueryData(queryKeys.accountPreferences(userId), saved);
        const syncedSettings = accountSettingsFromPreferences(saved);
        settingsRef.current = syncedSettings;
        setSettings(syncedSettings);
        onSyncedPlayedPercent(String(saved.playedPercent));
        saveAccountSettings(syncedSettings, userId);
        void queryClient.invalidateQueries({ queryKey: queryKeys.home });
        setAccountPreferencesNotice("账户偏好已同步到此账户");
        return saved;
      })
      .catch((error: unknown) => {
        if (error instanceof ApiError && error.code === "VERSION_CONFLICT") {
          accountPreferencesWriteBlocked.current = true;
          setAccountPreferencesBlocked(true);
          setAccountPreferencesNotice("偏好已在其他设备更新，请刷新账户设置后再保存");
          void accountPreferences.refetch();
        } else {
          setAccountPreferencesNotice(
            error instanceof Error ? `账户偏好保存失败：${error.message}` : "账户偏好保存失败，请重试。",
          );
        }
        return null;
      })
      .finally(() => {
        pendingAccountPreferenceWrites.current = Math.max(0, pendingAccountPreferenceWrites.current - 1);
        setAccountPreferencesSaving(pendingAccountPreferenceWrites.current > 0);
      });
    accountPreferencesWriteQueue.current = queuedWrite.then(() => undefined);
    return queuedWrite;
  };

  useEffect(() => {
    if (
      !accountPreferences.isSuccess
      || accountPreferences.isFetching
      || !accountPreferences.data
      || accountPreferencesInitialized.current
    ) return;
    accountPreferencesInitialized.current = true;
    accountPreferencesVersion.current = accountPreferences.data.version;
    onSyncedPlayedPercent(String(accountPreferences.data.playedPercent));
    const currentSettings = settingsRef.current;
    if (accountPreferences.data.version > 0) {
      const serverSettings = accountSettingsFromPreferences(accountPreferences.data);
      settingsRef.current = serverSettings;
      setSettings(serverSettings);
      saveAccountSettings(serverSettings, userId);
      setAccountPreferencesReady(true);
      return;
    }

    const legacySettings = readStoredAccountSettings(userId);
    if (legacySettings) {
      const migratedSettings = {
        ...currentSettings,
        ...legacySettings,
        libraryOrder: accountPreferences.data.libraryOrder.length
          ? accountPreferences.data.libraryOrder
          : legacySettings.libraryOrder,
        playedPercent: accountPreferences.data.playedPercent,
      };
      settingsRef.current = migratedSettings;
      setSettings(migratedSettings);
      void queueAccountPreferencesSave(migratedSettings).finally(() => {
        setAccountPreferencesReady(true);
      });
      return;
    }

    const serverDefaults = accountSettingsFromPreferences(accountPreferences.data);
    settingsRef.current = serverDefaults;
    setSettings(serverDefaults);
    setAccountPreferencesReady(true);
  }, [accountPreferences.data, accountPreferences.isFetching, accountPreferences.isSuccess, userId]);

  useEffect(() => {
    if (!accountPreferencesInitialized.current || !accountPreferences.data) return;
    if (pendingAccountPreferenceWrites.current > 0) return;
    if (accountPreferences.data.version <= (accountPreferencesVersion.current ?? -1)) return;
    accountPreferencesVersion.current = accountPreferences.data.version;
    const synced = accountSettingsFromPreferences(accountPreferences.data);
    settingsRef.current = synced;
    setSettings(synced);
    onSyncedPlayedPercent(String(accountPreferences.data.playedPercent));
    saveAccountSettings(synced, userId);
  }, [accountPreferences.data, userId]);

  useEffect(() => {
    if (!accountPreferencesReady) return;
    applyAccountTheme(settings.theme);
    applyAccountAccent(settings.accentColor);
  }, [accountPreferencesReady, settings.accentColor, settings.theme]);

  const updateSettings = (patch: Partial<AccountSettings>) => {
    const nextSettings = { ...settingsRef.current, ...patch };
    settingsRef.current = nextSettings;
    setSettings(nextSettings);
    if (Object.keys(patch).every((key) => key === "libraryOrder")) {
      saveAccountSettings(nextSettings, userId);
      return;
    }
    if (accountPreferencesReady && !accountPreferencesBlocked) {
      void queueAccountPreferencesSave(nextSettings);
    }
  };

  const getExpectedVersion = () => accountPreferencesVersion.current ?? 0;

  const setPreferencesVersion = (version: number | undefined) => {
    if (typeof version === "number") accountPreferencesVersion.current = version;
  };

  const syncPlayedPercentSetting = (playedPercent: number, preferencesVersion?: number) => {
    setPreferencesVersion(preferencesVersion);
    const nextSettings = { ...settingsRef.current, playedPercent };
    settingsRef.current = nextSettings;
    setSettings(nextSettings);
    saveAccountSettings(nextSettings, userId);
  };

  const markVersionConflict = () => {
    accountPreferencesWriteBlocked.current = true;
    setAccountPreferencesBlocked(true);
  };

  const accountPreferencesDisabled = !accountPreferencesReady || accountPreferencesBlocked;

  return {
    accountPreferences,
    settings,
    accountPreferencesReady,
    accountPreferencesSaving,
    accountPreferencesBlocked,
    accountPreferencesDisabled,
    accountPreferencesNotice,
    updateSettings,
    getExpectedVersion,
    setPreferencesVersion,
    syncPlayedPercentSetting,
    markVersionConflict,
  };
}
