import {
  Activity,
  BarChart3,
  Bell,
  Blocks,
  Coins,
  CreditCard,
  Gift,
  Globe,
  KeyRound,
  Layers,
  LayoutGrid,
  Package,
  Puzzle,
  Receipt,
  Settings2,
  Shield,
  ShoppingBag,
  Sparkles,
  Store,
  Tag,
  Ticket,
  Users,
  Wallet,
  Zap,
  type LucideIcon,
} from "lucide-react";

const PLUGIN_MOUNT_ICON_MAP: Record<string, LucideIcon> = {
  activity: Activity,
  "bar-chart": BarChart3,
  bell: Bell,
  blocks: Blocks,
  coins: Coins,
  "credit-card": CreditCard,
  gift: Gift,
  globe: Globe,
  "key-round": KeyRound,
  layers: Layers,
  "layout-grid": LayoutGrid,
  package: Package,
  puzzle: Puzzle,
  receipt: Receipt,
  settings: Settings2,
  shield: Shield,
  "shopping-bag": ShoppingBag,
  sparkles: Sparkles,
  store: Store,
  tag: Tag,
  ticket: Ticket,
  users: Users,
  wallet: Wallet,
  zap: Zap,
};

/**
 * Resolves a manifest-declared `uiMounts[].icon` identifier to an allowlisted Lucide icon.
 * Unknown or missing identifiers safely fall back to `Puzzle`.
 */
export function resolvePluginMountIcon(iconName?: string | null): LucideIcon {
  const normalized = iconName?.trim().toLowerCase();
  if (!normalized) return Puzzle;
  return PLUGIN_MOUNT_ICON_MAP[normalized] ?? Puzzle;
}
