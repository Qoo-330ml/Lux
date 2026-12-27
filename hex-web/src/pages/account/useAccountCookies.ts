import { useCallback, useMemo, useState, type Dispatch, type SetStateAction } from "react"
import { apiFetch } from "@/lib/utils"
import { type ConfigData, type CookieEntry, getErrorMessage } from "@/lib/config"
import type { AccountInfoData } from "@/features/account/types"
import {
  defaultCookieEntry,
  loadAccountInfoCache,
  saveAccountInfoCache,
} from "@/features/account/accountUtils"
import type { CookieTarget, CookieType, EmbyUserAccount, EmbyUserGroup, SignInResult } from "./types"
import {
  classify115VipStatus,
  extract115UserID,
  formatScannedCookieName,
  getBoundEmbyGroups,
  getBoundEmbyUsers,
  getCookieInfoKey,
  getCookieLabel,
  getCookieStableInfoKey,
  getGuestPoolMode,
  getPublicPoolGroups,
  groupGuestCookieEntries,
  inferCookieAppLabel,
  isSlotActive,
  normalizeCookieBindings,
  removeCookieIndexedState,
  resolveAccountInfoForIndices,
  resolveEmbyUserName,
  summarize115PoolCapacity,
  type GuestAccountGroup,
  type GuestPoolMode,
} from "./cookieUtils"
import { formatSignInText } from "./format"

type UseAccountCookiesParams = {
  config: ConfigData
  setConfig: Dispatch<SetStateAction<ConfigData>>
  embyUsers: EmbyUserAccount[]
  embyGroups: EmbyUserGroup[]
  showMsg: (type: "success" | "error", text: string) => void
  onCookieRemoved: (type: CookieType, index: number) => void
}

export function useAccountCookies({
  config,
  setConfig,
  embyUsers,
  embyGroups,
  showMsg,
  onCookieRemoved,
}: UseAccountCookiesParams) {
  const [cookieAccountInfos, setCookieAccountInfos] = useState<Record<string, AccountInfoData>>(loadAccountInfoCache)
  const [loadingCookieInfo, setLoadingCookieInfo] = useState<Record<string, boolean>>({})
  const [refreshingAll, setRefreshingAll] = useState(false)
  const [signingInAll, setSigningInAll] = useState(false)
  const [signInResult, setSignInResult] = useState<SignInResult | null>(null)

  const hydrateAccountInfosFromConfig = useCallback((merged: ConfigData) => {
    const cached = loadAccountInfoCache()
    const visible: Record<string, AccountInfoData> = {}
    ;(["main_cookies", "guest_cookies"] as CookieType[]).forEach(type => {
      merged.cookies[type].forEach((entry, index) => {
        if (!entry.cookie?.trim()) return
        const stableKey = getCookieStableInfoKey(entry.cookie, type, index)
        const legacyKey = getCookieInfoKey(type, index)
        const info = cached[stableKey] || cached[legacyKey]
        if (stableKey && info) {
          visible[stableKey] = info
        }
      })
    })
    saveAccountInfoCache(visible)
    setCookieAccountInfos(visible)
  }, [])

  const fetchCookieAccountInfo = useCallback(async (
    type: CookieType,
    index: number,
    force = false,
    overrideCookie?: string,
    overrideEntry?: CookieEntry,
  ): Promise<AccountInfoData | null> => {
    const entry = overrideEntry || config.cookies[type][index]
    const cookie = overrideCookie || entry?.cookie || ""
    const loadingKey = getCookieInfoKey(type, index)
    const stableKey = getCookieStableInfoKey(cookie, type, index)
    if (!entry || !entry.enabled || !cookie) return null
    if (!force && stableKey && cookieAccountInfos[stableKey]) return cookieAccountInfos[stableKey]

    setLoadingCookieInfo(prev => ({ ...prev, [loadingKey]: true }))
    try {
      const res = await apiFetch("/api/115/cookie/account/info", {
        method: "POST",
        body: JSON.stringify({
          account_name: getCookieLabel(type, index, entry),
          cookie,
        }),
      })
      const data = await res.json()
      if (res.ok && !data.error) {
        const authoritativeUID = data.user_id !== undefined && data.user_id !== null && String(data.user_id).trim() !== ""
          ? String(data.user_id).trim()
          : ""
        const targetKey = authoritativeUID ? `uid:${authoritativeUID}` : stableKey
        setCookieAccountInfos(prev => {
          const next = { ...prev }
          if (targetKey) next[targetKey] = data
          if (stableKey && stableKey !== targetKey) next[stableKey] = data
          delete next[loadingKey]
          saveAccountInfoCache(next)
          return next
        })
        return data
      } else {
        showMsg("error", `获取 ${getCookieLabel(type, index, entry)} 账号信息失败: ${data.error || "未知错误"}`)
      }
    } catch (err: unknown) {
      showMsg("error", `获取账号信息失败: ${getErrorMessage(err, "网络错误")}`)
    } finally {
      setLoadingCookieInfo(prev => ({ ...prev, [loadingKey]: false }))
    }
    return null
  }, [config.cookies, cookieAccountInfos, showMsg])

  const guestGroups = useMemo(
    () => groupGuestCookieEntries(config.cookies.guest_cookies),
    [config.cookies.guest_cookies],
  )

  const poolSummary = useMemo(
    () => summarize115PoolCapacity(config.cookies.main_cookies, guestGroups, cookieAccountInfos),
    [config.cookies.main_cookies, guestGroups, cookieAccountInfos],
  )

  const refreshAll115Accounts = useCallback(async () => {
    const targets: Array<{ type: CookieType; index: number }> = []
    const seenMainUIDs = new Set<string>()
    config.cookies.main_cookies.forEach((entry, idx) => {
      if (!isSlotActive(entry)) return
      const uid = extract115UserID(entry.cookie) || `slot:${idx}`
      if (seenMainUIDs.has(uid)) return
      seenMainUIDs.add(uid)
      targets.push({ type: "main_cookies", index: idx })
    })
    for (const group of guestGroups) {
      const activeSlot = group.slots.find(s => isSlotActive(s.entry))
      if (activeSlot) targets.push({ type: "guest_cookies", index: activeSlot.index })
    }
    if (targets.length === 0) {
      showMsg("error", "暂无已启用的 115 Cookie 可刷新")
      return
    }
    setRefreshingAll(true)
    try {
      await Promise.all(targets.map(t => fetchCookieAccountInfo(t.type, t.index, true)))
      showMsg("success", `已刷新 ${targets.length} 个独立 115 账号容量`)
    } finally {
      setRefreshingAll(false)
    }
  }, [config.cookies.main_cookies, guestGroups, fetchCookieAccountInfo, showMsg])

  const handleSignInAll = useCallback(async () => {
    setSigningInAll(true)
    try {
      const res = await apiFetch("/api/115/signin", {
        method: "POST",
        body: JSON.stringify({}),
      })
      const data = await res.json()
      const nextResult: SignInResult = {
        success: Boolean(data.success),
        points: data.total_points ?? data.points ?? 0,
        msg: data.msg || data.error || "签到失败",
        results: data.results,
      }
      setSignInResult(nextResult)
      showMsg(nextResult.success ? "success" : "error", formatSignInText(nextResult.msg, nextResult.points))
    } catch {
      const failResult: SignInResult = { success: false, points: 0, msg: "签到请求失败" }
      setSignInResult(failResult)
      showMsg("error", "签到请求失败")
    } finally {
      setSigningInAll(false)
    }
  }, [showMsg])

  const handleCookieReady = useCallback(async (target: CookieTarget, cookie: string, appName: string, accountName?: string) => {
    const { type, templateEntry } = target
    const isAppend = target.index === null
    const targetIndex = isAppend ? config.cookies[type].length : target.index!
    const baseEntry: CookieEntry = isAppend
      ? {
          ...defaultCookieEntry,
          ...(templateEntry
            ? {
                load_balance_enabled: templateEntry.load_balance_enabled,
                public_pool_scope: templateEntry.public_pool_scope,
                public_pool_groups: structuredClone(templateEntry.public_pool_groups ?? []),
                owner_emby_user_id: templateEntry.owner_emby_user_id,
                owner_emby_user_name: templateEntry.owner_emby_user_name,
                personal_transfer_enabled: templateEntry.personal_transfer_enabled,
                bound_emby_users: structuredClone(templateEntry.bound_emby_users ?? []),
                bound_emby_groups: structuredClone(templateEntry.bound_emby_groups ?? []),
                guest_cleanup_enabled: templateEntry.guest_cleanup_enabled,
                guest_cleanup_low: templateEntry.guest_cleanup_low,
                guest_cleanup_high: templateEntry.guest_cleanup_high,
              }
            : {}),
        }
      : (config.cookies[type][targetIndex] || defaultCookieEntry)

    const provisionalEntry: CookieEntry = {
      ...baseEntry,
      enabled: true,
      cookie,
      name: formatScannedCookieName(accountName, appName) || appName,
    }

    const oldStableKey = getCookieStableInfoKey(config.cookies[type][targetIndex]?.cookie, type, targetIndex)
    const newStableKey = getCookieStableInfoKey(cookie, type, targetIndex)
    const legacyKey = getCookieInfoKey(type, targetIndex)
    setCookieAccountInfos(prev => {
      const next = { ...prev }
      if (oldStableKey && oldStableKey !== newStableKey) delete next[oldStableKey]
      if (newStableKey) delete next[newStableKey]
      delete next[legacyKey]
      saveAccountInfoCache(next)
      return next
    })

    const info = await fetchCookieAccountInfo(type, targetIndex, true, cookie, provisionalEntry)
    const scannedName = formatScannedCookieName(info?.user_name || accountName, appName) || provisionalEntry.name

    setConfig(prev => {
      const next = structuredClone(prev)
      if (isAppend) {
        next.cookies[type].push({
          ...provisionalEntry,
          name: scannedName,
        })
      } else {
        if (targetIndex < 0 || targetIndex >= next.cookies[type].length) return prev
        next.cookies[type][targetIndex].cookie = cookie
        next.cookies[type][targetIndex].enabled = true
        next.cookies[type][targetIndex].name = scannedName
      }
      return next
    })
    showMsg("success", isAppend ? `已新增「${appName}」Cookie，已加入自动保存队列` : "Cookie 扫码登录成功，已加入自动保存队列")
  }, [config.cookies, fetchCookieAccountInfo, setConfig, showMsg])

  const addCookie = useCallback((type: CookieType, templateEntry?: CookieEntry): number => {
    const newIndex = config.cookies[type].length
    setConfig(prev => {
      const next = structuredClone(prev)
      const created: CookieEntry = {
        ...defaultCookieEntry,
        ...(templateEntry
          ? {
              load_balance_enabled: templateEntry.load_balance_enabled,
              public_pool_scope: templateEntry.public_pool_scope,
              public_pool_groups: structuredClone(templateEntry.public_pool_groups ?? []),
              owner_emby_user_id: templateEntry.owner_emby_user_id,
              owner_emby_user_name: templateEntry.owner_emby_user_name,
              personal_transfer_enabled: templateEntry.personal_transfer_enabled,
              bound_emby_users: structuredClone(templateEntry.bound_emby_users ?? []),
              bound_emby_groups: structuredClone(templateEntry.bound_emby_groups ?? []),
              guest_cleanup_enabled: templateEntry.guest_cleanup_enabled,
              guest_cleanup_low: templateEntry.guest_cleanup_low,
              guest_cleanup_high: templateEntry.guest_cleanup_high,
            }
          : {}),
      }
      next.cookies[type] = [...next.cookies[type], created]
      return next
    })
    return newIndex
  }, [config.cookies, setConfig])

  const clearCookieInfo = useCallback((type: CookieType, index?: number) => {
    setCookieAccountInfos(prev => {
      const next = { ...prev }
      if (index === undefined) {
        config.cookies[type].forEach((entry, idx) => {
          const sk = getCookieStableInfoKey(entry.cookie, type, idx)
          if (sk) delete next[sk]
          delete next[getCookieInfoKey(type, idx)]
        })
      } else {
        const targetEntry = config.cookies[type][index]
        const sk = getCookieStableInfoKey(targetEntry?.cookie, type, index)
        const sharedByOthers = Boolean(sk) && (["main_cookies", "guest_cookies"] as CookieType[]).some(t =>
          config.cookies[t].some((e, i) => !(t === type && i === index) && getCookieStableInfoKey(e.cookie, t, i) === sk),
        )
        if (sk && !sharedByOthers) delete next[sk]
        delete next[getCookieInfoKey(type, index)]
      }
      saveAccountInfoCache(next)
      return next
    })
  }, [config.cookies])

  const removeCookie = useCallback((type: CookieType, index: number) => {
    const removedEntry = config.cookies[type][index]
    const removedStableKey = getCookieStableInfoKey(removedEntry?.cookie, type, index)
    const stillReferenced = Boolean(removedStableKey) && (["main_cookies", "guest_cookies"] as CookieType[]).some(t =>
      config.cookies[t].some((e, i) => !(t === type && i === index) && getCookieStableInfoKey(e.cookie, t, i) === removedStableKey),
    )
    setConfig(prev => {
      const next = structuredClone(prev)
      next.cookies[type] = next.cookies[type].filter((_, i) => i !== index)
      return next
    })
    setCookieAccountInfos(prev => {
      const next = removeCookieIndexedState(prev, type, index)
      if (removedStableKey && !stillReferenced) {
        delete next[removedStableKey]
      }
      saveAccountInfoCache(next)
      return next
    })
    setLoadingCookieInfo(prev => removeCookieIndexedState(prev, type, index))
    onCookieRemoved(type, index)
  }, [config.cookies, onCookieRemoved, setConfig])

  const removeGuestGroup = useCallback((indices: number[]) => {
    const sortedDesc = [...indices].sort((a, b) => b - a)
    const removedSet = new Set(indices)
    const candidateKeys = new Set(
      indices.map(idx => getCookieStableInfoKey(config.cookies.guest_cookies[idx]?.cookie, "guest_cookies", idx)).filter(Boolean),
    )
    const remainingKeys = new Set<string>()
    config.cookies.main_cookies.forEach((e, i) => {
      const k = getCookieStableInfoKey(e.cookie, "main_cookies", i)
      if (k) remainingKeys.add(k)
    })
    config.cookies.guest_cookies.forEach((e, i) => {
      if (removedSet.has(i)) return
      const k = getCookieStableInfoKey(e.cookie, "guest_cookies", i)
      if (k) remainingKeys.add(k)
    })
    setConfig(prev => {
      const next = structuredClone(prev)
      next.cookies.guest_cookies = next.cookies.guest_cookies.filter((_, i) => !removedSet.has(i))
      return next
    })
    setCookieAccountInfos(prev => {
      let next = prev
      for (const idx of sortedDesc) {
        next = removeCookieIndexedState(next, "guest_cookies", idx)
      }
      candidateKeys.forEach(k => {
        if (!remainingKeys.has(k)) delete next[k]
      })
      saveAccountInfoCache(next)
      return next
    })
    setLoadingCookieInfo(prev => {
      let next = prev
      for (const idx of sortedDesc) {
        next = removeCookieIndexedState(next, "guest_cookies", idx)
      }
      return next
    })
    for (const idx of sortedDesc) {
      onCookieRemoved("guest_cookies", idx)
    }
  }, [config.cookies, onCookieRemoved, setConfig])

  const updateCookie = useCallback(<K extends keyof CookieEntry,>(type: CookieType, index: number, field: K, value: CookieEntry[K]) => {
    setConfig(prev => {
      const next = structuredClone(prev)
      if (!next.cookies[type][index]) return prev
      next.cookies[type][index][field] = value
      return next
    })
    if (field === "cookie") clearCookieInfo(type, index)
  }, [clearCookieInfo, setConfig])

  const renameGuestGroup = useCallback((indices: number[], name: string) => {
    const primaryIdx = indices[0]
    if (primaryIdx === undefined) return
    updateCookie("guest_cookies", primaryIdx, "name", name)
  }, [updateCookie])

  const toggleGuestGroupPool = useCallback((indices: number[], enabled: boolean) => {
    setConfig(prev => {
      const next = structuredClone(prev)
      indices.forEach(idx => {
        if (next.cookies.guest_cookies[idx]) {
          next.cookies.guest_cookies[idx].load_balance_enabled = enabled
          if (enabled && !next.cookies.guest_cookies[idx].public_pool_scope) {
            next.cookies.guest_cookies[idx].public_pool_scope = "all"
          }
        }
      })
      return next
    })
  }, [setConfig])

  const setGuestGroupPoolMode = useCallback((indices: number[], mode: GuestPoolMode, info: AccountInfoData | null) => {
    if (mode !== "bound_only") {
      const vip = classify115VipStatus(info)
      if (!vip.playable) {
        showMsg("error", "该账号为普通用户或 VIP 已过期，115 非会员无法播放，禁止加入公共播放池")
        return
      }
    }
    setConfig(prev => {
      const next = structuredClone(prev)
      indices.forEach(idx => {
        const entry = next.cookies.guest_cookies[idx]
        if (!entry) return
        if (mode === "bound_only") {
          entry.load_balance_enabled = false
          entry.public_pool_scope = ""
        } else if (mode === "public_groups") {
          entry.load_balance_enabled = true
          entry.public_pool_scope = "groups"
        } else {
          entry.load_balance_enabled = true
          entry.public_pool_scope = "all"
        }
      })
      return next
    })
  }, [setConfig, showMsg])

  const addGuestPublicPoolGroup = useCallback((indices: number[], groupID: string) => {
    const group = embyGroups.find(g => g.id === groupID)
    if (!group) return
    setConfig(prev => {
      const next = structuredClone(prev)
      indices.forEach(idx => {
        const entry = next.cookies.guest_cookies[idx]
        if (!entry) return
        const existing = getPublicPoolGroups(entry)
        if (existing.some(g => g.id === group.id)) return
        entry.public_pool_groups = [...existing, { id: group.id, name: group.name }]
      })
      return next
    })
  }, [embyGroups, setConfig])

  const removeGuestPublicPoolGroup = useCallback((indices: number[], groupID: string) => {
    setConfig(prev => {
      const next = structuredClone(prev)
      indices.forEach(idx => {
        const entry = next.cookies.guest_cookies[idx]
        if (!entry) return
        entry.public_pool_groups = getPublicPoolGroups(entry).filter(g => g.id !== groupID)
      })
      return next
    })
  }, [setConfig])

  const addGuestBoundGroup = useCallback((indices: number[], groupID: string) => {
    const group = embyGroups.find(g => g.id === groupID)
    if (!group) return
    setConfig(prev => {
      const next = structuredClone(prev)
      indices.forEach(idx => {
        const entry = next.cookies.guest_cookies[idx]
        if (!entry) return
        const existing = getBoundEmbyGroups(entry)
        if (existing.some(g => g.id === group.id)) return
        entry.bound_emby_groups = [...existing, { id: group.id, name: group.name }]
      })
      return next
    })
  }, [embyGroups, setConfig])

  const removeGuestBoundGroup = useCallback((indices: number[], groupID: string) => {
    setConfig(prev => {
      const next = structuredClone(prev)
      indices.forEach(idx => {
        const entry = next.cookies.guest_cookies[idx]
        if (!entry) return
        entry.bound_emby_groups = getBoundEmbyGroups(entry).filter(g => g.id !== groupID)
      })
      return next
    })
  }, [setConfig])

  const toggleGuestGroupCleanup = useCallback((indices: number[], enabled: boolean) => {
    setConfig(prev => {
      const next = structuredClone(prev)
      indices.forEach(idx => {
        if (next.cookies.guest_cookies[idx]) {
          next.cookies.guest_cookies[idx].guest_cleanup_enabled = enabled
        }
      })
      return next
    })
  }, [setConfig])

  const updateGuestGroupCleanupLow = useCallback((indices: number[], value: number) => {
    setConfig(prev => {
      const next = structuredClone(prev)
      const primary = next.cookies.guest_cookies[indices[0]]
      const high = primary?.guest_cleanup_high ?? 90
      const clamped = Math.min(value, high - 5)
      indices.forEach(idx => {
        if (next.cookies.guest_cookies[idx]) {
          next.cookies.guest_cookies[idx].guest_cleanup_low = clamped
        }
      })
      return next
    })
  }, [setConfig])

  const updateGuestGroupCleanupHigh = useCallback((indices: number[], value: number) => {
    setConfig(prev => {
      const next = structuredClone(prev)
      const primary = next.cookies.guest_cookies[indices[0]]
      const low = primary?.guest_cleanup_low ?? 70
      const clamped = Math.max(value, low + 5)
      indices.forEach(idx => {
        if (next.cookies.guest_cookies[idx]) {
          next.cookies.guest_cookies[idx].guest_cleanup_high = clamped
        }
      })
      return next
    })
  }, [setConfig])

  const addEmbyUserBinding = useCallback((indices: number[], embyUserID: string) => {
    const user = embyUsers.find(item => item.emby_user_id === embyUserID)
    if (!user) return
    const targetSet = new Set(indices)
    setConfig(prev => {
      const next = structuredClone(prev)
      next.cookies.guest_cookies.forEach((entry, index) => {
        entry.bound_emby_users = getBoundEmbyUsers(entry).filter(bound => bound.id !== embyUserID)
        normalizeCookieBindings(entry)
        if (targetSet.has(index)) {
          entry.bound_emby_users = [
            ...getBoundEmbyUsers(entry),
            { id: user.emby_user_id, name: resolveEmbyUserName(embyUsers, user.emby_user_id, user.display_name, user.emby_user_name) },
          ]
          normalizeCookieBindings(entry)
        }
      })
      return next
    })
  }, [embyUsers, setConfig])

  const removeEmbyUserBinding = useCallback((indices: number[], embyUserID: string) => {
    setConfig(prev => {
      const next = structuredClone(prev)
      indices.forEach(idx => {
        const entry = next.cookies.guest_cookies[idx]
        if (!entry) return
        entry.bound_emby_users = getBoundEmbyUsers(entry).filter(user => user.id !== embyUserID)
        normalizeCookieBindings(entry)
      })
      return next
    })
  }, [setConfig])

  const mainUsedApps = useMemo(
    () => config.cookies.main_cookies.map(c => inferCookieAppLabel(c.name, c.cookie)).filter(Boolean),
    [config.cookies.main_cookies],
  )

  const mainInfo = useMemo(
    () => resolveAccountInfoForIndices(
      "main_cookies",
      config.cookies.main_cookies.map((_, i) => i),
      cookieAccountInfos,
      config.cookies.main_cookies,
    ),
    [config.cookies.main_cookies, cookieAccountInfos],
  )

  const mainLoading = useMemo(
    () => config.cookies.main_cookies.some((_, i) => Boolean(loadingCookieInfo[getCookieInfoKey("main_cookies", i)])),
    [config.cookies.main_cookies, loadingCookieInfo],
  )

  const isGuestGroupIssue = useCallback((group: GuestAccountGroup) => {
    const active = group.slots.some(s => isSlotActive(s.entry))
    if (!active) return true
    if (group.slots.some(s => !s.entry.enabled || !s.entry.cookie?.trim())) return true
    const info = resolveAccountInfoForIndices("guest_cookies", group.indices, cookieAccountInfos, config.cookies.guest_cookies)
    const vip = classify115VipStatus(info)
    if (!vip.playable || vip.kind === "vip_expiring") return true
    const primary = group.slots[0]?.entry
    if (getGuestPoolMode(primary) === "public_groups" && getPublicPoolGroups(primary).length === 0) return true
    if (info && info.total_size > 0 && (info.used_size / info.total_size) * 100 >= 85) return true
    return false
  }, [config.cookies.guest_cookies, cookieAccountInfos])

  const guestIssueCount = useMemo(
    () => guestGroups.filter(isGuestGroupIssue).length,
    [guestGroups, isGuestGroupIssue],
  )

  return {
    cookieAccountInfos,
    loadingCookieInfo,
    refreshingAll,
    signingInAll,
    signInResult,
    guestGroups,
    poolSummary,
    mainUsedApps,
    mainInfo,
    mainLoading,
    guestIssueCount,
    isGuestGroupIssue,
    hydrateAccountInfosFromConfig,
    fetchCookieAccountInfo,
    refreshAll115Accounts,
    handleSignInAll,
    handleCookieReady,
    addCookie,
    removeCookie,
    removeGuestGroup,
    updateCookie,
    renameGuestGroup,
    toggleGuestGroupPool,
    setGuestGroupPoolMode,
    addGuestPublicPoolGroup,
    removeGuestPublicPoolGroup,
    addGuestBoundGroup,
    removeGuestBoundGroup,
    toggleGuestGroupCleanup,
    updateGuestGroupCleanupLow,
    updateGuestGroupCleanupHigh,
    addEmbyUserBinding,
    removeEmbyUserBinding,
  }
}
