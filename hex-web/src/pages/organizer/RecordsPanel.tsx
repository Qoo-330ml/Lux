/**
 * 「整理记录」卡片（表格、剧集分组展开、分页、提交失败记录、刷新）。
 *
 * 拆分自 `Organizer.tsx`：接管 expandedGroups / page / pageSize / failedRecordsSubmitting 四个 state、
 * toggleGroup / handlePageChange / handlePageSizeChange 三个函数、分页越界回夹的 effect，以及
 * submitFailedRecords（POST /api/organizer/failed-records/submit）。
 *
 * 与页面的交互：records 仍由页面持有（runTask、重新整理后都要刷新它），这里只按 props 渲染；
 * 刷新走 onRefresh（原 fetchRecords），重新整理入口走 onReorganize（原 openReorganize，
 * 整组时第二个参数仍是 row.records）；提示沿用页面的 showMsg。
 * 组件用 memo 包裹：切换任务卡片输入、弹窗开关不会再重渲染这张表。
 */
import { Fragment, memo, useEffect, useMemo, useState } from "react"
import { Badge } from "@/components/ui/badge"
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Pagination } from "@/components/ui/pagination"
import { Table, TableCell, TableHead, TableHeaderCell, TableRow, TableWrap } from "@/components/ui/table"
import { useIsDesktop } from "@/lib/useMediaQuery"
import { ChevronDown, ChevronRight, Loader2, RotateCcw } from "lucide-react"
import { episodeLabel, formatRecordTime, groupStatus, isRecordGroup, lastPathPart, normalizeTVGroupName, parentPath, toRecordRows } from "./recordUtils"
import type { OrganizerRecord } from "./types"

type RecordsPanelProps = {
  /** 整理记录（原页面 state records） */
  records: OrganizerRecord[]
  /** 是否正在拉取记录（原 recordsLoading） */
  recordsLoading: boolean
  /** 原 fetchRecords */
  onRefresh: () => void
  /** 原 openReorganize */
  onReorganize: (record: OrganizerRecord, batch?: OrganizerRecord[]) => void
}

const RecordsPanel = memo(function RecordsPanel({ records, recordsLoading, onRefresh, onReorganize }: RecordsPanelProps) {
  const isDesktop = useIsDesktop()
  const [expandedGroups, setExpandedGroups] = useState<Set<string>>(new Set())
  const [page, setPage] = useState(1)
  const [pageSize, setPageSize] = useState(10)
  const recordRows = useMemo(() => toRecordRows(records), [records])
  const visibleRecordRows = useMemo(() => {
    const start = (page - 1) * pageSize
    return recordRows.slice(start, start + pageSize)
  }, [page, pageSize, recordRows])

  useEffect(() => {
    const totalPages = Math.max(1, Math.ceil(recordRows.length / pageSize))
    if (page > totalPages) setPage(totalPages)
  }, [page, pageSize, recordRows.length])

  const handlePageChange = (newPage: number) => {
    setPage(newPage)
  }

  const handlePageSizeChange = (newSize: number) => {
    setPageSize(newSize)
    setPage(1)
  }

  const toggleGroup = (key: string) => {
    setExpandedGroups(prev => {
      const next = new Set(prev)
      if (next.has(key)) {
        next.delete(key)
      } else {
        next.add(key)
      }
      return next
    })
  }

  return (
    <Card className="bg-card">
      <CardHeader className="flex flex-row items-start justify-between gap-3 sm:items-center">
        <div className="min-w-0">
          <CardTitle className="text-base">整理记录</CardTitle>
          <p className="text-xs text-muted-foreground">列出自动识别、跳过和失败的结果，可对误识别条目手动重新整理</p>
        </div>
        <div className="flex shrink-0 items-center gap-2">
          <Button size="xs" variant="outline" onClick={() => onRefresh()} disabled={recordsLoading} className="bg-card hover:bg-[var(--color-surface-hover)]">
            {recordsLoading ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <RotateCcw className="mr-1.5 h-3.5 w-3.5" />}
            刷新
          </Button>
        </div>
      </CardHeader>
      <CardContent>
        {!isDesktop ? (
          <div className="divide-y divide-border overflow-hidden rounded-xl border border-border">
          {records.length === 0 ? (
            <div className="p-3">
              <EmptyState className="border-0 bg-transparent shadow-none" title="暂无整理记录" />
            </div>
          ) : visibleRecordRows.map(row => {
            if (isRecordGroup(row)) {
              const first = row.records[0]
              const status = groupStatus(row.records)
              const latest = row.records.reduce((max, record) => record.updated_at > max ? record.updated_at : max, first.updated_at)
              const episodes = row.records.map(episodeLabel).filter(Boolean)
              const expanded = expandedGroups.has(row.key)
              const groupTitle = first.tmdb_title || normalizeTVGroupName(first.original_name) || lastPathPart(parentPath(first.original_path)) || "未匹配"
              const targetDir = first.current_path || first.target_path ? parentPath(first.current_path || first.target_path) : ""
              const sourceDir = parentPath(first.original_path)
              return (
                <Fragment key={row.key}>
                  <div className="space-y-2 bg-muted/25 p-3 text-xs">
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex items-center gap-1.5">
                        <Badge variant={status === "success" ? "success" : status === "failed" ? "destructive" : "default"}>
                          {status}
                        </Badge>
                        <span className="text-[11px] text-muted-foreground">{formatRecordTime(latest)}</span>
                      </div>
                      <Button size="xs" variant="outline" onClick={() => onReorganize(first, row.records)} className="bg-card">
                        <RotateCcw className="mr-1 h-3 w-3" />
                        整部重整
                      </Button>
                    </div>
                    <button type="button" className="flex w-full items-center gap-1.5 text-left font-medium text-foreground" onClick={() => toggleGroup(row.key)}>
                      {expanded ? <ChevronDown className="h-3.5 w-3.5 shrink-0" /> : <ChevronRight className="h-3.5 w-3.5 shrink-0" />}
                      <span className="min-w-0 flex-1 break-words [overflow-wrap:anywhere]">剧集 · {groupTitle}{first.tmdb_year ? ` (${first.tmdb_year})` : ""}</span>
                    </button>
                    <div className="text-[11px] text-muted-foreground">
                      TMDB {first.tmdb_id || "-"} · 共 {row.records.length} 集{episodes.length > 0 ? ` · ${episodes.slice(0, 6).join("、")}${episodes.length > 6 ? "..." : ""}` : ""}
                    </div>
                    <div className="break-all text-[11px] text-muted-foreground">
                      {targetDir ? `目标：${targetDir}` : `来源：${sourceDir}`}
                    </div>
                  </div>
                  {expanded && row.records.map(record => (
                    <div key={record.id} className="space-y-1.5 bg-background/60 p-3 pl-5 text-xs">
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <div className="flex items-center gap-1.5">
                          <Badge variant={record.status === "success" ? "success" : record.status === "failed" ? "destructive" : "default"}>
                            {record.status}{record.manual_override ? " / 手动" : ""}
                          </Badge>
                          <span className="text-[11px] text-muted-foreground">{episodeLabel(record) || formatRecordTime(record.updated_at)}</span>
                        </div>
                        <Button size="xs" variant="outline" onClick={() => onReorganize(record)} className="bg-card">
                          <RotateCcw className="mr-1 h-3 w-3" />
                          重新整理
                        </Button>
                      </div>
                      <div className="break-all text-[11.5px] font-medium text-foreground">{record.original_name}</div>
                      <div className="break-all text-[11px] text-muted-foreground">→ {record.target_name || record.current_path || record.target_path || "-"}</div>
                    </div>
                  ))}
                </Fragment>
              )
            }
            const record = row
            return (
              <div key={record.id} className="space-y-1.5 p-3 text-xs">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex items-center gap-1.5">
                    <Badge variant={record.status === "success" ? "success" : record.status === "failed" ? "destructive" : "default"}>
                      {record.status}{record.manual_override ? " / 手动" : ""}
                    </Badge>
                    <span className="text-[11px] text-muted-foreground">{formatRecordTime(record.updated_at)}</span>
                  </div>
                  <Button size="xs" variant="outline" onClick={() => onReorganize(record)} className="bg-card">
                    <RotateCcw className="mr-1 h-3 w-3" />
                    重新整理
                  </Button>
                </div>
                <div className="break-words [overflow-wrap:anywhere] font-medium text-foreground">
                  {record.media_type === "tv" ? "剧集" : "电影"} · {record.tmdb_title || "未匹配"}{record.tmdb_year ? ` (${record.tmdb_year})` : ""}
                </div>
                <div className="text-[11px] text-muted-foreground">
                  TMDB {record.tmdb_id || "-"}{episodeLabel(record) ? ` · ${episodeLabel(record)}` : ""}
                </div>
                <div className="break-all text-[11px] text-muted-foreground">原：{record.original_name}</div>
                <div className="break-all text-[11px] text-foreground/85">目标：{record.target_name || record.current_path || record.target_path || "-"}</div>
              </div>
            )
          })}
          </div>
        ) : (
        <div>
        <TableWrap className="overflow-x-auto">
          <Table className="min-w-[980px]">
            <TableHead>
              <tr>
                <TableHeaderCell className="px-2 text-left">状态</TableHeaderCell>
                <TableHeaderCell className="px-2 text-left">识别结果</TableHeaderCell>
                <TableHeaderCell className="px-2 text-left">原始名称 → 目标位置</TableHeaderCell>
                <TableHeaderCell className="px-2 text-right">操作</TableHeaderCell>
              </tr>
            </TableHead>
            <tbody>
              {records.length === 0 ? (
                <tr>
                  <TableCell colSpan={4} className="p-3">
                    <EmptyState className="border-0 bg-transparent shadow-none" title="暂无整理记录" />
                  </TableCell>
                </tr>
              ) : visibleRecordRows.map(row => {
                if (isRecordGroup(row)) {
                  const first = row.records[0]
                  const status = groupStatus(row.records)
                  const latest = row.records.reduce((max, record) => record.updated_at > max ? record.updated_at : max, first.updated_at)
                  const episodes = row.records.map(episodeLabel).filter(Boolean)
                  const expanded = expandedGroups.has(row.key)
                  const groupTitle = first.tmdb_title || normalizeTVGroupName(first.original_name) || lastPathPart(parentPath(first.original_path)) || "未匹配"
                  const targetDir = first.current_path || first.target_path ? parentPath(first.current_path || first.target_path) : ""
                  const sourceDir = parentPath(first.original_path)
                  return (
                    <Fragment key={row.key}>
                      <TableRow className="bg-muted/30">
                        <TableCell className="px-2 py-3">
                          <Badge variant={status === "success" ? "success" : status === "failed" ? "destructive" : "default"}>
                            {status}
                          </Badge>
                          <div className="mt-1.5 text-[11px] leading-tight text-muted-foreground">
                            <div className="whitespace-nowrap" title={formatRecordTime(latest)}>{formatRecordTime(latest)}</div>
                          </div>
                        </TableCell>
                        <TableCell className="max-w-[240px] px-2 py-3">
                          <button type="button" className="flex max-w-full items-center gap-1 text-left" onClick={() => toggleGroup(row.key)}>
                            {expanded ? <ChevronDown className="h-3.5 w-3.5 shrink-0" /> : <ChevronRight className="h-3.5 w-3.5 shrink-0" />}
                            <span className="truncate">剧集 · {groupTitle}{first.tmdb_year ? ` (${first.tmdb_year})` : ""}</span>
                          </button>
                          <div className="truncate text-xs text-muted-foreground">
                            TMDB {first.tmdb_id || "-"} · {row.records.length} 集{episodes.length > 0 ? ` · ${episodes.slice(0, 6).join("、")}${episodes.length > 6 ? "..." : ""}` : ""}
                          </div>
                        </TableCell>
                        <TableCell className="max-w-[420px] overflow-hidden px-2 py-3">
                          <div className="truncate text-xs font-medium" title={episodes.join("、") || `${row.records.length} 集`}>
                            原始：共 {row.records.length} 集{episodes.length > 0 ? ` · ${episodes.slice(0, 8).join("、")}${episodes.length > 8 ? "..." : ""}` : ""}
                          </div>
                          <div className="truncate text-[11px] text-muted-foreground" title={targetDir || sourceDir}>
                            {targetDir ? `目标剧集目录：${targetDir}` : `来源目录：${sourceDir}`}
                          </div>
                        </TableCell>
                        <TableCell className="px-2 py-3 text-right">
                          <Button size="xs" variant="outline" onClick={() => onReorganize(first, row.records)} className="bg-card hover:bg-[var(--color-surface-hover)]">
                            <RotateCcw className="mr-2 h-3.5 w-3.5" />
                            整部重新整理
                          </Button>
                        </TableCell>
                      </TableRow>
                      {expanded && row.records.map(record => (
                        <TableRow key={record.id}>
                          <TableCell className="px-2 py-3">
                            <Badge variant={record.status === "success" ? "success" : record.status === "failed" ? "destructive" : "default"}>
                              {record.status}{record.manual_override ? " / 手动" : ""}
                            </Badge>
                            <div className="mt-1.5 text-[11px] leading-tight text-muted-foreground">
                              <div className="whitespace-nowrap" title={formatRecordTime(record.updated_at)}>{formatRecordTime(record.updated_at)}</div>
                            </div>
                          </TableCell>
                          <TableCell className="max-w-[200px] px-2 py-3 pl-7">
                            <div className="truncate">剧集 · {record.tmdb_title || "未匹配"}{record.tmdb_year ? ` (${record.tmdb_year})` : ""}</div>
                            <div className="truncate text-xs text-muted-foreground">TMDB {record.tmdb_id || "-"}{episodeLabel(record) ? ` · ${episodeLabel(record)}` : ""}</div>
                          </TableCell>
                          <TableCell className="max-w-[420px] overflow-hidden px-2 py-3">
                            <div className="truncate text-xs font-medium" title={record.original_name}>{record.original_name}</div>
                            <div className="truncate text-[11px] text-muted-foreground" title={record.original_path}>{record.original_path}</div>
                            <div className="flex items-center gap-1 py-1 text-muted-foreground/40">
                              <div className="h-px flex-1 bg-muted-foreground/20" />
                              <svg className="h-3 w-3" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                                <path d="M8 2v10M4 8l4 4 4-4" />
                              </svg>
                              <div className="h-px flex-1 bg-muted-foreground/20" />
                            </div>
                            <div className="truncate text-xs font-medium" title={record.target_name || "-"}>{record.target_name || "-"}</div>
                            <div className="truncate text-[11px] text-muted-foreground" title={record.current_path || record.target_path || "-"}>{record.current_path || record.target_path || "-"}</div>
                          </TableCell>
                          <TableCell className="px-2 py-3 text-right">
                            <Button size="xs" variant="outline" onClick={() => onReorganize(record)} className="bg-card hover:bg-[var(--color-surface-hover)]">
                              <RotateCcw className="mr-2 h-3.5 w-3.5" />
                              重新整理
                            </Button>
                          </TableCell>
                        </TableRow>
                      ))}
                    </Fragment>
                  )
                }
                const record = row
                return (
                  <TableRow key={record.id}>
                    <TableCell className="px-2 py-3">
                      <Badge variant={record.status === "success" ? "success" : record.status === "failed" ? "destructive" : "default"}>
                        {record.status}{record.manual_override ? " / 手动" : ""}
                      </Badge>
                      <div className="mt-1.5 text-[11px] leading-tight text-muted-foreground">
                        <div className="whitespace-nowrap" title={formatRecordTime(record.updated_at)}>{formatRecordTime(record.updated_at)}</div>
                      </div>
                    </TableCell>
                    <TableCell className="max-w-[200px] px-2 py-3">
                      <div className="truncate">{record.media_type === "tv" ? "剧集" : "电影"} · {record.tmdb_title || "未匹配"}{record.tmdb_year ? ` (${record.tmdb_year})` : ""}</div>
                      <div className="truncate text-xs text-muted-foreground">TMDB {record.tmdb_id || "-"}{episodeLabel(record) ? ` · ${episodeLabel(record)}` : ""}</div>
                    </TableCell>
                    <TableCell className="max-w-[420px] overflow-hidden px-2 py-3">
                            <div className="truncate text-xs font-medium" title={record.original_name}>{record.original_name}</div>
                            <div className="truncate text-[11px] text-muted-foreground" title={record.original_path}>{record.original_path}</div>
                            <div className="flex items-center gap-1 py-1 text-muted-foreground/40">
                              <div className="h-px flex-1 bg-muted-foreground/20" />
                              <svg className="h-3 w-3" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                                <path d="M8 2v10M4 8l4 4 4-4" />
                              </svg>
                              <div className="h-px flex-1 bg-muted-foreground/20" />
                            </div>
                            <div className="truncate text-xs font-medium" title={record.target_name || "-"}>{record.target_name || "-"}</div>
                            <div className="truncate text-[11px] text-muted-foreground" title={record.current_path || record.target_path || "-"}>{record.current_path || record.target_path || "-"}</div>
                          </TableCell>
                          <TableCell className="px-2 py-3 text-right">
                            <Button size="xs" variant="outline" onClick={() => onReorganize(record)} className="bg-card hover:bg-[var(--color-surface-hover)]">
                              <RotateCcw className="mr-2 h-3.5 w-3.5" />
                              重新整理
                            </Button>
                          </TableCell>
                  </TableRow>
                )
              })}
            </tbody>
          </Table>
        </TableWrap>
        </div>
        )}
        <Pagination
          page={page}
          totalPages={Math.ceil(recordRows.length / pageSize)}
          totalItems={recordRows.length}
          pageSize={pageSize}
          pageSizeOptions={[10, 25, 50]}
          onPageChange={handlePageChange}
          onPageSizeChange={handlePageSizeChange}
        />
      </CardContent>
    </Card>
  )
})

export default RecordsPanel
