import DiscoverHub from "@/pages/DiscoverHub";
import { HexStage } from "./HexStage";

export function AdminDiscoverPage() {
  return (
    <div className="lux-admin-page">
      <HexStage variant="grouped">
        <DiscoverHub embedded />
      </HexStage>
    </div>
  );
}
