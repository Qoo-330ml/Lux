import { useEffect, useMemo, useState } from "react"
import { Plus, RefreshCw, Search } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Badge } from "@/components/ui/badge"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import SourceIcon from "./SourceIcon"
import type { PTSiteCatalogItem } from "./types"

export function PTSiteCatalogModal({
  open,
  onOpenChange,
  sites,
  siteConfigDir,
  loading,
  onRefresh,
  onSelectSitePreset,
  onOpenPolicyDrawer,
  onOpenCustomAdapters,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  sites: PTSiteCatalogItem[]
  siteConfigDir: string
  loading: boolean
  onRefresh: () => void
  onSelectSitePreset: (site: PTSiteCatalogItem) => void
  onOpenPolicyDrawer?: () => void
  onOpenCustomAdapters?: () => void
}) {
  const [search, setSearch] = useState("")
  const [filterMode, setFilterMode] = useState<"all" | "unconfigured" | "configured">("all")

  useEffect(() => {
    if (!open) {
      setSearch("")
      setFilterMode("all")
    }
  }, [open])

  const configuredCount = useMemo(() => sites.filter(s => s.configured).length, [sites])

  const filteredSites = useMemo(() => {
    const q = search.trim().toLowerCase()
    return sites.filter(s => {
      if (filterMode === "configured" && !s.configured) return false
      if (filterMode === "unconfigured" && s.configured) return false
      if (!q) return true
      const hay = [s.id, s.name, s.base_url || "", ...(s.domains || [])].join(" ").toLowerCase()
      return hay.includes(q)
    })
  }, [sites, search, filterMode])

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-2xl">
        <DialogHeader>
          <DialogTitle>接入 PT 站点（内置站点库 · {configuredCount}/{sites.length} 已接入）</DialogTitle>
          <DialogDescription>
            内置主流中文 PT 站点域名、驱动与默认限流，点选即可快速接入；自定义站可放 YAML 至{" "}
            <code className="rounded bg-muted px-1">{siteConfigDir}</code>
          </DialogDescription>
        </DialogHeader>

        <div className="space-y-3 text-xs">
          <div className="flex flex-wrap items-center gap-2">
            <div className="relative min-w-[200px] flex-1">
              <Search className="pointer-events-none absolute left-2.5 top-2.5 h-3.5 w-3.5 text-muted-foreground" />
              <Input
                className="h-8 pl-8 text-xs"
                placeholder="搜索站点名称、ID 或域名（如 hdsky / mteam / audiences）..."
                value={search}
                onChange={e => setSearch(e.target.value)}
              />
            </div>
            <div className="flex items-center gap-1">
              {(["all", "unconfigured", "configured"] as const).map(mode => (
                <Button
                  key={mode}
                  type="button"
                  size="sm"
                  variant={filterMode === mode ? "default" : "outline"}
                  className="h-8 px-2.5 text-xs"
                  onClick={() => setFilterMode(mode)}
                >
                  {mode === "all" ? "全部" : mode === "configured" ? `已接入 (${configuredCount})` : "未接入"}
                </Button>
              ))}
              <Button
                type="button"
                variant="ghost"
                size="icon-sm"
                className="h-8 w-8"
                disabled={loading}
                onClick={onRefresh}
                title="刷新站点库"
              >
                <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
              </Button>
            </div>
          </div>

          <div className="max-h-[54vh] overflow-y-auto pr-1">
            {filteredSites.length === 0 ? (
              <p className="py-10 text-center text-muted-foreground">未找到匹配的 PT 站点预设</p>
            ) : (
              <div className="grid gap-2 sm:grid-cols-2">
                {filteredSites.map(site => {
                  const isApiKey = site.auth_type === "apikey" || site.driver === "mteam_api"
                  return (
                    <div
                      key={site.id}
                      className={`flex items-center justify-between gap-2.5 rounded-xl border px-3 py-2.5 transition-colors ${
                        site.configured
                          ? "border-emerald-500/30 bg-emerald-500/5"
                          : "border-border bg-card hover:border-primary/40 hover:bg-muted/30"
                      }`}
                    >
                      <div className="flex min-w-0 flex-1 items-center gap-2.5">
                        <SourceIcon
                          type="pt"
                          siteId={site.id}
                          baseUrl={site.base_url}
                          fallbackText={(site.id || site.name).replace(/[^a-zA-Z0-9]/g, "").slice(0, 2).toUpperCase() || "PT"}
                          size="sm"
                          lowPriority
                        />
                        <div className="min-w-0 flex-1">
                          <div className="flex items-center gap-1.5">
                            <span className="truncate font-semibold text-foreground" title={site.name}>
                              {site.name}
                            </span>
                            <Badge variant={isApiKey ? "warning" : "outline"} className="shrink-0 px-1.5 py-0 text-[10px]">
                              {isApiKey ? "API Key" : "Cookie"}
                            </Badge>
                            {site.hr_seed_hours ? (
                              <Badge variant="outline" className="shrink-0 px-1.5 py-0 text-[10px]">
                                H&amp;R {site.hr_seed_hours}h
                              </Badge>
                            ) : null}
                            {site.source === "custom" && (
                              <Badge variant="blue" className="shrink-0 px-1.5 py-0 text-[10px]">YAML</Badge>
                            )}
                          </div>
                          <p className="mt-0.5 truncate text-[11px] text-muted-foreground" title={site.base_url}>
                            {site.base_url || site.id}
                          </p>
                        </div>
                      </div>
                      <Button
                        type="button"
                        size="sm"
                        variant={site.configured ? "outline" : "default"}
                        className="h-7 shrink-0 px-2.5 text-xs"
                        onClick={() => {
                          onOpenChange(false)
                          onSelectSitePreset(site)
                        }}
                      >
                        {site.configured ? (
                          "编辑"
                        ) : (
                          <>
                            <Plus className="mr-1 h-3 w-3" />
                            接入
                          </>
                        )}
                      </Button>
                    </div>
                  )
                })}
              </div>
            )}
          </div>
        </div>

        <DialogFooter className="flex-wrap items-center justify-between gap-2 sm:justify-between">
          <div className="flex flex-wrap items-center gap-2">
            {onOpenPolicyDrawer && (
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="h-8 text-xs"
                onClick={() => {
                  onOpenChange(false)
                  onOpenPolicyDrawer()
                }}
              >
                CookieCloud / 找种策略
              </Button>
            )}
            {onOpenCustomAdapters && (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="h-8 text-xs"
                onClick={() => {
                  onOpenChange(false)
                  onOpenCustomAdapters()
                }}
              >
                自定义脚本适配
              </Button>
            )}
          </div>
          <Button variant="outline" onClick={() => onOpenChange(false)}>关闭</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
