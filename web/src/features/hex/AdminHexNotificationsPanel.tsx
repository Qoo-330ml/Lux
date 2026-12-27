import ConfigPage from "@/pages/Config";
import { HexStage } from "./HexStage";

export function AdminHexNotificationsPanel() {
  return (
    <HexStage variant="grouped">
      <ConfigPage section="notification" />
    </HexStage>
  );
}
