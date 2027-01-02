import {
  Check,
  CloudDownload,
  Copy,
  Download,
  ExternalLink,
  HardDrive,
  ListChecks,
  Loader2,
  Lock,
  Zap,
} from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { safeHttpUrl } from "@/lib/utils"
import {
  formatBytes,
  formatPublished,
  formatSeasonEpBadge,
  providerLabel,
  type GuardedAction,
} from "./mediaResourceSearchUtils"
import type { ActiveSearchResultItem } from "./types"

interface MediaResourceSearchResultCardProps {
  item: ActiveSearchResultItem
  doneLabel?: string
  busyKey: string
  hasShareStorages: boolean
  hasOfflineStorages: boolean
  hasDownloaders: boolean
  onGuardedAction: (item: ActiveSearchResultItem, action: GuardedAction) => void
  onHexPoolReceive: (item: ActiveSearchResultItem) => void
  onCopyLink: (item: ActiveSearchResultItem) => void
  onGoConfigureExtensions: () => void
}

export default function MediaResourceSearchResultCard({
  item,
  doneLabel,
  busyKey,
  hasShareStorages,
  hasOfflineStorages,
  hasDownloaders,
  onGuardedAction,
  onHexPoolReceive,
  onCopyLink,
  onGoConfigureExtensions,
}: MediaResourceSearchResultCardProps) {
  const seLabel = formatSeasonEpBadge(item)
  const sizeText = formatBytes(item.size_bytes)
  const pubText = formatPublished(item.published_at)
  const isFree = item.download_factor === 0
  const isHalf = item.download_factor !== null && item.download_factor !== undefined && item.download_factor > 0 && item.download_factor < 1
  const can115Transfer = item.actions.includes("share_transfer") && hasShareStorages
  const can115Preview = item.actions.includes("share_preview") && hasShareStorages
  const canDownload = item.actions.includes("downloader_submit") && hasDownloaders
  const canOffline = item.actions.includes("cloud_offline") && hasOfflineStorages
  const canHexPool = item.actions.includes("hexpool_receive")
  const canCopy = item.actions.includes("copy_link") && Boolean(item.download_url || item.ed2k)
  const safeDetailUrl = safeHttpUrl(item.detail_url)
  const isLocked = Boolean(item.requires_unlock && !item.download_url)
  const unlockCost = isLocked ? (item.unlock_cost || 0) : 0

  return (
    <div className="rounded-xl border border-border/85 bg-card/65 p-3 transition-colors hover:border-primary/35">
      <div className="flex flex-col gap-2.5 sm:flex-row sm:items-start sm:justify-between">
        <div className="min-w-0 flex-1 space-y-1.5">
          {/* Badges row */}
          <div className="flex flex-wrap items-center gap-1">
            <Badge
              variant={
                item.source_kind === "hexpool"
                  ? "success"
                  : item.source_kind === "cloud_share" && item.provider?.toLowerCase() === "115"
                    ? "primary"
                    : item.source_kind === "torrent"
                      ? "blue"
                      : "outline"
              }
              className="text-[10.5px]"
            >
              {providerLabel(item)}
            </Badge>
            {item.parsed?.resolution && (
              <Badge variant="teal" className="text-[10.5px]">{item.parsed.resolution}</Badge>
            )}
            {item.parsed?.source_tier && (
              <Badge variant="outline" className="text-[10.5px] uppercase">{item.parsed.source_tier}</Badge>
            )}
            {item.parsed?.hdr_formats?.map(h => (
              <Badge key={h} variant="warning" className="text-[10.5px]">{h}</Badge>
            ))}
            {item.parsed?.video_codec && (
              <Badge variant="default" className="text-[10.5px] uppercase">{item.parsed.video_codec}</Badge>
            )}
            {(item.parsed?.subtitle_languages || []).includes("zh") && (
              <Badge variant="success" className="text-[10.5px]">中字</Badge>
            )}
            {seLabel && (
              <Badge variant="outline" className="text-[10.5px]">{seLabel}</Badge>
            )}
            {isFree && <Badge variant="success" className="text-[10.5px]">FREE</Badge>}
            {isHalf && <Badge variant="blue" className="text-[10.5px]">{Math.round((item.download_factor || 0) * 100)}%</Badge>}
            {item.hit_and_run && <Badge variant="destructive" className="text-[10.5px]">H&amp;R</Badge>}
            {isLocked && unlockCost > 0 && (
              <Badge variant="warning" className="gap-0.5 text-[10.5px]">
                <Lock className="h-2.5 w-2.5" />
                需解锁 · {unlockCost} 积分
              </Badge>
            )}
            {isLocked && unlockCost === 0 && (
              <Badge variant="outline" className="text-[10.5px]">
                {item.unlocked ? "已解锁 · 待取链" : "免费解锁"}
              </Badge>
            )}
            {!isLocked && item.unlocked && (
              <Badge variant="success" className="text-[10.5px]">已解锁</Badge>
            )}
          </div>

          {/* Title & subtitle */}
          <p className="break-words text-[13px] font-medium leading-snug text-foreground">
            {item.title}
          </p>
          {item.subtitle && item.subtitle !== item.title && (
            <p className="break-words text-[11.5px] text-muted-foreground">
              {item.subtitle}
            </p>
          )}

          {/* Meta line */}
          <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-[11px] text-muted-foreground tabular-nums">
            <span>来源：{item.source_names.join(" / ")}</span>
            {sizeText && <span>体积：{sizeText}</span>}
            {item.seeders !== null && item.seeders !== undefined && (
              <span>
                做种：{item.seeders}
                {item.leechers !== null && item.leechers !== undefined ? ` / 下载 ${item.leechers}` : ""}
              </span>
            )}
            {pubText && <span>{pubText}</span>}
            {item.receive_code && <span className="font-mono">提取码：{item.receive_code}</span>}
          </div>
        </div>

        {/* Direct Actions */}
        <div className="flex shrink-0 flex-wrap items-center gap-1.5 sm:flex-col sm:items-end">
          <div className="flex flex-wrap items-center gap-1.5">
            {doneLabel && (
              <Badge variant="success" className="gap-1 text-[11px]">
                <Check className="h-3 w-3" />
                {doneLabel}
              </Badge>
            )}

            {can115Transfer && (
              <Button
                size="xs"
                disabled={busyKey === `${item.fingerprint}:share_transfer`}
                onClick={() => onGuardedAction(item, "share_transfer")}
              >
                {busyKey === `${item.fingerprint}:share_transfer` ? (
                  <Loader2 className="h-3 w-3 animate-spin" />
                ) : isLocked && unlockCost > 0 ? (
                  <Lock className="h-3 w-3" />
                ) : (
                  <HardDrive className="h-3 w-3" />
                )}
                {isLocked ? (unlockCost > 0 ? `解锁转存 (-${unlockCost}分)` : "解锁转存") : "转存"}
              </Button>
            )}

            {can115Preview && (
              <Button
                size="xs"
                variant="outline"
                disabled={Boolean(busyKey)}
                onClick={() => onGuardedAction(item, "share_preview")}
                title={isLocked ? "先解锁分享链接，再展开文件列表勾选转存" : "展开分享内文件列表，勾选指定文件/单集转存"}
              >
                <ListChecks className="h-3 w-3" />
                {isLocked ? "解锁挑文件" : "挑文件"}
              </Button>
            )}

            {canHexPool && (
              <Button
                size="xs"
                disabled={busyKey === `${item.fingerprint}:hexpool_receive`}
                onClick={() => onHexPoolReceive(item)}
              >
                {busyKey === `${item.fingerprint}:hexpool_receive` ? (
                  <Loader2 className="h-3 w-3 animate-spin" />
                ) : (
                  <Zap className="h-3 w-3" />
                )}
                秒传
              </Button>
            )}

            {canDownload && (
              <Button
                size="xs"
                variant={can115Transfer ? "outline" : "default"}
                disabled={busyKey === `${item.fingerprint}:downloader_submit`}
                onClick={() => onGuardedAction(item, "downloader_submit")}
              >
                {busyKey === `${item.fingerprint}:downloader_submit` ? (
                  <Loader2 className="h-3 w-3 animate-spin" />
                ) : (
                  <Download className="h-3 w-3" />
                )}
                {isLocked ? (unlockCost > 0 ? `解锁下载 (-${unlockCost}分)` : "解锁下载") : "下载"}
              </Button>
            )}

            {canOffline && (
              <Button
                size="xs"
                variant={canDownload ? "outline" : "default"}
                disabled={busyKey === `${item.fingerprint}:cloud_offline`}
                onClick={() => onGuardedAction(item, "cloud_offline")}
              >
                {busyKey === `${item.fingerprint}:cloud_offline` ? (
                  <Loader2 className="h-3 w-3 animate-spin" />
                ) : (
                  <CloudDownload className="h-3 w-3" />
                )}
                {isLocked ? (unlockCost > 0 ? `解锁离线 (-${unlockCost}分)` : "解锁离线") : "115离线"}
              </Button>
            )}

            {!can115Transfer && !canDownload && !canOffline && !canHexPool && item.actions.includes("downloader_submit") && (
              <Button size="xs" variant="outline" onClick={onGoConfigureExtensions}>
                未配下载器
              </Button>
            )}
          </div>

          {(canCopy || safeDetailUrl) && (
            <div className="flex items-center gap-1">
              {canCopy && (
                <Button
                  size="xs"
                  variant="ghost"
                  className="h-6 px-1.5 text-[11px] text-muted-foreground"
                  onClick={() => onCopyLink(item)}
                  title="复制链接"
                >
                  <Copy className="h-3 w-3" />
                  复制
                </Button>
              )}
              {safeDetailUrl && (
                <Button
                  size="xs"
                  variant="ghost"
                  className="h-6 px-1.5 text-[11px] text-muted-foreground"
                  asChild
                >
                  <a href={safeDetailUrl} target="_blank" rel="noopener noreferrer">
                    <ExternalLink className="h-3 w-3" />
                    原页
                  </a>
                </Button>
              )}
            </div>
          )}
        </div>
      </div>
    </div>
  )
}
