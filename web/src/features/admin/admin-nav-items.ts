import {
  Activity,
  BellRing,
  BookOpen,
  Cpu,
  Database,
  FileClock,
  PackageOpen,
  Settings2,
  Users,
} from "lucide-react";

export const adminNav = [
  { to: "/admin", label: "仪表盘", icon: Activity, end: true },
  { to: "/admin/libraries", label: "媒体库", icon: Database },
  { to: "/admin/plugins", label: "插件库", icon: PackageOpen },
  { to: "/admin/notifications", label: "通知", icon: BellRing },
  { to: "/admin/users", label: "用户与权限", icon: Users },
  { to: "/admin/jobs", label: "任务与日志", icon: FileClock },
  { to: "/admin/settings", label: "服务器设置", icon: Settings2 },
  { to: "/admin/transcoding", label: "转码", icon: Cpu },
  { to: "/admin/changelog", label: "更新日志", icon: BookOpen },
];
