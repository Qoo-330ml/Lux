/**
 * 命名规则字段与命名预览工具。
 *
 * 拆分自 `Organizer.tsx`：纯搬迁，字段 key/label/sample 与预览拼接逻辑保持原样。
 */

export const namingFields = [
  { key: "quality", label: "分辨率", sample: "2160p" },
  { key: "source", label: "片源", sample: "WEB-DL" },
  { key: "release_type", label: "版本", sample: "Remux" },
  { key: "hdr", label: "HDR", sample: "Dolby Vision P7 - HDR10+" },
  { key: "video_codec", label: "视频编码", sample: "HEVC" },
  { key: "audio_codec", label: "音频编码", sample: "TrueHD Atmos" },
  { key: "audio_channels", label: "声道", sample: "5.1" },
  { key: "audio_language", label: "音轨语言", sample: "国语" },
  { key: "subtitle", label: "字幕", sample: "CHS" },
  { key: "release_group", label: "发布组", sample: "Group" },
  { key: "color_depth", label: "色深", sample: "10-bit" },
  { key: "frame_rate", label: "帧率", sample: "60fps" },
  { key: "custom", label: "自定义属性", sample: "3Audios" },
]

export function namingPreview(kind: "movie" | "tv", fields: string[]) {
  const base = kind === "movie" ? "标题 (年份)" : "标题 - S01E01"
  const samples = fields
    .map(field => namingFields.find(item => item.key === field)?.sample)
    .filter(Boolean)
  return `${[base, ...samples].join(" - ")}.ext`
}
