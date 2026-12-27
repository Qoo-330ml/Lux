import type { ReactNode } from "react"
import {
  ArrowDown,
  Check,
  ChevronDown,
  ChevronUp,
  Clock,
  Code2,
  Copy,
  FileText,
  Search,
  X,
} from "lucide-react"
import { cn } from "@/lib/utils"
import {
  formatEntryForCopy,
  formatFullTimestamp,
  formatRelativeTime,
  getCategoryStyle,
  normalizeLogLevel,
  splitHighlightSegments,
  type InlinePill,
  type LogEntry,
  type LogViewModel,
} from "../logsView"
import { levelVisuals, pillToneClass } from "./logVisuals"

export function HighlightText({ text, query }: { text: string; query: string }): ReactNode {
  if (!query.trim()) return text
  const segments = splitHighlightSegments(text, query)
  return segments.map((seg, i) =>
    seg.match ? (
      <mark key={i} className="rounded-sm bg-warning/30 px-0.5 text-foreground">
        {seg.text}
      </mark>
    ) : (
      <span key={i}>{seg.text}</span>
    ),
  )
}

export interface InspectorBodyProps {
  entry: LogEntry
  vm: LogViewModel
  rowKey: string
  search: string
  rawJsonOpen: boolean
  copiedKey: string | null
  hasPrev: boolean
  hasNext: boolean
  onPrev: () => void
  onNext: () => void
  onClose: () => void
  onToggleRawJson: () => void
  onSearchValue: (value: string) => void
  onCopy: (key: string, value: string) => void
}

export function EvidenceInspectorBody({
  entry,
  vm,
  rowKey,
  search,
  rawJsonOpen,
  copiedKey,
  hasPrev,
  hasNext,
  onPrev,
  onNext,
  onClose,
  onToggleRawJson,
  onSearchValue,
  onCopy,
}: InspectorBodyProps) {
  const levelKey = normalizeLogLevel(entry.level)
  const lv = levelVisuals[levelKey]
  const LevelIcon = lv.icon
  const cat = getCategoryStyle(entry.category)

  return (
    <div className="flex h-full min-h-0 flex-col">
      {/* 检视台顶栏 */}
      <div className="flex items-center justify-between gap-2 border-b border-border/70 px-4 py-3">
        <div className="flex min-w-0 items-center gap-1.5">
          <span
            className={cn(
              "inline-flex shrink-0 items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-medium",
              lv.badge,
            )}
          >
            <LevelIcon className="h-3 w-3" />
            {lv.label}
          </span>
          <span
            className={cn(
              "inline-flex shrink-0 items-center rounded-full border px-2 py-0.5 text-[11px] font-medium",
              cat.color,
            )}
          >
            {cat.label}
          </span>
          {vm.action && (
            <span className="truncate rounded-md bg-muted/80 px-1.5 py-0.5 font-mono text-[10.5px] text-muted-foreground">
              {vm.action}
            </span>
          )}
        </div>

        <div className="flex shrink-0 items-center gap-0.5">
          <button
            type="button"
            disabled={!hasPrev}
            onClick={onPrev}
            className="rounded-lg p-1.5 text-muted-foreground hover:bg-muted hover:text-foreground disabled:opacity-30 transition-colors"
            title="上一条 (↑)"
            aria-label="上一条日志"
          >
            <ChevronUp className="h-3.5 w-3.5" />
          </button>
          <button
            type="button"
            disabled={!hasNext}
            onClick={onNext}
            className="rounded-lg p-1.5 text-muted-foreground hover:bg-muted hover:text-foreground disabled:opacity-30 transition-colors"
            title="下一条 (↓)"
            aria-label="下一条日志"
          >
            <ChevronDown className="h-3.5 w-3.5" />
          </button>
          <button
            type="button"
            onClick={onClose}
            className="ml-1 rounded-lg p-1.5 text-muted-foreground hover:bg-muted hover:text-foreground transition-colors"
            title="关闭检视台 (Esc)"
            aria-label="关闭检视台"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      </div>

      {/* 检视台滚动内容 */}
      <div className="flex-1 overflow-y-auto px-4 py-3.5 space-y-3.5">
        {/* 叙事主卡片 */}
        <div className="rounded-2xl border border-border/75 bg-secondary/35 p-3.5 space-y-2.5">
          <div className="text-[13.5px] font-medium leading-relaxed whitespace-pre-wrap break-words text-foreground">
            <HighlightText text={vm.summary} query={search} />
          </div>

          <div className="flex flex-wrap items-center justify-between gap-2 border-t border-border/60 pt-2.5 text-[11px] text-muted-foreground">
            <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1 font-mono tabular-nums">
              <span className="inline-flex items-center gap-1">
                <Clock className="h-3 w-3 opacity-70" />
                {formatFullTimestamp(entry.time)}
              </span>
              <span className="opacity-75">· {formatRelativeTime(entry.time)}</span>
              {vm.duration && (
                <span className="rounded bg-card px-1.5 py-0.5 text-[10.5px] text-foreground/85 border border-border/60">
                  耗时 {vm.duration}
                </span>
              )}
              {typeof entry.id === "number" && <span className="opacity-60">#{entry.id}</span>}
            </div>

            <div className="flex items-center gap-1">
              {vm.hasRawMetadata && (
                <button
                  type="button"
                  onClick={onToggleRawJson}
                  className={cn(
                    "inline-flex items-center gap-1 rounded-lg px-2 py-1 text-[11px] transition-colors",
                    rawJsonOpen
                      ? "bg-primary/12 text-primary"
                      : "text-muted-foreground hover:bg-card hover:text-foreground",
                  )}
                >
                  <Code2 className="h-3 w-3" />
                  JSON
                </button>
              )}
              <button
                type="button"
                onClick={() => onCopy(`${rowKey}-full`, formatEntryForCopy(entry))}
                className="inline-flex items-center gap-1 rounded-lg bg-card border border-border/70 px-2 py-1 text-[11px] font-medium text-foreground hover:bg-muted transition-colors"
              >
                {copiedKey === `${rowKey}-full` ? (
                  <>
                    <Check className="h-3 w-3 text-success" />
                    已复制
                  </>
                ) : (
                  <>
                    <Copy className="h-3 w-3" />
                    复制叙事
                  </>
                )}
              </button>
            </div>
          </div>
        </div>

        {/* 关键指标瓷砖 */}
        {vm.metrics.length > 0 && (
          <div className="grid grid-cols-2 gap-2">
            {vm.metrics.map((m, mi) => (
              <div
                key={`${m.label}-${mi}`}
                className={cn(
                  "rounded-xl px-3 py-2 flex flex-col gap-0.5",
                  pillToneClass(m.tone as InlinePill["tone"]),
                )}
              >
                <span className="text-[10.5px] opacity-75">{m.label}</span>
                <span className="font-mono text-[13px] font-semibold tabular-nums truncate" title={m.value}>
                  {m.value}
                </span>
              </div>
            ))}
          </div>
        )}

        {/* 路径流向图 */}
        {vm.flow && (vm.flow.from || vm.flow.to) && (
          <div className="rounded-2xl border border-border/70 bg-card p-3 space-y-2">
            <div className="text-[11px] font-semibold text-muted-foreground">
              {vm.flow.label || "路径流向"}
            </div>
            <div className="space-y-1.5">
              {vm.flow.from && (
                <div className="flex items-start justify-between gap-2 rounded-xl border border-border/60 bg-secondary/35 px-2.5 py-2">
                  <div className="min-w-0 flex-1">
                    <div className="text-[10px] font-medium text-muted-foreground">来源</div>
                    <div className="mt-0.5 break-all font-mono text-[11.5px] text-foreground">
                      <HighlightText text={vm.flow.from} query={search} />
                    </div>
                  </div>
                  <div className="flex shrink-0 items-center gap-0.5">
                    <button
                      type="button"
                      onClick={() => onSearchValue(vm.flow!.from!)}
                      className="rounded-md p-1 text-muted-foreground hover:bg-muted hover:text-foreground"
                      title="按来源路径反查"
                    >
                      <Search className="h-3 w-3" />
                    </button>
                    <button
                      type="button"
                      onClick={() => onCopy(`${rowKey}-flow-from`, vm.flow!.from!)}
                      className="rounded-md p-1 text-muted-foreground hover:bg-muted hover:text-foreground"
                      title="复制来源路径"
                    >
                      {copiedKey === `${rowKey}-flow-from` ? (
                        <Check className="h-3 w-3 text-success" />
                      ) : (
                        <Copy className="h-3 w-3" />
                      )}
                    </button>
                  </div>
                </div>
              )}

              {vm.flow.from && vm.flow.to && (
                <div className="flex justify-center text-primary/70">
                  <ArrowDown className="h-3.5 w-3.5" />
                </div>
              )}

              {vm.flow.to && (
                <div className="flex items-start justify-between gap-2 rounded-xl border border-primary/25 bg-primary/[0.045] px-2.5 py-2">
                  <div className="min-w-0 flex-1">
                    <div className="text-[10px] font-medium text-primary/80">目标</div>
                    <div className="mt-0.5 break-all font-mono text-[11.5px] text-foreground">
                      <HighlightText text={vm.flow.to} query={search} />
                    </div>
                  </div>
                  <div className="flex shrink-0 items-center gap-0.5">
                    <button
                      type="button"
                      onClick={() => onSearchValue(vm.flow!.to!)}
                      className="rounded-md p-1 text-muted-foreground hover:bg-muted hover:text-foreground"
                      title="按目标路径反查"
                    >
                      <Search className="h-3 w-3" />
                    </button>
                    <button
                      type="button"
                      onClick={() => onCopy(`${rowKey}-flow-to`, vm.flow!.to!)}
                      className="rounded-md p-1 text-muted-foreground hover:bg-muted hover:text-foreground"
                      title="复制目标路径"
                    >
                      {copiedKey === `${rowKey}-flow-to` ? (
                        <Check className="h-3 w-3 text-success" />
                      ) : (
                        <Copy className="h-3 w-3" />
                      )}
                    </button>
                  </div>
                </div>
              )}
            </div>
          </div>
        )}

        {/* 分组证据链 */}
        {vm.evidence.length > 0 && (
          <div className="space-y-2.5">
            {vm.evidence.map((group, gi) => (
              <div
                key={`${group.title}-${gi}`}
                className="rounded-2xl border border-border/70 bg-card p-3 space-y-2"
              >
                <div className="text-[11px] font-semibold tracking-wide text-muted-foreground">
                  {group.title}
                </div>
                <div className="divide-y divide-border/50">
                  {group.items.map((item, ii) => {
                    const fKey = `${rowKey}-ev-${gi}-${ii}`
                    return (
                      <div key={fKey} className="flex items-start justify-between gap-2 py-1.5 first:pt-0 last:pb-0">
                        <div className="min-w-0 flex-1">
                          <div className="text-[10.5px] text-muted-foreground">{item.label}</div>
                          <div
                            className={cn(
                              "mt-0.5 break-all text-[12px] text-foreground",
                              item.mono && "font-mono text-[11.5px]",
                            )}
                          >
                            <HighlightText text={item.value} query={search} />
                          </div>
                        </div>
                        <div className="flex shrink-0 items-center gap-0.5 pt-1">
                          <button
                            type="button"
                            onClick={() => onSearchValue(item.value)}
                            className="rounded-md p-1 text-muted-foreground hover:bg-muted hover:text-foreground"
                            title={`按「${item.value}」反查相关日志`}
                          >
                            <Search className="h-3 w-3" />
                          </button>
                          <button
                            type="button"
                            onClick={() => onCopy(fKey, item.value)}
                            className="rounded-md p-1 text-muted-foreground hover:bg-muted hover:text-foreground"
                            title="复制值"
                          >
                            {copiedKey === fKey ? (
                              <Check className="h-3 w-3 text-success" />
                            ) : (
                              <Copy className="h-3 w-3" />
                            )}
                          </button>
                        </div>
                      </div>
                    )
                  })}
                </div>
              </div>
            ))}
          </div>
        )}

        {/* 文件级明细 */}
        {vm.files.length > 0 && (
          <div className="rounded-2xl border border-border/70 bg-card p-3 space-y-2">
            <div className="flex items-center justify-between text-[11px] font-semibold text-muted-foreground">
              <span className="inline-flex items-center gap-1.5">
                <FileText className="h-3.5 w-3.5" />
                涉及文件（{vm.files.length}
                {vm.totalFiles > vm.files.length ? ` / 共 ${vm.totalFiles} 项` : " 项"}）
              </span>
            </div>
            <div className="max-h-60 space-y-1.5 overflow-y-auto pr-0.5">
              {vm.files.map((file, fi) => {
                const fileKey = `${rowKey}-file-${fi}`
                const displayName = file.name || file.to || file.from || "未命名"
                return (
                  <div
                    key={fileKey}
                    className="rounded-xl border border-border/60 bg-secondary/30 px-2.5 py-2 space-y-1"
                  >
                    <div className="flex items-center justify-between gap-2">
                      <div className="flex min-w-0 items-center gap-1.5">
                        <span className="truncate font-mono text-[11.5px] font-medium text-foreground">
                          <HighlightText text={displayName} query={search} />
                        </span>
                        {file.size && (
                          <span className="shrink-0 rounded bg-card px-1.5 py-0 text-[10px] font-mono text-muted-foreground border border-border/50">
                            {file.size}
                          </span>
                        )}
                        {file.status && file.status !== "ok" && file.status !== "success" && (
                          <span className="shrink-0 rounded bg-destructive/12 px-1.5 py-0 text-[10px] font-mono text-destructive">
                            {file.status}
                          </span>
                        )}
                      </div>
                      <button
                        type="button"
                        onClick={() => onCopy(fileKey, file.to || file.from || displayName)}
                        className="shrink-0 rounded-md p-1 text-muted-foreground hover:bg-muted hover:text-foreground"
                        title="复制文件路径"
                      >
                        {copiedKey === fileKey ? (
                          <Check className="h-3 w-3 text-success" />
                        ) : (
                          <Copy className="h-3 w-3" />
                        )}
                      </button>
                    </div>
                    {(file.from || file.to) && (
                      <div className="break-all font-mono text-[10.5px] text-muted-foreground">
                        {file.from && <span>{file.from}</span>}
                        {file.from && file.to && <span className="mx-1 text-primary/70">➔</span>}
                        {file.to && <span>{file.to}</span>}
                      </div>
                    )}
                    {(file.file_id || file.pickcode || file.reason) && (
                      <div className="flex flex-wrap items-center gap-x-2.5 gap-y-0.5 break-all font-mono text-[10px] text-muted-foreground">
                        {file.file_id && <span className="break-all">FileID {file.file_id}</span>}
                        {file.pickcode && <span className="break-all">PickCode {file.pickcode}</span>}
                        {file.reason && <span className="break-all text-destructive">原因：{file.reason}</span>}
                      </div>
                    )}
                  </div>
                )
              })}
            </div>
          </div>
        )}

        {/* 历史旧格式字段兼容 */}
        {!vm.isHexlog && vm.legacyFields.length > 0 && (
          <div className="rounded-2xl border border-border/70 bg-card p-3 space-y-2">
            <div className="text-[11px] font-semibold text-muted-foreground">附加明细</div>
            <div className="divide-y divide-border/50">
              {vm.legacyFields.map((field, fi) => {
                const fKey = `${rowKey}-field-${fi}`
                return (
                  <div key={fKey} className="flex items-start justify-between gap-2 py-1.5 first:pt-0 last:pb-0">
                    <div className="min-w-0 flex-1">
                      <div className="text-[10.5px] text-muted-foreground">{field.label}</div>
                      <div className="mt-0.5 break-all font-mono text-[11.5px] text-foreground">
                        <HighlightText text={field.value} query={search} />
                      </div>
                    </div>
                    <div className="flex shrink-0 items-center gap-0.5 pt-1">
                      <button
                        type="button"
                        onClick={() => onSearchValue(field.value)}
                        className="rounded-md p-1 text-muted-foreground hover:bg-muted hover:text-foreground"
                        title={`按「${field.value}」反查`}
                      >
                        <Search className="h-3 w-3" />
                      </button>
                      <button
                        type="button"
                        onClick={() => onCopy(fKey, field.value)}
                        className="rounded-md p-1 text-muted-foreground hover:bg-muted hover:text-foreground"
                        title="复制字段值"
                      >
                        {copiedKey === fKey ? (
                          <Check className="h-3 w-3 text-success" />
                        ) : (
                          <Copy className="h-3 w-3" />
                        )}
                      </button>
                    </div>
                  </div>
                )
              })}
            </div>
          </div>
        )}

        {/* 原始结构化 JSON */}
        {vm.hasRawMetadata && (rawJsonOpen || !vm.isHexlog) && (
          <div className="space-y-1.5">
            <div className="text-[11px] font-semibold text-muted-foreground">原始结构化元数据</div>
            <pre className="max-h-60 overflow-auto rounded-2xl border border-border/70 bg-secondary/40 p-3 font-mono text-[11px] leading-relaxed text-foreground/90">
              {vm.rawMetadata}
            </pre>
          </div>
        )}
      </div>
    </div>
  )
}
