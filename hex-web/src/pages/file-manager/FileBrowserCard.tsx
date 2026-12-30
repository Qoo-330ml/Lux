import { memo, useMemo, useState } from "react"
import {
  ChevronLeft,
  ChevronRight,
  ClipboardPaste,
  Copy,
  File,
  FileArchive,
  FileImage,
  FileText,
  FileVideo,
  Folder,
  FolderPlus,
  Home,
  Loader2,
  Move,
  Pencil,
  Sparkles,
  Trash2,
  X,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { EmptyState } from "@/components/ui/empty-state"
import { Pagination } from "@/components/ui/pagination"
import { Table, TableCell, TableHead, TableHeaderCell, TableRow, TableWrap } from "@/components/ui/table"
import { useIsDesktop } from "@/lib/useMediaQuery"
import {
  formatSize,
  parentPath,
  type ClipboardState,
  type FileSource,
  type ManagedFile,
} from "./fileManagerUtils"

const DEFAULT_PAGE_SIZE = 100
const PAGE_SIZE_OPTIONS = [50, 100, 200]

const VIDEO_EXTS = new Set(["mkv", "mp4", "mov", "avi", "wmv", "flv", "webm", "ts", "m2ts", "iso", "strm"])
const IMAGE_EXTS = new Set(["jpg", "jpeg", "png", "webp", "gif", "bmp", "svg", "avif"])
const TEXT_EXTS = new Set(["srt", "ass", "ssa", "vtt", "sub", "nfo", "txt", "md", "json", "xml", "yml", "yaml", "log"])
const ARCHIVE_EXTS = new Set(["zip", "rar", "7z", "tar", "gz", "bz2", "xz"])

function fileExtension(name: string): string {
  const dot = name.lastIndexOf(".")
  if (dot <= 0 || dot === name.length - 1) return ""
  return name.slice(dot + 1).toLowerCase()
}

function FileEntryIcon({ file, compact = false }: { file: ManagedFile; compact?: boolean }) {
  const boxSize = compact ? "h-7 w-7 rounded-lg" : "h-9 w-9 rounded-[10px]"
  const iconSize = compact ? "h-4 w-4" : "h-[18px] w-[18px]"

  if (file.is_dir) {
    return (
      <span
        aria-hidden="true"
        className={`flex ${boxSize} shrink-0 items-center justify-center bg-amber-500/14 text-amber-500 dark:bg-amber-400/14 dark:text-amber-400`}
      >
        <Folder className={iconSize} fill="currentColor" fillOpacity={0.18} strokeWidth={1.85} />
      </span>
    )
  }

  const ext = fileExtension(file.name)
  if (VIDEO_EXTS.has(ext)) {
    return (
      <span
        aria-hidden="true"
        className={`flex ${boxSize} shrink-0 items-center justify-center bg-sky-500/12 text-sky-500 dark:bg-sky-400/14 dark:text-sky-400`}
      >
        <FileVideo className={iconSize} strokeWidth={1.8} />
      </span>
    )
  }
  if (IMAGE_EXTS.has(ext)) {
    return (
      <span
        aria-hidden="true"
        className={`flex ${boxSize} shrink-0 items-center justify-center bg-violet-500/12 text-violet-500 dark:bg-violet-400/14 dark:text-violet-400`}
      >
        <FileImage className={iconSize} strokeWidth={1.8} />
      </span>
    )
  }
  if (ARCHIVE_EXTS.has(ext)) {
    return (
      <span
        aria-hidden="true"
        className={`flex ${boxSize} shrink-0 items-center justify-center bg-orange-500/12 text-orange-500 dark:bg-orange-400/14 dark:text-orange-400`}
      >
        <FileArchive className={iconSize} strokeWidth={1.8} />
      </span>
    )
  }
  if (TEXT_EXTS.has(ext)) {
    return (
      <span
        aria-hidden="true"
        className={`flex ${boxSize} shrink-0 items-center justify-center bg-secondary text-muted-foreground`}
      >
        <FileText className={iconSize} strokeWidth={1.8} />
      </span>
    )
  }
  return (
    <span
      aria-hidden="true"
      className={`flex ${boxSize} shrink-0 items-center justify-center bg-secondary text-muted-foreground`}
    >
      <File className={iconSize} strokeWidth={1.8} />
    </span>
  )
}

type FileRowProps = {
  file: ManagedFile
  isSelected: boolean
  isFirst?: boolean
  deferred?: boolean
  onNavigate: (nextPath: string) => void
  onToggleSelected: (file: ManagedFile) => void
}

const FileMobileRow = memo(function FileMobileRow({
  file,
  isSelected,
  isFirst = false,
  deferred = false,
  onNavigate,
  onToggleSelected,
}: FileRowProps) {
  return (
    <div
      role="listitem"
      data-selected={isSelected ? "true" : undefined}
      className={`relative flex items-center gap-2 px-4 py-2.5 transition-colors active:bg-[var(--color-surface-hover)]${
        isSelected ? " bg-[var(--color-surface-active)]" : ""
      }${deferred ? " hg-cv-row" : ""}`}
    >
      {!isFirst && (
        <span
          aria-hidden="true"
          className="pointer-events-none absolute inset-x-4 top-0 h-px bg-[var(--hg-hairline)]"
        />
      )}
      <label className="relative -ml-[11px] flex h-11 w-10 shrink-0 cursor-pointer items-center justify-center">
        <input
          type="checkbox"
          aria-label={`选择 ${file.name}`}
          checked={isSelected}
          onChange={() => onToggleSelected(file)}
        />
      </label>
      <button
        type="button"
        className="flex min-h-11 min-w-0 flex-1 items-center gap-3 text-left"
        onClick={() => (file.is_dir ? onNavigate(file.path) : onToggleSelected(file))}
      >
        <FileEntryIcon file={file} />
        <div className="min-w-0 flex-1">
          <div className="line-clamp-2 break-words text-[14px] font-medium leading-[1.35] tracking-[-0.01em] text-foreground">
            {file.name}
          </div>
          <div className="mt-0.5 flex flex-wrap items-center gap-x-1.5 text-[12px] leading-tight text-muted-foreground tabular-nums">
            <span>{file.is_dir ? "文件夹" : formatSize(file.size)}</span>
            {file.modified_at ? (
              <>
                <span className="opacity-45" aria-hidden="true">·</span>
                <span>{new Date(file.modified_at * 1000).toLocaleDateString()}</span>
              </>
            ) : null}
          </div>
        </div>
        {file.is_dir ? (
          <ChevronRight className="h-4 w-4 shrink-0 text-muted-foreground/45" aria-hidden="true" />
        ) : null}
      </button>
    </div>
  )
})

const FileDesktopRow = memo(function FileDesktopRow({
  file,
  isSelected,
  onNavigate,
  onToggleSelected,
}: FileRowProps) {
  return (
    <TableRow className={isSelected ? "bg-[var(--color-surface-active)]" : undefined}>
      <TableCell className="w-11">
        <input
          type="checkbox"
          aria-label={`选择 ${file.name}`}
          checked={isSelected}
          onChange={() => onToggleSelected(file)}
        />
      </TableCell>
      <TableCell>
        <button
          type="button"
          className="group flex max-w-full items-center gap-2.5 text-left transition-colors hover:text-primary"
          onClick={() => (file.is_dir ? onNavigate(file.path) : onToggleSelected(file))}
        >
          <FileEntryIcon file={file} compact />
          <span className="truncate font-medium">{file.name}</span>
          {file.is_dir ? (
            <ChevronRight
              className="h-3.5 w-3.5 shrink-0 text-muted-foreground/40 transition-transform group-hover:translate-x-0.5 group-hover:text-muted-foreground"
              aria-hidden="true"
            />
          ) : null}
        </button>
      </TableCell>
      <TableCell className="text-right text-xs text-muted-foreground tabular-nums">
        {file.is_dir ? "-" : formatSize(file.size)}
      </TableCell>
      <TableCell className="text-right text-xs text-muted-foreground tabular-nums">
        {file.modified_at ? new Date(file.modified_at * 1000).toLocaleString() : "-"}
      </TableCell>
    </TableRow>
  )
})

type FileBrowserCardProps = {
  source: FileSource
  path: string
  crumbs: Array<{ name: string; path: string }>
  cacheState: { cached: boolean; updatedAt?: string } | null
  clipboard: ClipboardState | null
  canPaste: boolean
  pasting: boolean
  loading: boolean
  files: ManagedFile[]
  selected: Set<string>
  selectedFiles: ManagedFile[]
  allSelected: boolean
  onNavigate: (nextPath: string) => void
  onMakeDir: () => void
  onPaste: () => void
  onClearClipboard: () => void
  onRename: () => void
  onTransfer: (operation: "move" | "copy") => void
  onOpenOrganizeDialog: () => void
  onRemove: () => void
  onClearSelection: () => void
  onToggleSelected: (file: ManagedFile) => void
  onToggleSelectAll: () => void
}

export const FileBrowserCard = memo(function FileBrowserCard({
  source,
  path,
  crumbs,
  cacheState,
  clipboard,
  canPaste,
  pasting,
  loading,
  files,
  selected,
  selectedFiles,
  allSelected,
  onNavigate,
  onMakeDir,
  onPaste,
  onClearClipboard,
  onRename,
  onTransfer,
  onOpenOrganizeDialog,
  onRemove,
  onClearSelection,
  onToggleSelected,
  onToggleSelectAll,
}: FileBrowserCardProps) {
  const isDesktop = useIsDesktop()
  const [pageState, setPageState] = useState<{ scope: string; page: number }>({ scope: `${source}:${path}`, page: 1 })
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE)

  const currentScope = `${source}:${path}`
  const totalPages = Math.max(1, Math.ceil(files.length / pageSize))
  const rawPage = pageState.scope === currentScope ? pageState.page : 1
  const currentPage = Math.min(rawPage, totalPages)

  const visibleFiles = useMemo(() => {
    if (files.length <= pageSize) return files
    const start = (currentPage - 1) * pageSize
    return files.slice(start, start + pageSize)
  }, [files, currentPage, pageSize])

  const handlePageChange = (nextPage: number) => {
    setPageState({ scope: currentScope, page: nextPage })
  }

  const handlePageSizeChange = (nextSize: number) => {
    setPageSize(nextSize)
    setPageState({ scope: currentScope, page: 1 })
  }

  const showPagination = !loading && files.length > PAGE_SIZE_OPTIONS[0]
  const showFooterBack = Boolean(path) && (isDesktop || loading || files.length === 0)

  return (
    <Card className="overflow-hidden bg-card">
      {/* Unified header bar: breadcrumb + cache status + actions */}
      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-2 border-b border-[var(--hg-hairline)] px-4 py-3">
        <nav
          aria-label="目录路径"
          className="no-scrollbar flex min-w-0 flex-1 items-center gap-0.5 overflow-x-auto whitespace-nowrap"
        >
          {crumbs.map((crumb, index) => {
            const isCurrent = index === crumbs.length - 1
            return (
              <div key={crumb.path || "root"} className="inline-flex shrink-0 items-center gap-0.5">
                {index > 0 && (
                  <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground/45" aria-hidden="true" />
                )}
                <button
                  type="button"
                  aria-current={isCurrent ? "page" : undefined}
                  className={`inline-flex min-h-7 shrink-0 items-center gap-1.5 rounded-lg px-2 py-1 text-[13px] transition-colors hover:bg-[var(--color-surface-hover)] ${
                    index === 0 ? "-ml-1.5" : ""
                  } ${
                    isCurrent ? "font-semibold text-foreground" : "text-muted-foreground hover:text-foreground"
                  }`}
                  onClick={() => onNavigate(crumb.path)}
                >
                  {index === 0 && <Home className="h-3.5 w-3.5 shrink-0 opacity-80" aria-hidden="true" />}
                  <span>{crumb.name}</span>
                </button>
              </div>
            )
          })}
        </nav>

        <div className="flex shrink-0 flex-wrap items-center justify-end gap-2">
          {source === "cloud" && cacheState && (
            <span
              className="text-[11.5px] text-muted-foreground tabular-nums"
              title={cacheState.updatedAt ? `缓存时间 ${new Date(cacheState.updatedAt).toLocaleString()}` : undefined}
            >
              {cacheState.cached ? "缓存" : "已刷新"}
              {cacheState.updatedAt
                ? ` · ${new Date(cacheState.updatedAt).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}`
                : ""}
            </span>
          )}
          <Button variant="outline" size="xs" onClick={onMakeDir}>
            <FolderPlus className="h-3.5 w-3.5" aria-hidden="true" />
            新建目录
          </Button>
          {clipboard && (
            <div className="inline-flex items-center gap-1">
              <Button variant="outline" size="xs" disabled={!canPaste || pasting} onClick={onPaste}>
                {pasting ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" aria-hidden="true" />
                ) : (
                  <ClipboardPaste className="h-3.5 w-3.5" aria-hidden="true" />
                )}
                粘贴 ({clipboard.files.length})
              </Button>
              <Button
                variant="ghost"
                size="icon-sm"
                className="h-7 w-7 text-muted-foreground"
                onClick={onClearClipboard}
                aria-label="清空剪贴板"
                title="清空剪贴板"
              >
                <X className="h-3.5 w-3.5" aria-hidden="true" />
              </Button>
            </div>
          )}
        </div>
      </div>

      {/* Flush selection action strip */}
      {selectedFiles.length > 0 && (
        <div className="flex flex-wrap items-center gap-2 border-b border-[var(--hg-hairline)] bg-[var(--color-surface-active)] px-4 py-2.5">
          <span className="text-xs font-semibold text-foreground tabular-nums">已选 {selectedFiles.length} 项</span>
          <div className="flex flex-wrap items-center gap-1.5">
            {selectedFiles.length === 1 && (
              <Button variant="outline" size="xs" onClick={onRename}>
                <Pencil className="h-3.5 w-3.5" aria-hidden="true" />
                重命名
              </Button>
            )}
            <Button variant="outline" size="xs" onClick={() => onTransfer("move")}>
              <Move className="h-3.5 w-3.5" aria-hidden="true" />
              移动
            </Button>
            <Button variant="outline" size="xs" onClick={() => onTransfer("copy")}>
              <Copy className="h-3.5 w-3.5" aria-hidden="true" />
              复制
            </Button>
            <Button variant="outline" size="xs" onClick={onOpenOrganizeDialog}>
              <Sparkles className="h-3.5 w-3.5" aria-hidden="true" />
              识别整理
            </Button>
            <Button variant="destructive" size="xs" onClick={onRemove}>
              <Trash2 className="h-3.5 w-3.5" aria-hidden="true" />
              删除
            </Button>
          </div>
          <Button variant="ghost" size="xs" className="ml-auto text-muted-foreground" onClick={onClearSelection}>
            取消选择
          </Button>
        </div>
      )}

      {/* Content area */}
      {loading ? (
        <div className="flex min-h-48 items-center justify-center px-4 text-sm text-muted-foreground">
          <Loader2 className="mr-2 h-4 w-4 animate-spin" aria-hidden="true" />
          读取中
        </div>
      ) : files.length === 0 ? (
        <EmptyState icon={<Folder />} title="当前目录为空" />
      ) : isDesktop ? (
        <TableWrap className="border-0">
          <Table>
            <TableHead>
              <TableRow>
                <TableHeaderCell className="w-11">
                  <input type="checkbox" aria-label="全选" checked={allSelected} onChange={onToggleSelectAll} />
                </TableHeaderCell>
                <TableHeaderCell className="text-left">名称</TableHeaderCell>
                <TableHeaderCell className="text-right">大小</TableHeaderCell>
                <TableHeaderCell className="text-right">修改时间</TableHeaderCell>
              </TableRow>
            </TableHead>
            <tbody>
              {visibleFiles.map(file => (
                <FileDesktopRow
                  key={`${file.id || ""}:${file.path}`}
                  file={file}
                  isSelected={selected.has(file.path)}
                  onNavigate={onNavigate}
                  onToggleSelected={onToggleSelected}
                />
              ))}
            </tbody>
          </Table>
        </TableWrap>
      ) : (
        <div>
          <div className="flex items-center justify-between gap-2 border-b border-[var(--hg-hairline)] px-4 py-1.5 text-[12px] text-muted-foreground">
            <label className="inline-flex min-h-8 -ml-[11px] cursor-pointer items-center gap-2.5 pl-[11px] pr-2 select-none">
              <input
                type="checkbox"
                aria-label="全选当前目录"
                checked={allSelected}
                onChange={onToggleSelectAll}
              />
              <span>{allSelected ? "取消全选" : "全选"}</span>
            </label>
            <div className="flex items-center gap-2 tabular-nums">
              {path && (
                <button
                  type="button"
                  onClick={() => onNavigate(parentPath(path))}
                  className="inline-flex min-h-7 items-center gap-0.5 rounded-full px-2 py-0.5 text-[12px] font-medium text-muted-foreground transition-colors hover:bg-[var(--color-surface-hover)] hover:text-foreground"
                >
                  <ChevronLeft className="h-3.5 w-3.5" aria-hidden="true" />
                  上级
                </button>
              )}
              <span>共 {files.length} 项</span>
            </div>
          </div>
          <div role="list" aria-label="目录内容">
            {visibleFiles.map((file, index) => (
              <FileMobileRow
                key={`${file.id || ""}:${file.path}`}
                file={file}
                isSelected={selected.has(file.path)}
                isFirst={index === 0}
                deferred={index >= 16}
                onNavigate={onNavigate}
                onToggleSelected={onToggleSelected}
              />
            ))}
          </div>
        </div>
      )}

      {/* Footer: pagination and/or back-to-parent */}
      {(showPagination || showFooterBack) && (
        <div className="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--hg-hairline)] px-4 py-2.5">
          {showFooterBack ? (
            <Button variant="ghost" size="xs" onClick={() => onNavigate(parentPath(path))}>
              <ChevronLeft className="h-3.5 w-3.5" aria-hidden="true" />
              返回上级
            </Button>
          ) : (
            <span />
          )}
          {showPagination && (
            <Pagination
              page={currentPage}
              totalPages={totalPages}
              totalItems={files.length}
              pageSize={pageSize}
              pageSizeOptions={PAGE_SIZE_OPTIONS}
              onPageChange={handlePageChange}
              onPageSizeChange={handlePageSizeChange}
            />
          )}
        </div>
      )}
    </Card>
  )
})
