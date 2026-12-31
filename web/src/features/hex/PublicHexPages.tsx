import { Navigate, useLocation } from "react-router-dom";
import EmbyInviteRegisterPage from "@/pages/EmbyInviteRegister";
import { hexRoute } from "@/lib/utils";
import { HexBridgeProvider } from "./HexBridgeProvider";
import { HexStage } from "./HexStage";

export function PublicInvitePage() {
  return (
    <HexBridgeProvider>
      <HexStage variant="plain">
        <EmbyInviteRegisterPage />
      </HexStage>
    </HexBridgeProvider>
  );
}

export function HexLegacyRedirect() {
  const location = useLocation();
  const stripped = location.pathname.replace(/^\/hex(?=\/|$)/i, "") || "/";
  const target = hexRoute(`${stripped}${location.search}`);
  return <Navigate to={target} replace />;
}
