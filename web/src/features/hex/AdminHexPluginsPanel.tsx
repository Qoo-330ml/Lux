import PluginPackagesPanel from "@/pages/settings/PluginPackagesPanel";
import { HexStage } from "./HexStage";

export function AdminHexPluginsPanel() {
  return (
    <HexStage variant="grouped">
      <PluginPackagesPanel
        tabBar={
          <p className="text-[13px] text-muted-foreground">
            管理网盘驱动（115 / WebDAV / OpenList）与资源源二进制扩展包，支持上传或链接安装。
          </p>
        }
      />
    </HexStage>
  );
}
