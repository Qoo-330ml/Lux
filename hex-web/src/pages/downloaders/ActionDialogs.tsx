import { useEffect, useMemo, useState } from "react"
import {
  AlertTriangle,
  ArrowDown,
  ArrowDownToLine,
  ArrowUp,
  ArrowUpToLine,
  FolderInput,
  Loader2,
  Replace,
  SlidersHorizontal,
  Tag,
  Trash2,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import type { DownloaderTask } from "@/pages/subscriptions/types"
import { parseTagInput } from "./utils"

export function MoveLocationDialog({
  open,
  onOpenChange,
  count,
  initialPath,
  busy,
  onConfirm,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  count: number
  initialPath: string
  busy: boolean
  onConfirm: (savePath: string) => Promise<void>
}) {
  const [path, setPath] = useState(initialPath)

  useEffect(() => {
    if (open) setPath(initialPath)
  }, [open, initialPath])

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-md">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <FolderInput className="h-4 w-4 text-primary" />
            修改保存路径
          </DialogTitle>
          <DialogDescription>
            将选中的 {count} 个任务迁移到新目录（由下载器自动移动文件）
          </DialogDescription>
        </DialogHeader>
        <div className="space-y-1.5 py-1">
          <Label className="text-xs">目标目录（下载器容器内路径）</Label>
          <Input
            value={path}
            onChange={e => setPath(e.target.value)}
            placeholder="/media/downloads/video"
            className="font-mono text-xs"
          />
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={busy}>
            取消
          </Button>
          <Button onClick={() => void onConfirm(path.trim())} disabled={busy || !path.trim()}>
            {busy && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
            确认迁移
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export function OrganizeTasksDialog({
  open,
  onOpenChange,
  count,
  isQB,
  existingCategories,
  existingTags,
  busy,
  onApplyCategory,
  onApplyTags,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  count: number
  isQB: boolean
  existingCategories: string[]
  existingTags: string[]
  busy: boolean
  onApplyCategory: (category: string) => Promise<void>
  onApplyTags: (tags: string[], mode: "add" | "remove" | "set") => Promise<void>
}) {
  const [tab, setTab] = useState<"tags" | "category">(isQB ? "category" : "tags")
  const [category, setCategory] = useState("")
  const [tagMode, setTagMode] = useState<"add" | "remove" | "set">("add")
  const [tagsText, setTagsText] = useState("")

  useEffect(() => {
    if (open) {
      setTab(isQB ? "category" : "tags")
      setCategory("")
      setTagsText("")
      setTagMode("add")
    }
  }, [open, isQB])

  const handleConfirm = async () => {
    if (tab === "category" && isQB) {
      await onApplyCategory(category.trim())
    } else {
      await onApplyTags(parseTagInput(tagsText), tagMode)
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-md">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Tag className="h-4 w-4 text-primary" />
            批量整理（已选 {count} 项）
          </DialogTitle>
          <DialogDescription>统一更新所选种子的分类或标签</DialogDescription>
        </DialogHeader>

        <div className="space-y-4 py-1">
          {isQB && (
            <SegmentedControl
              value={tab}
              onChange={setTab}
              options={[
                { value: "category", label: "修改分类" },
                { value: "tags", label: "管理标签" },
              ]}
              className="w-full grid grid-cols-2"
            />
          )}

          {tab === "category" && isQB ? (
            <div className="space-y-2">
              <Label className="text-xs">分类名称（留空则清除分类）</Label>
              <Input
                value={category}
                onChange={e => setCategory(e.target.value)}
                placeholder="输入新分类或点选下方已有分类"
                className="text-xs"
              />
              {existingCategories.length > 0 && (
                <div className="flex flex-wrap gap-1.5 pt-1">
                  {existingCategories.slice(0, 16).map(cat => (
                    <button
                      key={cat}
                      type="button"
                      onClick={() => setCategory(cat)}
                      className={`rounded-full border px-2.5 py-0.5 text-[11px] transition-colors cursor-pointer ${
                        category === cat
                          ? "border-primary bg-primary/12 text-primary font-medium"
                          : "border-border bg-card text-muted-foreground hover:text-foreground"
                      }`}
                    >
                      {cat}
                    </button>
                  ))}
                </div>
              )}
            </div>
          ) : (
            <div className="space-y-3">
              <SegmentedControl
                value={tagMode}
                onChange={setTagMode}
                options={[
                  { value: "add", label: "追加标签" },
                  { value: "remove", label: "移除标签" },
                  { value: "set", label: "覆写标签" },
                ]}
                className="w-full grid grid-cols-3"
              />
              <div className="space-y-1.5">
                <Label className="text-xs">标签（逗号分隔）</Label>
                <Input
                  value={tagsText}
                  onChange={e => setTagsText(e.target.value)}
                  placeholder="例如 hexgate, keep, 4k"
                  className="text-xs"
                />
              </div>
              {existingTags.length > 0 && (
                <div className="flex flex-wrap gap-1.5">
                  {existingTags.slice(0, 18).map(tg => (
                    <button
                      key={tg}
                      type="button"
                      onClick={() => {
                        const cur = parseTagInput(tagsText)
                        if (!cur.includes(tg)) setTagsText([...cur, tg].join(", "))
                      }}
                      className="rounded-full border border-border bg-card px-2.5 py-0.5 text-[11px] text-muted-foreground hover:border-primary/40 hover:text-foreground cursor-pointer"
                    >
                      + {tg}
                    </button>
                  ))}
                </div>
              )}
            </div>
          )}
        </div>

        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={busy}>
            取消
          </Button>
          <Button
            onClick={() => void handleConfirm()}
            disabled={busy || (tab === "tags" && tagMode !== "set" && parseTagInput(tagsText).length === 0)}
          >
            {busy && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
            应用修改
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export function DeleteTasksDialog({
  open,
  onOpenChange,
  names,
  busy,
  onConfirm,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  names: string[]
  busy: boolean
  onConfirm: (deleteFiles: boolean) => Promise<void>
}) {
  const [deleteFiles, setDeleteFiles] = useState(false)

  useEffect(() => {
    if (open) setDeleteFiles(false)
  }, [open])

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-md">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2 text-destructive">
            <Trash2 className="h-4 w-4" />
            删除 {names.length} 个种子任务
          </DialogTitle>
          <DialogDescription>请确认是否从下载器中移除以下任务</DialogDescription>
        </DialogHeader>

        <div className="space-y-3 py-1">
          <div className="max-h-36 overflow-y-auto rounded-xl border border-border bg-card/70 p-2.5 space-y-1 text-xs">
            {names.slice(0, 8).map((n, idx) => (
              <div key={`${n}-${idx}`} className="truncate text-foreground/90">
                • {n}
              </div>
            ))}
            {names.length > 8 && (
              <div className="text-[11px] text-muted-foreground">…… 以及其余 {names.length - 8} 个任务</div>
            )}
          </div>

          <label className="flex cursor-pointer items-center justify-between gap-3 rounded-xl border border-destructive/30 bg-destructive/6 px-3.5 py-2.5">
            <div className="min-w-0">
              <div className="flex items-center gap-1.5 text-xs font-semibold text-destructive">
                <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                同时删除磁盘上的本地文件
              </div>
              <div className="mt-0.5 text-[11px] text-muted-foreground">
                勾选后会直接删除对应数据文件，不可恢复（硬链副本不受影响）
              </div>
            </div>
            <Switch checked={deleteFiles} onCheckedChange={setDeleteFiles} />
          </label>
        </div>

        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={busy}>
            取消
          </Button>
          <Button variant="destructive" onClick={() => void onConfirm(deleteFiles)} disabled={busy}>
            {busy && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
            {deleteFiles ? "删除任务并清理文件" : "仅移除种子任务"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export function ReplaceTrackerDialog({
  open,
  onOpenChange,
  allTasks,
  selectedHashes,
  busy,
  onConfirm,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  allTasks: DownloaderTask[]
  selectedHashes: string[]
  busy: boolean
  onConfirm: (params: { hashes: string[]; find: string; replace: string }) => Promise<void>
}) {
  const [scope, setScope] = useState<"selected" | "all">(selectedHashes.length > 0 ? "selected" : "all")
  const [find, setFind] = useState("")
  const [replace, setReplace] = useState("")

  useEffect(() => {
    if (open) {
      setScope(selectedHashes.length > 0 ? "selected" : "all")
      setFind("")
      setReplace("")
    }
  }, [open, selectedHashes.length])

  const targetTasks = useMemo(() => {
    if (scope === "selected" && selectedHashes.length > 0) {
      const set = new Set(selectedHashes)
      return allTasks.filter(t => set.has(t.info_hash))
    }
    return allTasks
  }, [allTasks, scope, selectedHashes])

  const previewMatchCount = useMemo(() => {
    const f = find.trim()
    if (!f) return 0
    return targetTasks.filter(t => (t.tracker || "").includes(f)).length
  }, [targetTasks, find])

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Replace className="h-4 w-4 text-primary" />
            批量替换 Tracker URL
          </DialogTitle>
          <DialogDescription>
            适用于 PT 站点更换域名或重置 Passkey，按子串精确替换每个任务中的所有匹配 Tracker
          </DialogDescription>
        </DialogHeader>

        <div className="space-y-3.5 py-1">
          {selectedHashes.length > 0 && (
            <SegmentedControl<"selected" | "all">
              value={scope}
              onChange={setScope}
              options={[
                { value: "selected", label: `仅已选 (${selectedHashes.length})` },
                { value: "all", label: `全部任务 (${allTasks.length})` },
              ]}
              className="w-full grid grid-cols-2"
            />
          )}

          <div className="space-y-1.5">
            <Label className="text-xs">查找原内容（域名或旧 Passkey）</Label>
            <Input
              value={find}
              onChange={e => setFind(e.target.value)}
              placeholder="例如 old.tracker.org 或 passkey=旧密钥"
              className="font-mono text-xs"
            />
          </div>

          <div className="space-y-1.5">
            <Label className="text-xs">替换为新内容</Label>
            <Input
              value={replace}
              onChange={e => setReplace(e.target.value)}
              placeholder="例如 new.tracker.org 或 passkey=新密钥"
              className="font-mono text-xs"
            />
          </div>

          {find.trim() && (
            <div className="rounded-xl border border-border bg-card px-3 py-2 text-[11.5px] text-muted-foreground">
              主 Tracker 预估命中 <span className="font-mono font-semibold text-foreground">{previewMatchCount}</span> / {targetTasks.length} 个任务
              （后端会扫描每个任务的全部备用 Tracker）
            </div>
          )}
        </div>

        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={busy}>
            取消
          </Button>
          <Button
            onClick={() =>
              void onConfirm({
                hashes: scope === "selected" ? selectedHashes : [],
                find: find.trim(),
                replace: replace.trim(),
              })
            }
            disabled={busy || !find.trim() || find.trim() === replace.trim()}
          >
            {busy && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
            执行批量替换
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export function BatchStrategyDialog({
  open,
  onOpenChange,
  count,
  isQB,
  busy,
  onApplyOption,
  onQueueAction,
  onApplyShareLimits,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  count: number
  isQB: boolean
  busy: boolean
  onApplyOption: (patch: {
    force_start?: boolean
    sequential_download?: boolean
    first_last_piece_prio?: boolean
    super_seeding?: boolean
    auto_tmm?: boolean
  }) => Promise<void>
  onQueueAction: (action: "top" | "up" | "down" | "bottom") => Promise<void>
  onApplyShareLimits: (ratioLimit: number, seedingTimeMin: number) => Promise<void>
}) {
  const [tab, setTab] = useState<"strategy" | "share">("strategy")
  const [ratioMode, setRatioMode] = useState<"global" | "unlimited" | "custom">("global")
  const [ratioVal, setRatioVal] = useState("2.0")
  const [timeMode, setTimeMode] = useState<"global" | "unlimited" | "custom">("global")
  const [timeVal, setTimeVal] = useState("10080")

  useEffect(() => {
    if (open) {
      setTab("strategy")
      setRatioMode("global")
      setRatioVal("2.0")
      setTimeMode("global")
      setTimeVal("10080")
    }
  }, [open])

  const submitShare = async () => {
    const r = ratioMode === "global" ? -2 : ratioMode === "unlimited" ? -1 : Math.max(0, Number(ratioVal) || 0)
    const m = timeMode === "global" ? -2 : timeMode === "unlimited" ? -1 : Math.max(0, Math.round(Number(timeVal) || 0))
    await onApplyShareLimits(r, m)
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <SlidersHorizontal className="h-4 w-4 text-primary" />
            高级策略、队列与保种上限（已选 {count} 项）
          </DialogTitle>
          <DialogDescription>批量调整下载策略开关、队列优先级或单任务分享率/保种时长上限</DialogDescription>
        </DialogHeader>

        <div className="space-y-4 py-1">
          <SegmentedControl<"strategy" | "share">
            value={tab}
            onChange={setTab}
            options={[
              { value: "strategy", label: "下载策略与队列" },
              { value: "share", label: "分享率与保种上限" },
            ]}
            className="w-full grid grid-cols-2"
          />

          {tab === "strategy" ? (
            <div className="space-y-3.5">
              <div className="rounded-xl border border-border bg-card p-3 space-y-2">
                <div className="text-xs font-semibold text-foreground">队列优先级调整</div>
                <div className="grid grid-cols-2 gap-1.5 sm:grid-cols-4">
                  <Button size="xs" variant="outline" disabled={busy} onClick={() => void onQueueAction("top")}>
                    <ArrowUpToLine className="mr-1 h-3 w-3" />
                    置顶
                  </Button>
                  <Button size="xs" variant="outline" disabled={busy} onClick={() => void onQueueAction("up")}>
                    <ArrowUp className="mr-1 h-3 w-3" />
                    上移
                  </Button>
                  <Button size="xs" variant="outline" disabled={busy} onClick={() => void onQueueAction("down")}>
                    <ArrowDown className="mr-1 h-3 w-3" />
                    下移
                  </Button>
                  <Button size="xs" variant="outline" disabled={busy} onClick={() => void onQueueAction("bottom")}>
                    <ArrowDownToLine className="mr-1 h-3 w-3" />
                    置底
                  </Button>
                </div>
              </div>

              <div className="rounded-xl border border-border bg-card divide-y divide-border text-xs">
                {[
                  { key: "force_start", label: "强制开始 (Force Start)", desc: "忽略队列上限立即下载/做种", qbOnly: false },
                  { key: "sequential_download", label: "顺序下载 (Sequential)", desc: "按文件分片顺序下载，便于边下边看", qbOnly: false },
                  { key: "first_last_piece_prio", label: "首尾块优先", desc: "优先下载视频头尾索引块，加速预览", qbOnly: true },
                  { key: "super_seeding", label: "超级做种 (Super Seeding)", desc: "仅分发稀缺分片，适合新种保种", qbOnly: true },
                  { key: "auto_tmm", label: "自动种子管理 (AutoTMM)", desc: "按分类规则自动管理保存路径", qbOnly: true },
                ]
                  .filter(item => isQB || !item.qbOnly)
                  .map(item => (
                    <div key={item.key} className="flex items-center justify-between gap-2 px-3 py-2.5">
                      <div className="min-w-0">
                        <div className="font-medium text-foreground">{item.label}</div>
                        <div className="text-[11px] text-muted-foreground">{item.desc}</div>
                      </div>
                      <div className="flex shrink-0 items-center gap-1">
                        <Button
                          size="xs"
                          variant="outline"
                          disabled={busy}
                          onClick={() => void onApplyOption({ [item.key]: true })}
                        >
                          开启
                        </Button>
                        <Button
                          size="xs"
                          variant="ghost"
                          disabled={busy}
                          onClick={() => void onApplyOption({ [item.key]: false })}
                        >
                          关闭
                        </Button>
                      </div>
                    </div>
                  ))}
              </div>
            </div>
          ) : (
            <div className="space-y-3.5">
              <div className="space-y-2 rounded-xl border border-border bg-card p-3">
                <Label className="text-xs font-semibold">分享率上限 (Ratio Limit)</Label>
                <SegmentedControl<"global" | "unlimited" | "custom">
                  value={ratioMode}
                  onChange={setRatioMode}
                  options={[
                    { value: "global", label: "跟随全局" },
                    { value: "unlimited", label: "不限制" },
                    { value: "custom", label: "自定义" },
                  ]}
                  className="w-full grid grid-cols-3"
                />
                {ratioMode === "custom" && (
                  <Input
                    type="number"
                    min={0}
                    step={0.1}
                    value={ratioVal}
                    onChange={e => setRatioVal(e.target.value)}
                    placeholder="例如 2.0"
                    className="h-8 text-xs font-mono"
                  />
                )}
              </div>

              <div className="space-y-2 rounded-xl border border-border bg-card p-3">
                <Label className="text-xs font-semibold">保种时长上限（分钟）</Label>
                <SegmentedControl<"global" | "unlimited" | "custom">
                  value={timeMode}
                  onChange={setTimeMode}
                  options={[
                    { value: "global", label: "跟随全局" },
                    { value: "unlimited", label: "不限制" },
                    { value: "custom", label: "自定义" },
                  ]}
                  className="w-full grid grid-cols-3"
                />
                {timeMode === "custom" && (
                  <div className="space-y-1.5">
                    <Input
                      type="number"
                      min={0}
                      value={timeVal}
                      onChange={e => setTimeVal(e.target.value)}
                      placeholder="分钟数，如 1440 = 24 小时"
                      className="h-8 text-xs font-mono"
                    />
                    <div className="flex flex-wrap gap-1.5">
                      {[
                        { label: "24 小时", val: "1440" },
                        { label: "3 天", val: "4320" },
                        { label: "7 天", val: "10080" },
                        { label: "30 天", val: "43200" },
                      ].map(p => (
                        <button
                          key={p.val}
                          type="button"
                          onClick={() => setTimeVal(p.val)}
                          className="rounded-full border border-border bg-background px-2 py-0.5 text-[10.5px] text-muted-foreground hover:border-primary/40 hover:text-foreground cursor-pointer"
                        >
                          {p.label}
                        </button>
                      ))}
                    </div>
                  </div>
                )}
              </div>

              <div className="flex justify-end">
                <Button size="sm" disabled={busy} onClick={() => void submitShare()}>
                  {busy && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
                  应用保种上限
                </Button>
              </div>
            </div>
          )}
        </div>

        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={busy}>
            关闭
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
