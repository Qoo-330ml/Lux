export interface OptionItem {
  value: string
  label: string
}

export const MOVIE_GENRE_OPTIONS: OptionItem[] = [
  { value: "16", label: "动画 (16)" },
  { value: "99", label: "纪录片 (99)" },
  { value: "28", label: "动作 (28)" },
  { value: "12", label: "冒险 (12)" },
  { value: "35", label: "喜剧 (35)" },
  { value: "80", label: "犯罪 (80)" },
  { value: "18", label: "剧情 (18)" },
  { value: "10751", label: "家庭 (10751)" },
  { value: "14", label: "奇幻 (14)" },
  { value: "36", label: "历史 (36)" },
  { value: "27", label: "恐怖 (27)" },
  { value: "10402", label: "音乐 (10402)" },
  { value: "9648", label: "悬疑 (9648)" },
  { value: "10749", label: "爱情 (10749)" },
  { value: "878", label: "科幻 (878)" },
  { value: "53", label: "惊悚 (53)" },
  { value: "10752", label: "战争 (10752)" },
  { value: "37", label: "西部 (37)" },
]

export const TV_GENRE_OPTIONS: OptionItem[] = [
  { value: "16", label: "动画 (16)" },
  { value: "10762", label: "儿童 (10762)" },
  { value: "10764", label: "真人秀/综艺 (10764)" },
  { value: "10767", label: "脱口秀 (10767)" },
  { value: "99", label: "纪录片 (99)" },
  { value: "10759", label: "动作冒险 (10759)" },
  { value: "35", label: "喜剧 (35)" },
  { value: "80", label: "犯罪 (80)" },
  { value: "18", label: "剧情 (18)" },
  { value: "10751", label: "家庭 (10751)" },
  { value: "9648", label: "悬疑 (9648)" },
  { value: "10765", label: "科幻奇幻 (10765)" },
  { value: "10768", label: "战争政治 (10768)" },
  { value: "10766", label: "肥皂剧 (10766)" },
  { value: "10763", label: "新闻 (10763)" },
]

export const COUNTRY_OPTIONS: OptionItem[] = [
  { value: "CN", label: "中国大陆 (CN)" },
  { value: "HK", label: "中国香港 (HK)" },
  { value: "TW", label: "中国台湾 (TW)" },
  { value: "JP", label: "日本 (JP)" },
  { value: "KR", label: "韩国 (KR)" },
  { value: "US", label: "美国 (US)" },
  { value: "GB", label: "英国 (GB)" },
  { value: "CA", label: "加拿大 (CA)" },
  { value: "AU", label: "澳大利亚 (AU)" },
  { value: "FR", label: "法国 (FR)" },
  { value: "DE", label: "德国 (DE)" },
  { value: "ES", label: "西班牙 (ES)" },
  { value: "IT", label: "意大利 (IT)" },
  { value: "SE", label: "瑞典 (SE)" },
  { value: "DK", label: "丹麦 (DK)" },
  { value: "NO", label: "挪威 (NO)" },
  { value: "NL", label: "荷兰 (NL)" },
  { value: "TH", label: "泰国 (TH)" },
  { value: "SG", label: "新加坡 (SG)" },
  { value: "MY", label: "马来西亚 (MY)" },
  { value: "VN", label: "越南 (VN)" },
  { value: "IN", label: "印度 (IN)" },
  { value: "RU", label: "俄罗斯 (RU)" },
]

export const LANGUAGE_OPTIONS: OptionItem[] = [
  { value: "zh", label: "中文/华语 (zh)" },
  { value: "cn", label: "粤语 (cn)" },
  { value: "ja", label: "日语 (ja)" },
  { value: "ko", label: "韩语 (ko)" },
  { value: "en", label: "英语 (en)" },
  { value: "fr", label: "法语 (fr)" },
  { value: "de", label: "德语 (de)" },
  { value: "es", label: "西班牙语 (es)" },
  { value: "it", label: "意大利语 (it)" },
  { value: "th", label: "泰语 (th)" },
  { value: "ru", label: "俄语 (ru)" },
  { value: "hi", label: "印地语 (hi)" },
]

export const RESOLUTION_OPTIONS: OptionItem[] = [
  { value: "2160p", label: "4K / 2160p" },
  { value: "1080p", label: "1080p" },
  { value: "720p", label: "720p" },
  { value: "4320p", label: "8K / 4320p" },
]

export const HDR_OPTIONS: OptionItem[] = [
  { value: "any", label: "任意 HDR" },
  { value: "dv", label: "杜比视界 (DV)" },
  { value: "HDR10+", label: "HDR10+" },
  { value: "HDR10", label: "HDR10" },
  { value: "HLG", label: "HLG" },
]

export const RELEASE_TYPE_OPTIONS: OptionItem[] = [
  { value: "REMUX", label: "REMUX" },
  { value: "BluRay", label: "BluRay" },
  { value: "WEB-DL", label: "WEB-DL" },
  { value: "WEBRip", label: "WEBRip" },
  { value: "HDTV", label: "HDTV" },
  { value: "IMAX", label: "IMAX" },
  { value: "Director's Cut", label: "导演剪辑版" },
  { value: "Extended", label: "加长版" },
]

export const SEPARATOR_OPTIONS: Array<{ value: string; label: string; sample: string }> = [
  { value: " - ", label: "短横线（默认）", sample: "标题 - 2160p - HEVC" },
  { value: ".", label: "点号紧凑", sample: "标题.2160p.HEVC" },
  { value: " ", label: "空格", sample: "标题 2160p HEVC" },
  { value: "_", label: "下划线", sample: "标题_2160p_HEVC" },
]

export const SEASON_DIR_OPTIONS: Array<{ value: "season" | "season_pad" | "s_pad"; label: string; sample: string }> = [
  { value: "season", label: "Season 1（默认）", sample: "Season 1 / Season 12" },
  { value: "season_pad", label: "Season 01（补零）", sample: "Season 01 / Season 12" },
  { value: "s_pad", label: "S01（极简）", sample: "S01 / S12" },
]

export const TMDB_ID_FORMAT_OPTIONS: Array<{ value: "tmdb" | "tmdbid" | "bracket"; label: string; sample: string }> = [
  { value: "tmdb", label: "Lux / Plex 风格", sample: "{tmdb-95396}" },
  { value: "tmdbid", label: "Emby / Jellyfin 风格", sample: "{tmdbid-95396}" },
  { value: "bracket", label: "方括号兼容风格", sample: "[tmdbid=95396]" },
]

export interface TemplateVariableItem {
  token: string
  label: string
  example: string
  scope: "all" | "tv"
}

export const TEMPLATE_VARIABLES: TemplateVariableItem[] = [
  { token: "{title}", label: "作品中文标题", example: "人生切割术", scope: "all" },
  { token: "{original_title}", label: "原始标题", example: "Severance", scope: "all" },
  { token: "{year}", label: "年份", example: "2022", scope: "all" },
  { token: "{tmdb_tag}", label: "TMDB 标签（按上方格式）", example: "{tmdb-95396}", scope: "all" },
  { token: "{tmdb_id}", label: "TMDB 纯数字 ID", example: "95396", scope: "all" },
  { token: "{imdb_id}", label: "IMDb ID", example: "tt11280740", scope: "all" },
  { token: "{category}", label: "命中的分类目录", example: "美剧", scope: "all" },
  { token: "{season_dir}", label: "季目录（按上方格式）", example: "Season 02", scope: "tv" },
  { token: "{season}", label: "季号（不补零）", example: "2", scope: "tv" },
  { token: "{season:02}", label: "季号（两位补零）", example: "02", scope: "tv" },
  { token: "{episode:02}", label: "集号（两位补零）", example: "05", scope: "tv" },
  { token: "{episode_code}", label: "完整集号（支持连集）", example: "S02E05", scope: "tv" },
  { token: "{air_date}", label: "播出日期", example: "2025-02-14", scope: "tv" },
  { token: "{media_tags}", label: "上方已选媒体标签串", example: "2160p - HEVC", scope: "all" },
  { token: "{quality}", label: "分辨率", example: "2160p", scope: "all" },
  { token: "{source}", label: "片源", example: "WEB-DL", scope: "all" },
  { token: "{release_type}", label: "版本", example: "REMUX", scope: "all" },
  { token: "{hdr}", label: "HDR", example: "Dolby Vision", scope: "all" },
  { token: "{video_codec}", label: "视频编码", example: "HEVC", scope: "all" },
  { token: "{audio_codec}", label: "音频编码", example: "DDP 5.1", scope: "all" },
  { token: "{audio_channels}", label: "声道", example: "5.1", scope: "all" },
  { token: "{audio_language}", label: "音轨语言", example: "国语", scope: "all" },
  { token: "{subtitle}", label: "字幕", example: "CHS", scope: "all" },
  { token: "{release_group}", label: "发布组", example: "NTb", scope: "all" },
  { token: "{color_depth}", label: "色深", example: "10-bit", scope: "all" },
  { token: "{frame_rate}", label: "帧率", example: "60fps", scope: "all" },
  { token: "{edition}", label: "特别版本", example: "IMAX", scope: "all" },
  { token: "{part}", label: "分集后缀", example: "part1", scope: "tv" },
  { token: "{custom}", label: "自定义/花絮标注", example: "幕后花絮", scope: "all" },
  { token: "{ext}", label: "文件扩展名", example: ".mkv", scope: "all" },
]

export interface SimulatorSample {
  id: string
  label: string
  media_type: "movie" | "tv"
  file_name: string
  title: string
  original_title: string
  year: number
  tmdb_id: number
  genre_ids: number[]
  origin_country: string[]
  original_language: string
  vote_average: number
}

export const SIMULATOR_SAMPLES: SimulatorSample[] = [
  {
    id: "us-tv",
    label: "美剧 4K 杜比视界",
    media_type: "tv",
    file_name: "Severance.S02E05.2160p.WEB-DL.DV.HEVC.DDP5.1.CHS-NTb.mkv",
    title: "人生切割术",
    original_title: "Severance",
    year: 2022,
    tmdb_id: 95396,
    genre_ids: [18, 9648, 10765],
    origin_country: ["US"],
    original_language: "en",
    vote_average: 8.4,
  },
  {
    id: "hk-tv",
    label: "港剧（区分国产）",
    media_type: "tv",
    file_name: "The.Queen.of.News.S01E08.1080p.WEB-DL.H265.AAC.mkv",
    title: "新闻女王",
    original_title: "新聞女王",
    year: 2023,
    tmdb_id: 229955,
    genre_ids: [18],
    origin_country: ["HK"],
    original_language: "cn",
    vote_average: 7.9,
  },
  {
    id: "cn-tv",
    label: "国产剧",
    media_type: "tv",
    file_name: "Blossoms.Shanghai.S01E01.2160p.WEB-DL.H265.60fps.DDP5.1-HHWEB.mkv",
    title: "繁花",
    original_title: "繁花",
    year: 2023,
    tmdb_id: 106818,
    genre_ids: [18],
    origin_country: ["CN", "HK"],
    original_language: "zh",
    vote_average: 8.6,
  },
  {
    id: "uk-tv",
    label: "英剧",
    media_type: "tv",
    file_name: "Sherlock.S03E01.1080p.BluRay.x264.DTS-WiKi.mkv",
    title: "神探夏洛克",
    original_title: "Sherlock",
    year: 2010,
    tmdb_id: 19885,
    genre_ids: [80, 18, 9648],
    origin_country: ["GB"],
    original_language: "en",
    vote_average: 8.5,
  },
  {
    id: "jp-anime",
    label: "日番",
    media_type: "tv",
    file_name: "[ANi] Sousou no Frieren - 01 [1080P][Baha][WEB-DL][AAC AVC][CHT].mp4",
    title: "葬送的芙莉莲",
    original_title: "葬送のフリーレン",
    year: 2023,
    tmdb_id: 209867,
    genre_ids: [16, 10759, 10765, 18],
    origin_country: ["JP"],
    original_language: "ja",
    vote_average: 8.8,
  },
  {
    id: "cn-anime",
    label: "国漫",
    media_type: "tv",
    file_name: "凡人修仙传.S01E112.2160p.WEB-DL.HEVC.10bit-ADWeb.mp4",
    title: "凡人修仙传",
    original_title: "凡人修仙传",
    year: 2020,
    tmdb_id: 106449,
    genre_ids: [16, 10759, 10765],
    origin_country: ["CN"],
    original_language: "zh",
    vote_average: 8.5,
  },
  {
    id: "us-anime",
    label: "欧美动画",
    media_type: "tv",
    file_name: "Arcane.S02E03.2160p.NF.WEB-DL.DV.HEVC.DDP5.1-FLUX.mkv",
    title: "英雄联盟：双城之战",
    original_title: "Arcane",
    year: 2021,
    tmdb_id: 94605,
    genre_ids: [16, 10765, 10759, 18],
    origin_country: ["US"],
    original_language: "en",
    vote_average: 8.7,
  },
  {
    id: "jp-anime-movie",
    label: "日本动画电影",
    media_type: "movie",
    file_name: "Spirited.Away.2001.1080p.BluRay.REMUX.AVC.DTS-HD.MA.6.1-FGT.mkv",
    title: "千与千寻",
    original_title: "千と千尋の神隠し",
    year: 2001,
    tmdb_id: 129,
    genre_ids: [16, 10751, 14],
    origin_country: ["JP"],
    original_language: "ja",
    vote_average: 8.5,
  },
  {
    id: "4k-movie",
    label: "4K 欧美大片",
    media_type: "movie",
    file_name: "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.HDR10+.HEVC.TrueHD.Atmos.7.1-FraMeSToR.mkv",
    title: "沙丘2",
    original_title: "Dune: Part Two",
    year: 2024,
    tmdb_id: 693134,
    genre_ids: [878, 12],
    origin_country: ["US"],
    original_language: "en",
    vote_average: 8.2,
  },
  {
    id: "tv-extra",
    label: "剧集花絮 (Extras)",
    media_type: "tv",
    file_name: "Severance.S02E05.幕后花絮.1080p.WEB-DL.HEVC.mkv",
    title: "人生切割术",
    original_title: "Severance",
    year: 2022,
    tmdb_id: 95396,
    genre_ids: [18, 9648],
    origin_country: ["US"],
    original_language: "en",
    vote_average: 8.4,
  },
]

const labelLookup = new Map<string, string>()
for (const item of [...MOVIE_GENRE_OPTIONS, ...TV_GENRE_OPTIONS]) {
  labelLookup.set(`genre:${item.value}`, item.label.replace(/\s*\(\d+\)$/, ""))
}
for (const item of COUNTRY_OPTIONS) {
  labelLookup.set(`country:${item.value.toUpperCase()}`, item.label.replace(/\s*\([A-Z]+\)$/, ""))
}
for (const item of LANGUAGE_OPTIONS) {
  labelLookup.set(`lang:${item.value.toLowerCase()}`, item.label.replace(/\s*\([a-z]+\)$/, ""))
}

export function formatRuleTokenLabel(kind: "genre" | "country" | "lang", raw: string): string {
  const key =
    kind === "country"
      ? `country:${raw.trim().toUpperCase()}`
      : kind === "lang"
        ? `lang:${raw.trim().toLowerCase()}`
        : `genre:${raw.trim()}`
  return labelLookup.get(key) ?? raw.trim()
}

export function splitCommaValues(raw: string): string[] {
  return raw
    .split(/[,，]/)
    .map(s => s.trim())
    .filter(Boolean)
}

export function toggleCommaValue(raw: string, value: string, caseInsensitive = true): string {
  const list = splitCommaValues(raw)
  const target = caseInsensitive ? value.toLowerCase() : value
  const exists = list.some(item => (caseInsensitive ? item.toLowerCase() : item) === target)
  const next = exists
    ? list.filter(item => (caseInsensitive ? item.toLowerCase() : item) !== target)
    : [...list, value]
  return next.join(",")
}
