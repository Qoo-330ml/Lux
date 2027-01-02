import { Link2, Upload, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { LuxButton, LuxIconButton, LuxTextField } from "../../../components/ui";
import { readCsrfToken } from "../../../lib/api/transport";

type ConflictInfo = {
  plugin_id?: string;
  existing_version?: string;
  incoming_version?: string;
  existing_source?: string;
  targetPluginId?: string;
};

type HexJsonResponseMeta = {
  error?: string;
  message?: string;
  conflict?: boolean | ConflictInfo;
  plugin_id?: string;
  existing_version?: string;
  incoming_version?: string;
  existing_source?: string;
};

function extractConflictInfo(
  data: HexJsonResponseMeta,
  targetPluginId?: string,
): ConflictInfo | null {
  if (!data.conflict) return null;
  if (typeof data.conflict === "object") {
    return {
      ...data.conflict,
      targetPluginId: targetPluginId || data.conflict.targetPluginId || data.conflict.plugin_id,
    };
  }
  return {
    plugin_id: data.plugin_id,
    existing_version: data.existing_version,
    incoming_version: data.incoming_version,
    existing_source: data.existing_source,
    targetPluginId: targetPluginId || data.plugin_id,
  };
}

type InspectResult = {
  kind: "manifest" | "registry" | "artifact";
  host_platform?: string;
  platform_supported?: boolean;
  existing?: boolean;
  filename?: string;
  manifest?: {
    id: string;
    display_name?: string;
    version?: string;
    category?: string;
    description?: string;
  };
  registry?: {
    name?: string;
    plugins: Array<{
      id: string;
      display_name?: string;
      version?: string;
      description?: string;
      installed?: boolean;
      installed_version?: string;
      has_update?: boolean;
    }>;
  };
};

async function hexJsonFetch<T>(url: string, init?: RequestInit): Promise<{ ok: boolean; status: number; data: T & HexJsonResponseMeta }> {
  const method = (init?.method ?? "GET").toUpperCase();
  const headers = new Headers(init?.headers);
  if (method !== "GET" && method !== "HEAD") {
    const csrf = readCsrfToken();
    if (csrf) headers.set("X-CSRF-Token", csrf);
  }
  const res = await fetch(url, {
    credentials: "same-origin",
    ...init,
    headers,
  });
  const data = (await res.json().catch(() => ({}))) as T & HexJsonResponseMeta;
  return { ok: res.ok, status: res.status, data };
}

export function HexPackageInstallDialog({
  open,
  platform,
  onClose,
  onInstalled,
}: {
  open: boolean;
  platform?: string;
  onClose: () => void;
  onInstalled: () => void;
}) {
  const [tab, setTab] = useState<"url" | "upload">("url");
  const [remoteUrl, setRemoteUrl] = useState("");
  const [remoteAuth, setRemoteAuth] = useState("");
  const [remoteSha, setRemoteSha] = useState("");
  const [remoteUseProxy, setRemoteUseProxy] = useState(false);
  const [inspecting, setInspecting] = useState(false);
  const [inspectResult, setInspectResult] = useState<InspectResult | null>(null);
  const [urlConflict, setUrlConflict] = useState<ConflictInfo | null>(null);
  const [uploadFile, setUploadFile] = useState<File | null>(null);
  const [uploadSha, setUploadSha] = useState("");
  const [uploadConflict, setUploadConflict] = useState<ConflictInfo | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState("");
  const closeRef = useRef<HTMLButtonElement>(null);

  const resetAndClose = useCallback(() => {
    setError("");
    setUrlConflict(null);
    setUploadConflict(null);
    setInspectResult(null);
    onClose();
  }, [onClose]);

  useEffect(() => {
    if (!open) return;
    closeRef.current?.focus();
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        resetAndClose();
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [open, resetAndClose]);

  if (!open || typeof document === "undefined") return null;

  const handleInspectUrl = async () => {
    if (!remoteUrl.trim()) return;
    setInspecting(true);
    setError("");
    setUrlConflict(null);
    try {
      const res = await hexJsonFetch<{ data?: InspectResult } & InspectResult>(
        "/api/hex/plugins/packages/inspect-url",
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            url: remoteUrl.trim(),
            auth_header: remoteAuth.trim() || undefined,
            use_proxy: remoteUseProxy,
          }),
        },
      );
      if (!res.ok) {
        setError(res.data.error || res.data.message || `解析链接失败 (HTTP ${res.status})`);
        return;
      }
      setInspectResult((res.data.data ?? res.data) as InspectResult);
    } catch (err) {
      setError(err instanceof Error ? err.message : "解析链接失败");
    } finally {
      setInspecting(false);
    }
  };

  const handleInstallUrl = async (targetPluginId = "", allowOverwrite = false) => {
    if (!remoteUrl.trim()) return;
    setSubmitting(true);
    setError("");
    if (!allowOverwrite) setUrlConflict(null);
    try {
      const res = await hexJsonFetch<Record<string, unknown>>(
        "/api/hex/plugins/packages/install/url",
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            url: remoteUrl.trim(),
            plugin_id: targetPluginId || undefined,
            sha256: remoteSha.trim() || undefined,
            auth_header: remoteAuth.trim() || undefined,
            use_proxy: remoteUseProxy,
            allow_overwrite: allowOverwrite,
          }),
        },
      );
      if (res.status === 409 && res.data.conflict) {
        const conflict = extractConflictInfo(res.data, targetPluginId);
        if (conflict) {
          setUrlConflict(conflict);
          return;
        }
      }
      if (!res.ok) {
        setError(res.data.error || res.data.message || `安装失败 (HTTP ${res.status})`);
        return;
      }
      onInstalled();
      resetAndClose();
    } catch (err) {
      setError(err instanceof Error ? err.message : "链接安装失败");
    } finally {
      setSubmitting(false);
    }
  };

  const handleUploadInstall = async (allowOverwrite = false) => {
    if (!uploadFile) return;
    setSubmitting(true);
    setError("");
    if (!allowOverwrite) setUploadConflict(null);
    try {
      const form = new FormData();
      form.append("file", uploadFile);
      if (uploadSha.trim()) form.append("sha256", uploadSha.trim());
      if (allowOverwrite) form.append("allow_overwrite", "true");
      const res = await hexJsonFetch<Record<string, unknown>>(
        "/api/hex/plugins/packages/install/upload",
        {
          method: "POST",
          body: form,
        },
      );
      if (res.status === 409 && res.data.conflict) {
        const conflict = extractConflictInfo(res.data);
        if (conflict) {
          setUploadConflict(conflict);
          return;
        }
      }
      if (!res.ok) {
        setError(res.data.error || res.data.message || `上传安装失败 (HTTP ${res.status})`);
        return;
      }
      onInstalled();
      resetAndClose();
    } catch (err) {
      setError(err instanceof Error ? err.message : "上传安装失败");
    } finally {
      setSubmitting(false);
    }
  };

  return createPortal(
    <div
      className="lux-admin-plugin-dialog-backdrop"
      role="presentation"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) resetAndClose();
      }}
    >
      <section
        className="lux-admin-plugin-dialog lux-admin-plugin-store-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="hex-package-install-dialog-title"
      >
        <div className="lux-admin-plugin-dialog-heading">
          <div>
            <h2 id="hex-package-install-dialog-title">安装外部扩展包</h2>
            <p className="lux-admin-plugin-dialog-copy">
              通过远程链接或本地文件安装网盘驱动、资源源或下载器二进制扩展包（当前平台：{platform || "自动识别"}）。
            </p>
          </div>
          <LuxIconButton
            className="lux-admin-plugin-dialog-close"
            ref={closeRef}
            type="button"
            aria-label="关闭安装外部扩展包"
            onClick={resetAndClose}
          >
            <X size={17} />
          </LuxIconButton>
        </div>

        <div className="lux-admin-plugin-install-mode-tabs" role="tablist" aria-label="扩展包安装方式">
          <button
            type="button"
            role="tab"
            aria-selected={tab === "url"}
            className={tab === "url" ? "is-active" : ""}
            onClick={() => {
              setTab("url");
              setError("");
            }}
          >
            <Link2 size={14} aria-hidden="true" />
            <span>链接安装</span>
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === "upload"}
            className={tab === "upload" ? "is-active" : ""}
            onClick={() => {
              setTab("upload");
              setError("");
            }}
          >
            <Upload size={14} aria-hidden="true" />
            <span>上传文件</span>
          </button>
        </div>

        {tab === "url" ? (
          <form
            className="lux-admin-plugin-dialog-form"
            onSubmit={(event) => {
              event.preventDefault();
              void handleInstallUrl(
                urlConflict?.targetPluginId || urlConflict?.plugin_id || "",
                Boolean(urlConflict || inspectResult?.existing),
              );
            }}
          >
            <div className="lux-admin-plugin-store-source-field">
              <label htmlFor="hex-pkg-remote-url">清单 / 仓库索引 / 压缩包链接</label>
              <div className="lux-admin-plugin-store-source-input">
                <LuxTextField
                  id="hex-pkg-remote-url"
                  type="url"
                  value={remoteUrl}
                  onChange={(event) => {
                    setRemoteUrl(event.target.value);
                    setInspectResult(null);
                    setUrlConflict(null);
                    setError("");
                  }}
                  placeholder="https://example.com/registry.json 或插件直链"
                />
                <LuxButton
                  tone="secondary"
                  type="button"
                  disabled={inspecting || !remoteUrl.trim()}
                  onClick={() => void handleInspectUrl()}
                >
                  {inspecting ? "解析中…" : "解析预览"}
                </LuxButton>
              </div>
            </div>

            <div className="lux-admin-plugin-store-source-field">
              <label htmlFor="hex-pkg-remote-auth">认证 Header（可选）</label>
              <LuxTextField
                id="hex-pkg-remote-auth"
                type="password"
                value={remoteAuth}
                onChange={(event) => setRemoteAuth(event.target.value)}
                placeholder="Bearer ghp_xxx 或留空"
              />
            </div>

            <div className="lux-admin-plugin-store-source-field">
              <label htmlFor="hex-pkg-remote-sha">期望 SHA-256（可选，直链时生效）</label>
              <LuxTextField
                id="hex-pkg-remote-sha"
                type="text"
                value={remoteSha}
                onChange={(event) => setRemoteSha(event.target.value)}
                placeholder="留空跳过或使用清单摘要"
              />
            </div>

            <label className="lux-admin-plugin-checkbox-row">
              <input
                type="checkbox"
                checked={remoteUseProxy}
                onChange={(event) => setRemoteUseProxy(event.target.checked)}
              />
              <span>下载时使用系统代理（默认直连）</span>
            </label>

            {inspectResult?.kind === "manifest" && inspectResult.manifest ? (
              <div className="lux-admin-plugin-inspect-box">
                <strong>
                  {inspectResult.manifest.display_name || inspectResult.manifest.id}
                  {inspectResult.manifest.version ? ` v${inspectResult.manifest.version}` : ""}
                </strong>
                {inspectResult.manifest.description ? <p>{inspectResult.manifest.description}</p> : null}
                {inspectResult.platform_supported === false ? (
                  <p className="lux-error-copy">当前平台 {inspectResult.host_platform} 不在支持列表中。</p>
                ) : null}
              </div>
            ) : null}

            {inspectResult?.kind === "registry" && inspectResult.registry ? (
              <div className="lux-admin-plugin-inspect-box">
                <strong>{inspectResult.registry.name || "插件仓库索引"}（{inspectResult.registry.plugins.length} 项）</strong>
                <div className="lux-admin-plugin-registry-list">
                  {inspectResult.registry.plugins.map((entry) => (
                    <div key={entry.id} className="lux-admin-plugin-registry-row">
                      <div>
                        <span>{entry.display_name || entry.id}</span>
                        {entry.version ? <small>v{entry.version}</small> : null}
                      </div>
                      <LuxButton
                        tone="secondary"
                        size="compact"
                        type="button"
                        disabled={submitting}
                        onClick={() => void handleInstallUrl(entry.id, Boolean(entry.installed))}
                      >
                        {entry.installed ? (entry.has_update ? "升级" : "重装") : "安装"}
                      </LuxButton>
                    </div>
                  ))}
                </div>
              </div>
            ) : null}

            {urlConflict ? (
              <p className="lux-error-copy" role="alert">
                插件「{urlConflict.plugin_id || urlConflict.targetPluginId || "未知插件"}」已存在（当前 {urlConflict.existing_version || "未知"} → 新版 {urlConflict.incoming_version || "未知"}），点击下方按钮可确认覆盖安装。
              </p>
            ) : null}

            {error ? <p className="lux-error-copy" role="alert">{error}</p> : null}

            <div className="lux-admin-plugin-dialog-actions">
              <LuxButton tone="secondary" type="button" onClick={resetAndClose}>取消</LuxButton>
              {inspectResult?.kind !== "registry" || urlConflict ? (
                <LuxButton
                  tone="primary"
                  type="submit"
                  disabled={
                    submitting ||
                    !remoteUrl.trim() ||
                    (inspectResult?.kind === "manifest" && inspectResult.platform_supported === false)
                  }
                >
                  {submitting ? "安装中…" : urlConflict ? "确认覆盖升级" : "下载并安装"}
                </LuxButton>
              ) : null}
            </div>
          </form>
        ) : (
          <form
            className="lux-admin-plugin-dialog-form"
            onSubmit={(event) => {
              event.preventDefault();
              void handleUploadInstall(Boolean(uploadConflict));
            }}
          >
            <div className="lux-admin-plugin-store-source-field">
              <label htmlFor="hex-pkg-upload-file">选择插件包文件（二进制 / .tar.gz / .zip）</label>
              <input
                id="hex-pkg-upload-file"
                type="file"
                onChange={(event) => {
                  setUploadFile(event.target.files?.[0] ?? null);
                  setUploadConflict(null);
                  setError("");
                }}
              />
            </div>

            <div className="lux-admin-plugin-store-source-field">
              <label htmlFor="hex-pkg-upload-sha">期望 SHA-256 校验值（可选）</label>
              <LuxTextField
                id="hex-pkg-upload-sha"
                type="text"
                value={uploadSha}
                onChange={(event) => setUploadSha(event.target.value)}
                placeholder="留空跳过校验"
              />
            </div>

            {uploadConflict ? (
              <p className="lux-error-copy" role="alert">
                插件「{uploadConflict.plugin_id || "未知插件"}」已存在（当前 {uploadConflict.existing_version || "未知"} → 新版 {uploadConflict.incoming_version || "未知"}），点击下方按钮可确认覆盖安装。
              </p>
            ) : null}

            {error ? <p className="lux-error-copy" role="alert">{error}</p> : null}

            <div className="lux-admin-plugin-dialog-actions">
              <LuxButton tone="secondary" type="button" onClick={resetAndClose}>取消</LuxButton>
              <LuxButton tone="primary" type="submit" disabled={submitting || !uploadFile}>
                {submitting ? "安装中…" : uploadConflict ? "确认覆盖升级" : "校验并安装"}
              </LuxButton>
            </div>
          </form>
        )}
      </section>
    </div>,
    document.body,
  );
}
