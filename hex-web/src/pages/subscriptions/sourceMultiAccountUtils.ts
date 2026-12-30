export type ManagedAccountCard = {
  index: number
  key: string
  title: string
  subtitle: string
  isPrimary: boolean
  ok: boolean
  error: string
  inCooldown: boolean
  cooldownSec: number
  points: number | null
  vipLabel: string
  quotaText: string
  extraQuotaText: string
  checkedInToday: boolean | null
  lastCheckinResult: string
  email: string
}

export type AccountsSnapshot = {
  accounts: ManagedAccountCard[]
  totalCount: number
  availableCount: number
  totalPoints: number | null
  message: string
}

export function asNumber(v: unknown): number | null {
  if (typeof v === "number" && Number.isFinite(v)) return v
  if (typeof v === "string" && v.trim() !== "") {
    const n = Number(v)
    return Number.isFinite(n) ? n : null
  }
  return null
}

export function asStr(v: unknown): string {
  return typeof v === "string" ? v.trim() : ""
}

export function normalizeAccountList(
  pluginId: string,
  data: Record<string, unknown>,
  message: string,
): AccountsSnapshot {
  const rawList = Array.isArray(data.accounts) ? data.accounts : []
  const accounts: ManagedAccountCard[] = rawList.map((rawItem, i) => {
    const item = (rawItem && typeof rawItem === "object" ? rawItem : {}) as Record<string, unknown>
    const idx = asNumber(item.index) ?? i
    const ok = item.ok !== false
    const error = asStr(item.error)
    const inCooldown = Boolean(item.in_cooldown)
    const cooldownSec = Math.max(0, Math.round(asNumber(item.cooldown_remaining_sec) ?? 0))
    const points = asNumber(item.points)

    if (pluginId === "hdhaven") {
      const nickname = asStr(item.nickname)
      const userNumber =
        asStr(item.user_number) || (asNumber(item.user_number) !== null ? String(item.user_number) : "")
      const displayLabel = asStr(item.display_label) || asStr(item.label)
      const title =
        nickname ||
        displayLabel ||
        (userNumber ? `用户 #${userNumber}` : `栖影账号 #${idx + 1}`)
      const subtitleParts: string[] = []
      if (userNumber && !title.includes(`#${userNumber}`)) subtitleParts.push(`#${userNumber}`)
      const tokenHint = asStr(item.token_hint)
      if (tokenHint) subtitleParts.push(tokenHint)

      const isMember = Boolean(item.is_member)
      const memberType = asStr(item.member_type)
      const vipLabel = isMember ? memberType || "会员" : ""
      const unlimited = Boolean(item.unlimited_quota)
      const dailyLimit = asNumber(item.daily_limit)
      const quotaText = unlimited
        ? "日额度 不限"
        : dailyLimit !== null
          ? `日额度 ${dailyLimit}`
          : ""
      const checkedInToday = typeof item.checkin_today === "boolean" ? item.checkin_today : null

      return {
        index: idx,
        key: asStr(item.account_key) || String(idx),
        title,
        subtitle: subtitleParts.join(" · "),
        isPrimary: Boolean(item.is_primary),
        ok,
        error,
        inCooldown,
        cooldownSec,
        points,
        vipLabel,
        quotaText,
        extraQuotaText: "",
        checkedInToday,
        lastCheckinResult: asStr(item.last_checkin_result),
        email: "",
      }
    }

    const email = asStr(item.email)
    const nickname = asStr(item.nickname)
    const username = asStr(item.username)
    const accountLabel = asStr(item.account_label) || asStr(item.label)
    const accountKey = asStr(item.account_key) || email || String(idx)
    const title = accountLabel || nickname || email || username || `账号 #${idx + 1}`
    const subtitle =
      email && email.toLowerCase() !== title.toLowerCase()
        ? email
        : username && username.toLowerCase() !== title.toLowerCase()
          ? username
          : ""

    const vip = Boolean(item.vip)
    const vipLabel = vip ? "VIP" : ""
    const unlimitedUnlock = Boolean(item.unlimited_unlock || item.has_unlimited_unlock)
    const unlockRem = asNumber(item.unlock_remaining)
    const unlockLim = asNumber(item.unlock_limit)
    const quotaText = unlimitedUnlock
      ? "普通解锁 不限"
      : unlockRem !== null && unlockLim !== null
        ? `普通余 ${unlockRem}/${unlockLim}`
        : ""
    const unlimitedBp = Boolean(item.unlimited_big_package || item.has_unlimited_big_package)
    const bpRem = asNumber(item.big_package_remaining)
    const bpLim = asNumber(item.big_package_limit)
    const extraQuotaText = unlimitedBp
      ? "大包 不限"
      : bpRem !== null && bpLim !== null
        ? `大包余 ${bpRem}/${bpLim}`
        : ""
    const checkedInToday =
      typeof item.checked_in_today === "boolean"
        ? item.checked_in_today
        : typeof item.checkin_today === "boolean"
          ? item.checkin_today
          : null

    return {
      index: idx,
      key: accountKey,
      title,
      subtitle,
      isPrimary: idx === 0,
      ok,
      error,
      inCooldown,
      cooldownSec,
      points,
      vipLabel,
      quotaText,
      extraQuotaText,
      checkedInToday,
      lastCheckinResult: asStr(item.last_checkin_result),
      email: email || (accountKey.includes("@") ? accountKey : ""),
    }
  })

  const totalCount = asNumber(data.account_count) ?? accounts.length
  const availableCount = asNumber(data.available_account_count) ?? accounts.filter(a => a.ok).length
  const totalPoints = asNumber(data.total_points)

  return {
    accounts,
    totalCount,
    availableCount,
    totalPoints,
    message,
  }
}
