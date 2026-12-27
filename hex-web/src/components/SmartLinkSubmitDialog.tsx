import { useEffect, useMemo, useState } from "react"
import {
  AlertTriangle,
  CheckCircle2,
  CloudDownload,
  Download,
  FileVideo,
  Film,
  Link2,
  Loader2,
  Search,
  Send,
  Share2,
  Sparkles,
  Tv,
  Zap,
} from "lucide-react"
import SlidePanel from "@/components/SlidePanel"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { apiQuery } from "@/lib/query"
import { getErrorMessage } from "@/lib/config"
import {
  formatSEWithPart,
  resolveEpisodePlanDisplayMeta,
  summarizeEpisodePlanRows,
} from "@/lib/episodePlanTags"
import { useToast } from "@/lib/toast"

export interface LinkInspectFile {
  index: number
  file_id?: string
  path: string
  name: string
  size: number
  selected: boolean
}

export interface LinkTMDBCandidate {
  kind: "movie" | "tv" | string
  tmdb_id: number
  title: string
  original_title?: string
  year: number
  release_date?: string
  poster_path?: string
  vote_average?: number
}

export interface EpisodePlanItem {
  id?: number
  plan_key?: string
  tmdb_id?: number
  media_type?: string
  media_title?: string
  file_index: number
  file_path: string
  file_size: number
  source_season: number
  source_episode: number
  library_season: number
  library_episode: number
  canonical_season: number
  canonical_episode: number
  selected: boolean
  organize_status?: string
  target_path?: string
  split_package_detected?: boolean
  split_package_reason?: string
  note?: string
  content_kind?: string
  episode_part_num?: number
  variant_label?: string
  air_date?: string
  archive_target?: string
}

interface LinkInspectTargetOption {
  target: "downloader" | "cloud_offline" | "share_transfer" | string
  label: string
  available: boolean
  recommended: boolean
  reason?: string
}

interface LinkInspectResponse {
  kind: "magnet" | "ed2k" | "torrent_url" | "cloud_share" | string
  normalized_url: string
  receive_code?: string
  title: string
  info_hash?: string
  total_size: number
  tracker_count?: number
  parsed_title?: string
  parsed_year?: number
  parsed_season?: number
  parsed_episode?: number
  parsed_media_type: string
  parsed_quality?: string
  files: LinkInspectFile[]
  tmdb_candidates: LinkTMDBCandidate[]
  episode_plan?: {
    plan_key: string
    split_package_detected: boolean
    split_package_reasons?: string[]
    selected_count: number
    total_count: number
    items: EpisodePlanItem[]
  }
  targets: LinkInspectTargetOption[]
  recommended_target: string
  default_downloader_id?: string
  default_storage_id?: string
  default_save_path?: string
  available_downloaders: Array<{ id: string; name: string }>
  available_storages: Array<{ id: string; name?: string; supports_share: boolean; supports_offline: boolean }>
  warnings?: string[]
}

interface SmartLinkSubmitDialogProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  initialInput?: string
  onSubmitted?: (result: { target: string; plan_key?: string; subscription_id?: number }) => void
}

function formatBytes(bytes: number): string {
  if (!bytes || bytes <= 0) return "-"
  const units = ["B", "KB", "MB", "GB", "TB"]
  let val = bytes
  let idx = 0
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024
    idx++
  }
  return `${val.toFixed(idx >= 2 ? 2 : 0)} ${units[idx]}`
}

interface SourceSearchMetaLite {
  storages?: Array<{
    id: string
    name?: string
    supports_share_transfer?: boolean
    supports_offline_download?: boolean
  }>
  defaults?: {
    storage_id?: string
    save_path?: string
    auto_organize?: boolean
    auto_generate_strm?: boolean
  }
}

interface Detected115Share {
  url: string
  receiveCode: string
}

const SHARE_115_URL_RE = /https?:\/\/(?:[\w.-]+\.)?(?:115\.com|115cdn\.com|anxia\.com)\/s\/[A-Za-z0-9]+[^\s]*/i
const SHARE_RECEIVE_CODE_RE = /(?:访问码|提取码|密码|password|code)[：:\s=]+([A-Za-z0-9]{4,8})/i

function detect115ShareInput(rawInput: string, explicitCode: string): Detected115Share | null {
  const trimmed = rawInput.trim()
  if (!trimmed) return null
  const lower = trimmed.toLowerCase()
  if (lower.includes("magnet:?") || lower.includes("ed2k://")) return null
  const urlMatch = trimmed.match(SHARE_115_URL_RE)
  if (!urlMatch) return null
  const url = urlMatch[0]
  let code = explicitCode.trim()
  if (!code) {
    const codeMatch = trimmed.match(SHARE_RECEIVE_CODE_RE)
    if (codeMatch?.[1]) {
      code = codeMatch[1]
    } else {
      try {
        const parsed = new URL(url)
        code = (
          parsed.searchParams.get("password") ||
          parsed.searchParams.get("pwd") ||
          parsed.searchParams.get("receive_code") ||
          ""
        ).trim()
      } catch {
        // ignore malformed URL
      }
    }
  }
  return { url, receiveCode: code }
}

const KIND_LABELS: Record<string, string> = {
  magnet: "磁力链接",
  ed2k: "ED2K 电驴",
  torrent_url: "种子直链",
  cloud_share: "115 分享",
}

export default function SmartLinkSubmitDialog({
  open,
  onOpenChange,
  initialInput = "",
  onSubmitted,
}: SmartLinkSubmitDialogProps) {
  const { toast } = useToast()
  const [rawInput, setRawInput] = useState(initialInput)
  const [receiveCode, setReceiveCode] = useState("")
  const [inspecting, setInspecting] = useState(false)
  const [submitting, setSubmitting] = useState(false)
  const [quickSubmitting, setQuickSubmitting] = useState(false)
  const [inspected, setInspected] = useState<LinkInspectResponse | null>(null)
  const [selectedTMDBIdx, setSelectedTMDBIdx] = useState<number>(-1)
  const [target, setTarget] = useState<string>("")
  const [downloaderID, setDownloaderID] = useState<string>("")
  const [storageID, setStorageID] = useState<string>("")
  const [savePath, setSavePath] = useState<string>("")
  const [createSub, setCreateSub] = useState<boolean>(false)
  const [paused, setPaused] = useState<boolean>(false)
  const [planItems, setPlanItems] = useState<EpisodePlanItem[]>([])
  const [metaLoaded, setMetaLoaded] = useState<boolean>(false)
  const [shareStorages, setShareStorages] = useState<Array<{ id: string; name?: string }>>([])
  const [defaultInboxPath, setDefaultInboxPath] = useState<string>("/HexGate收件箱")
  const [sharePipelineFlags, setSharePipelineFlags] = useState<{ autoOrganize: boolean; autoStrm: boolean }>({
    autoOrganize: false,
    autoStrm: false,
  })

  useEffect(() => {
    if (!open) return
    if (initialInput) {
      setRawInput(initialInput)
    }
    let cancelled = false
    apiQuery<SourceSearchMetaLite>("/api/sources/search-meta")
      .then((meta) => {
        if (cancelled) return
        const available = (meta.storages || [])
          .filter((s) => s.supports_share_transfer)
          .map((s) => ({ id: s.id, name: s.name || s.id }))
        setShareStorages(available)
        const defStorage = meta.defaults?.storage_id || available[0]?.id || ""
        setStorageID((prev) => prev || defStorage)
        if (meta.defaults?.save_path) {
          setDefaultInboxPath(meta.defaults.save_path)
        }
        setSharePipelineFlags({
          autoOrganize: Boolean(meta.defaults?.auto_organize),
          autoStrm: Boolean(meta.defaults?.auto_generate_strm),
        })
        setMetaLoaded(true)
      })
      .catch(() => {
        if (!cancelled) setMetaLoaded(true)
      })
    return () => {
      cancelled = true
    }
  }, [open, initialInput])

  const detected115 = useMemo(
    () => detect115ShareInput(rawInput, receiveCode),
    [rawInput, receiveCode],
  )

  const selectedTMDB = useMemo(() => {
    if (!inspected || selectedTMDBIdx < 0 || selectedTMDBIdx >= inspected.tmdb_candidates.length) {
      return null
    }
    return inspected.tmdb_candidates[selectedTMDBIdx] ?? null
  }, [inspected, selectedTMDBIdx])

  const selectedCount = useMemo(() => planItems.filter((it) => it.selected).length, [planItems])
  const planSummary = useMemo(() => summarizeEpisodePlanRows(planItems), [planItems])

  const handleInputChange = (next: string) => {
    setRawInput(next)
    if (inspected) {
      setInspected(null)
      setPlanItems([])
      setSelectedTMDBIdx(-1)
      setCreateSub(false)
    }
  }

  const handleDirect115Transfer = async () => {
    const share = detected115
    if (!share) {
      toast({ variant: "error", text: "未检测到有效的 115 分享链接" })
      return
    }
    setQuickSubmitting(true)
    try {
      const effectiveStorageID = storageID || shareStorages[0]?.id || undefined
      const data = await apiQuery<{
        ok: boolean
        message: string
        target: string
        plan_key?: string
        subscription_id?: number
        warning?: string
      }>("/api/link/submit", {
        method: "POST",
        body: JSON.stringify({
          url: share.url,
          receive_code: share.receiveCode || undefined,
          target: "share_transfer",
          storage_id: effectiveStorageID,
        }),
      })
      toast({
        variant: "success",
        text: data.warning ? `${data.message}（${data.warning}）` : data.message,
      })
      onSubmitted?.({ target: data.target, plan_key: data.plan_key, subscription_id: data.subscription_id })
      onOpenChange(false)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "115 直接转存失败，请检查链接或存储配置") })
    } finally {
      setQuickSubmitting(false)
    }
  }

  const handleInspect = async () => {
    const trimmed = rawInput.trim()
    if (!trimmed) {
      toast({ variant: "error", text: "请输入磁力链、ED2K、.torrent URL 或 115 分享链接" })
      return
    }
    setInspecting(true)
    try {
      const data = await apiQuery<LinkInspectResponse>("/api/link/inspect", {
        method: "POST",
        body: JSON.stringify({
          input: trimmed,
          receive_code: receiveCode.trim() || undefined,
          storage_id: storageID || undefined,
        }),
      })
      setInspected(data)
      if (data.receive_code && !receiveCode.trim()) {
        setReceiveCode(data.receive_code)
      }
      // Only auto-select a TMDB candidate when its media type matches parsed_media_type;
      // otherwise leave unlocked (-1) so downstream full organizer handles recognition.
      const matchedIdx = data.tmdb_candidates.findIndex(
        (c) => !data.parsed_media_type || c.kind === data.parsed_media_type,
      )
      setSelectedTMDBIdx(matchedIdx)
      if (matchedIdx < 0) {
        setCreateSub(false)
      }
      setTarget(data.recommended_target || data.targets.find((t) => t.available)?.target || "downloader")
      setDownloaderID(data.default_downloader_id || data.available_downloaders[0]?.id || "")
      setStorageID(data.default_storage_id || data.available_storages[0]?.id || "")
      setSavePath(data.default_save_path || "")
      if (data.episode_plan?.items) {
        setPlanItems(data.episode_plan.items)
      } else {
        setPlanItems(
          data.files.map((f) => ({
            file_index: f.index,
            file_path: f.path || f.name,
            file_size: f.size,
            source_season: data.parsed_season || 0,
            source_episode: data.parsed_episode || 0,
            library_season: data.parsed_season || 0,
            library_episode: data.parsed_episode || 0,
            canonical_season: data.parsed_season || 0,
            canonical_episode: data.parsed_episode || 0,
            selected: f.selected,
          })),
        )
      }
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "链接探测失败，请检查链接格式") })
    } finally {
      setInspecting(false)
    }
  }

  const toggleItem = (idx: number) => {
    setPlanItems((prev) =>
      prev.map((it, i) => (i === idx ? { ...it, selected: !it.selected } : it)),
    )
  }

  const toggleAllItems = (nextSelected: boolean) => {
    setPlanItems((prev) => prev.map((it) => ({ ...it, selected: nextSelected })))
  }

  const toggleAllExtras = (nextSelected: boolean) => {
    setPlanItems((prev) =>
      prev.map((it) =>
        resolveEpisodePlanDisplayMeta(it).isExtras ? { ...it, selected: nextSelected } : it,
      ),
    )
  }

  const handleSubmit = async () => {
    if (!inspected) return
    if (planItems.length > 0 && selectedCount === 0) {
      toast({ variant: "error", text: "请至少勾选 1 个文件，或直接使用整包直转" })
      return
    }
    setSubmitting(true)
    try {
      const fileByIndex = new Map<number, LinkInspectFile>()
      inspected.files.forEach((f) => fileByIndex.set(f.index, f))
      const selectedFileIndices: number[] = []
      const selectedFileIDs: string[] = []
      planItems.forEach((it, idx) => {
        if (!it.selected) return
        selectedFileIndices.push(it.file_index)
        const f = fileByIndex.get(it.file_index) ?? inspected.files[idx]
        if (f?.file_id) {
          selectedFileIDs.push(f.file_id)
        }
      })

      // For 115 share transfers, when every file in the share remains selected, omit
      // selected_file_ids so 115 transfers the root folder intact instead of flattening files.
      const isPartialShareSelection =
        target === "share_transfer" && planItems.length > 0 && selectedCount < planItems.length

      const data = await apiQuery<{
        ok: boolean
        message: string
        target: string
        plan_key?: string
        subscription_id?: number
        warning?: string
      }>("/api/link/submit", {
        method: "POST",
        body: JSON.stringify({
          url: inspected.normalized_url,
          receive_code: receiveCode.trim() || inspected.receive_code || undefined,
          title: selectedTMDB?.title || inspected.title || inspected.parsed_title,
          target,
          downloader_id: target === "downloader" ? downloaderID : undefined,
          storage_id: target !== "downloader" ? storageID : undefined,
          save_path: savePath.trim() || undefined,
          paused,
          selected_file_ids:
            isPartialShareSelection && selectedFileIDs.length > 0 ? selectedFileIDs : undefined,
          selected_file_indices:
            target === "downloader" && selectedFileIndices.length > 0 ? selectedFileIndices : undefined,
          media_hint: selectedTMDB
            ? {
                tmdb_id: selectedTMDB.tmdb_id,
                media_type: selectedTMDB.kind,
                title: selectedTMDB.title,
                original_title: selectedTMDB.original_title,
                year: selectedTMDB.year,
                season_number: inspected.parsed_season || undefined,
              }
            : undefined,
          create_subscription: Boolean(createSub && selectedTMDB),
          episode_plans: planItems.length > 0 ? planItems : undefined,
        }),
      })

      toast({
        variant: "success",
        text: data.warning ? `${data.message}（${data.warning}）` : data.message,
      })
      onSubmitted?.({ target: data.target, plan_key: data.plan_key, subscription_id: data.subscription_id })
      onOpenChange(false)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "提交失败，请检查目标配置") })
    } finally {
      setSubmitting(false)
    }
  }

  return (
    <SlidePanel
      open={open}
      onClose={() => onOpenChange(false)}
      title="智能链接探测与提交"
      description="115 分享支持免探测一键直转；也支持磁力链、ED2K、.torrent 探测与高级挑集"
      width="672px"
    >
      <div className="space-y-5">
        {/* Input bar */}
        <div className="rounded-2xl border border-border/70 bg-card/60 p-4 space-y-3">
          <div className="space-y-1.5">
            <Label htmlFor="smart-link-input" className="text-xs font-medium text-muted-foreground">
              粘贴任意资源链接或 115 分享文案
            </Label>
            <textarea
              id="smart-link-input"
              rows={3}
              value={rawInput}
              onChange={(e) => handleInputChange(e.target.value)}
              placeholder="magnet:?xt=urn:btih:... / ed2k://|file|... / https://.../xxx.torrent / https://115cdn.com/s/... 访问码: abcd"
              className="w-full rounded-xl border border-input bg-background/70 px-3 py-2 text-xs font-mono leading-relaxed focus:outline-none focus:ring-2 focus:ring-primary/40"
            />
          </div>
          <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
            <Input
              value={receiveCode}
              onChange={(e) => setReceiveCode(e.target.value)}
              placeholder={detected115?.receiveCode ? `已自动提取：${detected115.receiveCode}` : "提取码（可选，115 文案自动提取）"}
              className="h-9 w-full sm:w-56 text-xs"
            />
            {detected115 ? (
              <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
                <Button
                  size="sm"
                  onClick={handleDirect115Transfer}
                  disabled={quickSubmitting || inspecting || (metaLoaded && shareStorages.length === 0)}
                  className="w-full sm:w-auto shrink-0 gap-1.5"
                >
                  {quickSubmitting ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Zap className="h-3.5 w-3.5" />}
                  {quickSubmitting ? "正在直转..." : "一键直接转存"}
                </Button>
                <Button
                  size="sm"
                  variant="outline"
                  onClick={handleInspect}
                  disabled={inspecting || quickSubmitting}
                  className="w-full sm:w-auto shrink-0 gap-1.5"
                >
                  {inspecting ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Search className="h-3.5 w-3.5" />}
                  {inspecting ? "正在探测..." : "高级探测（挑集/建订阅）"}
                </Button>
              </div>
            ) : (
              <Button size="sm" onClick={handleInspect} disabled={inspecting} className="w-full sm:w-auto shrink-0 gap-1.5">
                {inspecting ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Search className="h-3.5 w-3.5" />}
                {inspecting ? "正在探测..." : "探测解析"}
              </Button>
            )}
          </div>
        </div>

        {/* Fast direct 115 transfer panel (zero extra 115 probe requests) */}
        {detected115 && !inspected && (
          <div className="rounded-2xl border border-primary/35 bg-primary/5 p-4 space-y-3">
            <div className="flex flex-wrap items-center gap-2">
              <Badge variant="primary" className="gap-1">
                <Share2 className="h-3 w-3" />
                115 分享快速直转
              </Badge>
              <Badge variant="success" className="text-[10px]">
                零探测请求
              </Badge>
              {detected115.receiveCode && (
                <Badge variant="outline" className="font-mono text-[10px]">
                  提取码：{detected115.receiveCode}
                </Badge>
              )}
              {sharePipelineFlags.autoOrganize && (
                <Badge variant="teal" className="text-[10px]">
                  自动识别整理
                </Badge>
              )}
              {sharePipelineFlags.autoStrm && (
                <Badge variant="outline" className="text-[10px]">
                  自动生成 STRM
                </Badge>
              )}
            </div>
            <p className="text-xs text-muted-foreground leading-relaxed">
              默认直接整包转存至网盘收件箱，不递归扫描分享目录也不提前锁定 TMDB，交由后端完整识别重命名引擎自动归档；如需挑集转存或顺手建追更订阅，可点击上方「高级探测」。
            </p>
            {metaLoaded && shareStorages.length === 0 ? (
              <div className="rounded-xl border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-xs text-amber-600 dark:text-amber-300 flex items-start gap-1.5">
                <AlertTriangle className="h-3.5 w-3.5 mt-0.5 shrink-0" />
                <span>尚未配置支持分享转存的 115 存储账号，请先在存储配置中添加 115 驱动。</span>
              </div>
            ) : (
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                <div className="space-y-1">
                  <Label className="text-xs">目标网盘账号</Label>
                  {shareStorages.length > 1 ? (
                    <Select value={storageID} onValueChange={setStorageID}>
                      <SelectTrigger className="h-9 text-xs">
                        <SelectValue placeholder="选择 115 存储" />
                      </SelectTrigger>
                      <SelectContent>
                        {shareStorages.map((st) => (
                          <SelectItem key={st.id} value={st.id}>
                            {st.name || st.id}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  ) : (
                    <div className="flex h-9 items-center rounded-md border border-border/60 bg-background/60 px-3 text-xs text-foreground">
                      {shareStorages[0]?.name || shareStorages[0]?.id || "默认 115 存储"}
                    </div>
                  )}
                </div>
                <div className="space-y-1">
                  <Label className="text-xs">网盘收件箱</Label>
                  <div className="flex h-9 items-center rounded-md border border-border/60 bg-muted/30 px-3 text-xs font-mono text-muted-foreground">
                    {defaultInboxPath}
                  </div>
                </div>
              </div>
            )}
          </div>
        )}

        {/* Inspect Result */}
        {inspected && (
          <div className="space-y-4">
            {/* Summary strip */}
            <div className="rounded-2xl border border-border/70 bg-card/55 p-4 space-y-2.5">
              <div className="flex flex-wrap items-center gap-2">
                <Badge variant="primary" className="gap-1">
                  <Link2 className="h-3 w-3" />
                  {KIND_LABELS[inspected.kind] || inspected.kind}
                </Badge>
                <Badge variant="outline" className="gap-1">
                  {inspected.parsed_media_type === "movie" ? <Film className="h-3 w-3" /> : <Tv className="h-3 w-3" />}
                  {inspected.parsed_media_type === "movie" ? "电影" : "剧集"}
                </Badge>
                {inspected.parsed_quality && <Badge variant="teal">{inspected.parsed_quality}</Badge>}
                {inspected.total_size > 0 && <Badge variant="outline">{formatBytes(inspected.total_size)}</Badge>}
                {inspected.info_hash && (
                  <span className="text-[11px] font-mono text-muted-foreground truncate max-w-[200px]">
                    Hash: {inspected.info_hash.slice(0, 12)}…
                  </span>
                )}
              </div>
              <div className="text-sm font-medium text-foreground break-all">
                {inspected.title || inspected.parsed_title || inspected.normalized_url}
              </div>
              {inspected.warnings && inspected.warnings.length > 0 && (
                <div className="rounded-xl border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-xs text-amber-600 dark:text-amber-300 space-y-1">
                  {inspected.warnings.map((w, idx) => (
                    <div key={idx} className="flex items-start gap-1.5">
                      <AlertTriangle className="h-3.5 w-3.5 mt-0.5 shrink-0" />
                      <span>{w}</span>
                    </div>
                  ))}
                </div>
              )}
            </div>

            {/* TMDB candidates */}
            {inspected.tmdb_candidates.length > 0 && (
              <div className="space-y-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className="text-xs font-medium text-muted-foreground flex items-center gap-1.5">
                    <Sparkles className="h-3.5 w-3.5 shrink-0 text-primary" />
                    TMDB 识别预览（点击切换或取消锁定）
                  </span>
                  <div className="flex flex-wrap items-center gap-2">
                    <Button
                      type="button"
                      size="xs"
                      variant={selectedTMDBIdx < 0 ? "default" : "outline"}
                      className="h-6 px-2 text-[10.5px]"
                      onClick={() => {
                        setSelectedTMDBIdx(-1)
                        setCreateSub(false)
                      }}
                    >
                      不锁定（交由整理器识别）
                    </Button>
                    <label
                      className={`flex shrink-0 items-center gap-1.5 whitespace-nowrap text-xs select-none ${
                        selectedTMDB ? "cursor-pointer" : "opacity-50 cursor-not-allowed"
                      }`}
                    >
                      <input
                        type="checkbox"
                        disabled={!selectedTMDB}
                        checked={Boolean(createSub && selectedTMDB)}
                        onChange={(e) => setCreateSub(e.target.checked)}
                        className="shrink-0 rounded border-input accent-primary"
                      />
                      同时创建追更订阅
                    </label>
                  </div>
                </div>
                {selectedTMDBIdx < 0 && (
                  <div className="rounded-xl border border-border/60 bg-muted/30 px-3 py-1.5 text-[11px] text-muted-foreground">
                    当前未锁定 TMDB，提交后将由后端完整识别重命名流水线自动匹配。
                  </div>
                )}
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
                  {inspected.tmdb_candidates.map((cand, idx) => {
                    const active = idx === selectedTMDBIdx
                    return (
                      <button
                        key={`${cand.kind}-${cand.tmdb_id}`}
                        type="button"
                        onClick={() => {
                          if (active) {
                            setSelectedTMDBIdx(-1)
                            setCreateSub(false)
                          } else {
                            setSelectedTMDBIdx(idx)
                          }
                        }}
                        className={`text-left rounded-xl border p-2.5 transition-all ${
                          active
                            ? "border-primary/70 bg-primary/10 shadow-sm"
                            : "border-border/60 bg-card/40 hover:border-border"
                        }`}
                      >
                        <div className="flex items-center justify-between gap-2">
                          <span className="text-xs font-semibold truncate">{cand.title}</span>
                          <Badge variant={active ? "primary" : "outline"} className="text-[10px] shrink-0">
                            #{cand.tmdb_id}
                          </Badge>
                        </div>
                        <div className="mt-1 flex items-center gap-2 text-[11px] text-muted-foreground">
                          <span>{cand.kind === "movie" ? "电影" : "剧集"}</span>
                          {cand.year > 0 && <span>· {cand.year}</span>}
                          {cand.vote_average ? <span>· ★ {cand.vote_average.toFixed(1)}</span> : null}
                        </div>
                      </button>
                    )
                  })}
                </div>
              </div>
            )}

            {/* Split package alert + 3-coordinate file checklist */}
            {planItems.length > 0 && (
              <div className="space-y-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="text-xs font-medium text-muted-foreground flex items-center gap-1.5">
                      <FileVideo className="h-3.5 w-3.5 shrink-0" />
                      三坐标选集计划（已选 {selectedCount} / {planItems.length}）
                    </span>
                    {planSummary.partCount > 0 && (
                      <Badge variant="blue" className="text-[10px]">
                        分段 {planSummary.partCount}
                      </Badge>
                    )}
                    {planSummary.extrasCount > 0 && (
                      <Badge
                        variant="outline"
                        className="border-violet-500/35 bg-violet-500/10 text-[10px] text-violet-700 dark:text-violet-300"
                      >
                        extras {planSummary.selectedExtrasCount}/{planSummary.extrasCount}
                      </Badge>
                    )}
                  </div>
                  <div className="flex flex-wrap items-center gap-1.5">
                    <Button
                      type="button"
                      variant="ghost"
                      size="xs"
                      className="h-6 px-2 text-[10.5px]"
                      onClick={() => toggleAllItems(selectedCount < planItems.length)}
                    >
                      {selectedCount < planItems.length ? "全选" : "全不选"}
                    </Button>
                    {planSummary.extrasCount > 0 && (
                      <Button
                        type="button"
                        variant="ghost"
                        size="xs"
                        className="h-6 px-2 text-[10.5px]"
                        onClick={() => toggleAllExtras(planSummary.selectedExtrasCount < planSummary.extrasCount)}
                      >
                        {planSummary.selectedExtrasCount < planSummary.extrasCount ? "全选 extras" : "取消 extras"}
                      </Button>
                    )}
                    {inspected.episode_plan?.split_package_detected && (
                      <Badge variant="warning" className="shrink-0 gap-1">
                        <AlertTriangle className="h-3 w-3" />
                        检测到拆季/混包
                      </Badge>
                    )}
                  </div>
                </div>
                {inspected.episode_plan?.split_package_reasons && inspected.episode_plan.split_package_reasons.length > 0 && (
                  <div className="rounded-xl border border-amber-500/35 bg-amber-500/10 px-3 py-2 text-xs text-amber-700 dark:text-amber-300">
                    {inspected.episode_plan.split_package_reasons.join("；")}
                  </div>
                )}
                <div className="max-h-56 overflow-y-auto rounded-xl border border-border/60 divide-y divide-border/50 bg-background/40">
                  {planItems.map((it, idx) => {
                    const meta = resolveEpisodePlanDisplayMeta(it)
                    return (
                    <label
                      key={`${it.file_index}-${it.file_path}`}
                      className="flex items-center gap-2.5 px-3 py-2 text-xs hover:bg-muted/30 cursor-pointer"
                    >
                      <input
                        type="checkbox"
                        checked={it.selected}
                        onChange={() => toggleItem(idx)}
                        className="rounded border-input accent-primary shrink-0"
                      />
                      <div className="min-w-0 flex-1">
                        <div className="flex items-center gap-1.5 min-w-0">
                          <div className="truncate font-mono text-[11px]">{it.file_path}</div>
                          {meta.partNum > 0 && (
                            <Badge variant="blue" className="shrink-0 px-1.5 py-0 text-[10px]">
                              Part {meta.partNum}
                            </Badge>
                          )}
                          {meta.isExtras && (
                            <Badge
                              variant="outline"
                              className="shrink-0 border-violet-500/35 bg-violet-500/10 px-1.5 py-0 text-[10px] text-violet-700 dark:text-violet-300"
                            >
                              extras{meta.variantLabel && meta.variantLabel !== "衍生内容" ? ` · ${meta.variantLabel}` : ""}
                            </Badge>
                          )}
                          {meta.isPilot && (
                            <Badge variant="teal" className="shrink-0 px-1.5 py-0 text-[10px]">
                              先导片
                            </Badge>
                          )}
                          {meta.airDate && (
                            <Badge variant="outline" className="shrink-0 px-1.5 py-0 text-[10px] font-mono">
                              {meta.airDate}
                            </Badge>
                          )}
                        </div>
                        <div className="flex flex-wrap items-center gap-1.5 mt-0.5 text-[10px] text-muted-foreground">
                          <span>{formatBytes(it.file_size)}</span>
                          {inspected.parsed_media_type !== "movie" && (
                            meta.isExtras ? (
                              <span className="text-violet-600 dark:text-violet-300">→ extras/</span>
                            ) : (
                              <>
                                <span>· 源 {formatSEWithPart(it.source_season, it.source_episode, meta.partNum)}</span>
                                <span>→ 入库 {formatSEWithPart(it.library_season, it.library_episode, meta.partNum)}</span>
                                <span>→ TMDB {formatSEWithPart(it.canonical_season, it.canonical_episode, meta.partNum)}</span>
                              </>
                            )
                          )}
                          {it.note && (
                            <span className={meta.isNeutralNote ? "text-muted-foreground" : "text-amber-500"}>
                              · {it.note}
                            </span>
                          )}
                        </div>
                      </div>
                    </label>
                  )})}
                </div>
              </div>
            )}

            {/* Target dispatch configuration */}
            <div className="rounded-2xl border border-border/70 bg-card/55 p-4 space-y-3">
              <div className="text-xs font-medium text-muted-foreground">投递通道</div>
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
                {inspected.targets.map((opt) => {
                  const active = target === opt.target
                  const Icon =
                    opt.target === "share_transfer"
                      ? Share2
                      : opt.target === "cloud_offline"
                        ? CloudDownload
                        : Download
                  return (
                    <button
                      key={opt.target}
                      type="button"
                      disabled={!opt.available}
                      onClick={() => setTarget(opt.target)}
                      className={`text-left rounded-xl border p-3 transition-all ${
                        !opt.available
                          ? "opacity-45 cursor-not-allowed border-border/40"
                          : active
                            ? "border-primary bg-primary/10"
                            : "border-border/60 hover:border-border"
                      }`}
                    >
                      <div className="flex items-center justify-between gap-2">
                        <span className="text-xs font-semibold flex items-center gap-1.5">
                          <Icon className="h-3.5 w-3.5" />
                          {opt.label}
                        </span>
                        {opt.recommended && opt.available && (
                          <Badge variant="success" className="text-[10px]">
                            推荐
                          </Badge>
                        )}
                      </div>
                      {opt.reason && <div className="mt-1 text-[11px] text-muted-foreground">{opt.reason}</div>}
                    </button>
                  )
                })}
              </div>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3 pt-1">
                {target === "downloader" ? (
                  <div className="space-y-1">
                    <Label className="text-xs">下载器实例</Label>
                    <Select value={downloaderID} onValueChange={setDownloaderID}>
                      <SelectTrigger className="h-9 text-xs">
                        <SelectValue placeholder="选择下载器" />
                      </SelectTrigger>
                      <SelectContent>
                        {inspected.available_downloaders.map((dl) => (
                          <SelectItem key={dl.id} value={dl.id}>
                            {dl.name}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  </div>
                ) : (
                  <div className="space-y-1">
                    <Label className="text-xs">目标网盘账号</Label>
                    <Select value={storageID} onValueChange={setStorageID}>
                      <SelectTrigger className="h-9 text-xs">
                        <SelectValue placeholder="选择 115 存储" />
                      </SelectTrigger>
                      <SelectContent>
                        {inspected.available_storages.map((st) => (
                          <SelectItem key={st.id} value={st.id}>
                            {st.name || st.id}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  </div>
                )}

                {target === "downloader" ? (
                  <div className="space-y-1">
                    <Label className="text-xs">保存路径（可选）</Label>
                    <Input
                      value={savePath}
                      onChange={(e) => setSavePath(e.target.value)}
                      placeholder="留空使用下载器默认路径"
                      className="h-9 text-xs font-mono"
                    />
                  </div>
                ) : (
                  <div className="space-y-1">
                    <Label className="text-xs">网盘收件箱</Label>
                    <div className="flex h-9 items-center rounded-md border border-border/60 bg-muted/30 px-3 text-xs font-mono text-muted-foreground">
                      {inspected.default_save_path || "/HexGate收件箱"}
                    </div>
                  </div>
                )}
              </div>

              {target === "downloader" && (
                <label className="flex items-center gap-2 text-xs text-muted-foreground cursor-pointer select-none">
                  <input
                    type="checkbox"
                    checked={paused}
                    onChange={(e) => setPaused(e.target.checked)}
                    className="rounded border-input accent-primary"
                  />
                  以暂停状态添加至下载器（确认后再手动开始）
                </label>
              )}
            </div>

            {/* Footer submit */}
            <div className="flex flex-wrap items-center justify-end gap-2 pt-2">
              <Button variant="outline" size="sm" onClick={() => onOpenChange(false)}>
                取消
              </Button>
              {inspected.kind === "cloud_share" && detected115 && (
                <Button
                  variant="outline"
                  size="sm"
                  onClick={handleDirect115Transfer}
                  disabled={quickSubmitting || submitting}
                  className="gap-1.5"
                >
                  {quickSubmitting ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Zap className="h-3.5 w-3.5" />}
                  忽略探测直接整包转存
                </Button>
              )}
              <Button
                size="sm"
                onClick={handleSubmit}
                disabled={submitting || quickSubmitting || !target || (planItems.length > 0 && selectedCount === 0)}
                className="gap-1.5"
              >
                {submitting ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Send className="h-3.5 w-3.5" />}
                {submitting ? "提交中..." : "确认提交"}
              </Button>
            </div>
          </div>
        )}

        {!inspected && !detected115 && (
          <div className="rounded-2xl border border-dashed border-border/70 p-6 text-center text-xs text-muted-foreground space-y-2">
            <CheckCircle2 className="h-6 w-6 mx-auto text-primary/60" />
            <div>支持直接粘贴一整段 115 分享文案（免探测一键直转，自动提取访问码），或粘贴磁力链 / ED2K / .torrent URL。</div>
          </div>
        )}
      </div>
    </SlidePanel>
  )
}
