import { useSearchParams } from "react-router-dom";
import UserListPage from "@/pages/UserList";
import { HexStage } from "./HexStage";

export function AdminHexUserGroupsPanel() {
  const [searchParams] = useSearchParams();
  const defaultTab = searchParams.get("subtab") === "users" ? "users" : "groups";
  return (
    <HexStage variant="grouped">
      <UserListPage embedded defaultTab={defaultTab} />
    </HexStage>
  );
}
