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
import {
  advanceKnownAccountPreferencesVersion,
  enqueueAccountPreferencesWrite,
  getKnownAccountPreferencesVersion,
  setKnownAccountPreferencesVersion,
} from "../preferences-coordinator";

function accountPreferencesUpdateFor(
  settings: AccountSettings,
  expectedVersion: number,
  includeLibraryOrder: boolean,
): AccountPreferencesUpdate {
  const update: Omit<AccountPreferencesUpdate, "libraryOrder"> & { libraryOrder?: string[] } = {
    expectedVersion,
    theme: settings.theme,
    accentColor: settings.accentColor,
    showMediaLibraries: settings.showMediaLibraries,
    showContinueWatching: settings.showContinueWatching,
    audioLanguage: settings.audioLanguage,
    subtitleLanguage: settings.subtitleLanguage,
    autoPlayNextEpisode: settings.autoPlayNextEpisode,
    playedPercent: settings.playedPercent,
  };
  if (includeLibraryOrder) {
    update.libraryOrder = settings.libraryOrder;
  }
  return update as AccountPreferencesUpdate;
}

function accountSettingsFromPreferences(preferences: AccountPreferences): AccountSettings {
  return {
    theme: preferences.theme,
    accentColor: preferences.accentColor,
    libraryOrder: Array.isArray(preferences.libraryOrder) ? preferences.libraryOrder : [],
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
  const pendingAccountPreferenceWrites = useRef(0);
  const writeSeqRef = useRef(0);
  const lastSyncedPlayedPercentRef = useRef<number | null>(null);
  const [accountPreferencesReady, setAccountPreferencesReady] = useState(false);
  const [accountPreferencesSaving, setAccountPreferencesSaving] = useState(false);
  const [accountPreferencesBlocked, setAccountPreferencesBlocked] = useState(false);
  const [accountPreferencesNotice, setAccountPreferencesNotice] = useState<string | null>(null);

  const getExpectedVersion = () => {
    const known = getKnownAccountPreferencesVersion(queryClient, userId);
    const cached = queryClient.getQueryData<AccountPreferences>(queryKeys.accountPreferences(userId))?.version;
    const local = accountPreferencesVersion.current;
    const candidates = [known, cached, local].filter((value): value is number => typeof value === "number");
    return candidates.length ? Math.max(...candidates) : 0;
  };

  const setPreferencesVersion = (version: number | undefined) => {
    if (typeof version !== "number") return;
    accountPreferencesVersion.current = version;
    advanceKnownAccountPreferencesVersion(queryClient, userId, version);
  };

  const enqueuePreferencesMutation = <T,>(task: () => Promise<T>): Promise<T> => {
    pendingAccountPreferenceWrites.current += 1;
    setAccountPreferencesSaving(true);
    return enqueueAccountPreferencesWrite(queryClient, userId, task).finally(() => {
      pendingAccountPreferenceWrites.current = Math.max(0, pendingAccountPreferenceWrites.current - 1);
      setAccountPreferencesSaving(pendingAccountPreferenceWrites.current > 0);
    });
  };

  const queueAccountPreferencesSave = (patch: Partial<AccountSettings>): Promise<AccountPreferences | null> => {
    const mySeq = ++writeSeqRef.current;
    setAccountPreferencesNotice(null);
    return enqueuePreferencesMutation(async () => {
      if (accountPreferencesWriteBlocked.current) return null;
      if (accountPreferencesVersion.current === null && getKnownAccountPreferencesVersion(queryClient, userId) === null) {
        throw new Error("账户偏好尚未加载");
      }
      const expectedVersion = getExpectedVersion();
      const cached = queryClient.getQueryData<AccountPreferences>(queryKeys.accountPreferences(userId));
      const base = cached ? accountSettingsFromPreferences(cached) : settingsRef.current;
      const snapshot = { ...base, ...patch };
      const includeLibraryOrder = Object.prototype.hasOwnProperty.call(patch, "libraryOrder");
      const saved = await api.updateAccountPreferences(
        accountPreferencesUpdateFor(snapshot, expectedVersion, includeLibraryOrder),
      );
      setPreferencesVersion(saved.version);
      queryClient.setQueryData(queryKeys.accountPreferences(userId), saved);
      const syncedSettings = accountSettingsFromPreferences(saved);
      const isLatestWrite = mySeq === writeSeqRef.current;
      if (isLatestWrite) {
        settingsRef.current = syncedSettings;
        setSettings(syncedSettings);
        saveAccountSettings(syncedSettings, userId);
      }
      if (saved.playedPercent !== lastSyncedPlayedPercentRef.current) {
        lastSyncedPlayedPercentRef.current = saved.playedPercent;
        onSyncedPlayedPercent(String(saved.playedPercent));
      }
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
      if (isLatestWrite) {
        setAccountPreferencesNotice("账户偏好已同步到此账户");
      }
      return saved;
    }).catch((error: unknown) => {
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
    });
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
    advanceKnownAccountPreferencesVersion(queryClient, userId, accountPreferences.data.version);
    lastSyncedPlayedPercentRef.current = accountPreferences.data.playedPercent;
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
  }, [accountPreferences.data, accountPreferences.isFetching, accountPreferences.isSuccess, queryClient, userId]);

  useEffect(() => {
    if (!accountPreferencesInitialized.current || !accountPreferences.data) return;
    if (pendingAccountPreferenceWrites.current > 0) return;
    if (accountPreferences.data.version <= (accountPreferencesVersion.current ?? -1)) return;
    accountPreferencesVersion.current = accountPreferences.data.version;
    advanceKnownAccountPreferencesVersion(queryClient, userId, accountPreferences.data.version);
    const synced = accountSettingsFromPreferences(accountPreferences.data);
    settingsRef.current = synced;
    setSettings(synced);
    if (accountPreferences.data.playedPercent !== lastSyncedPlayedPercentRef.current) {
      lastSyncedPlayedPercentRef.current = accountPreferences.data.playedPercent;
      onSyncedPlayedPercent(String(accountPreferences.data.playedPercent));
    }
    saveAccountSettings(synced, userId);
  }, [accountPreferences.data, queryClient, userId]);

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
      void queueAccountPreferencesSave(patch);
    }
  };

  const syncPlayedPercentSetting = (playedPercent: number, preferencesVersion?: number) => {
    setPreferencesVersion(preferencesVersion);
    lastSyncedPlayedPercentRef.current = playedPercent;
    const nextSettings = { ...settingsRef.current, playedPercent };
    settingsRef.current = nextSettings;
    setSettings(nextSettings);
    saveAccountSettings(nextSettings, userId);
  };

  const markVersionConflict = () => {
    accountPreferencesWriteBlocked.current = true;
    setAccountPreferencesBlocked(true);
    setAccountPreferencesNotice("偏好已在其他设备更新，请刷新账户设置后再保存");
  };

  const refreshPreferences = async () => {
    setAccountPreferencesNotice(null);
    const result = await accountPreferences.refetch();
    if (!result.data) {
      setAccountPreferencesNotice(
        result.error instanceof Error
          ? `账户偏好刷新失败：${result.error.message}`
          : "账户偏好刷新失败，请重试。",
      );
      return false;
    }
    accountPreferencesVersion.current = result.data.version;
    setKnownAccountPreferencesVersion(queryClient, userId, result.data.version);
    const fresh = accountSettingsFromPreferences(result.data);
    settingsRef.current = fresh;
    setSettings(fresh);
    lastSyncedPlayedPercentRef.current = result.data.playedPercent;
    onSyncedPlayedPercent(String(result.data.playedPercent));
    saveAccountSettings(fresh, userId);
    accountPreferencesWriteBlocked.current = false;
    setAccountPreferencesBlocked(false);
    return true;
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
    enqueuePreferencesMutation,
    getExpectedVersion,
    setPreferencesVersion,
    syncPlayedPercentSetting,
    markVersionConflict,
    refreshPreferences,
  };
}
