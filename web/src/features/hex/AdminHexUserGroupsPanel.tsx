import UserListPage from "@/pages/UserList";
import { HexStage } from "./HexStage";

export function AdminHexUserGroupsPanel() {
  return (
    <HexStage variant="grouped">
      <UserListPage embedded defaultTab="groups" />
    </HexStage>
  );
}
