import ConfigPage from "@/pages/Config";
import { HexStage } from "./HexStage";

export function AdminHexSettingsPanel() {
  return (
    <HexStage variant="grouped">
      <ConfigPage section="system" />
    </HexStage>
  );
}
