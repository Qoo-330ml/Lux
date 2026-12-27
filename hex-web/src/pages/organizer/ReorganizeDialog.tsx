/**
 * 「重新整理」弹窗（手动指定电影/剧集、TMDB 编号与季集后重跑整理）。
 *
 * 拆分自 `Organizer.tsx`：接管 manualType / manualTMDBID / manualSeason / manualEpisode /
 * seasonLimit / tmdbQuery / tmdbSearching / tmdbResults / reorganizing 九个 state，以及
 * openReorganize 里的预填、searchTMDB、submitReorganize。
 *
 * 与页面的交互：页面只保留「当前整理目标」（reorganizeTarget = { record, records }），
 * 打开时以 target 作为 key 让弹窗重新挂载，useState 初始值等价于原 openReorganize 里的 8 个 setState
 * （含 seasonLimit = Math.max(5, record.season || 0)、TMDB 查询词 = tmdb_title || 去扩展名的原始名）。
 * 成功后先 onClose() 再 onSubmitted()（原 closeReorganize → fetchRecords），提示仍走 showMsg。
 * 请求 URL、method、payload 与文案保持原样。
 */
import { useState } from "react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Loader2, RotateCcw, Search } from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { inferEpisodeFromName, inferSeasonFromName } from "./recordUtils"
import type { OrganizerRecord, TMDBResult } from "./types"

type ReorganizeDialogProps = {
  /** 原 openReorganize(record, batch) 的两个入参 */
  target: { record: OrganizerRecord; records: OrganizerRecord[] }
  /** 原 closeReorganize */
  onClose: () => void
  /** 原成功后的 fetchRecords */
  onSubmitted: () => void
  /** 原页面里的 showMsg */
  showMsg: (type: "success" | "error", text: string) => void
}

export default function ReorganizeDialog({ target, onClose, onSubmitted, showMsg }: ReorganizeDialogProps) {
  const editingRecord = target.record
  const editingRecords = target.records
  const [manualType, setManualType] = useState<"movie" | "tv">(editingRecord.media_type === "tv" ? "tv" : "movie")
  const [manualTMDBID, setManualTMDBID] = useState(editingRecord.tmdb_id > 0 ? String(editingRecord.tmdb_id) : "")
  const [manualSeason, setManualSeason] = useState(String(editingRecord.season > 0 ? editingRecord.season : 1))
  const [manualEpisode, setManualEpisode] = useState(editingRecord.episode > 0 ? String(editingRecord.episode) : "")
  const [seasonLimit, setSeasonLimit] = useState(Math.max(5, editingRecord.season || 0))
  const [tmdbQuery, setTMDBQuery] = useState(editingRecord.tmdb_title || editingRecord.original_name.replace(/\.[^.]+$/, ""))
  const [tmdbSearching, setTMDBSearching] = useState(false)
  const [tmdbResults, setTMDBResults] = useState<TMDBResult[]>([])
  const [reorganizing, setReorganizing] = useState(false)

  const searchTMDB = async () => {
    if (!tmdbQuery.trim()) return
    setTMDBSearching(true)
    try {
      const params = new URLSearchParams({ type: manualType, query: tmdbQuery.trim() })
      const res = await apiFetch(`/api/organizer/tmdb/search?${params.toString()}`)
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      setTMDBResults(Array.isArray(data.results) ? data.results : [])
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err))
    } finally {
      setTMDBSearching(false)
    }
  }

  const submitReorganize = async () => {
    setReorganizing(true)
    try {
      const targets = editingRecords.length > 0 ? editingRecords : [editingRecord]
      for (const record of targets) {
        const body: Record<string, unknown> = {
          media_type: manualType,
          tmdb_id: Number(manualTMDBID),
        }
        if (manualType === "tv") {
          const parsedManualSeason = Number(manualSeason)
          const fallbackSeason = Number.isFinite(parsedManualSeason) && parsedManualSeason >= 0 ? parsedManualSeason : 1
          const season = targets.length > 1
            ? (record.season > 0 ? record.season : (inferSeasonFromName(record.original_name) || fallbackSeason))
            : fallbackSeason
          const episode = targets.length > 1 ? (record.episode > 0 ? record.episode : inferEpisodeFromName(record.original_name)) : Number(manualEpisode)
          if (episode <= 0) {
            throw new Error(`${record.original_name}: 无法从文件名推断集数，请展开后单集重新整理`)
          }
          body.season = season >= 0 ? season : 1
          body.episode = episode
        }
        const res = await apiFetch(`/api/organizer/records/${record.id}/reorganize`, {
          method: "POST",
          body: JSON.stringify(body),
        })
        const data = await res.json()
        if (!res.ok) throw new Error(`${record.original_name}: ${data.error}`)
      }
      showMsg("success", targets.length > 1 ? `已重新整理 ${targets.length} 集` : "重新整理完成")
      onClose()
      onSubmitted()
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err))
    } finally {
      setReorganizing(false)
    }
  }

  return (
    <Dialog open onOpenChange={open => !open && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>重新整理</DialogTitle>
          <DialogDescription className="break-all">
            {editingRecords.length > 1 ? `共 ${editingRecords.length} 集，将按各自原集号重新整理` : editingRecord?.original_name}
          </DialogDescription>
        </DialogHeader>
        <div className="grid grid-cols-1 gap-4">
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div className="space-y-2">
              <Label>类型</Label>
              <Select value={manualType} onValueChange={v => setManualType(v as "movie" | "tv")}>
                <SelectTrigger><SelectValue /></SelectTrigger>
                <SelectContent>
                  <SelectItem value="movie">电影</SelectItem>
                  <SelectItem value="tv">剧集</SelectItem>
                </SelectContent>
              </Select>
            </div>
            <div className="space-y-2">
              <Label>TMDB 编号</Label>
              <div className="flex items-center gap-2">
                <Input className="min-w-0 flex-1" value={manualTMDBID} onChange={e => setManualTMDBID(e.target.value)} inputMode="numeric" />
                <Button type="button" size="icon" variant="outline" onClick={searchTMDB} disabled={tmdbSearching} className="shrink-0 bg-card hover:bg-[var(--color-surface-hover)]">
                  {tmdbSearching ? <Loader2 className="h-4 w-4 animate-spin" /> : <Search className="h-4 w-4" />}
                </Button>
              </div>
            </div>
          </div>
          <div className="space-y-2">
            <Label>搜索名称</Label>
            <div className="flex items-center gap-2">
              <Input className="min-w-0 flex-1" value={tmdbQuery} onChange={e => setTMDBQuery(e.target.value)} onKeyDown={e => { if (e.key === "Enter") searchTMDB() }} />
              <Button type="button" variant="outline" onClick={searchTMDB} disabled={tmdbSearching} className="shrink-0 bg-card hover:bg-[var(--color-surface-hover)]">查询</Button>
            </div>
            {tmdbResults.length > 0 && (
              <div className="max-h-44 overflow-auto rounded-md border">
                {tmdbResults.map(result => (
                  <button
                    key={`${result.Type}-${result.ID}`}
                    type="button"
                    className="flex w-full items-center justify-between gap-2 border-b px-3 py-2 text-left text-sm last:border-0 hover:bg-muted"
                    onClick={() => {
                      setManualTMDBID(String(result.ID))
                      setTMDBQuery(result.Title)
                    }}
                  >
                    <span className="min-w-0 truncate">{result.Title}</span>
                    <span className="shrink-0 whitespace-nowrap text-xs text-muted-foreground">#{result.ID}{result.Year ? ` · ${result.Year}` : ""}</span>
                  </button>
                ))}
              </div>
            )}
          </div>
          {manualType === "tv" && (
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <div className="space-y-2">
                <Label>季</Label>
                <Select value={manualSeason} onValueChange={v => v === "more" ? setSeasonLimit(prev => prev + 10) : setManualSeason(v)}>
                  <SelectTrigger><SelectValue /></SelectTrigger>
                  <SelectContent>
                    {Array.from({ length: seasonLimit + 1 }, (_, season) => (
                      <SelectItem key={season} value={String(season)}>第 {season} 季</SelectItem>
                    ))}
                    <SelectItem value="more">加载更多季...</SelectItem>
                  </SelectContent>
                </Select>
              </div>
              <div className="space-y-2">
                <Label>集</Label>
                <Input value={manualEpisode} onChange={e => setManualEpisode(e.target.value)} inputMode="numeric" />
              </div>
            </div>
          )}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose} className="bg-card hover:bg-[var(--color-surface-hover)]">取消</Button>
          <Button onClick={submitReorganize} disabled={reorganizing || !manualTMDBID || (manualType === "tv" && editingRecords.length <= 1 && !manualEpisode)}>
            {reorganizing ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <RotateCcw className="h-3.5 w-3.5" />}
            确认重新整理
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
