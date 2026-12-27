import { memo, useMemo, useState } from "react"
import {
  ChevronRight,
  ClipboardPaste,
  Copy,
  File,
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
import { Card, CardContent } from "@/components/ui/card"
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

type FileRowProps = {
  file: ManagedFile
  isSelected: boolean
  deferred?: boolean
  onNavigate: (nextPath: string) => void
  onToggleSelected: (file: ManagedFile) => void
}

const FileMobileRow = memo(function FileMobileRow({
  file,
  isSelected,
  deferred = false,
  onNavigate,
  onToggleSelected,
}: FileRowProps) {
  return (
    <div className={`flex items-center gap-2.5 px-3 py-2.5 active:bg-[var(--color-surface-hover)]${deferred ? " hg-cv-row" : ""}`}>
      <label className="flex h-8 w-6 shrink-0 items-center justify-center">
        <input
          type="checkbox"
          className="h-4 w-4"
          checked={isSelected}
          onChange={() => onToggleSelected(file)}
        />
      </label>
      <button
        type="button"
        className="flex min-w-0 flex-1 items-center gap-2.5 text-left"
        onClick={() => (file.is_dir ? onNavigate(file.path) : onToggleSelected(file))}
      >
        {file.is_dir ? (
          <Folder className="h-5 w-5 shrink-0 text-amber-500" />
        ) : (
          <File className="h-5 w-5 shrink-0 text-muted-foreground" />
        )}
        <div className="min-w-0 flex-1">
          <div className="break-all line-clamp-2 text-[13.5px] font-medium leading-snug text-foreground">
            {file.name}
          </div>
          <div className="mt-0.5 flex flex-wrap items-center gap-x-2 text-[11px] text-muted-foreground tabular-nums">
            <span>{file.is_dir ? "文件夹" : formatSize(file.size)}</span>
            {file.modified_at ? <span>· {new Date(file.modified_at * 1000).toLocaleDateString()}</span> : null}
          </div>
        </div>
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
    <TableRow>
      <TableCell>
        <input type="checkbox" checked={isSelected} onChange={() => onToggleSelected(file)} />
      </TableCell>
      <TableCell>
        <button
          className="flex max-w-full items-center gap-2 text-left hover:text-primary"
          onClick={() => (file.is_dir ? onNavigate(file.path) : onToggleSelected(file))}
        >
          {file.is_dir ? (
            <Folder className="h-4 w-4 shrink-0 text-amber-500" />
          ) : (
            <File className="h-4 w-4 shrink-0 text-muted-foreground" />
          )}
          <span className="truncate">{file.name}</span>
        </button>
      </TableCell>
      <TableCell className="text-right text-xs text-muted-foreground">{file.is_dir ? "-" : formatSize(file.size)}</TableCell>
      <TableCell className="text-right text-xs text-muted-foreground">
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

  return (
    <Card className="bg-card">
      <CardContent className="space-y-3 pt-4 sm:pt-5">
        <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
          <div className="no-scrollbar flex w-full min-w-0 items-center gap-1 overflow-x-auto whitespace-nowrap sm:w-auto sm:flex-1">
            <Button variant="ghost" size="icon-sm" className="shrink-0" onClick={() => onNavigate("")} title="根目录">
              <Home className="h-3.5 w-3.5" />
            </Button>
            {crumbs.map((crumb, index) => (
              <button
                key={crumb.path || "root"}
                className="inline-flex shrink-0 items-center gap-1 rounded-md px-1.5 py-1 text-xs text-muted-foreground hover:bg-accent"
                onClick={() => onNavigate(crumb.path)}
              >
                {index > 0 && <ChevronRight className="h-3 w-3" />}
                {crumb.name}
              </button>
            ))}
          </div>
          <div className="flex flex-wrap shrink-0 items-center justify-end gap-2">
            {source === "cloud" && cacheState && (
              <span
                className="text-[11px] text-muted-foreground tabular-nums"
                title={cacheState.updatedAt ? `缓存时间 ${new Date(cacheState.updatedAt).toLocaleString()}` : undefined}
              >
                {cacheState.cached ? "缓存" : "已刷新"}
                {cacheState.updatedAt
                  ? ` · ${new Date(cacheState.updatedAt).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}`
                  : ""}
              </span>
            )}
            <Button variant="outline" size="xs" onClick={onMakeDir} className="bg-card hover:bg-[var(--color-surface-hover)]">
              <FolderPlus className="h-3.5 w-3.5" />
              新建目录
            </Button>
            {clipboard && (
              <div className="inline-flex items-center gap-1">
                <Button
                  variant="outline"
                  size="xs"
                  disabled={!canPaste || pasting}
                  onClick={onPaste}
                  className="bg-card hover:bg-[var(--color-surface-hover)]"
                >
                  {pasting ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <ClipboardPaste className="h-3.5 w-3.5" />}
                  粘贴 ({clipboard.files.length})
                </Button>
                <Button variant="ghost" size="icon-sm" className="h-7 w-7 text-muted-foreground" onClick={onClearClipboard} title="清空剪贴板">
                  <X className="h-3.5 w-3.5" />
                </Button>
              </div>
            )}
          </div>
        </div>

        {selectedFiles.length > 0 && (
          <div className="flex flex-wrap items-center gap-2 rounded-xl border border-primary/25 bg-primary/5 px-3 py-2">
            <span className="text-xs font-medium text-foreground">已选 {selectedFiles.length} 项</span>
            <div className="flex flex-wrap items-center gap-1.5">
              {selectedFiles.length === 1 && (
                <Button variant="outline" size="xs" onClick={onRename} className="bg-card hover:bg-[var(--color-surface-hover)]">
                  <Pencil className="h-3.5 w-3.5" />
                  重命名
                </Button>
              )}
              <Button variant="outline" size="xs" onClick={() => onTransfer("move")} className="bg-card hover:bg-[var(--color-surface-hover)]">
                <Move className="h-3.5 w-3.5" />
                移动
              </Button>
              <Button variant="outline" size="xs" onClick={() => onTransfer("copy")} className="bg-card hover:bg-[var(--color-surface-hover)]">
                <Copy className="h-3.5 w-3.5" />
                复制
              </Button>
              <Button variant="outline" size="xs" onClick={onOpenOrganizeDialog} className="bg-card hover:bg-[var(--color-surface-hover)]">
                <Sparkles className="h-3.5 w-3.5" />
                识别整理
              </Button>
              <Button variant="destructive" size="xs" onClick={onRemove}>
                <Trash2 className="h-3.5 w-3.5" />
                删除
              </Button>
            </div>
            <Button variant="ghost" size="xs" className="ml-auto text-muted-foreground" onClick={onClearSelection}>
              取消选择
            </Button>
          </div>
        )}

        {loading ? (
          <div className="flex min-h-48 items-center justify-center text-sm text-muted-foreground">
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
            读取中
          </div>
        ) : files.length === 0 ? (
          <EmptyState icon={<Folder />} title="当前目录为空" />
        ) : (
          <>
            {isDesktop ? (
              <TableWrap>
                <Table>
                  <TableHead>
                    <TableRow>
                      <TableHeaderCell className="w-10">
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
              <div className="divide-y divide-border/70 overflow-hidden rounded-xl border border-border">
                {visibleFiles.map((file, index) => (
                  <FileMobileRow
                    key={`${file.id || ""}:${file.path}`}
                    file={file}
                    isSelected={selected.has(file.path)}
                    deferred={index >= 16}
                    onNavigate={onNavigate}
                    onToggleSelected={onToggleSelected}
                  />
                ))}
              </div>
            )}

            {files.length > PAGE_SIZE_OPTIONS[0] && (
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
          </>
        )}

        {path && (
          <Button variant="ghost" size="xs" onClick={() => onNavigate(parentPath(path))}>
            返回上级
          </Button>
        )}
      </CardContent>
    </Card>
  )
})
