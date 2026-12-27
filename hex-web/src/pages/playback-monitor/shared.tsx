/**
 * 播放监控页面的复用展示组件（头像 / 空状态）。
 */
import { useEffect, useState, type ElementType } from "react"
import { playbackAvatarLabel } from "./format"

export function PlaybackUserAvatar({ userName, avatarURL }: { userName: string; avatarURL?: string }) {
  const [failed, setFailed] = useState(false)
  useEffect(() => setFailed(false), [avatarURL])

  const className = "flex h-8 w-8 shrink-0 items-center justify-center rounded-full bg-primary/10 text-xs font-semibold text-primary"
  if (avatarURL && !failed) {
    return <img src={avatarURL} alt="" className={`${className} object-cover`} loading="lazy" decoding="async" onError={() => setFailed(true)} />
  }
  return <div aria-hidden="true" className={className}>{playbackAvatarLabel(userName)}</div>
}

export function EmptyState({ icon: Icon, text }: { icon: ElementType; text: string }) {
  return (
    <div className="flex min-h-40 flex-col items-center justify-center gap-3 rounded-[12px] bg-secondary/45 text-muted-foreground">
      <Icon className="h-8 w-8 opacity-75" />
      <span className="text-sm">{text}</span>
    </div>
  )
}
