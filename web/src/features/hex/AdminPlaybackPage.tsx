import EmbyHub from "@/pages/EmbyHub";
import { HexStage } from "./HexStage";

export function AdminPlaybackPage() {
  return (
    <div className="lux-admin-page">
      <header className="lux-admin-page-heading">
        <div>
          <h1>播放与直链</h1>
          <p>302 直链缓存、片头片尾标记、历史播放审计与多 IP 动态风控。</p>
        </div>
      </header>

      <HexStage variant="grouped">
        <EmbyHub unifiedLux />
      </HexStage>
    </div>
  );
}
