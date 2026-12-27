import { Bell, Globe, Puzzle } from "lucide-react";
import { useSearchParams } from "react-router-dom";
import SettingsCenter, { type SettingsSectionId } from "@/pages/SettingsCenter";
import { HexStage } from "./HexStage";

function resolveHexSettingsSection(raw: string | null): SettingsSectionId {
  if (raw === "notify") return "notify";
  if (raw === "extensions" || raw === "hexpool") return "extensions";
  return "general";
}

export function AdminHexSettingsPanel() {
  const [searchParams, setSearchParams] = useSearchParams();
  const section = resolveHexSettingsSection(searchParams.get("section"));
  const initialOpenHexPool =
    searchParams.get("section") === "hexpool" || searchParams.get("hexpool") === "1";

  const selectSection = (next: SettingsSectionId) => {
    const nextParams = new URLSearchParams(searchParams);
    nextParams.set("tab", "cloud");
    nextParams.set("section", next);
    nextParams.delete("hexpool");
    if (next !== "extensions") {
      nextParams.delete("extTab");
    }
    setSearchParams(nextParams, { replace: true });
  };

  return (
    <div className="lux-admin-hex-settings-wrap">
      <div className="lux-admin-hex-switch" role="tablist" aria-label="云盘与扩展设置分区">
        <button
          type="button"
          role="tab"
          aria-selected={section === "general"}
          className={section === "general" ? "lux-admin-hex-switch-btn is-active" : "lux-admin-hex-switch-btn"}
          onClick={() => selectSection("general")}
        >
          <Globe size={14} aria-hidden="true" />
          <span>基础与 TMDB</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={section === "notify"}
          className={section === "notify" ? "lux-admin-hex-switch-btn is-active" : "lux-admin-hex-switch-btn"}
          onClick={() => selectSection("notify")}
        >
          <Bell size={14} aria-hidden="true" />
          <span>通知通道</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={section === "extensions"}
          className={section === "extensions" ? "lux-admin-hex-switch-btn is-active" : "lux-admin-hex-switch-btn"}
          onClick={() => selectSection("extensions")}
        >
          <Puzzle size={14} aria-hidden="true" />
          <span>订阅源与插件</span>
        </button>
      </div>

      <HexStage variant="grouped">
        <SettingsCenter
          forcedSection={section}
          embeddedInLux
          initialOpenHexPool={initialOpenHexPool}
        />
      </HexStage>
    </div>
  );
}
