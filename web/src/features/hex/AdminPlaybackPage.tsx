import EmbyHub from "@/pages/EmbyHub";
import { HexStage } from "./HexStage";

export function AdminPlaybackPage() {
  return (
    <div className="lux-admin-page">
      <header className="lux-admin-page-heading">
        <div>
          <h1>播放与直链</h1>
          <p>实时播放活跃审计、302 直链缓存、片头片尾标记与接入风控策略。</p>
        </div>
      </header>

      <HexStage variant="grouped">
        <EmbyHub unifiedLux />
      </HexStage>
    </div>
  );
}
