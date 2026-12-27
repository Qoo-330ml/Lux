/**
 * 账号页 cookie 相关的纯函数与工具（Emby 用户显示名、绑定归一化、缓存 key、
 * 115 UID 提取、单账号多端 Cookie 聚合与去重容量汇总）。
 */
import type { BoundEmbyGroup, ConfigData, CookieEntry, TransferFallbackPolicy } from "@/lib/config"
import type { AccountInfoData } from "@/features/account/types"
import { humanUserName } from "../../lib/userDisplay.ts"
import type { CookieType, EmbyUserAccount, EmbyUserGroup } from "./types"

export const QR_APP_LABELS = [
  "QAndroid",
  "网页版",
  "115 iOS",
  "115 Android",
  "115 iPad",
  "TV",
  "微信小程序",
  "支付宝小程序",
  "iOS",
  "Android",
] as const

export interface IndexedCookieSlot {
  index: number
  entry: CookieEntry
}

export interface GuestAccountGroup {
  key: string
  uid: string
  primaryIndex: number
  indices: number[]
  slots: IndexedCookieSlot[]
}

export type VipPlayabilityKind =
  | "vip_forever"
  | "vip_active"
  | "vip_expiring"
  | "vip_expired"
  | "free"
  | "unknown"

export interface VipPlayabilityInfo {
  kind: VipPlayabilityKind
  playable: boolean
  label: string
  daysLeft: number | null
  expireDateText: string | null
}

export type GuestPoolMode = "bound_only" | "public_groups" | "public_all"

export interface PoolCapacitySummary {
  totalBytes: number
  usedBytes: number
  freeBytes: number
  percent: number
  warningCount: number
  activeAccountCount: number
  onlineSlotCount: number
  totalSlotCount: number
  publicPoolCount: number
  boundEmbyUserCount: number
  playableVipGuestCount: number
  ineligibleGuestCount: number
  expiringSoonGuestCount: number
}

export function classify115VipStatus(info: AccountInfoData | null, nowMs = Date.now()): VipPlayabilityInfo {
  if (!info) {
    return {
      kind: "unknown",
      playable: true,
      label: "未校验",
      daysLeft: null,
      expireDateText: null,
    }
  }
  const level = (info.level_name || "").trim()
  if (level.includes("永久")) {
    return {
      kind: "vip_forever",
      playable: true,
      label: level,
      daysLeft: null,
      expireDateText: "永久有效",
    }
  }
  if (!level || level === "普通用户") {
    return {
      kind: "free",
      playable: false,
      label: "普通用户 · 不可播",
      daysLeft: null,
      expireDateText: null,
    }
  }
  const expireSec = Number(info.expire || 0)
  if (expireSec > 0) {
    const expireMs = expireSec * 1000
    const expireDateText = new Date(expireMs).toLocaleDateString("zh-CN", {
      year: "numeric",
      month: "2-digit",
      day: "2-digit",
    })
    if (expireMs <= nowMs) {
      return {
        kind: "vip_expired",
        playable: false,
        label: "VIP 已过期 · 不可播",
        daysLeft: 0,
        expireDateText,
      }
    }
    const daysLeft = Math.max(1, Math.ceil((expireMs - nowMs) / 86_400_000))
    if (daysLeft <= 7) {
      return {
        kind: "vip_expiring",
        playable: true,
        label: `${level} · 剩 ${daysLeft} 天`,
        daysLeft,
        expireDateText,
      }
    }
    return {
      kind: "vip_active",
      playable: true,
      label: level,
      daysLeft,
      expireDateText,
    }
  }
  return {
    kind: "vip_active",
    playable: true,
    label: level,
    daysLeft: null,
    expireDateText: null,
  }
}

export function getBoundEmbyGroups(entry: CookieEntry): BoundEmbyGroup[] {
  return (entry.bound_emby_groups ?? []).filter(group => Boolean(group?.id))
}

export function getPublicPoolGroups(entry: CookieEntry): BoundEmbyGroup[] {
  return (entry.public_pool_groups ?? []).filter(group => Boolean(group?.id))
}

export function getGuestPoolMode(entry: CookieEntry | undefined): GuestPoolMode {
  if (!entry || !entry.load_balance_enabled) return "bound_only"
  return entry.public_pool_scope === "groups" ? "public_groups" : "public_all"
}

export function resolveEmbyUserName(users: EmbyUserAccount[], userID: string | undefined, ...values: Array<string | undefined>) {
  const user = users.find(item => item.emby_user_id === userID)
  return humanUserName(userID, ...values, user?.display_name, user?.emby_user_name)
}

export function getBoundEmbyUsers(entry: CookieEntry) {
  return (entry.bound_emby_users ?? []).filter(user => Boolean(user.id))
}

export function getCookieOwner(entry: CookieEntry) {
  const id = entry.owner_emby_user_id || ""
  if (!id) return null
  return {
    id,
    name: humanUserName(id, entry.owner_emby_user_name),
  }
}

export function normalizeCookieBindings(entry: CookieEntry) {
  const seen = new Set<string>()
  const users = getBoundEmbyUsers(entry).filter(user => {
    if (!user.id || seen.has(user.id)) return false
    seen.add(user.id)
    return true
  })
  entry.bound_emby_users = users
  if (users.length === 0) {
    entry.personal_transfer_enabled = false
  }
}

export function getCookieInfoKey(type: CookieType, index: number) {
  return `${type}:${index}`
}

function fnv1aHex(input: string): string {
  let hash = 0x811c9dc5
  for (let i = 0; i < input.length; i++) {
    hash ^= input.charCodeAt(i)
    hash = Math.imul(hash, 0x01000193)
  }
  return (hash >>> 0).toString(16).padStart(8, "0")
}

/**
 * 返回不随数组下标漂移的稳定缓存键：
 * - 优先使用 115 纯数字 UID（`uid:<id>`），同账号多端共享同一份空间/资料缓存；
 * - 无 UID 时按 Cookie 内容计算短指纹（`fp:<hash>`）；
 * - 空 Cookie 时回退旧格式 `${type}:${index}`。
 */
export function getCookieStableInfoKey(
  cookie: string | undefined,
  fallbackType?: CookieType,
  fallbackIndex?: number,
): string {
  const uid = extract115UserID(cookie)
  if (uid) return `uid:${uid}`
  const trimmed = (cookie || "").trim()
  if (trimmed) return `fp:${fnv1aHex(trimmed)}`
  if (fallbackType !== undefined && fallbackIndex !== undefined) {
    return getCookieInfoKey(fallbackType, fallbackIndex)
  }
  return ""
}

export function getCookieLabel(type: CookieType, index: number, entry: CookieEntry) {
  if (entry.name) return entry.name
  return type === "guest_cookies" ? `访客 #${index + 1}` : `Cookie #${index + 1}`
}

export function formatScannedCookieName(accountName: string | undefined, appName: string) {
  const cleanAccountName = accountName?.trim()
  const cleanAppName = appName.trim()
  if (cleanAccountName && cleanAppName) return `${cleanAccountName} ${cleanAppName}`
  return cleanAccountName || cleanAppName
}

export function extract115UserID(cookie: string | undefined): string {
  if (!cookie) return ""
  const match = cookie.match(/(?:^|[;\s])UID=([0-9]+)(?:_|;|\s|$)/i)
  return match?.[1] ?? ""
}

export function extract115SSOEnt(cookie: string | undefined): string {
  if (!cookie) return ""
  const match = cookie.match(/(?:^|[;\s])UID=[0-9]+_([A-Za-z0-9]+)(?:_|;|\s|$)/i)
  return match?.[1]?.toUpperCase() ?? ""
}

const SSOENT_APP_LABELS: Record<string, string> = {
  A1: "网页版",
  B1: "115 客户端",
  D1: "115 iOS",
  D2: "115 iOS",
  D3: "115 iOS",
  F1: "115 Android",
  F2: "115 Android",
  F3: "115 Android",
  M1: "115 Android",
  I1: "115 iPad",
  H1: "TV",
  T1: "TV",
  R1: "微信小程序",
  R2: "支付宝小程序",
  Q1: "QAndroid",
  Q2: "QAndroid",
  Q3: "QAndroid",
  P1: "115 桌面端",
  P2: "115 桌面端",
}

export function inferAppLabelFromSSOEnt(ssoent: string | undefined): string {
  const code = (ssoent || "").trim().toUpperCase()
  if (!code) return ""
  if (SSOENT_APP_LABELS[code]) return SSOENT_APP_LABELS[code]
  if (code.startsWith("A")) return "网页版"
  if (code.startsWith("D")) return "115 iOS"
  if (code.startsWith("F") || code.startsWith("M")) return "115 Android"
  if (code.startsWith("I")) return "115 iPad"
  if (code.startsWith("H") || code.startsWith("T")) return "TV"
  if (code.startsWith("R1")) return "微信小程序"
  if (code.startsWith("R2")) return "支付宝小程序"
  return ""
}

export function inferCookieAppLabel(name: string | undefined, cookie?: string): string {
  const cleanName = (name || "").trim()
  if (cleanName) {
    const lower = cleanName.toLowerCase()
    for (const label of QR_APP_LABELS) {
      if (lower.includes(label.toLowerCase())) return label
    }
    if (lower.includes("web")) return "网页版"
    if (lower.includes("wechat")) return "微信小程序"
    if (lower.includes("alipay")) return "支付宝小程序"
    if (lower.includes("ipad")) return "115 iPad"
  }
  return inferAppLabelFromSSOEnt(extract115SSOEnt(cookie))
}

export interface DuplicateSSOEntConflict {
  uid: string
  ssoent: string
  appLabel: string
  indices: number[]
}

/** 返回条目列表中全部非空去重 115 UID（保持首次出现顺序） */
export function detectDistinctCookieUIDs(entries: CookieEntry[]): string[] {
  const seen = new Set<string>()
  const uids: string[] = []
  for (const entry of entries) {
    const uid = extract115UserID(entry?.cookie)
    if (uid && !seen.has(uid)) {
      seen.add(uid)
      uids.push(uid)
    }
  }
  return uids
}

/** 检测已启用的 Cookie 中是否存在同 115 UID + 同终端标识（ssoent）冲突（115 服务端会互踢下线） */
export function detectDuplicateSSOEntConflicts(entries: CookieEntry[]): DuplicateSSOEntConflict[] {
  const buckets = new Map<string, DuplicateSSOEntConflict>()
  entries.forEach((entry, index) => {
    if (!isSlotActive(entry)) return
    const uid = extract115UserID(entry.cookie)
    const ssoent = extract115SSOEnt(entry.cookie)
    if (!uid || !ssoent) return
    const key = `${uid}:${ssoent}`
    const existing = buckets.get(key)
    if (existing) {
      existing.indices.push(index)
      return
    }
    buckets.set(key, {
      uid,
      ssoent,
      appLabel: inferAppLabelFromSSOEnt(ssoent) || ssoent,
      indices: [index],
    })
  })
  return Array.from(buckets.values()).filter(item => item.indices.length > 1)
}

export function maskCookiePreview(cookie: string | undefined): string {
  const trimmed = (cookie || "").trim()
  if (!trimmed) return "未填写 Cookie"
  const uidMatch = trimmed.match(/(?:^|[;\s])(UID=[^;\s]+)/i)
  if (uidMatch?.[1]) return `${uidMatch[1]} ···`
  return trimmed.length > 24 ? `${trimmed.slice(0, 24)}···` : trimmed
}

export function isSlotActive(entry: CookieEntry | undefined): boolean {
  return Boolean(entry && entry.enabled && entry.cookie?.trim())
}

/**
 * 将访客 Cookie 按 115 UID 聚合成「单账号多端 Cookie」分组。
 * - 拥有相同有效 115 UID 的条目合并为同一张小号卡（支持多端轮询）；
 * - 未填 Cookie 或无法解析 UID 的条目保留为独立卡片，避免误合并。
 */
export function groupGuestCookieEntries(entries: CookieEntry[]): GuestAccountGroup[] {
  const groups: GuestAccountGroup[] = []
  const byUID = new Map<string, GuestAccountGroup>()

  entries.forEach((entry, index) => {
    const uid = extract115UserID(entry.cookie)
    if (uid) {
      const existing = byUID.get(uid)
      if (existing) {
        existing.indices.push(index)
        existing.slots.push({ index, entry })
        return
      }
      const group: GuestAccountGroup = {
        key: `uid:${uid}`,
        uid,
        primaryIndex: index,
        indices: [index],
        slots: [{ index, entry }],
      }
      byUID.set(uid, group)
      groups.push(group)
      return
    }

    groups.push({
      key: `idx:${index}`,
      uid: "",
      primaryIndex: index,
      indices: [index],
      slots: [{ index, entry }],
    })
  })

  return groups
}

export function resolveAccountInfoForIndices(
  type: CookieType,
  indices: number[],
  cookieAccountInfos: Record<string, AccountInfoData>,
  entries?: CookieEntry[],
): AccountInfoData | null {
  if (entries) {
    // 优先按稳定键（uid:<id> 或 fp:<hash>）查询，避免删改重排顺序造成错位
    const activeFirst = [
      ...indices.filter(idx => isSlotActive(entries[idx])),
      ...indices.filter(idx => !isSlotActive(entries[idx])),
    ]
    for (const idx of activeFirst) {
      const stableKey = getCookieStableInfoKey(entries[idx]?.cookie)
      if (stableKey && cookieAccountInfos[stableKey]) {
        return cookieAccountInfos[stableKey]
      }
    }
  }
  for (const idx of indices) {
    const info = cookieAccountInfos[getCookieInfoKey(type, idx)]
    if (info) return info
  }
  return null
}

/**
 * 按独立 115 账号去重汇总号池容量，避免同账号多条 Cookie 重复计算 TB。
 */
export function summarize115PoolCapacity(
  mainCookies: CookieEntry[],
  guestGroups: GuestAccountGroup[],
  cookieAccountInfos: Record<string, AccountInfoData>,
): PoolCapacitySummary {
  let totalBytes = 0
  let usedBytes = 0
  let warningCount = 0
  let activeAccountCount = 0

  const mainOnline = mainCookies.filter(isSlotActive).length
  const mainIndices = mainCookies.map((_, i) => i)
  const mainInfo = resolveAccountInfoForIndices("main_cookies", mainIndices, cookieAccountInfos, mainCookies)
  if (mainOnline > 0) {
    activeAccountCount += 1
    if (mainInfo && mainInfo.total_size > 0) {
      totalBytes += mainInfo.total_size
      usedBytes += mainInfo.used_size
      if ((mainInfo.used_size / mainInfo.total_size) * 100 >= 85) warningCount += 1
    }
  }

  let guestOnlineSlots = 0
  let guestTotalSlots = 0
  let publicPoolCount = 0
  let playableVipGuestCount = 0
  let ineligibleGuestCount = 0
  let expiringSoonGuestCount = 0
  const boundUserIDs = new Set<string>()
  const guestEntriesByIndex: CookieEntry[] = []
  for (const group of guestGroups) {
    for (const slot of group.slots) {
      guestEntriesByIndex[slot.index] = slot.entry
    }
  }

  for (const group of guestGroups) {
    guestTotalSlots += group.slots.length
    const online = group.slots.filter(s => isSlotActive(s.entry)).length
    guestOnlineSlots += online

    const primary = group.slots[0]?.entry
    if (primary) {
      getBoundEmbyUsers(primary).forEach(u => boundUserIDs.add(u.id))
    }

    const info = resolveAccountInfoForIndices("guest_cookies", group.indices, cookieAccountInfos, guestEntriesByIndex)
    const vip = classify115VipStatus(info)

    if (online > 0) {
      activeAccountCount += 1
      if (!vip.playable) {
        ineligibleGuestCount += 1
      } else {
        if (vip.kind === "vip_forever" || vip.kind === "vip_active" || vip.kind === "vip_expiring") {
          playableVipGuestCount += 1
        }
        if (vip.kind === "vip_expiring") {
          expiringSoonGuestCount += 1
        }
        if (group.slots.some(s => Boolean(s.entry.load_balance_enabled))) {
          publicPoolCount += 1
        }
        if (info && info.total_size > 0) {
          totalBytes += info.total_size
          usedBytes += info.used_size
          if ((info.used_size / info.total_size) * 100 >= 85) warningCount += 1
        }
      }
    }
  }

  const freeBytes = Math.max(totalBytes - usedBytes, 0)
  const percent = totalBytes > 0 ? Math.min((usedBytes / totalBytes) * 100, 100) : 0

  return {
    totalBytes,
    usedBytes,
    freeBytes,
    percent,
    warningCount,
    activeAccountCount,
    onlineSlotCount: mainOnline + guestOnlineSlots,
    totalSlotCount: mainCookies.length + guestTotalSlots,
    publicPoolCount,
    boundEmbyUserCount: boundUserIDs.size,
    playableVipGuestCount,
    ineligibleGuestCount,
    expiringSoonGuestCount,
  }
}

export interface RouteSimulationStep {
  tier: "MODE" | "P0" | "P1" | "P2" | "P3a" | "P3b" | "P4"
  title: string
  status: "hit" | "skip" | "blocked" | "pass"
  detail: string
  candidates?: string[]
  skippedReasons?: string[]
}

export interface RouteSimulationResult {
  outcome: "guest" | "main" | "blocked"
  tier: RouteSimulationStep["tier"]
  headline: string
  summary: string
  userGroups: EmbyUserGroup[]
  effectiveFallback: TransferFallbackPolicy
  steps: RouteSimulationStep[]
}

/**
 * 与后端 Redir302 + 115 驱动完全同构的 P0 → P1 → P2 → P3a → P3b → P4 路由模拟器（纯函数）。
 */
export function simulateTransferRoute(params: {
  embyUserID: string
  embyUserName: string
  cookies: ConfigData["cookies"]
  guestGroups: GuestAccountGroup[]
  cookieAccountInfos: Record<string, AccountInfoData>
  embyGroups: EmbyUserGroup[]
  nowMs?: number
}): RouteSimulationResult {
  const { embyUserID, embyUserName, cookies, guestGroups, cookieAccountInfos, embyGroups, nowMs = Date.now() } = params
  const userGroups = embyGroups.filter(g => (g.members ?? []).includes(embyUserID))
  const userGroupIDSet = new Set(userGroups.map(g => g.id))

  // Compute effective P4 fallback policy (multi-group conflict: fallback_main wins over strict_no_main)
  const overrides = cookies.group_fallback_policies ?? {}
  let effectiveFallback: TransferFallbackPolicy = cookies.transfer_fallback_policy === "strict_no_main" ? "strict_no_main" : "fallback_main"
  let matchedOverride = false
  let overridePolicy: TransferFallbackPolicy = "strict_no_main"
  for (const g of userGroups) {
    const p = overrides[g.id]
    if (p === "fallback_main" || p === "strict_no_main") {
      matchedOverride = true
      if (p === "fallback_main") {
        overridePolicy = "fallback_main"
        break
      }
    }
  }
  if (matchedOverride) {
    effectiveFallback = overridePolicy
  }

  const steps: RouteSimulationStep[] = []
  const mainOnline = cookies.main_cookies.filter(isSlotActive).length

  if (cookies.transfer_mode === "off") {
    steps.push({
      tier: "MODE",
      title: "大号转小号总开关",
      status: "hit",
      detail: "当前已关闭大号转小号播放，所有 Emby 用户直连主号播放。",
    })
    return {
      outcome: "main",
      tier: "MODE",
      headline: "直连管理员主号（大转小已关闭）",
      summary: mainOnline > 0 ? `主号 ${mainOnline} 条在线 Cookie 将直接签发 302 播放链接` : "警告：当前无在线主号 Cookie",
      userGroups,
      effectiveFallback,
      steps,
    }
  }

  // P0: Direct main whitelist
  const directByUser = (cookies.direct_main_emby_users ?? []).some(u => u.id === embyUserID)
  const directGroup = (cookies.direct_main_emby_groups ?? []).find(g => userGroupIDSet.has(g.id))
  if (directByUser || directGroup) {
    const reason = directByUser
      ? `用户「${embyUserName}」在主号直连白名单中`
      : `所属用户组「${directGroup?.name || directGroup?.id}」在主号直连白名单中`
    steps.push({
      tier: "P0",
      title: "P0 · 主号直连白名单",
      status: "hit",
      detail: `${reason}，跳过转存直接由主号播放。`,
    })
    return {
      outcome: "main",
      tier: "P0",
      headline: "直连管理员主号（命中 P0 白名单）",
      summary: reason,
      userGroups,
      effectiveFallback,
      steps,
    }
  }
  steps.push({
    tier: "P0",
    title: "P0 · 主号直连白名单",
    status: "pass",
    detail: "未命中直连白名单，进入小号转存路由。",
  })

  const evaluateTier = (
    tier: "P1" | "P2" | "P3a" | "P3b",
    title: string,
    matcher: (group: GuestAccountGroup) => boolean,
  ) => {
    const matched = guestGroups.filter(matcher)
    const playableNames: string[] = []
    const skippedReasons: string[] = []

    for (const group of matched) {
      const primary = group.slots[0]?.entry
      const info = resolveAccountInfoForIndices("guest_cookies", group.indices, cookieAccountInfos, cookies.guest_cookies)
      const name = primary?.name?.trim() || info?.user_name || `小号 #${group.primaryIndex + 1}`
      const activeCount = group.slots.filter(s => isSlotActive(s.entry)).length
      if (activeCount === 0) {
        skippedReasons.push(`${name}（无在线 Cookie）`)
        continue
      }
      const vip = classify115VipStatus(info, nowMs)
      if (!vip.playable) {
        skippedReasons.push(`${name}（${vip.label}，VIP 门禁拦截）`)
        continue
      }
      playableNames.push(vip.kind === "unknown" ? `${name}（未校验 VIP）` : `${name}（${vip.label}）`)
    }

    if (playableNames.length > 0) {
      steps.push({
        tier,
        title,
        status: "hit",
        detail: `命中 ${playableNames.length} 个可播 VIP 小号，将优先选用空闲 / 最久未用账号转存至 ${cookies.instant_transfer_dir || "/Hexgate"}。`,
        candidates: playableNames,
        skippedReasons: skippedReasons.length > 0 ? skippedReasons : undefined,
      })
      return { hit: true, playableNames }
    }

    steps.push({
      tier,
      title,
      status: skippedReasons.length > 0 ? "skip" : "pass",
      detail: skippedReasons.length > 0
        ? `匹配到 ${skippedReasons.length} 个账号但均不可播，自动顺延下一层。`
        : "无匹配小号，继续检查下一层。",
      skippedReasons: skippedReasons.length > 0 ? skippedReasons : undefined,
    })
    return { hit: false, playableNames: [] }
  }

  const p1 = evaluateTier("P1", "P1 · 个人专属 VIP 小号", g =>
    getBoundEmbyUsers(g.slots[0].entry).some(u => u.id === embyUserID),
  )
  if (p1.hit) {
    return {
      outcome: "guest",
      tier: "P1",
      headline: `命中 P1 个人专属：${p1.playableNames[0]}`,
      summary: p1.playableNames.length > 1 ? `共 ${p1.playableNames.length} 个可播专属号参与轮询容灾` : "优先使用个人专属 VIP 小号秒传播放",
      userGroups,
      effectiveFallback,
      steps,
    }
  }

  const p2 = evaluateTier("P2", "P2 · 用户组专属 VIP 小号", g =>
    getBoundEmbyGroups(g.slots[0].entry).some(bg => userGroupIDSet.has(bg.id)),
  )
  if (p2.hit) {
    return {
      outcome: "guest",
      tier: "P2",
      headline: `命中 P2 用户组专属：${p2.playableNames[0]}`,
      summary: p2.playableNames.length > 1 ? `组内 ${p2.playableNames.length} 个可播 VIP 小号轮询` : "通过用户组专属 VIP 小号秒传播放",
      userGroups,
      effectiveFallback,
      steps,
    }
  }

  const p3a = evaluateTier("P3a", "P3a · 指定组公共池 VIP", g => {
    const primary = g.slots[0].entry
    if (getGuestPoolMode(primary) !== "public_groups") return false
    return getPublicPoolGroups(primary).some(pg => userGroupIDSet.has(pg.id))
  })
  if (p3a.hit) {
    return {
      outcome: "guest",
      tier: "P3a",
      headline: `命中 P3a 指定组公共池：${p3a.playableNames[0]}`,
      summary: `共 ${p3a.playableNames.length} 个组内公共 VIP 小号参与均衡`,
      userGroups,
      effectiveFallback,
      steps,
    }
  }

  const p3b = evaluateTier("P3b", "P3b · 全员公共池 VIP", g =>
    getGuestPoolMode(g.slots[0].entry) === "public_all",
  )
  if (p3b.hit) {
    return {
      outcome: "guest",
      tier: "P3b",
      headline: `命中 P3b 全员公共池：${p3b.playableNames[0]}`,
      summary: `共 ${p3b.playableNames.length} 个全员公共 VIP 小号参与均衡`,
      userGroups,
      effectiveFallback,
      steps,
    }
  }

  // P4: Fallback policy
  if (effectiveFallback === "strict_no_main") {
    steps.push({
      tier: "P4",
      title: "P4 · 无可用 VIP 小号回退策略",
      status: "blocked",
      detail: matchedOverride
        ? "命中用户组覆盖策略「严禁回退主号」，拒绝播放以保护主号并发与安全。"
        : "遵循全局策略「严禁回退主号」，拒绝播放以保护主号并发与安全。",
    })
    return {
      outcome: "blocked",
      tier: "P4",
      headline: "拒绝播放（严禁回退主号）",
      summary: "当前无可用 115 会员小号，且生效策略禁止回退主号（返回 429/限流保护）",
      userGroups,
      effectiveFallback,
      steps,
    }
  }

  steps.push({
    tier: "P4",
    title: "P4 · 无可用 VIP 小号回退策略",
    status: "hit",
    detail: matchedOverride
      ? "命中用户组覆盖策略「自动回退主号」，临时由主号兜底播放。"
      : "遵循全局策略「自动回退主号」，临时由主号兜底播放。",
  })
  return {
    outcome: "main",
    tier: "P4",
    headline: "兜底回退管理员主号播放",
    summary: mainOnline > 0 ? "未找到可播 VIP 小号，已按回退策略改由主号直链播放" : "警告：回退主号但当前无在线主号 Cookie",
    userGroups,
    effectiveFallback,
    steps,
  }
}

export function removeCookieIndexedState<T>(state: Record<string, T>, type: CookieType, removedIndex: number): Record<string, T> {
  const next: Record<string, T> = {}
  const prefix = `${type}:`

  Object.entries(state).forEach(([key, value]) => {
    if (!key.startsWith(prefix)) {
      next[key] = value
      return
    }

    const index = Number(key.slice(prefix.length))
    if (!Number.isInteger(index)) {
      next[key] = value
      return
    }
    if (index < removedIndex) {
      next[key] = value
    } else if (index > removedIndex) {
      next[getCookieInfoKey(type, index - 1)] = value
    }
  })

  return next
}

/** 该 Emby 用户是否已绑定在其它访客账号（排除同账号的多条 Cookie）上 */
export function isEmbyUserBoundElsewhere(
  guestCookies: CookieEntry[],
  embyUserID: string,
  excludedIndices: number | number[],
) {
  const excluded = new Set(Array.isArray(excludedIndices) ? excludedIndices : [excludedIndices])
  return guestCookies.some((entry, index) => (
    !excluded.has(index) && getBoundEmbyUsers(entry).some(user => user.id === embyUserID)
  ))
}
