/**
 * 播放监控页面的常量。
 *
 * 拆分自 `PlaybackMonitor.tsx`：纯搬迁，取值与顺序保持原样。
 */

export const clientPresets = [
  { name: "iOS", description: "iPhone / iPad 第三方播放器", keywords: ["infuse", "vidhub", "fileball", "senplayer", "nplayer", "aplayer", "outplayer"] },
  { name: "Android", description: "安卓手机和平板播放器", keywords: ["vidhub", "mx player", "kodi", "nova", "vimu", "just player"] },
  { name: "TV", description: "电视盒子和大屏客户端", keywords: ["kodi", "vlc", "vidhub", "infuse"] },
  { name: "Desktop", description: "桌面端播放器", keywords: ["vlc", "kodi", "mpv", "potplayer"] },
]

export const userTableGridClass = "grid min-w-[700px] grid-cols-[22px_minmax(120px,1fr)_minmax(90px,0.55fr)_90px_120px_90px_124px] gap-2"
export const playbackPanelClass = "hg-inset-group border-0 shadow-none"
