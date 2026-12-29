import { useContext } from "react";
import { ToastProvider } from "@/components/ui/toast";
import { ToastContext } from "@/lib/toast";
import LogsPage, {
  type ActiveLogChannelId,
  type AuditChannelConfig,
  type HostLogExportConfig,
} from "@/pages/Logs";
import { HexStage } from "./HexStage";

export type AdminHexLogsPanelProps = {
  initialChannel?: ActiveLogChannelId;
  auditChannel?: AuditChannelConfig;
  hostLogExport?: HostLogExportConfig;
};

export function AdminHexLogsPanel({
  initialChannel,
  auditChannel,
  hostLogExport,
}: AdminHexLogsPanelProps) {
  const hasToastProvider = Boolean(useContext(ToastContext));
  const stage = (
    <HexStage variant="grouped">
      <LogsPage
        embedded
        initialChannel={initialChannel}
        auditChannel={auditChannel}
        hostLogExport={hostLogExport}
      />
    </HexStage>
  );

  return hasToastProvider ? stage : <ToastProvider>{stage}</ToastProvider>;
}
