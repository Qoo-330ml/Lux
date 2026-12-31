import "./plugin-mounts.css";
import { useQuery } from "@tanstack/react-query";
import { useLocation, useParams } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { PluginUiFrame } from "./PluginUiFrame";

export function AdminPluginMountPage() {
  const { pluginId = "", mountId = "" } = useParams();
  const location = useLocation();
  const mountsQuery = useQuery({
    queryKey: queryKeys.adminPluginUiMounts,
    queryFn: () => api.adminPluginUiMounts(),
    staleTime: 30_000,
    retry: false,
  });

  if (mountsQuery.isPending) {
    return (
      <div className="lux-admin-page">
        <div className="lux-plugin-mount-empty" role="status">正在加载插件页面…</div>
      </div>
    );
  }

  const mount = (mountsQuery.data?.mounts ?? []).find(
    (entry) =>
      entry.pluginId === pluginId
      && entry.mountId === mountId
      && entry.placement === "admin_nav",
  );

  if (!mount) {
    return (
      <div className="lux-admin-page">
        <div className="lux-plugin-mount-empty" role="status">
          <h2>插件页面不可用</h2>
          <p>对应插件可能尚未安装、已被禁用，或未声明该管理控制台入口。</p>
        </div>
      </div>
    );
  }

  return (
    <div className="lux-admin-page">
      <PluginUiFrame mount={mount} extraSearch={location.search} />
    </div>
  );
}

export function UserPluginMountPage() {
  const { pluginId = "", mountId = "" } = useParams();
  const location = useLocation();
  const mountsQuery = useQuery({
    queryKey: queryKeys.userPluginUiMounts,
    queryFn: () => api.userPluginUiMounts(),
    staleTime: 30_000,
    retry: false,
  });

  if (mountsQuery.isPending) {
    return (
      <div className="lux-admin-page">
        <div className="lux-plugin-mount-empty" role="status">正在加载扩展页面…</div>
      </div>
    );
  }

  const mount = (mountsQuery.data?.mounts ?? []).find(
    (entry) =>
      entry.pluginId === pluginId
      && entry.mountId === mountId
      && entry.placement === "user_portal_nav",
  );

  if (!mount) {
    return (
      <div className="lux-admin-page">
        <div className="lux-plugin-mount-empty" role="status">
          <h2>扩展页面不可用</h2>
          <p>该服务插件当前未启用或未提供此入口。</p>
        </div>
      </div>
    );
  }

  return (
    <div className="lux-admin-page">
      <PluginUiFrame mount={mount} extraSearch={location.search} />
    </div>
  );
}

export function PublicPluginMountPage() {
  const { pluginId = "", slug = "", "*": wildcardPath = "" } = useParams();
  const location = useLocation();
  const mountsQuery = useQuery({
    queryKey: queryKeys.publicPluginUiMounts,
    queryFn: () => api.publicPluginUiMounts(),
    staleTime: 30_000,
    retry: false,
  });

  if (mountsQuery.isPending) {
    return (
      <main className="lux-state-screen" role="status">
        <p>正在打开页面…</p>
      </main>
    );
  }

  const mount = (mountsQuery.data?.mounts ?? []).find(
    (entry) =>
      entry.pluginId === pluginId
      && entry.placement === "public_page"
      && (entry.publicSlug === slug || entry.mountId === slug),
  );

  if (!mount) {
    return (
      <main className="lux-state-screen" role="status">
        <h1>页面不可用</h1>
        <p>对应公开扩展页面未启用或不存在。</p>
      </main>
    );
  }

  return (
    <PluginUiFrame
      mount={mount}
      subPath={wildcardPath || undefined}
      extraSearch={location.search}
      publicMode
    />
  );
}
