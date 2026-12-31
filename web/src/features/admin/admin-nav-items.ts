import {
  Activity,
  BellRing,
  BookOpen,
  Cloud,
  Compass,
  Database,
  FileClock,
  PackageOpen,
  Radio,
  Settings2,
  SlidersHorizontal,
  Users,
} from "lucide-react";

export const adminNav = [
  { to: "/admin", label: "仪表盘", icon: Activity, end: true },
  { to: "/admin/libraries", label: "媒体库", icon: Database },
  { to: "/admin/cloud", label: "云盘", icon: Cloud },
  { to: "/admin/sources", label: "订阅引擎", icon: SlidersHorizontal },
  { to: "/admin/discover", label: "订阅", icon: Compass },
  { to: "/admin/playback", label: "播放", icon: Radio },
  { to: "/admin/plugins", label: "插件库", icon: PackageOpen },
  { to: "/admin/notifications", label: "通知", icon: BellRing },
  { to: "/admin/users", label: "用户与权限", icon: Users },
  { to: "/admin/jobs", label: "任务与日志", icon: FileClock },
  { to: "/admin/settings", label: "服务器设置", icon: Settings2 },
  { to: "/admin/changelog", label: "更新日志", icon: BookOpen },
];
