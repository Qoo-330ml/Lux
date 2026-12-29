import "./account.css";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  ChevronDown,
  ChevronUp,
  CreditCard,
  GripVertical,
  LogOut,
  Monitor,
  Moon,
  Palette,
  PlayCircle,
  Sparkles,
  Sun,
  UserRound,
} from "lucide-react";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Link, useLocation, useNavigate } from "react-router-dom";
import { LuxButton, LuxSelect, LuxTextField, luxButtonClass } from "../../components/ui";
import { ApiError, api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { clearSessionCaches } from "../../lib/api/session";
import type { AccountPreferences, AuthSession, LuxUser } from "../../lib/api/types";
import { useAvatar } from "../../lib/auth/avatar-context";
import { moveLibrary, orderLibraries } from "./account-settings";
import { AccentOption, libraryKindLabel, SettingsSection, ToggleRow } from "./sections/AccountSectionPrimitives";
import { AvatarEditorSection } from "./sections/AvatarEditorSection";
import { PasswordChangeForm } from "./sections/PasswordChangeForm";
import { useAccountPreferencesSync } from "./sections/useAccountPreferencesSync";

export function AccountPage({ user }: { user: LuxUser }) {
  const location = useLocation();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const accountProfile = useQuery({ queryKey: queryKeys.accountProfile, queryFn: () => api.accountProfile() });
  const libraries = useQuery({ queryKey: queryKeys.libraries, queryFn: () => api.libraries() });
  const playbackSettings = useQuery({ queryKey: queryKeys.userSettings, queryFn: () => api.userSettings() });
  const hexMembership = useQuery({
    queryKey: ["hex-my-me", user.id],
    queryFn: async () => {
      try {
        const res = await fetch("/api/hex/my/me", { credentials: "same-origin" });
        if (!res.ok) return null;
        const json = await res.json() as {
          data?: {
            granules?: number;
            expires_at?: string | null;
            never_expires?: boolean;
            is_expired?: boolean;
            days_left?: number;
            checkin_streak?: number;
            groups?: Array<{ id?: string; name?: string }> | null;
            pay_enabled?: boolean;
          };
        };
        return json.data ?? null;
      } catch {
        return null;
      }
    },
    retry: false,
    staleTime: 60_000,
  });
  const { avatarUrl, setAvatarUrl } = useAvatar();
  const [playedPercent, setPlayedPercent] = useState("95");
  const {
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
  } = useAccountPreferencesSync(user.id, setPlayedPercent);
  const [refreshingPreferences, setRefreshingPreferences] = useState(false);
  const [pendingLibraryOrder, setPendingLibraryOrder] = useState<string[] | null>(null);
  const [draggedLibraryId, setDraggedLibraryId] = useState<string | null>(null);
  const [avatarImageFailed, setAvatarImageFailed] = useState(false);
  const [pendingAvatarUrl, setPendingAvatarUrl] = useState<string | null>(null);
  const [libraryOrderNotice, setLibraryOrderNotice] = useState<string | null>(null);
  const [playedPercentNotice, setPlayedPercentNotice] = useState<string | null>(null);
  const [profileName, setProfileName] = useState(user.displayName || user.usernameNormalized);
  const [profileEmail, setProfileEmail] = useState("");
  const [profileNotice, setProfileNotice] = useState<string | null>(null);
  const [emailVerificationNotice, setEmailVerificationNotice] = useState<{
    kind: "pending" | "success" | "error";
    message: string;
  } | null>(null);
  const [activeSection, setActiveSection] = useState<"membership" | "appearance" | "home-layout" | "playback" | "account">("membership");
  const emailVerificationHandled = useRef(false);

  useEffect(() => {
    if (typeof window === "undefined" || typeof IntersectionObserver === "undefined") return;
    const sectionIds: Array<"membership" | "appearance" | "home-layout" | "playback" | "account"> = [
      "membership",
      "appearance",
      "home-layout",
      "playback",
      "account",
    ];
    const elements = sectionIds
      .map((id) => document.getElementById(id))
      .filter((element): element is HTMLElement => Boolean(element));
    if (!elements.length) return;

    const observer = new IntersectionObserver(
      (entries) => {
        const visible = entries
          .filter((entry) => entry.isIntersecting)
          .sort((a, b) => a.boundingClientRect.top - b.boundingClientRect.top)[0];
        if (visible?.target.id) {
          setActiveSection(visible.target.id as "membership" | "appearance" | "home-layout" | "playback" | "account");
        }
      },
      { rootMargin: "-96px 0px -60% 0px", threshold: 0 },
    );
    elements.forEach((element) => observer.observe(element));
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    if (playbackSettings.data) setPlayedPercent(String(playbackSettings.data.playedPercent));
  }, [playbackSettings.data]);

  const orderedLibraries = useMemo(
    () => pendingLibraryOrder
      ? orderLibraries(libraries.data?.libraries ?? [], pendingLibraryOrder)
      : libraries.data?.libraries ?? [],
    [libraries.data?.libraries, pendingLibraryOrder],
  );
  const useAdminLibraryOrder = playbackSettings.data?.useAdminLibraryOrder ?? true;
  const libraryOrderForced = playbackSettings.data?.libraryOrderForced ?? false;
  const libraryOrderLocked = libraryOrderForced || (!user.canManageServer && useAdminLibraryOrder);
  const pendingEmail = accountProfile.data?.user.pendingEmail ?? null;
  const emailStatus = accountProfile.isPending
    ? "正在读取资料…"
    : pendingEmail
      ? `待验证邮箱：${pendingEmail}`
      : accountProfile.data?.user.emailVerifiedAt
        ? "邮箱已验证"
        : profileEmail
          ? "保存后将发送邮箱验证邮件。"
          : "尚未设置邮箱";

  useEffect(() => {
    if (!pendingLibraryOrder || !libraries.data?.libraries) return;
    const serverOrder = libraries.data.libraries.map((library) => library.id);
    if (serverOrder.length === pendingLibraryOrder.length
      && serverOrder.every((id, index) => id === pendingLibraryOrder[index])) {
      setPendingLibraryOrder(null);
    }
  }, [libraries.data?.libraries, pendingLibraryOrder]);

  const logout = useMutation({
    mutationFn: () => api.logout(),
    onSuccess: () => {
      clearSessionCaches(queryClient);
      navigate("/login", { replace: true });
    },
  });

  const savePlaybackSettings = useMutation({
    mutationFn: (nextPlayedPercent: number) =>
      enqueuePreferencesMutation(async () => {
        const data = await api.updateUserSettings({
          playedPercent: nextPlayedPercent,
          expectedVersion: getExpectedVersion(),
        });
        setPreferencesVersion(data.preferencesVersion);
        queryClient.setQueryData<AccountPreferences>(queryKeys.accountPreferences(user.id), (current) => current
          ? { ...current, playedPercent: data.playedPercent, version: data.preferencesVersion ?? current.version }
          : current);
        return data;
      }),
    onSuccess: (data) => {
      setPlayedPercent(String(data.playedPercent));
      syncPlayedPercentSetting(data.playedPercent, data.preferencesVersion);
      setPlayedPercentNotice("播放阈值已保存");
      void queryClient.invalidateQueries({ queryKey: queryKeys.userSettings });
    },
    onError: (error) => {
      if (error instanceof ApiError && error.code === "VERSION_CONFLICT") {
        markVersionConflict();
        setPlayedPercentNotice("偏好已在其他设备更新，请刷新账户设置后再保存");
        return;
      }
      setPlayedPercentNotice(error instanceof Error ? error.message : "播放阈值保存失败，请重试。");
    },
  });

  const saveLibraryOrder = useMutation({
    mutationFn: ({ libraryOrder }: { libraryOrder: string[]; previousOrder: string[] }) =>
      enqueuePreferencesMutation(async () => {
        const data = await api.updateLibraryOrder({
          libraryOrder,
          expectedVersion: getExpectedVersion(),
        });
        setPreferencesVersion(data.preferencesVersion);
        queryClient.setQueryData<AccountPreferences>(queryKeys.accountPreferences(user.id), (current) => current
          ? { ...current, libraryOrder: data.libraryOrder, version: data.preferencesVersion ?? current.version }
          : current);
        return data;
      }),
    onSuccess: (data) => {
      setPendingLibraryOrder(data.libraryOrder);
      setPreferencesVersion(data.preferencesVersion);
      updateSettings({ libraryOrder: data.libraryOrder });
      setLibraryOrderNotice("媒体库顺序已保存");
      queryClient.setQueryData(queryKeys.libraryOrder, data);
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
    },
    onError: (error, variables) => {
      setPendingLibraryOrder(null);
      updateSettings({ libraryOrder: variables.previousOrder });
      if (error instanceof ApiError && error.code === "VERSION_CONFLICT") {
        markVersionConflict();
        setLibraryOrderNotice("偏好已在其他设备更新，请刷新账户设置后再保存");
        return;
      }
      setLibraryOrderNotice(error instanceof Error ? `媒体库顺序保存失败：${error.message}` : "媒体库顺序保存失败，请重试。");
    },
  });

  const handleRefreshPreferences = async () => {
    if (refreshingPreferences) return;
    setRefreshingPreferences(true);
    setPlayedPercentNotice(null);
    setLibraryOrderNotice(null);
    try {
      await Promise.all([
        refreshPreferences(),
        playbackSettings.refetch(),
        libraries.refetch(),
      ]);
    } finally {
      setRefreshingPreferences(false);
    }
  };

  const saveLibraryOrderPreference = useMutation({
    mutationFn: (useAdminLibraryOrder: boolean) => api.updateUserSettings({ useAdminLibraryOrder }),
    onSuccess: (data) => {
      queryClient.setQueryData(queryKeys.userSettings, data);
      setPendingLibraryOrder(null);
      setLibraryOrderNotice(data.useAdminLibraryOrder ? "已切换为按照管理员顺序排序" : "已切换为使用个人媒体库顺序");
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraryOrder });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
    },
    onError: (error) => setLibraryOrderNotice(error instanceof Error ? `媒体库顺序设置失败：${error.message}` : "媒体库顺序设置失败，请重试。"),
  });

  const saveProfile = useMutation({
    mutationFn: async () => {
      const profileUser = accountProfile.data?.user;
      const previousPendingEmail = profileUser?.pendingEmail ?? null;
      const currentEmail = (profileUser?.pendingEmail ?? profileUser?.email ?? "").trim();
      const nextEmail = profileEmail.trim();
      const currentName = profileUser?.displayName || profileUser?.usernameNormalized || user.displayName || user.usernameNormalized;
      const emailChanged = nextEmail !== currentEmail;
      const wantsUnverifiedEmailResend = !profileUser?.pendingEmail
        && !profileUser?.emailVerifiedAt
        && nextEmail.length > 0
        && profileName === currentName;
      const emailSubmitted = emailChanged || wantsUnverifiedEmailResend;
      const result = await api.updateAccountProfile(
        emailSubmitted
          ? { displayName: profileName, email: profileEmail }
          : { displayName: profileName },
      );
      return { ...result, emailSubmitted, previousPendingEmail };
    },
    onSuccess: ({ user: updatedUser, emailSubmitted, previousPendingEmail }) => {
      setProfileName(updatedUser.displayName || updatedUser.usernameNormalized);
      setProfileEmail(updatedUser.pendingEmail ?? updatedUser.email ?? "");
      const verificationEmailSent = Boolean(updatedUser.pendingEmail)
        && (emailSubmitted || updatedUser.pendingEmail !== previousPendingEmail);
      setProfileNotice(verificationEmailSent ? "账户资料已保存，验证邮件已发送。" : "账户资料已保存");
      queryClient.setQueryData(queryKeys.accountProfile, { user: updatedUser });
      queryClient.setQueryData<AuthSession>(queryKeys.me, (current) => current
        ? { ...current, user: { ...current.user, ...updatedUser } }
        : current);
      void queryClient.invalidateQueries({ queryKey: queryKeys.me });
    },
    onError: (error) => setProfileNotice(error instanceof Error ? `资料保存失败：${error.message}` : "资料保存失败，请重试。"),
  });

  const resendEmailVerification = useMutation({
    mutationFn: () => api.resendAccountEmailVerification(),
    onSuccess: () => setEmailVerificationNotice({ kind: "success", message: "验证邮件已重新发送，请检查邮箱。" }),
    onError: (error) => setEmailVerificationNotice({
      kind: "error",
      message: error instanceof Error ? `验证邮件发送失败：${error.message}` : "验证邮件发送失败，请重试。",
    }),
  });

  useLayoutEffect(() => {
    if (emailVerificationHandled.current) return;
    const windowToken = typeof window !== "undefined"
      ? new URLSearchParams(window.location.hash.slice(1)).get("token")
      : null;
    const routerToken = new URLSearchParams(location.hash.slice(1)).get("token");
    const token = windowToken || routerToken;
    if (!token) return;

    emailVerificationHandled.current = true;
    if (windowToken && typeof window !== "undefined") {
      window.history.replaceState(
        window.history.state,
        "",
        `${window.location.pathname}${window.location.search}`,
      );
    }
    if (routerToken) {
      navigate(
        { pathname: location.pathname, search: location.search, hash: "" },
        { replace: true, state: location.state },
      );
    }
    setEmailVerificationNotice({ kind: "pending", message: "正在验证邮箱…" });
    void api.verifyAccountEmail({ token })
      .then(() => {
        setEmailVerificationNotice({ kind: "success", message: "邮箱验证成功。" });
        void queryClient.invalidateQueries({ queryKey: queryKeys.accountProfile });
      })
      .catch((error: unknown) => {
        setEmailVerificationNotice({
          kind: "error",
          message: error instanceof Error ? `邮箱验证失败：${error.message}` : "邮箱验证失败，请检查链接后重试。",
        });
      });
  }, [location.hash, location.pathname, location.search, location.state, navigate, queryClient]);

  useEffect(() => {
    const profileUser = accountProfile.data?.user;
    if (!profileUser) return;
    setProfileName(profileUser.displayName || profileUser.usernameNormalized);
    setProfileEmail(profileUser.pendingEmail ?? profileUser.email ?? "");
  }, [accountProfile.data?.user]);

  const persistLibraryOrder = (libraryOrder: string[]) => {
    if (libraryOrderLocked || accountPreferencesDisabled || saveLibraryOrder.isPending) return;
    const previousOrder = settings.libraryOrder;
    setLibraryOrderNotice(null);
    setPendingLibraryOrder(libraryOrder);
    updateSettings({ libraryOrder });
    saveLibraryOrder.mutate({ libraryOrder, previousOrder });
  };

  const reorderLibrary = (libraryId: string, direction: "up" | "down") => {
    const index = orderedLibraries.findIndex((library) => library.id === libraryId);
    if (index === -1) return;
    persistLibraryOrder(moveLibrary(orderedLibraries.map((library) => library.id), index, direction));
  };

  const dropLibrary = (targetId: string) => {
    if (!draggedLibraryId || draggedLibraryId === targetId) return;
    const fromIndex = orderedLibraries.findIndex((library) => library.id === draggedLibraryId);
    const targetIndex = orderedLibraries.findIndex((library) => library.id === targetId);
    if (fromIndex === -1 || targetIndex === -1) return;
    const next = [...orderedLibraries.map((library) => library.id)];
    const [moved] = next.splice(fromIndex, 1);
    next.splice(targetIndex, 0, moved);
    persistLibraryOrder(next);
    setDraggedLibraryId(null);
  };

  const displayName = user.displayName || user.usernameNormalized;
  const initials = displayName.slice(0, 1).toUpperCase();
  const displayedAvatarUrl = pendingAvatarUrl ?? (avatarImageFailed ? null : avatarUrl);

  return (
    <section className="lux-page lux-account-page">
      <div className="lux-account-page-heading">
        <div>
          <h1>账户设置</h1>
          <p>管理你的观影偏好，让 Lux 更贴合你的使用习惯。</p>
        </div>
        <span className="lux-account-sync-status">
          <span aria-hidden="true" />
          {accountPreferencesSaving
            ? "正在同步账户偏好…"
            : accountPreferencesReady
              ? "账户偏好已同步 · 头像单独保存"
              : "正在读取账户偏好…"}
        </span>
      </div>

      <div className="lux-account-settings-grid">
        <aside className="lux-account-settings-sidebar" aria-label="账户资料">
          <div className="lux-account-profile-card">
            <div className="lux-settings-avatar" aria-hidden="true">
              {displayedAvatarUrl ? (
                <img
                  src={displayedAvatarUrl}
                  alt=""
                  onError={pendingAvatarUrl ? undefined : () => setAvatarImageFailed(true)}
                />
              ) : initials}
            </div>
            <div className="lux-account-profile-meta">
              <div className="lux-account-profile-title">
                <strong>{displayName}</strong>
                <span className="lux-account-role-pill">{user.canManageServer ? "管理员" : "成员"}</span>
              </div>
              <span className="lux-account-profile-handle">@{user.usernameNormalized}</span>
            </div>
            <LuxButton
              tone="secondary"
              size="compact"
              className="lux-account-logout-button"
              type="button"
              onClick={() => logout.mutate()}
              disabled={logout.isPending}
            >
              <LogOut size={14} />{logout.isPending ? "正在退出…" : "退出登录"}
            </LuxButton>
            {logout.error ? <p className="lux-error-copy lux-account-logout-error" role="alert">{logout.error.message}</p> : null}
          </div>
        </aside>

        <nav className="lux-account-settings-nav" aria-label="账户设置导航">
          <a
            href="#membership"
            className={activeSection === "membership" ? "is-active" : undefined}
            onClick={() => setActiveSection("membership")}
          >
            <Sparkles size={15} /><span>会员与积分</span>
          </a>
          <a
            href="#appearance"
            className={activeSection === "appearance" ? "is-active" : undefined}
            onClick={() => setActiveSection("appearance")}
          >
            <Palette size={15} /><span>外观</span>
          </a>
          <a
            href="#home-layout"
            className={activeSection === "home-layout" ? "is-active" : undefined}
            onClick={() => setActiveSection("home-layout")}
          >
            <Monitor size={15} /><span>首页排版</span>
          </a>
          <a
            href="#playback"
            className={activeSection === "playback" ? "is-active" : undefined}
            onClick={() => setActiveSection("playback")}
          >
            <PlayCircle size={15} /><span>播放</span>
          </a>
          <a
            href="#account"
            className={activeSection === "account" ? "is-active" : undefined}
            onClick={() => setActiveSection("account")}
          >
            <UserRound size={15} /><span>账户</span>
          </a>
        </nav>

        <div className="lux-account-settings-content">
          {accountPreferences.error && !accountPreferencesReady ? (
            <p className="lux-error-copy" role="alert">
              账户偏好读取失败：{accountPreferences.error.message}{" "}
              <button type="button" onClick={() => void accountPreferences.refetch()}>重试</button>
            </p>
          ) : null}
          {accountPreferencesNotice ? (
            <p className={accountPreferencesBlocked || accountPreferencesNotice.startsWith("账户偏好保存失败") || accountPreferencesNotice.startsWith("账户偏好刷新失败") ? "lux-error-copy" : "lux-account-notice"}
              role={accountPreferencesBlocked || accountPreferencesNotice.startsWith("账户偏好保存失败") || accountPreferencesNotice.startsWith("账户偏好刷新失败") ? "alert" : "status"}>
              {accountPreferencesNotice}
              {accountPreferencesBlocked ? (
                <>
                  {" "}
                  <LuxButton
                    tone="secondary"
                    size="compact"
                    type="button"
                    onClick={() => void handleRefreshPreferences()}
                    disabled={refreshingPreferences}
                  >
                    {refreshingPreferences ? "正在刷新…" : "刷新账户设置"}
                  </LuxButton>
                </>
              ) : null}
            </p>
          ) : null}
          <SettingsSection id="membership" icon={<Sparkles size={18} />} title="会员与积分">
            <div className="lux-setting-row lux-account-membership-row">
              <div>
                <strong>
                  {typeof hexMembership.data?.granules === "number"
                    ? `当前积分：${hexMembership.data.granules.toLocaleString("zh-CN")}`
                    : "会员中心与积分服务"}
                </strong>
                <p>
                  {formatAccountMembershipSummary(hexMembership.data)}
                </p>
              </div>
              <div className="lux-account-membership-actions">
                <Link className={luxButtonClass({ tone: "primary", size: "compact" })} to="/portal">
                  <Sparkles size={14} aria-hidden="true" />进入会员与积分
                </Link>
                <Link className={luxButtonClass({ tone: "secondary", size: "compact" })} to="/pay">
                  <CreditCard size={14} aria-hidden="true" />会员购买
                </Link>
              </div>
            </div>
          </SettingsSection>

          <SettingsSection id="appearance" icon={<Palette size={18} />} title="主题">
            <div className="lux-setting-row lux-theme-row">
              <div>
                <strong>界面主题</strong>
                <p>选择 Lux 的显示方式，此偏好会随账户同步。</p>
              </div>
              <div className="lux-theme-options" role="group" aria-label="界面主题">
                <button
                  className={settings.theme === "light" ? "is-selected" : ""}
                  type="button"
                  aria-label="切换到浅色模式"
                  aria-pressed={settings.theme === "light"}
                  disabled={accountPreferencesDisabled}
                  onClick={() => updateSettings({ theme: "light" })}
                >
                  <Sun size={16} />浅色
                </button>
                <button
                  className={settings.theme === "dark" ? "is-selected" : ""}
                  type="button"
                  aria-label="切换到深色模式"
                  aria-pressed={settings.theme === "dark"}
                  disabled={accountPreferencesDisabled}
                  onClick={() => updateSettings({ theme: "dark" })}
                >
                  <Moon size={16} />深色
                </button>
              </div>
            </div>
            <div className="lux-setting-row lux-accent-row">
              <div>
                <strong>强调色</strong>
                <p>用于按钮、进度和选中状态的界面色彩。</p>
              </div>
              <div className="lux-accent-options" role="group" aria-label="界面强调色">
                <AccentOption color="podcast" label="播客紫" selected={settings.accentColor === "podcast"} disabled={accountPreferencesDisabled} onSelect={() => updateSettings({ accentColor: "podcast" })} />
                <AccentOption color="silver" label="银灰" selected={settings.accentColor === "silver"} disabled={accountPreferencesDisabled} onSelect={() => updateSettings({ accentColor: "silver" })} />
                <AccentOption color="berry" label="莓果" selected={settings.accentColor === "berry"} disabled={accountPreferencesDisabled} onSelect={() => updateSettings({ accentColor: "berry" })} />
                <AccentOption color="ocean" label="海蓝" selected={settings.accentColor === "ocean"} disabled={accountPreferencesDisabled} onSelect={() => updateSettings({ accentColor: "ocean" })} />
                <AccentOption color="amber" label="琥珀" selected={settings.accentColor === "amber"} disabled={accountPreferencesDisabled} onSelect={() => updateSettings({ accentColor: "amber" })} />
                <AccentOption color="mint" label="薄荷" selected={settings.accentColor === "mint"} disabled={accountPreferencesDisabled} onSelect={() => updateSettings({ accentColor: "mint" })} />
              </div>
            </div>
          </SettingsSection>

          <SettingsSection id="home-layout" icon={<Monitor size={18} />} title="首页排版">
            <div className="lux-setting-block">
              <div className="lux-setting-block-heading">
                <div>
                  <strong>媒体库顺序</strong>
                  <p>拖动卡片调整首页媒体库的显示顺序，也可以使用右侧箭头。</p>
                </div>
                <span className="lux-setting-hint">{libraryOrderLocked ? "由管理员控制" : "可拖拽排序"}</span>
              </div>
              {libraries.isPending ? (
                <div className="lux-account-library-list" aria-busy="true" aria-label="正在加载媒体库">
                  <div className="lux-account-library-skeleton" />
                  <div className="lux-account-library-skeleton" />
                </div>
              ) : libraries.error ? (
                <p className="lux-error-copy" role="alert">媒体库顺序暂时无法加载：{libraries.error.message}</p>
              ) : orderedLibraries.length ? (
                <div className="lux-account-library-list" role="list" aria-label="首页媒体库顺序">
                  {orderedLibraries.map((library, index) => (
                    <div
                      className="lux-account-library-row"
                      key={library.id}
                      role="listitem"
                      draggable={!libraryOrderLocked && !accountPreferencesDisabled && !saveLibraryOrder.isPending}
                      onDragStart={() => { if (!libraryOrderLocked && !accountPreferencesDisabled && !saveLibraryOrder.isPending) setDraggedLibraryId(library.id); }}
                      onDragEnd={() => setDraggedLibraryId(null)}
                      onDragOver={(event) => event.preventDefault()}
                      onDrop={() => { if (!libraryOrderLocked && !accountPreferencesDisabled && !saveLibraryOrder.isPending) dropLibrary(library.id); }}
                    >
                      <GripVertical className="lux-drag-handle" size={17} aria-hidden="true" />
                      <div className="lux-account-library-index" aria-hidden="true">{String(index + 1).padStart(2, "0")}</div>
                      <div className="lux-account-library-copy"><strong>{library.name}</strong><span>{libraryKindLabel(library.kind)}</span></div>
                      <div className="lux-account-library-actions">
                        <button type="button" aria-label={`上移媒体库 ${library.name}`} disabled={libraryOrderLocked || accountPreferencesDisabled || saveLibraryOrder.isPending || index === 0} onClick={() => reorderLibrary(library.id, "up")}><ChevronUp size={16} /></button>
                        <button type="button" aria-label={`下移媒体库 ${library.name}`} disabled={libraryOrderLocked || accountPreferencesDisabled || saveLibraryOrder.isPending || index === orderedLibraries.length - 1} onClick={() => reorderLibrary(library.id, "down")}><ChevronDown size={16} /></button>
                      </div>
                    </div>
                  ))}
                </div>
              ) : (
                <div className="lux-account-empty">还没有可排序的媒体库。</div>
              )}
              {libraryOrderNotice ? <p className="lux-account-notice" role="status">{libraryOrderNotice}</p> : null}
            </div>
            <div className="lux-setting-divider" />
            <ToggleRow
              title="按照管理员顺序排序"
              description={libraryOrderForced ? "服务器已强制使用管理员保存的媒体库顺序，当前设置不可取消。" : "让首页和媒体库入口使用管理员保存的媒体库顺序。"}
              checked={useAdminLibraryOrder}
              disabled={libraryOrderForced || playbackSettings.isPending || saveLibraryOrderPreference.isPending}
              onChange={(checked) => saveLibraryOrderPreference.mutate(checked)}
            />
            <ToggleRow title="显示媒体库区块" description="在首页展示你有权限访问的媒体库。" checked={settings.showMediaLibraries} disabled={accountPreferencesDisabled} onChange={(checked) => updateSettings({ showMediaLibraries: checked })} />
            <ToggleRow title="显示继续观看区块" description="在首页保留最近播放但尚未看完的内容。" checked={settings.showContinueWatching} disabled={accountPreferencesDisabled} onChange={(checked) => updateSettings({ showContinueWatching: checked })} />
          </SettingsSection>

          <SettingsSection id="playback" icon={<PlayCircle size={18} />} title="播放与显示">
            <div className="lux-setting-form-grid">
              <label className="lux-setting-field">
                <span>默认音轨语言</span>
                <LuxSelect
                  value={settings.audioLanguage}
                  options={["原始音轨", "简体中文", "English", "日本語"].map((language) => ({ value: language, label: language }))}
                  onChange={(audioLanguage) => updateSettings({ audioLanguage })}
                  disabled={accountPreferencesDisabled}
                  aria-label="默认音轨语言"
                />
                <small>播放时优先选择匹配的音频轨道。</small>
              </label>
              <label className="lux-setting-field">
                <span>默认字幕语言</span>
                <LuxSelect
                  value={settings.subtitleLanguage}
                  options={["关闭字幕", "简体中文", "繁體中文", "English"].map((language) => ({ value: language, label: language }))}
                  onChange={(subtitleLanguage) => updateSettings({ subtitleLanguage })}
                  disabled={accountPreferencesDisabled}
                  aria-label="默认字幕语言"
                />
                <small>没有匹配轨道时由播放器决定回退策略。</small>
              </label>
            </div>
            <div className="lux-setting-divider" />
            <ToggleRow title="自动播放下一集" description="一集结束后自动开始播放下一集。" checked={settings.autoPlayNextEpisode} disabled={accountPreferencesDisabled} onChange={(checked) => updateSettings({ autoPlayNextEpisode: checked })} />

            <div className="lux-setting-divider" />
            <div className="lux-setting-row">
              <div>
                <strong>自动标记已看</strong>
                <p>播放达到此百分比后，当前电影或单集会自动标记为已看。默认 95%。</p>
              </div>
              <form
                className="lux-account-playback-threshold"
                onSubmit={(event) => {
                  event.preventDefault();
                  setPlayedPercentNotice(null);
                  const trimmed = playedPercent.trim();
                  const parsed = Number(trimmed);
                  if (!trimmed || !Number.isInteger(parsed) || parsed < 1 || parsed > 100) {
                    setPlayedPercentNotice("请输入 1 到 100 之间的整数");
                    return;
                  }
                  savePlaybackSettings.mutate(parsed);
                }}
              >
                <div className="lux-admin-input-with-suffix">
                  <LuxTextField aria-label="自动标记已看百分比" type="number" min="1" max="100" step="1" required value={playedPercent} disabled={accountPreferencesDisabled || savePlaybackSettings.isPending} onChange={(event) => { setPlayedPercentNotice(null); setPlayedPercent(event.target.value); }} />
                  <em>%</em>
                </div>
                <LuxButton tone="secondary" size="compact" type="submit" disabled={accountPreferencesDisabled || accountPreferencesSaving || savePlaybackSettings.isPending || playbackSettings.isPending}>
                  {savePlaybackSettings.isPending ? "保存中…" : "保存"}
                </LuxButton>
                {playedPercentNotice ? <span role={playedPercentNotice.startsWith("请输入") || savePlaybackSettings.isError ? "alert" : "status"}>{playedPercentNotice}</span> : null}
              </form>
            </div>
          </SettingsSection>

          <SettingsSection id="account" icon={<UserRound size={18} />} title="账户">
            <AvatarEditorSection
              displayName={displayName}
              displayedAvatarUrl={displayedAvatarUrl}
              pendingAvatarUrl={pendingAvatarUrl}
              onPendingAvatarUrlChange={setPendingAvatarUrl}
              onAvatarImageFailed={() => setAvatarImageFailed(true)}
              onAvatarUploaded={(nextUrl) => {
                setAvatarUrl(nextUrl);
                setAvatarImageFailed(false);
                setPendingAvatarUrl(null);
              }}
            />
            <div className="lux-setting-divider" />
            <form className="lux-account-form-grid lux-account-profile-form" onSubmit={(event) => { event.preventDefault(); setProfileNotice(null); saveProfile.mutate(); }}>
              <div className="lux-setting-form-grid lux-account-fields-grid">
                <label className="lux-setting-field"><span>显示名称</span><LuxTextField value={profileName} onChange={(event) => setProfileName(event.target.value)} /></label>
                <label className="lux-setting-field"><span>账号</span><LuxTextField value={user.usernameNormalized} readOnly /></label>
                <label className="lux-setting-field lux-account-email-field"><span>邮箱</span><LuxTextField type="email" value={profileEmail} onChange={(event) => setProfileEmail(event.target.value)} autoComplete="email" placeholder="可选" /></label>
              </div>
              <div className="lux-account-profile-save">
                <div className="lux-account-email-status">
                  <span className={accountProfile.data?.user.emailVerifiedAt ? "lux-account-status-dot is-verified" : "lux-account-status-dot"} aria-hidden="true" />
                  <small>{emailStatus}</small>
                </div>
                <div className="lux-account-profile-save-actions">
                  {pendingEmail ? <LuxButton tone="secondary" size="compact" type="button" aria-label="重新发送邮箱验证邮件" onClick={() => { setEmailVerificationNotice(null); resendEmailVerification.mutate(); }} disabled={resendEmailVerification.isPending}>{resendEmailVerification.isPending ? "正在发送…" : "重新发送验证邮件"}</LuxButton> : null}
                  <LuxButton tone="primary" size="compact" type="submit" disabled={saveProfile.isPending || accountProfile.isPending}>{saveProfile.isPending ? "保存中…" : "保存资料"}</LuxButton>
                </div>
              </div>
            </form>
            {accountProfile.error ? <p className="lux-error-copy" role="alert">账户资料读取失败：{accountProfile.error.message}</p> : null}
            {profileNotice ? <p className={saveProfile.error ? "lux-error-copy" : "lux-account-notice"} role={saveProfile.error ? "alert" : "status"}>{profileNotice}</p> : null}
            {emailVerificationNotice ? <p className={emailVerificationNotice.kind === "error" ? "lux-error-copy" : "lux-account-notice"} role={emailVerificationNotice.kind === "error" ? "alert" : "status"}>{emailVerificationNotice.message}</p> : null}
            {resendEmailVerification.isPending ? <p className="lux-account-notice" role="status">正在发送验证邮件…</p> : null}
            <div className="lux-setting-divider" />
            <PasswordChangeForm usernameNormalized={user.usernameNormalized} />
          </SettingsSection>
        </div>
      </div>
    </section>
  );
}

function formatAccountMembershipSummary(data: {
  granules?: number;
  expires_at?: string | null;
  never_expires?: boolean;
  is_expired?: boolean;
  days_left?: number;
  checkin_streak?: number;
  groups?: Array<{ id?: string; name?: string }> | null;
} | null | undefined): string {
  if (!data) {
    return "前往个人中心进行每日签到、积分商城兑换、口令红包、邀请返利与会员自助购买。";
  }
  const parts: string[] = [];
  if (data.never_expires) {
    parts.push("会员状态：永久有效");
  } else if (data.expires_at) {
    const dateLabel = data.expires_at.slice(0, 10);
    if (data.is_expired) {
      parts.push(`会员已到期（${dateLabel}）`);
    } else if (typeof data.days_left === "number") {
      parts.push(`到期日期：${dateLabel}（剩余 ${data.days_left} 天）`);
    } else {
      parts.push(`到期日期：${dateLabel}`);
    }
  } else {
    parts.push("未设置会员有效期");
  }
  const groupNames = (data.groups ?? [])
    .map((g) => g?.name?.trim())
    .filter((name): name is string => Boolean(name));
  if (groupNames.length > 0) {
    parts.push(`分组：${groupNames.join(" / ")}`);
  }
  if (typeof data.checkin_streak === "number" && data.checkin_streak > 0) {
    parts.push(`已连续签到 ${data.checkin_streak} 天`);
  }
  return parts.join(" · ");
}
