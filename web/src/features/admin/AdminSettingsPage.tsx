import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Check, RefreshCw, Save, Settings2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Navigate, useSearchParams } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { AdminApiKeyPanel } from "./AdminApiKeyPanel";
import type {
  AdminNetworkProxySettings,
  LoginBackgroundSource,
  NetworkProxyDiagnostics,
  NetworkProxyProbe,
} from "../../lib/api/types";
import { LuxButton, LuxDisclosure, LuxSelectField, LuxSwitch, LuxTextField } from "../../components/ui";

const emptyNetworkProxy: AdminNetworkProxySettings = {
  configured: false,
  url: null,
  hasCredentials: false,
  source: "none",
  restartRequired: true,
};

function generateWebhookApiKey(): string {
  const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
  const bytes = new Uint8Array(20);
  crypto.getRandomValues(bytes);
  return `hexgate-${Array.from(bytes, (byte) => chars[byte % chars.length]).join("")}`;
}

export function AdminSettingsPage() {
  const queryClient = useQueryClient();
  const [searchParams] = useSearchParams();
  const settings = useQuery({ queryKey: queryKeys.adminSettings, queryFn: () => api.adminSettings() });
  const plugins = useQuery({
    queryKey: queryKeys.adminPlugins,
    queryFn: () => api.adminPlugins(),
    staleTime: 30_000,
  });
  const hexConfig = useQuery({
    queryKey: queryKeys.adminHexConfig,
    queryFn: () => api.adminHexConfig(),
    retry: false,
  });
  const [minimumMinutes, setMinimumMinutes] = useState("2");
  const [showMetadataPending, setShowMetadataPending] = useState(true);
  const [forceAdminLibraryOrder, setForceAdminLibraryOrder] = useState(false);
  const [playbackError, setPlaybackError] = useState("");
  const [loginBackgroundSource, setLoginBackgroundSource] = useState<LoginBackgroundSource>("STATIC");
  const [proxyUrl, setProxyUrl] = useState("");
  const [publicBaseUrl, setPublicBaseUrl] = useState("");
  const [webhookApiKey, setWebhookApiKey] = useState("");
  const [tmdbApiKeyOverride, setTmdbApiKeyOverride] = useState("");
  const [saved, setSaved] = useState(false);
  const [loginBackgroundSaved, setLoginBackgroundSaved] = useState(false);
  const [proxySaved, setProxySaved] = useState(false);
  const [publicBaseUrlSaved, setPublicBaseUrlSaved] = useState(false);
  const [hexAdvancedSaved, setHexAdvancedSaved] = useState<string | null>(null);
  const [advancedOpen, setAdvancedOpen] = useState(() => searchParams.get("tab") === "cloud");
  const [proxyDiagnostics, setProxyDiagnostics] = useState<NetworkProxyDiagnostics | null>(null);
  const playbackDirtyRef = useRef(false);
  const loginBackgroundDirtyRef = useRef(false);
  const proxyDirtyRef = useRef(false);
  const publicBaseUrlDirtyRef = useRef(false);
  const hexAdvancedDirtyRef = useRef(false);

  useEffect(() => {
    if (!settings.data) return;
    if (!playbackDirtyRef.current) {
      setMinimumMinutes(String(Math.round(settings.data.resumeMinTicks / 600000000)));
      setShowMetadataPending(settings.data.mediaStrategy.showMetadataPending ?? true);
      setForceAdminLibraryOrder(settings.data.forceAdminLibraryOrder ?? false);
    }
    if (!loginBackgroundDirtyRef.current) {
      setLoginBackgroundSource(settings.data.loginBackgroundSource ?? "STATIC");
    }
    if (!proxyDirtyRef.current) {
      setProxyUrl(settings.data.networkProxy?.url ?? "");
    }
    if (!publicBaseUrlDirtyRef.current) {
      setPublicBaseUrl(settings.data.publicBaseUrl ?? "");
    }
  }, [settings.data]);

  useEffect(() => {
    const raw = hexConfig.data?.data;
    if (!raw || hexAdvancedDirtyRef.current) return;
    setWebhookApiKey(typeof raw.system?.webhook_api_key === "string" ? raw.system.webhook_api_key : "");
    setTmdbApiKeyOverride(typeof raw.organizer?.tmdb_api_key === "string" ? raw.organizer.tmdb_api_key : "");
  }, [hexConfig.data]);

  const save = useMutation({
    mutationFn: (minutes: number) => api.updateAdminSettings({
      resumeMinTicks: minutes * 600000000,
      forceAdminLibraryOrder,
      mediaStrategy: {
        ...settings.data!.mediaStrategy,
        showMetadataPending,
      },
    }),
    onSuccess: (data) => {
      playbackDirtyRef.current = false;
      setPlaybackError("");
      setMinimumMinutes(String(Math.round(data.resumeMinTicks / 600000000)));
      setSaved(true);
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminSettings });
    },
    onError: () => setSaved(false),
  });

  const submitPlaybackSettings = () => {
    const trimmed = minimumMinutes.trim();
    if (!trimmed || !/^\d+$/.test(trimmed)) {
      save.reset();
      setPlaybackError("请输入大于等于 0 的整数分钟数。");
      return;
    }
    const minutes = Number.parseInt(trimmed, 10);
    if (!Number.isFinite(minutes) || minutes < 0) {
      save.reset();
      setPlaybackError("请输入大于等于 0 的整数分钟数。");
      return;
    }
    setPlaybackError("");
    save.mutate(minutes);
  };

  const saveProxy = useMutation({
    mutationFn: () => api.updateAdminSettings({ networkProxyUrl: proxyUrl.trim() || null }),
    onSuccess: (data) => {
      proxyDirtyRef.current = false;
      setProxyUrl(data.networkProxy?.url ?? "");
      setProxyDiagnostics(null);
      setProxySaved(true);
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminSettings });
    },
    onError: () => setProxySaved(false),
  });

  const savePublicBaseUrl = useMutation({
    mutationFn: () => api.updateAdminSettings({ publicBaseUrl: publicBaseUrl.trim() || null }),
    onSuccess: (data) => {
      publicBaseUrlDirtyRef.current = false;
      setPublicBaseUrl(data.publicBaseUrl ?? "");
      setPublicBaseUrlSaved(true);
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminSettings });
    },
    onError: () => setPublicBaseUrlSaved(false),
  });

  const saveLoginBackground = useMutation({
    mutationFn: () => api.updateAdminSettings({ loginBackgroundSource }),
    onSuccess: (data) => {
      loginBackgroundDirtyRef.current = false;
      setLoginBackgroundSource(data.loginBackgroundSource);
      setLoginBackgroundSaved(true);
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminSettings });
    },
    onError: () => setLoginBackgroundSaved(false),
  });

  const saveHexAdvanced = useMutation({
    mutationFn: async () => {
      const latest = await api.adminHexConfig().catch(() => hexConfig.data);
      if (!latest?.data) {
        throw new Error("无法读取高级扩展配置，请刷新后重试。");
      }
      const nextWebhookKey = webhookApiKey.trim();
      const nextTmdbKey = tmdbApiKeyOverride.trim();
      const nextData = {
        ...latest.data,
        system: {
          ...(latest.data.system ?? {}),
          webhook_api_key: nextWebhookKey,
        },
        organizer: {
          ...(latest.data.organizer ?? {}),
          tmdb_api_key: nextTmdbKey,
        },
      };
      const result = await api.updateAdminHexConfig({
        data: nextData,
        revision: latest.revision,
      });
      return {
        webhookApiKey: nextWebhookKey,
        tmdbApiKeyOverride: nextTmdbKey,
        reloadError: result?.reload_error,
      };
    },
    onSuccess: (result) => {
      hexAdvancedDirtyRef.current = false;
      setWebhookApiKey(result.webhookApiKey);
      setTmdbApiKeyOverride(result.tmdbApiKeyOverride);
      setHexAdvancedSaved(
        result.reloadError
          ? `高级扩展配置已保存，但热加载失败：${result.reloadError}`
          : "高级扩展配置已保存并生效。",
      );
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminHexConfig });
    },
    onError: () => setHexAdvancedSaved(null),
  });

  const testProxy = useMutation({
    mutationFn: () => api.testAdminNetworkProxy(proxyUrl.trim() || undefined),
    onSuccess: (data) => setProxyDiagnostics(data),
    onError: () => setProxyDiagnostics(null),
  });

  const legacySection = searchParams.get("section");
  if (legacySection === "notify") {
    return <Navigate to="/admin/notifications?tab=cloud" replace />;
  }
  if (legacySection === "hexpool" || searchParams.get("hexpool") === "1") {
    return <Navigate to="/admin/discover?tab=hexpool" replace />;
  }
  if (legacySection === "extensions") {
    const extTab = searchParams.get("extTab");
    if (extTab === "packages" || extTab === "plugins") {
      return <Navigate to="/admin/plugins" replace />;
    }
    return <Navigate to="/admin/discover?tab=sources" replace />;
  }

  if (settings.isPending) return <AdminSettingsState label="正在读取服务器设置…" />;
  if (settings.error) return <AdminSettingsState label={settings.error.message} error />;

  const networkProxy = settings.data?.networkProxy ?? emptyNetworkProxy;
  const loginBackgroundPlugins = (plugins.data?.plugins ?? []).filter((plugin) =>
    plugin.installed
    && plugin.enabled
    && plugin.available
    && plugin.capabilities?.includes("login_background.get"),
  );
  const savedLoginBackgroundSource = settings.data?.loginBackgroundSource ?? "STATIC";
  const savedPluginIsAvailable = loginBackgroundPlugins.some(
    (plugin) => `PLUGIN:${plugin.id}` === loginBackgroundSource,
  );
  const loginBackgroundStatusMessage = loginBackgroundSource === savedLoginBackgroundSource
    ? getLoginBackgroundStatusMessage(settings.data?.loginBackgroundSourceStatus)
    : null;
  const savedWebhookApiKey = typeof hexConfig.data?.data?.system?.webhook_api_key === "string"
    ? hexConfig.data.data.system.webhook_api_key.trim()
    : "";
  const savedTmdbApiKeyOverride = typeof hexConfig.data?.data?.organizer?.tmdb_api_key === "string"
    ? hexConfig.data.data.organizer.tmdb_api_key.trim()
    : "";
  const hexAdvancedHint = hexConfig.isPending
    ? "读取中…"
    : hexConfig.error
      ? "暂时不可用"
      : `${savedWebhookApiKey ? "回调密钥已配置" : "回调密钥未配置"} · ${savedTmdbApiKeyOverride ? "TMDB 独立覆盖" : "TMDB 跟随内置插件"}`;

  return (
    <div className="lux-admin-page">
      <header className="lux-admin-page-heading">
        <div>
          <h1>服务器设置</h1>
          <p>调整 API 密钥、播放与登录展示、全局网络与公网访问及高级扩展配置。</p>
        </div>
      </header>

      <section className="lux-admin-panel lux-admin-settings-panel" aria-labelledby="admin-api-key-heading">
        <AdminApiKeyPanel />
      </section>

      <section className="lux-admin-panel lux-admin-settings-panel" aria-labelledby="playback-settings-heading">
        <div className="lux-admin-panel-heading">
          <div><h2 id="playback-settings-heading">播放行为</h2></div>
          <Settings2 size={20} className="lux-admin-panel-icon" />
        </div>
        <div className="lux-admin-settings-form">
          <label>
            <span>继续观看最小进度</span>
            <small>低于此播放时长的记录不会显示在“继续观看”。</small>
            <div className="lux-admin-input-with-suffix">
              <LuxTextField type="number" min="0" step={1} required value={minimumMinutes} onChange={(event) => { playbackDirtyRef.current = true; setSaved(false); setPlaybackError(""); save.reset(); setMinimumMinutes(event.target.value); }} />
              <em>分钟</em>
            </div>
          </label>
          <LuxSwitch className="lux-admin-toggle" aria-label="显示媒体库待确认标记" checked={showMetadataPending} onChange={(event) => { playbackDirtyRef.current = true; setSaved(false); setPlaybackError(""); save.reset(); setShowMetadataPending(event.target.checked); }} label="显示媒体库待确认标记" />
          <small>关闭后只隐藏卡片上的标记，不会改变待确认状态或待确认筛选。</small>
          <LuxSwitch className="lux-admin-toggle" aria-label="媒体库顺序强制按照管理员排序" checked={forceAdminLibraryOrder} onChange={(event) => { playbackDirtyRef.current = true; setSaved(false); setPlaybackError(""); save.reset(); setForceAdminLibraryOrder(event.target.checked); }} label="媒体库顺序强制按照管理员排序" />
          <small>开启后，普通用户只能按照管理员保存的媒体库顺序浏览。</small>
          <LuxButton tone="primary" className="lux-settings-save" type="button" disabled={save.isPending} onClick={submitPlaybackSettings}>
            <Save size={16} /> {save.isPending ? "保存中…" : "保存设置"}
          </LuxButton>
        </div>
        {saved ? <p className="lux-settings-saved"><Check size={15} /> 设置已保存</p> : null}
        {playbackError ? <p className="lux-error-copy" role="alert">{playbackError}</p> : null}
        {save.error ? <p className="lux-error-copy" role="alert">{save.error.message}</p> : null}
      </section>

      <section className="lux-admin-panel lux-admin-settings-panel" aria-labelledby="login-background-heading">
        <div className="lux-admin-panel-heading">
          <div><h2 id="login-background-heading">登录页背景</h2></div>
        </div>
        <div className="lux-admin-settings-form">
          <label>
            <span>登录页背景来源</span>
            <small>固定海报墙保持现有登录页视觉；最新添加展示电影和剧集海报，插件来源使用 Lux 固定布局。</small>
            <LuxSelectField
              aria-label="登录页背景来源"
              value={loginBackgroundSource}
              onChange={(event) => {
                loginBackgroundDirtyRef.current = true;
                setLoginBackgroundSaved(false);
                saveLoginBackground.reset();
                setLoginBackgroundSource(event.target.value as LoginBackgroundSource);
              }}
            >
              <option value="STATIC">固定海报墙</option>
              <option value="RECENTLY_ADDED">媒体库最新添加</option>
              {loginBackgroundSource.startsWith("PLUGIN:") && !savedPluginIsAvailable ? (
                <option value={loginBackgroundSource} disabled>
                  {plugins.isPending ? "正在确认当前插件状态" : plugins.error ? "当前插件状态无法确认" : "当前所选插件不可用"}
                </option>
              ) : null}
              {loginBackgroundPlugins.map((plugin) => (
                <option key={plugin.id} value={`PLUGIN:${plugin.id}`}>{plugin.name}</option>
              ))}
            </LuxSelectField>
          </label>
          {plugins.isPending ? (
            <p className="lux-login-background-status" role="status">正在读取已安装的登录背景插件…</p>
          ) : null}
          {plugins.error ? (
            <p className="lux-login-background-status is-error" role="alert">无法读取已安装的登录背景插件；请检查插件服务后重试。</p>
          ) : null}
          {loginBackgroundSource !== "STATIC" ? (
            <p className="lux-login-background-warning">
              选择媒体库或插件内容后，背景图片会在未登录页面公开展示，请确认来源和内容适合公开访问。
            </p>
          ) : null}
          {loginBackgroundSource.startsWith("PLUGIN:") && loginBackgroundStatusMessage ? (
            <p className="lux-login-background-status" role="status">{loginBackgroundStatusMessage}</p>
          ) : null}
          <LuxButton tone="primary" className="lux-settings-save"
            type="button"
            disabled={saveLoginBackground.isPending}
            onClick={() => saveLoginBackground.mutate()}
          >
            <Save size={16} /> {saveLoginBackground.isPending ? "保存中…" : "保存登录页背景"}
          </LuxButton>
        </div>
        {loginBackgroundSaved ? <p className="lux-settings-saved"><Check size={15} /> 登录页背景设置已保存</p> : null}
        {saveLoginBackground.error ? <p className="lux-error-copy" role="alert">{saveLoginBackground.error.message}</p> : null}
      </section>

      <section className="lux-admin-panel lux-admin-settings-panel" aria-labelledby="network-access-heading">
        <div className="lux-admin-panel-heading">
          <div><h2 id="network-access-heading">网络与公网访问</h2></div>
        </div>

        <div className="lux-admin-settings-form">
          <h3 id="network-proxy-heading" className="lux-admin-settings-subhead">网络代理设置</h3>
          <label>
            <span>代理地址</span>
            <small>支持 HTTP、HTTPS、SOCKS4、SOCKS4A、SOCKS5 和 SOCKS5H，例如 http://192.168.1.2:7890。此处为全站唯一代理配置，内置 Hexgate 刮削、订阅、通知与网盘插件将自动同步复用。</small>
            <LuxTextField
              type="url"
              aria-label="网络代理地址"
              autoComplete="off"
              placeholder="http://192.168.1.2:7890"
              value={proxyUrl}
              onChange={(event) => {
                proxyDirtyRef.current = true;
                setProxySaved(false);
                setProxyDiagnostics(null);
                saveProxy.reset();
                testProxy.reset();
                setProxyUrl(event.target.value);
              }}
            />
          </label>
          <p className="lux-network-proxy-help">
            {networkProxy.hasCredentials
              ? "代理认证信息已配置，页面不会显示密码；保存当前脱敏地址会保留现有认证信息。"
              : "如代理需要认证，可在地址中填写用户名；认证信息只保存在服务器配置文件中，不会返回到前端。"}
          </p>
          {networkProxy.source === "environment" && !networkProxy.url ? <p className="lux-network-proxy-status">当前代理由环境变量提供。</p> : null}
          <div className="lux-network-proxy-actions">
            <LuxButton tone="primary" className="lux-settings-save" type="button" disabled={saveProxy.isPending} onClick={() => saveProxy.mutate()}>
              <Save size={16} /> {saveProxy.isPending ? "保存中…" : "保存网络代理"}
            </LuxButton>
            <LuxButton tone="secondary" className="lux-settings-save" type="button" disabled={testProxy.isPending} onClick={() => testProxy.mutate()}>
              {testProxy.isPending ? "检测中…" : "检测延迟与出口"}
            </LuxButton>
          </div>
        </div>
        {proxySaved ? <p className="lux-settings-saved"><Check size={15} /> 网络代理设置已保存，内置 Hexgate 已即时同步，Lux 核心连接在重启后完全生效。</p> : null}
        {saveProxy.error ? <p className="lux-error-copy" role="alert">{saveProxy.error.message}</p> : null}
        {testProxy.error ? <p className="lux-error-copy" role="alert">{testProxy.error.message}</p> : null}
        {proxyDiagnostics ? <NetworkProxyDiagnosticsView diagnostics={proxyDiagnostics} /> : null}

        <div className="lux-admin-settings-divider" role="separator" />

        <div className="lux-admin-settings-form">
          <h3 id="public-base-url-heading" className="lux-admin-settings-subhead">站点公网访问地址</h3>
          <label>
            <span>公网地址（可选）</span>
            <small>用于生成企业微信回调、分享转存接口、支付回调与外链地址，内置 Hexgate 会自动继承；留空时将回退到「注册与邮件」中的 SMTP 站点地址。</small>
            <LuxTextField
              type="url"
              aria-label="站点公网访问地址"
              autoComplete="off"
              placeholder="https://lux.example.com"
              value={publicBaseUrl}
              onChange={(event) => {
                publicBaseUrlDirtyRef.current = true;
                setPublicBaseUrlSaved(false);
                savePublicBaseUrl.reset();
                setPublicBaseUrl(event.target.value);
              }}
            />
          </label>
          <div className="lux-network-proxy-actions">
            <LuxButton tone="primary" className="lux-settings-save" type="button" disabled={savePublicBaseUrl.isPending} onClick={() => savePublicBaseUrl.mutate()}>
              <Save size={16} /> {savePublicBaseUrl.isPending ? "保存中…" : "保存站点公网地址"}
            </LuxButton>
          </div>
        </div>
        {publicBaseUrlSaved ? <p className="lux-settings-saved"><Check size={15} /> 站点公网访问地址已保存并同步到内置 Hexgate。</p> : null}
        {savePublicBaseUrl.error ? <p className="lux-error-copy" role="alert">{savePublicBaseUrl.error.message}</p> : null}
      </section>

      <LuxDisclosure
        className="lux-admin-settings-disclosure"
        summary="高级扩展设置"
        hint={hexAdvancedHint}
        open={advancedOpen}
        onToggle={(event) => setAdvancedOpen(event.currentTarget.open)}
      >
        {hexConfig.isPending ? (
          <p className="lux-network-proxy-status" role="status">正在读取高级扩展设置…</p>
        ) : hexConfig.error ? (
          <p className="lux-error-copy" role="alert">高级扩展设置暂时无法读取：{hexConfig.error.message}</p>
        ) : (
          <div className="lux-admin-settings-form">
            <label>
              <span>外部回调 / 分享转存密钥</span>
              <small>用于分享转存、企业微信回调等内置 Hexgate 外部自动化入口鉴权（与上方共享管理员 API Key 独立）。</small>
              <div className="lux-admin-settings-inline-row">
                <LuxTextField
                  type="text"
                  aria-label="外部回调与分享转存密钥"
                  autoComplete="off"
                  placeholder="留空则禁用需要密钥的外部回调接口"
                  value={webhookApiKey}
                  onChange={(event) => {
                    hexAdvancedDirtyRef.current = true;
                    setHexAdvancedSaved(null);
                    saveHexAdvanced.reset();
                    setWebhookApiKey(event.target.value);
                  }}
                />
                <LuxButton
                  tone="secondary"
                  size="compact"
                  type="button"
                  onClick={() => {
                    hexAdvancedDirtyRef.current = true;
                    setHexAdvancedSaved(null);
                    saveHexAdvanced.reset();
                    setWebhookApiKey(generateWebhookApiKey());
                  }}
                >
                  <RefreshCw size={14} /> 生成
                </LuxButton>
              </div>
            </label>

            <label>
              <span>TMDB API Key（可选覆盖）</span>
              <small>默认自动复用 Lux 内置 TMDB 刮削插件密钥、语言/地区与缓存；仅需为整理与订阅指定独立密钥时填写。</small>
              <LuxTextField
                type="text"
                aria-label="TMDB API Key 可选覆盖"
                autoComplete="off"
                placeholder="留空自动复用 Lux TMDB 插件的 API Key 与语言/地区设置"
                value={tmdbApiKeyOverride}
                onChange={(event) => {
                  hexAdvancedDirtyRef.current = true;
                  setHexAdvancedSaved(null);
                  saveHexAdvanced.reset();
                  setTmdbApiKeyOverride(event.target.value);
                }}
              />
            </label>

            <div className="lux-network-proxy-actions">
              <LuxButton
                tone="primary"
                className="lux-settings-save"
                type="button"
                disabled={saveHexAdvanced.isPending}
                onClick={() => saveHexAdvanced.mutate()}
              >
                <Save size={16} /> {saveHexAdvanced.isPending ? "保存中…" : "保存高级设置"}
              </LuxButton>
            </div>
            {hexAdvancedSaved ? <p className="lux-settings-saved"><Check size={15} /> {hexAdvancedSaved}</p> : null}
            {saveHexAdvanced.error ? <p className="lux-error-copy" role="alert">{saveHexAdvanced.error.message}</p> : null}
          </div>
        )}
      </LuxDisclosure>
    </div>
  );
}

function NetworkProxyDiagnosticsView({ diagnostics }: { diagnostics: NetworkProxyDiagnostics }) {
  return (
    <div className="lux-network-proxy-diagnostics" role="status" aria-live="polite">
      <div className="lux-network-proxy-egress">
        <div><span>网络出口 IP</span><strong>{diagnostics.egressIp ?? "未获取"}</strong></div>
        <div><span>出口国家/地区</span><strong>{diagnostics.egressCountry ?? "未获取"}</strong></div>
      </div>
      <p className="lux-network-proxy-help">检测来源：{diagnostics.proxySource === "input" ? "当前输入地址" : diagnostics.proxySource === "settings" ? "已保存设置" : diagnostics.proxySource === "environment" ? "环境变量" : "当前直连配置"}。延迟为 Lux 服务端发起请求到收到响应的耗时。</p>
      <ul className="lux-network-proxy-probes" aria-label="网络代理延迟检测结果">
        {diagnostics.probes.map((probe) => <NetworkProxyProbeRow key={probe.id} probe={probe} />)}
      </ul>
    </div>
  );
}

function NetworkProxyProbeRow({ probe }: { probe: NetworkProxyProbe }) {
  const result = probe.reachable
    ? `${probe.latencyMs ?? "—"} ms${probe.status ? ` · HTTP ${probe.status}` : ""}`
    : `检测失败（${probe.error ?? "请求失败"}）`;
  return <li><span>{probe.label}</span><strong>{result}</strong></li>;
}

function AdminSettingsState({ label, error = false }: { label: string; error?: boolean }) {
  return <section className="lux-admin-page-state" role={error ? "alert" : "status"}><h1>{error ? "设置加载失败" : "正在加载设置"}</h1><p>{label}</p></section>;
}

function getLoginBackgroundStatusMessage(status?: string): string | null {
  switch (status) {
    case "READY":
      return null;
    case "REFRESHING":
      return "正在获取背景数据；刷新完成前登录页会继续使用固定海报墙。";
    case "REFRESH_FAILED_USING_CACHE":
      return "背景刷新暂时失败，登录页正在使用上次缓存。";
    case "PLUGIN_DISABLED":
      return "所选背景插件已停用，登录页会回退到固定海报墙；启用后可自动恢复。";
    case "PLUGIN_NOT_INSTALLED":
      return "所选背景插件未安装，登录页会回退到固定海报墙；重新安装后可自动恢复。";
    case "PLUGIN_UNAVAILABLE":
      return "所选背景插件当前不可用，登录页会回退到固定海报墙；所选来源仍会保留。";
    case "REFRESH_FAILED":
    case "PLUGIN_EXECUTION_FAILED":
    case "INVALID_PLUGIN_RESPONSE":
    case "EMPTY_PLUGIN_RESPONSE":
      return "背景数据暂时不可用，登录页会回退到固定海报墙；系统会在后台重试。";
    default:
      return "所选背景插件当前不可用，登录页会回退到固定海报墙；所选来源仍会保留。";
  }
}
