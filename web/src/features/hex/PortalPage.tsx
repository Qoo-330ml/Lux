import MyPortalPage from "@/pages/MyPortal";
import { HexStage } from "./HexStage";

export function PortalPage() {
  return (
    <HexStage variant="portal">
      <MyPortalPage embeddedInLuxShell />
    </HexStage>
  );
}
