import { NavLink, useLocation } from "react-router-dom"
import type { LucideIcon } from "lucide-react"
import { cn } from "@/lib/utils"

export type DockNavItem = {
  to: string
  label: string
  shortLabel: string
  icon: LucideIcon
  end?: boolean
  mobilePrimary?: boolean
  matchPrefixes?: string[]
}

type MobileBottomDockProps = {
  items: DockNavItem[]
}

function isRouteActive(pathname: string, item: DockNavItem) {
  if (item.end && pathname === item.to) return true
  if (!item.end && (pathname === item.to || pathname.startsWith(`${item.to}/`))) return true
  if (item.matchPrefixes?.some(prefix => pathname === prefix || pathname.startsWith(`${prefix}/`))) {
    return true
  }
  return false
}

export default function MobileBottomDock({ items }: MobileBottomDockProps) {
  const location = useLocation()
  const primaryItems = items.filter(item => item.mobilePrimary).slice(0, 3)

  return (
    <nav
      aria-label="移动端主导航"
      data-glass-dock="mobile"
      className="hg-mobile-tabbar pb-safe fixed inset-x-0 bottom-0 z-50 lg:hidden"
    >
      <div
        className={cn(
          "mx-auto grid w-full max-w-[460px] px-2",
          primaryItems.length <= 2 ? "grid-cols-2" : "grid-cols-3"
        )}
      >
        {primaryItems.map(item => {
          const Icon = item.icon
          const active = isRouteActive(location.pathname, item)
          return (
            <NavLink
              key={item.to}
              to={item.to}
              end={item.end}
              data-active={active ? "true" : "false"}
              className="hg-mobile-tabbar-item"
              aria-label={item.label}
              aria-current={active ? "page" : undefined}
            >
              <Icon className="h-[21px] w-[21px]" strokeWidth={active ? 2.25 : 1.8} />
              <span>{item.shortLabel}</span>
            </NavLink>
          )
        })}
      </div>
    </nav>
  )
}
