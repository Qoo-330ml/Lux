import { humanUserName } from "../lib/userDisplay.ts"

export type EmbyUser = {
  emby_user_id: string
  emby_user_name: string
  display_name?: string
  avatar_url?: string
  is_current_emby_user?: boolean
  is_disabled?: boolean
  expires_at?: string
  never_expires?: boolean
  is_expired?: boolean
  ip_threshold?: number
  effective_ip_threshold?: number
  groups?: string[]
  last_login_at?: string
  granules?: number
  checkin_streak?: number
  last_checkin_date?: string
  invite_quota?: number
  banned?: boolean
  ban_reason?: string
}

export type AdminUser = EmbyUser

const userCollator = new Intl.Collator("zh-Hans-CN-u-co-pinyin", {
  numeric: true,
  sensitivity: "base",
})

export function buildUserPlaybackURL(userID: string): string {
  return `/api/emby/playback-sessions?${new URLSearchParams({ user: userID, page_size: "6" })}`
}

export function buildAdminPointsTransactionsURL(userID: string, page = 1, pageSize = 20): string {
  return `/api/admin/points/transactions?${new URLSearchParams({
    emby_user_id: userID,
    page: String(page),
    page_size: String(pageSize),
  })}`
}

export function buildEmbyUserDeleteURL(userID: string): string {
  return `/api/users/emby/${encodeURIComponent(userID)}`
}

export function buildPlaybackClientInfo(values: Array<string | undefined>): string {
  const seen = new Set<string>()
  return values.reduce<string[]>((result, value) => {
    const detail = value?.trim()
    if (!detail || seen.has(detail)) return result
    seen.add(detail)
    result.push(detail)
    return result
  }, []).join(" · ")
}

function firstMeaningfulName(userID: string, ...values: Array<string | undefined>): string {
  return values.map(value => value?.trim()).find(value => value && value !== userID) || userID
}

export function getAdminUserDisplayName(user: AdminUser): string {
  return humanUserName(user.emby_user_id, user.emby_user_name, user.display_name)
}

export function isCurrentEmbyUser(user: Pick<AdminUser, "is_current_emby_user">): boolean {
  return user.is_current_emby_user === true
}

export function normalizeAdminUsers(embyUsers: EmbyUser[]): AdminUser[] {
  return embyUsers.map(user => ({
    ...user,
    emby_user_name: firstMeaningfulName(user.emby_user_id, user.emby_user_name, user.display_name),
    display_name: firstMeaningfulName(user.emby_user_id, user.display_name, user.emby_user_name),
  }))
}

export function filterAdminUsers(users: AdminUser[], query: string): AdminUser[] {
  const needle = query.trim().toLocaleLowerCase()
  if (!needle) return users
  return users.filter(user => [user.display_name, user.emby_user_name, user.emby_user_id]
    .some(value => value?.toLocaleLowerCase().includes(needle)))
}

export function sortAdminUsers(users: AdminUser[]): AdminUser[] {
  return [...users].sort((left, right) => {
    const leftName = getAdminUserDisplayName(left)
    const rightName = getAdminUserDisplayName(right)
    const leftStartsWithDigit = /^\d/.test(leftName)
    const rightStartsWithDigit = /^\d/.test(rightName)
    const leftStartsWithLatin = /^[A-Za-z]/.test(leftName)
    const rightStartsWithLatin = /^[A-Za-z]/.test(rightName)
    const leftGroup = leftStartsWithDigit ? 0 : leftStartsWithLatin ? 1 : 2
    const rightGroup = rightStartsWithDigit ? 0 : rightStartsWithLatin ? 1 : 2
    if (leftGroup !== rightGroup) return leftGroup - rightGroup
    return userCollator.compare(leftName, rightName) || userCollator.compare(left.emby_user_id, right.emby_user_id)
  })
}
