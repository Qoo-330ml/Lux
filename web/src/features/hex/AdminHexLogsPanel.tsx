import LogsPage from "@/pages/Logs";
import { HexStage } from "./HexStage";

export function AdminHexLogsPanel() {
  return (
    <HexStage variant="grouped">
      <LogsPage embedded />
    </HexStage>
  );
}
