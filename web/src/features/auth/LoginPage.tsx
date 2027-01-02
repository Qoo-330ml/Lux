import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { FormEvent, type CSSProperties, useEffect, useMemo, useRef, useState } from "react";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { PluginLoginBackgroundResponse, PluginUiMountView } from "../../lib/api/types";
import { LuxButton, LuxTextField } from "../../components/ui";
import { resolvePluginMountIcon } from "../plugins/plugin-mount-icons";
import { publicPluginMountRoute } from "../plugins/plugin-mount-url";

const POSTER_WIDTH_PERCENT = 78;
const POSTER_COLUMN_COUNT = 5;
const POSTER_COLUMN_WIDTH_PERCENT = POSTER_WIDTH_PERCENT / 3;
const EMPTY_PUBLIC_MOUNTS: PluginUiMountView[] = [];

export function LoginPage() {
  const queryClient = useQueryClient();
  const loginBackground = useQuery({
    queryKey: queryKeys.loginBackground,
    queryFn: () => api.loginBackground(),
    retry: false,
    staleTime: 5 * 60 * 1000,
  });
  const publicPluginMountsQuery = useQuery({
    queryKey: queryKeys.publicPluginUiMounts,
    queryFn: () =>
      typeof api.publicPluginUiMounts === "function"
        ? api.publicPluginUiMounts()
        : Promise.resolve({ mounts: EMPTY_PUBLIC_MOUNTS }),
    retry: false,
    staleTime: 60_000,
  });
  const publicPageMounts = useMemo(
    () => (publicPluginMountsQuery.data?.mounts ?? EMPTY_PUBLIC_MOUNTS).filter(
      (mount) => mount.placement === "public_page",
    ),
    [publicPluginMountsQuery.data?.mounts],
  );
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [showPassword, setShowPassword] = useState(false);
  const [failedBackgroundKey, setFailedBackgroundKey] = useState<string | null>(null);
  const [failedPosterState, setFailedPosterState] = useState<{ key: string; indices: number[] }>({
    key: "",
    indices: [],
  });
  const loginInFlightRef = useRef(false);

  const login = useMutation({
    mutationFn: () => api.login(username, password),
    onSuccess: async () => {
      await queryClient.fetchQuery({
        queryKey: queryKeys.me,
        queryFn: () => api.me(),
        retry: false,
      });
    },
    onSettled: () => {
      loginInFlightRef.current = false;
    },
  });

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (login.isPending || loginInFlightRef.current) return;
    loginInFlightRef.current = true;
    login.mutate();
  }

  const background = loginBackground.data;
  const pluginBackground = background && "contentKind" in background
    ? background as PluginLoginBackgroundResponse
    : undefined;
  const pluginItems = pluginBackground?.items ?? [];
  const pluginPosterItems = pluginBackground?.contentKind === "POSTER_FEED"
    ? pluginBackground.items.filter((item) => item.imageUrl.trim().length > 0)
    : [];
  const pluginHeroItem = pluginBackground?.contentKind === "HERO_IMAGE"
    ? pluginBackground.items[0]
    : undefined;
  const pluginSinglePosterItem = pluginBackground?.contentKind === "SINGLE_POSTER"
    ? pluginBackground.items[0]
    : undefined;
  const pluginSingleImageItem = pluginBackground?.contentKind === "SINGLE_IMAGE"
    ? pluginBackground.items[0]
    : undefined;
  const backgroundKey = [
    background?.source ?? "STATIC",
    ...(background?.source === "RECENTLY_ADDED"
      ? background.images
      : pluginItems.map((item) => item.imageUrl)),
  ].join("\n");
  useEffect(() => setFailedBackgroundKey(null), [backgroundKey]);
  const backgroundFailed = failedBackgroundKey === backgroundKey;
  const posterImages = backgroundFailed
    ? []
    : background?.source === "RECENTLY_ADDED"
      ? background.images.filter((image) => image.trim().length > 0)
      : pluginPosterItems.map((item) => item.imageUrl);
  const heroItem = backgroundFailed ? undefined : pluginHeroItem;
  const singlePosterItem = backgroundFailed ? undefined : pluginSinglePosterItem;
  const singleImageItem = backgroundFailed ? undefined : pluginSingleImageItem;
  const tmdbSource = background?.source === "PLUGIN:org.lux.tmdb-trending-background"
    || (background?.source === "PLUGIN:org.lux.login-background"
      && (pluginBackground?.sourceName?.includes("TMDb")
        || pluginItems.some((item) => item.imageUrl.startsWith("https://image.tmdb.org/"))));
  const showStaticPosterWall = background !== undefined || loginBackground.isError;
  const markBackgroundFailed = () => setFailedBackgroundKey(backgroundKey);
  const failedPosterIndices = failedPosterState.key === backgroundKey
    ? new Set(failedPosterState.indices)
    : null;
  const visiblePosters = posterImages
    .map((image, index) => ({ image, index }))
    .filter(({ index }) => !failedPosterIndices?.has(index));
  const markPosterTileFailed = (tileIndex: number) => {
    setFailedPosterState((current) => {
      const existing = current.key === backgroundKey ? current.indices : [];
      if (existing.includes(tileIndex)) return current;
      return { key: backgroundKey, indices: [...existing, tileIndex] };
    });
  };
  const posterColumns = visiblePosters.reduce<Array<Array<{ image: string; index: number }>>>(
    (columns, entry) => {
      columns[entry.index % POSTER_COLUMN_COUNT].push(entry);
      return columns;
    },
    Array.from({ length: POSTER_COLUMN_COUNT }, () => []),
  );
  const posterColumnWidth = `${POSTER_COLUMN_WIDTH_PERCENT}%`;

  return (
    <main className="lux-auth-screen lux-auth-split-layout">
      {/* 顶部品牌标 (浮动在左上角，与效果图完全一致) */}
      <div className="lux-auth-brand-badge">
        <img
          className="lux-auth-brand-icon"
          src="/logo-white.svg"
          alt="Lux"
          width="34"
          height="34"
        />
        <span className="lux-auth-brand-text">Lux</span>
      </div>

      {/* 左侧海报艺术长卷展示区 */}
      <section className="lux-auth-visual" aria-label="登录页背景">
        {singlePosterItem ? (
          <>
            {/* 同图模糊铺满视觉区，完整原比例海报居中叠在其上，避免上下露黑边又把海报裁掉 */}
            <img
              className="lux-auth-single-poster-backdrop"
              src={singlePosterItem.imageUrl}
              alt=""
              aria-hidden="true"
              loading="eager"
              onError={markBackgroundFailed}
            />
            <img
              className="lux-auth-single-poster"
              src={singlePosterItem.imageUrl}
              alt=""
              aria-hidden="true"
              loading="eager"
              onError={markBackgroundFailed}
            />
          </>
        ) : singleImageItem ? (
          <>
            <img
              className="lux-auth-single-image"
              src={singleImageItem.imageUrl}
              alt=""
              aria-hidden="true"
              loading="eager"
              onError={markBackgroundFailed}
            />
            <LoginBackgroundCredit
              item={singleImageItem}
              sourceName={pluginBackground?.sourceName}
            />
          </>
        ) : heroItem ? (
          <>
            <img
              className="lux-auth-hero-image"
              src={heroItem.imageUrl}
              alt=""
              aria-hidden="true"
              loading="eager"
              onError={markBackgroundFailed}
            />
            <div className="lux-auth-hero-shade" aria-hidden="true" />
            <LoginBackgroundCredit
              item={heroItem}
              sourceName={pluginBackground?.sourceName}
              copyrightNotice={pluginBackground?.copyrightNotice}
            />
          </>
        ) : visiblePosters.length > 0 ? (
          <div
            className="lux-auth-poster-waterfall"
            style={{ "--lux-auth-poster-column-width": posterColumnWidth } as CSSProperties}
          >
            {posterColumns.map((column, columnIndex) => (
              <div className="lux-auth-poster-waterfall-column" key={`poster-column-${columnIndex}`}>
                {column.map(({ image, index }) => (
                  <img
                    key={`${image}-${index}`}
                    src={image}
                    alt=""
                    loading={index < 6 ? "eager" : "lazy"}
                    onError={() => markPosterTileFailed(index)}
                  />
                ))}
              </div>
            ))}
          </div>
        ) : showStaticPosterWall ? (
          <img
            className="lux-auth-poster-wall"
            src="/lux-poster-wall.jpg"
            alt=""
            loading="eager"
          />
        ) : null}
        {singlePosterItem || singleImageItem ? null : <div className="lux-auth-visual-fade" />}
      </section>

      {tmdbSource ? (
        <details className="lux-auth-credits">
          <summary>关于与鸣谢</summary>
          <div className="lux-auth-credits-panel">
            <a href="https://www.themoviedb.org/" target="_blank" rel="noreferrer">
              <img
                className="lux-auth-tmdb-mark"
                src="https://www.themoviedb.org/assets/2/v4/logos/v2/blue_long_2-9665a76b1ae401a510ec1e0ca40ddcb3b0cfe45f1d51b77a308fea0845885648.svg"
                alt="TMDB"
                width="78"
                height="22"
                loading="lazy"
              />
              <span>The Movie Database</span>
            </a>
            <p>This product uses TMDB and the TMDB APIs but is not endorsed, certified, or otherwise approved by TMDB.</p>
          </div>
        </details>
      ) : null}

      {/* 右侧 / 居中液态毛玻璃登录浮卡 */}
      <section className="lux-auth-panel">
        <div className="lux-auth-card lux-auth-card-animated">
          <div className="lux-auth-header">
            <div className="lux-auth-card-mark" aria-hidden="true">
              <img src="/logo-white.svg" alt="" width="26" height="26" />
            </div>
            <h1 className="lux-auth-title">登录媒体中心</h1>
            <p className="lux-auth-desc">连接至您的私有 Lux 媒体服务器</p>
          </div>

          <form className="lux-auth-form" autoComplete="on" onSubmit={submit}>
            <div className="lux-auth-field">
              <label htmlFor="username">用户名</label>
              <LuxTextField
                id="username"
                name="username"
                type="text"
                value={username}
                onChange={(event) => setUsername(event.target.value)}
                autoComplete="username"
                placeholder="请输入用户名"
                required
              />
            </div>

            <div className="lux-auth-field">
              <label htmlFor="password">密码</label>
              <div className="lux-auth-password-wrapper">
                <LuxTextField
                  id="password"
                  name="password"
                  type={showPassword ? "text" : "password"}
                  value={password}
                  onChange={(event) => setPassword(event.target.value)}
                  autoComplete="current-password"
                  placeholder="••••••••"
                  required
                />
                <button
                  type="button"
                  className="lux-auth-password-toggle"
                  onClick={() => setShowPassword((v) => !v)}
                  aria-label={showPassword ? "隐藏密码" : "显示密码"}
                  title={showPassword ? "隐藏密码" : "显示密码"}
                >
                  <svg
                    className="lux-eye-icon"
                    viewBox="0 0 24 24"
                    fill="none"
                    stroke="currentColor"
                    strokeWidth="1.8"
                    aria-hidden="true"
                  >
                    {showPassword ? (
                      <>
                        <path d="M17.94 17.94A10.07 10.07 0 0112 20c-7 0-11-8-11-8a18.45 18.45 0 015.06-5.94M9.9 4.24A9.12 9.12 0 0112 4c7 0 11 8 11 8a18.5 18.5 0 01-2.16 3.19m-6.72-1.07a3 3 0 11-4.24-4.24" />
                        <line x1="1" y1="1" x2="23" y2="23" />
                      </>
                    ) : (
                      <>
                        <path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z" />
                        <circle cx="12" cy="12" r="3" />
                      </>
                    )}
                  </svg>
                </button>
              </div>
            </div>

            <LuxButton size="large" className="lux-auth-submit-btn"
              type="submit"
              disabled={login.isPending}
            >
              {login.isPending ? "正在进入…" : "进入影院 ›"}
            </LuxButton>
          </form>

          {login.error ? (
            <p className="lux-error-copy" role="alert">
              {login.error.message}
            </p>
          ) : null}

          {publicPageMounts.length > 0 ? (
            <div className="lux-auth-secondary-actions">
              {publicPageMounts.map((mount) => {
                const Icon = resolvePluginMountIcon(mount.icon);
                return (
                  <a
                    key={`${mount.pluginId}:${mount.mountId}`}
                    className="lux-auth-extension-link"
                    href={publicPluginMountRoute(mount.pluginId, mount.publicSlug || mount.mountId)}
                  >
                    <Icon size={15} strokeWidth={1.9} aria-hidden="true" />
                    <span>{mount.label}</span>
                  </a>
                );
              })}
            </div>
          ) : null}
        </div>
      </section>
    </main>
  );
}

function LoginBackgroundCredit({
  item,
  sourceName,
  copyrightNotice,
}: {
  item: PluginLoginBackgroundResponse["items"][number];
  sourceName?: string;
  copyrightNotice?: string;
}) {
  const title = item.title ?? sourceName;
  const notice = item.copyrightNotice ?? copyrightNotice;
  return (
    <div className="lux-auth-background-credit" aria-live="polite">
      {title ? item.attributionUrl ? (
        <a href={item.attributionUrl} target="_blank" rel="noopener noreferrer">{title}</a>
      ) : <span>{title}</span> : null}
      {notice ? <span>{notice}</span> : null}
      {item.licenseUrl && item.licenseUrl !== item.attributionUrl ? (
        <a href={item.licenseUrl} target="_blank" rel="noopener noreferrer">查看许可证</a>
      ) : null}
    </div>
  );
}
