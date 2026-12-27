import { useEffect, useRef, useState } from "react"
import {
  Bug,
  Maximize2,
  Minimize2,
  Pause,
  Play,
  RotateCcw,
  Search,
  SlidersHorizontal,
  X,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { cn } from "@/lib/utils"
import {
  getCategoryStyle,
  LOG_DOMAIN_CHANNELS,
  LOG_SEARCH_WINDOWS,
  type LogDomainChannelId,
} from "../logsView"
import type { LevelScope } from "./useLogsStream"

interface LogFilterHeaderProps {
  embedded?: boolean
  page: number
  paused: boolean
  debug115Enabled: boolean
  total: number
  fullscreen: boolean
  levelScope: LevelScope
  problemCount: number
  search: string
  searchDays: string
  hasActiveFilters: boolean
  channelId: LogDomainChannelId
  subCategory: string
  channelSubCategories: string[]
  onBackToLive: () => void
  onTogglePause: () => void
  onToggleFullscreen: () => void
  onOpenTools: () => void
  onChangeLevelScope: (next: LevelScope) => void
  onChangeSearch: (value: string) => void
  onChangeSearchDays: (days: string) => void
  onResetAllFilters: () => void
  onSelectChannel: (channel: LogDomainChannelId) => void
  onToggleSubCategory: (cat: string) => void
}

export default function LogFilterHeader({
  embedded = false,
  page,
  paused,
  debug115Enabled,
  total,
  fullscreen,
  levelScope,
  problemCount,
  search,
  searchDays,
  hasActiveFilters,
  channelId,
  subCategory,
  channelSubCategories,
  onBackToLive,
  onTogglePause,
  onToggleFullscreen,
  onOpenTools,
  onChangeLevelScope,
  onChangeSearch,
  onChangeSearchDays,
  onResetAllFilters,
  onSelectChannel,
  onToggleSubCategory,
}: LogFilterHeaderProps) {
  const [searchInput, setSearchInput] = useState(search)
  const searchTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)

  useEffect(() => {
    setSearchInput(search)
  }, [search])

  useEffect(() => {
    return () => {
      if (searchTimerRef.current) clearTimeout(searchTimerRef.current)
    }
  }, [])

  const handleSearchInputChange = (value: string) => {
    setSearchInput(value)
    if (searchTimerRef.current) clearTimeout(searchTimerRef.current)
    searchTimerRef.current = setTimeout(() => {
      onChangeSearch(value.trim())
    }, 250)
  }

  const handleClearSearch = () => {
    if (searchTimerRef.current) clearTimeout(searchTimerRef.current)
    setSearchInput("")
    onChangeSearch("")
  }

  const handleReset = () => {
    if (searchTimerRef.current) clearTimeout(searchTimerRef.current)
    setSearchInput("")
    onResetAllFilters()
  }
  return (
    <>
      {/* 顶栏：Apple 编辑部大标题与克制操作栏 */}
      <div className="flex flex-wrap items-center justify-between gap-2.5">
        <div className="flex min-w-0 flex-wrap items-center gap-2.5">
          {(!embedded || fullscreen) && (
            <h1 className="hg-page-title">
              系统日志
            </h1>
          )}

          {page > 1 ? (
            <button
              type="button"
              onClick={onBackToLive}
              className="inline-flex items-center gap-1.5 rounded-full border border-border bg-card px-2.5 py-0.5 text-[11px] font-medium text-muted-foreground transition-colors hover:text-foreground"
              title="返回第 1 页并恢复实时追踪"
            >
              <span className="h-1.5 w-1.5 rounded-full bg-muted-foreground" />
              历史第 {page} 页 · 回实时
            </button>
          ) : paused ? (
            <button
              type="button"
              onClick={onTogglePause}
              className="inline-flex items-center gap-1.5 rounded-full border border-warning/30 bg-warning/10 px-2.5 py-0.5 text-[11px] font-medium text-warning transition-colors hover:bg-warning/15"
              title="点击恢复实时更新"
            >
              <span className="h-1.5 w-1.5 rounded-full bg-warning" />
              已暂停
            </button>
          ) : (
            <span className="inline-flex items-center gap-1.5 rounded-full border border-success/30 bg-success/10 px-2.5 py-0.5 text-[11px] font-medium text-success">
              <span className="h-1.5 w-1.5 animate-pulse rounded-full bg-success" />
              实时流
            </span>
          )}

          {debug115Enabled && (
            <button
              type="button"
              onClick={onOpenTools}
              className="inline-flex items-center gap-1 rounded-full border border-warning/35 bg-warning/12 px-2 py-0.5 text-[11px] font-medium text-warning transition-colors hover:bg-warning/18"
              title="115 详细调试已开启，点击管理"
            >
              <Bug className="h-3 w-3" />
              115 调试中
            </button>
          )}

          <span className="hidden text-xs text-muted-foreground tabular-nums sm:inline">
            共 {total.toLocaleString()} 条
          </span>
        </div>

        <div className="flex items-center gap-1.5">
          <Button
            variant="secondary"
            size="xs"
            className={cn("rounded-full", paused && "bg-primary/14 text-primary hover:bg-primary/20")}
            onClick={onTogglePause}
          >
            {paused ? (
              <>
                <Play className="mr-1.5 h-3.5 w-3.5" />
                继续
              </>
            ) : (
              <>
                <Pause className="mr-1.5 h-3.5 w-3.5" />
                暂停
              </>
            )}
          </Button>

          <Button
            variant="secondary"
            size="xs"
            className="rounded-full"
            onClick={onToggleFullscreen}
            title={fullscreen ? "退出全屏 (Esc)" : "全屏专注"}
            aria-label={fullscreen ? "退出全屏" : "全屏专注"}
          >
            {fullscreen ? <Minimize2 className="h-3.5 w-3.5" /> : <Maximize2 className="h-3.5 w-3.5" />}
          </Button>

          <Button
            variant="secondary"
            size="xs"
            className={cn("rounded-full", debug115Enabled && "bg-warning/15 text-warning hover:bg-warning/20")}
            onClick={onOpenTools}
            title="导出日志、视图偏好、115 调试与清理"
          >
            <SlidersHorizontal className="mr-1.5 h-3.5 w-3.5" />
            <span className="hidden sm:inline">工具与导出</span>
          </Button>
        </div>
      </div>

      {/* 聚焦控制面：状态分段 + 搜索 + 领域频道 */}
      <div className="hg-inset-group space-y-2.5 p-3 sm:p-3.5">
        <div className="flex flex-wrap items-center gap-2">
          <div className="max-w-full overflow-x-auto no-scrollbar">
            <SegmentedControl<LevelScope>
              value={levelScope}
              onChange={onChangeLevelScope}
              className="w-fit"
              options={[
                { value: "", label: "全部" },
                {
                  value: "warn,error",
                  label: (
                    <span className="inline-flex items-center gap-1.5">
                      <span>异常</span>
                      {problemCount > 0 && (
                        <span className="rounded-full bg-destructive/15 px-1.5 py-0 font-mono text-[10px] font-semibold text-destructive tabular-nums">
                          {problemCount > 999 ? "999+" : problemCount}
                        </span>
                      )}
                    </span>
                  ),
                },
                { value: "success", label: "完成" },
                { value: "info", label: "动态" },
              ]}
            />
          </div>

          <div className="flex w-full min-w-0 items-center gap-2 sm:w-auto sm:flex-1">
            <div className="relative min-w-0 flex-1">
              <Search className="pointer-events-none absolute top-1/2 left-2.5 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
              <Input
                placeholder="搜索叙事内容、文件名、路径、用户、IP..."
                value={searchInput}
                onChange={e => handleSearchInputChange(e.target.value)}
                className="h-9 pr-8 pl-8 text-xs sm:h-8"
              />
              {searchInput && (
                <button
                  type="button"
                  onClick={handleClearSearch}
                  className="absolute top-1/2 right-2 -translate-y-1/2 rounded p-0.5 text-muted-foreground hover:text-foreground"
                  aria-label="清除搜索"
                >
                  <X className="h-3.5 w-3.5" />
                </button>
              )}
            </div>

            {Boolean(searchInput.trim() || search) && (
              <Select value={searchDays} onValueChange={onChangeSearchDays}>
                <SelectTrigger
                  className="h-9 w-[96px] shrink-0 text-xs sm:h-8"
                  title="搜索时间范围"
                  aria-label="搜索时间范围"
                >
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {LOG_SEARCH_WINDOWS.map(opt => (
                    <SelectItem key={opt.value} value={opt.value}>
                      {opt.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            )}
          </div>

          {hasActiveFilters && (
            <Button
              variant="ghost"
              size="xs"
              onClick={handleReset}
              className="text-xs text-muted-foreground"
            >
              <RotateCcw className="mr-1 h-3 w-3" />
              重置
            </Button>
          )}
        </div>

        {/* 领域频道切换 + 子分类微钻取 */}
        <div className="flex flex-wrap items-center gap-1.5">
          <div className="no-scrollbar flex max-w-full items-center gap-1 overflow-x-auto">
            {LOG_DOMAIN_CHANNELS.map(ch => {
              const active = channelId === ch.id && !subCategory
              const inChannel = channelId === ch.id
              return (
                <button
                  key={ch.id}
                  type="button"
                  onClick={() => onSelectChannel(ch.id)}
                  className={cn(
                    "inline-flex h-7 shrink-0 cursor-pointer items-center rounded-full px-3 text-[12px] font-medium transition-colors",
                    active
                      ? "bg-primary text-primary-foreground"
                      : inChannel
                        ? "border border-primary/25 bg-primary/10 text-primary"
                        : "bg-secondary/80 text-muted-foreground hover:bg-secondary hover:text-foreground",
                  )}
                >
                  {ch.label}
                </button>
              )
            })}
          </div>

          {channelSubCategories.length > 0 && (
            <>
              <div className="mx-1 hidden h-4 w-px bg-border sm:block" />
              <div className="no-scrollbar flex max-w-full min-w-0 items-center gap-1 overflow-x-auto">
                {channelSubCategories.map(cat => {
                  const style = getCategoryStyle(cat)
                  const active = subCategory === cat
                  return (
                    <button
                      key={cat}
                      type="button"
                      onClick={() => onToggleSubCategory(cat)}
                      className={cn(
                        "inline-flex h-6 shrink-0 cursor-pointer items-center rounded-md border px-2 text-[11px] font-medium transition-colors",
                        active
                          ? style.color
                          : "border-transparent bg-muted/50 text-muted-foreground hover:bg-muted hover:text-foreground",
                      )}
                    >
                      {style.label}
                    </button>
                  )
                })}
              </div>
            </>
          )}
        </div>
      </div>
    </>
  )
}
