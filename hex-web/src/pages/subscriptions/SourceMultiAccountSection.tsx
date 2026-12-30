import { useCallback, useEffect, useRef, useState } from "react"
import {
  AlertCircle,
  CheckCircle2,
  ExternalLink,
  KeyRound,
  Plus,
  RefreshCw,
  RotateCw,
  ShieldCheck,
  Trash2,
  UserCheck,
} from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import {
  getCachedPluginAction,
  setCachedPluginAction,
} from "@/lib/pluginActionCache"
import { useToast } from "@/lib/toast"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import type { PluginAuthFlowSpec, PluginDescriptor } from "./types"
import {
  asStr,
  normalizeAccountList,
  type AccountsSnapshot,
  type ManagedAccountCard,
} from "./sourceMultiAccountUtils"

type Props = {
  plugin: PluginDescriptor
  instanceId: string
  oauthFlow: PluginAuthFlowSpec | null
  refreshNonce: number
  onEnsureInstance: () => Promise<string | null>
  onOpenOAuth: (targetInstanceId: string) => void
  onConfigPatched: (patch: Record<string, unknown>) => void
  onAccountsChanged: () => void
  onSubDialogOpenChange?: (open: boolean) => void
}

export default function SourceMultiAccountSection({
  plugin,
  instanceId,
  oauthFlow,
  refreshNonce,
  onEnsureInstance,
  onOpenOAuth,
  onConfigPatched,
  onAccountsChanged,
  onSubDialogOpenChange,
}: Props) {
  const { toast } = useToast()
  const pluginId = plugin.id
  const pluginDisplayName = plugin.manifest.display_name || pluginId
  const hasEntitlementsAction = Boolean(plugin.manifest.actions?.some(a => a.id === "entitlements"))
  const listActionId = pluginId === "dian115" && hasEntitlementsAction ? "entitlements" : "account_info"
  const isOAuthPrimary = Boolean(oauthFlow)

  const emptySnapshot: AccountsSnapshot = {
    accounts: [],
    totalCount: 0,
    availableCount: 0,
    totalPoints: null,
    message: "",
  }

  const readCachedSnapshot = useCallback(
    (targetInstanceId: string): AccountsSnapshot | null => {
      if (!targetInstanceId) return null
      const cached = getCachedPluginAction(pluginId, targetInstanceId, listActionId)
      if (!cached) return null
      return normalizeAccountList(pluginId, cached.data, cached.message)
    },
    [listActionId, pluginId],
  )

  const initialCached = readCachedSnapshot(instanceId)
  const [loading, setLoading] = useState(false)
  const [refreshing, setRefreshing] = useState(false)
  const [fromCache, setFromCache] = useState(Boolean(initialCached))
  const [loadError, setLoadError] = useState("")
  const [snapshot, setSnapshot] = useState<AccountsSnapshot>(() => initialCached ?? emptySnapshot)
  const requestSeqRef = useRef(0)

  // Add / re-login popup state
  const [addDialogOpen, setAddDialogOpen] = useState(false)
  const [addDialogReloginTarget, setAddDialogReloginTarget] = useState<string>("")
  const [addEmail, setAddEmail] = useState("")
  const [addPassword, setAddPassword] = useState("")
  const [addToken, setAddToken] = useState("")
  const [addShowTokenFallback, setAddShowTokenFallback] = useState(false)
  const [addCallbackOrToken, setAddCallbackOrToken] = useState("")
  const [addLabel, setAddLabel] = useState("")
  const [addSubmitting, setAddSubmitting] = useState(false)
  const [addError, setAddError] = useState("")

  // Remove confirmation dialog state
  const [removeTarget, setRemoveTarget] = useState<ManagedAccountCard | null>(null)
  const [removing, setRemoving] = useState(false)

  useEffect(() => {
    onSubDialogOpenChange?.(addDialogOpen || Boolean(removeTarget))
    return () => {
      onSubDialogOpenChange?.(false)
    }
  }, [addDialogOpen, removeTarget, onSubDialogOpenChange])

  const loadAccounts = useCallback(
    async (targetInstanceId: string, options?: { hydrateCache?: boolean }) => {
      const seq = ++requestSeqRef.current
      if (!targetInstanceId) {
        setSnapshot({
          accounts: [],
          totalCount: 0,
          availableCount: 0,
          totalPoints: null,
          message: "",
        })
        setFromCache(false)
        setLoading(false)
        setRefreshing(false)
        setLoadError("")
        return
      }

      let hasVisibleData = false
      if (options?.hydrateCache) {
        const cached = readCachedSnapshot(targetInstanceId)
        if (cached) {
          setSnapshot(cached)
          setFromCache(true)
          hasVisibleData = true
        } else {
          setSnapshot({
            accounts: [],
            totalCount: 0,
            availableCount: 0,
            totalPoints: null,
            message: "",
          })
          setFromCache(false)
        }
      } else {
        hasVisibleData = Boolean(readCachedSnapshot(targetInstanceId))
      }

      if (hasVisibleData) {
        setRefreshing(true)
        setLoading(false)
      } else {
        setLoading(true)
        setRefreshing(false)
      }
      setLoadError("")
      try {
        const res = await apiFetch(
          `/api/plugins/${encodeURIComponent(pluginId)}/instances/${encodeURIComponent(targetInstanceId)}/actions/${encodeURIComponent(listActionId)}`,
          { method: "POST", body: JSON.stringify({ params: {} }) },
        )
        const json = await res.json().catch(() => ({}))
        if (!res.ok) {
          throw new Error(json.error || json.message || `读取账号列表失败 (HTTP ${res.status})`)
        }
        if (seq !== requestSeqRef.current) return
        const data = (json.data && typeof json.data === "object" ? json.data : {}) as Record<string, unknown>
        const message = asStr(json.message)
        setCachedPluginAction(pluginId, targetInstanceId, listActionId, data, message)
        setSnapshot(normalizeAccountList(pluginId, data, message))
        setFromCache(false)
      } catch (err) {
        if (seq !== requestSeqRef.current) return
        setLoadError(getErrorMessage(err, "读取已登录账号失败"))
      } finally {
        if (seq === requestSeqRef.current) {
          setLoading(false)
          setRefreshing(false)
        }
      }
    },
    [listActionId, pluginId, readCachedSnapshot],
  )

  useEffect(() => {
    void loadAccounts(instanceId, { hydrateCache: true })
  }, [instanceId, refreshNonce, loadAccounts])

  const persistConfigPatch = async (targetInstanceId: string, patch: Record<string, unknown>) => {
    const res = await apiFetch(
      `/api/plugins/${encodeURIComponent(pluginId)}/instances/${encodeURIComponent(targetInstanceId)}/ui-config`,
      { method: "PATCH", body: JSON.stringify(patch) },
    )
    const json = await res.json().catch(() => ({}))
    if (!res.ok) {
      throw new Error(json.error || json.message || `保存账号配置失败 (HTTP ${res.status})`)
    }
    onConfigPatched(patch)
  }

  const openPasswordLoginModal = (prefillEmail = "") => {
    setAddDialogReloginTarget(prefillEmail)
    setAddEmail(prefillEmail)
    setAddPassword("")
    setAddToken("")
    setAddShowTokenFallback(false)
    setAddCallbackOrToken("")
    setAddLabel("")
    setAddError("")
    setAddDialogOpen(true)
  }

  const handlePrimaryAddClick = async () => {
    if (isOAuthPrimary) {
      const targetId = instanceId || (await onEnsureInstance())
      if (!targetId) return
      onOpenOAuth(targetId)
      return
    }
    openPasswordLoginModal("")
  }

  const handleOpenManualTokenClick = () => {
    openPasswordLoginModal("")
  }

  const handleCardRelogin = async (acc: ManagedAccountCard) => {
    if (isOAuthPrimary) {
      const targetId = instanceId || (await onEnsureInstance())
      if (!targetId) return
      onOpenOAuth(targetId)
      return
    }
    openPasswordLoginModal(acc.email)
  }

  const submitAddAccount = async () => {
    setAddError("")
    let params: Record<string, unknown>
    if (isOAuthPrimary) {
      const raw = addCallbackOrToken.trim()
      if (!raw) {
        setAddError("请粘贴授权回调链接、授权码或 hdt_ Token")
        return
      }
      params = raw.startsWith("hdt_") || raw.toLowerCase().startsWith("bearer ")
        ? { access_token: raw }
        : { callback_url: raw }
      if (addLabel.trim()) {
        params.label = addLabel.trim()
      }
    } else {
      const email = addEmail.trim()
      const password = addPassword.trim()
      const token = addToken.trim()
      if (!token && (!email || !password)) {
        setAddError("请填写登录邮箱与密码（或展开下方填入 portal_token Cookie 兜底）")
        return
      }
      params = {}
      if (email) params.email = email
      if (password) params.password = password
      if (token) params.token = token
    }

    setAddSubmitting(true)
    try {
      const targetId = instanceId || (await onEnsureInstance())
      if (!targetId) {
        setAddSubmitting(false)
        return
      }
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(pluginId)}/instances/${encodeURIComponent(targetId)}/actions/add_account`,
        { method: "POST", body: JSON.stringify({ params }) },
      )
      const json = await res.json().catch(() => ({}))
      if (!res.ok || json.ok === false) {
        throw new Error(json.error || json.message || `添加账号失败 (HTTP ${res.status})`)
      }
      const patch =
        json.data && typeof json.data === "object" && json.data.config_patch && typeof json.data.config_patch === "object"
          ? (json.data.config_patch as Record<string, unknown>)
          : null
      if (!patch) {
        throw new Error("验证成功，但插件未返回账号持久化补丁")
      }
      await persistConfigPatch(targetId, patch)
      setAddDialogOpen(false)
      toast({ variant: "success", text: asStr(json.message) || "已添加账号" })
      await loadAccounts(targetId)
      onAccountsChanged()
    } catch (err) {
      setAddError(getErrorMessage(err, "登录验证失败"))
    } finally {
      setAddSubmitting(false)
    }
  }

  const confirmRemoveAccount = async () => {
    if (!removeTarget || !instanceId) return
    setRemoving(true)
    try {
      const params: Record<string, unknown> = { account_index: removeTarget.index }
      if (removeTarget.key) params.account_key = removeTarget.key
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(pluginId)}/instances/${encodeURIComponent(instanceId)}/actions/remove_account`,
        { method: "POST", body: JSON.stringify({ params }) },
      )
      const json = await res.json().catch(() => ({}))
      if (!res.ok || json.ok === false) {
        throw new Error(json.error || json.message || `移除账号失败 (HTTP ${res.status})`)
      }
      const patch =
        json.data && typeof json.data === "object" && json.data.config_patch && typeof json.data.config_patch === "object"
          ? (json.data.config_patch as Record<string, unknown>)
          : null
      if (!patch) {
        throw new Error("移除失败：插件未返回配置更新补丁")
      }
      await persistConfigPatch(instanceId, patch)
      setRemoveTarget(null)
      toast({ variant: "success", text: asStr(json.message) || "已移除账号" })
      await loadAccounts(instanceId)
      onAccountsChanged()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "移除账号失败") })
    } finally {
      setRemoving(false)
    }
  }

  const { accounts, totalCount, availableCount, totalPoints } = snapshot
  const countBadgeVariant =
    totalCount === 0
      ? "outline"
      : availableCount === totalCount
        ? "success"
        : availableCount > 0
          ? "warning"
          : "destructive"

  return (
    <>
      <div
        className="space-y-3 rounded-xl border border-border/80 bg-muted/25 p-3.5"
        data-multi-account-section={pluginId}
      >
        {/* Header Bar */}
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="font-medium text-foreground">已登录账号</span>
            <Badge variant={countBadgeVariant}>
              {totalCount === 0 ? "未登录" : `${availableCount}/${totalCount} 可用`}
            </Badge>
            {totalCount > 0 && totalPoints !== null && (
              <Badge variant="outline">总积分 {totalPoints}</Badge>
            )}
            {refreshing && (
              <Badge variant="outline" className="text-[10px] font-normal text-muted-foreground">
                {fromCache ? "缓存已显示 · 后台刷新中..." : "刷新中..."}
              </Badge>
            )}
          </div>
          <div className="flex flex-wrap items-center gap-1.5">
            {instanceId && (
              <Button
                type="button"
                size="sm"
                variant="ghost"
                className="h-7 px-2 text-xs"
                disabled={loading || refreshing}
                aria-label="刷新账号状态"
                onClick={() => void loadAccounts(instanceId)}
              >
                <RefreshCw className={`h-3.5 w-3.5 ${loading || refreshing ? "animate-spin" : ""}`} />
              </Button>
            )}
            {isOAuthPrimary && (
              <Button
                type="button"
                size="sm"
                variant="outline"
                className="h-7 px-2.5 text-xs"
                onClick={handleOpenManualTokenClick}
              >
                <KeyRound className="mr-1 h-3 w-3" />
                Token 添加
              </Button>
            )}
            <Button
              type="button"
              size="sm"
              variant="default"
              className="h-7 px-2.5 text-xs"
              onClick={() => void handlePrimaryAddClick()}
            >
              {isOAuthPrimary ? (
                <>
                  <ExternalLink className="mr-1 h-3 w-3" />
                  + 添加账号
                </>
              ) : (
                <>
                  <Plus className="mr-1 h-3.5 w-3.5" />
                  添加账号
                </>
              )}
            </Button>
          </div>
        </div>

        {/* Status / Error Feedback */}
        {loadError && (
          <div className="flex items-center justify-between gap-2 rounded-lg border border-rose-500/30 bg-rose-500/10 px-2.5 py-2 text-[11px] text-rose-600 dark:text-rose-400">
            <span className="flex items-center gap-1.5">
              <AlertCircle className="h-3.5 w-3.5 shrink-0" />
              {fromCache ? `后台刷新失败（当前显示缓存）：${loadError}` : loadError}
            </span>
            {instanceId && (
              <Button
                type="button"
                size="sm"
                variant="ghost"
                className="h-6 px-2 text-[11px]"
                onClick={() => void loadAccounts(instanceId)}
              >
                重试
              </Button>
            )}
          </div>
        )}

        {/* Account Small Cards Grid or Empty State */}
        {loading && accounts.length === 0 ? (
          <div className="rounded-lg border border-dashed border-border/70 bg-background/50 px-3 py-4 text-center text-[11px] text-muted-foreground">
            正在同步已登录账号状态...
          </div>
        ) : accounts.length === 0 ? (
          <div className="flex flex-col items-start justify-between gap-2.5 rounded-lg border border-dashed border-border/80 bg-background/60 p-3 sm:flex-row sm:items-center">
            <div className="space-y-0.5">
              <div className="font-medium text-foreground">暂未登录账号</div>
              <p className="text-[11px] text-muted-foreground">
                {isOAuthPrimary
                  ? "点击「+ 添加账号」弹窗完成 OAuth 授权，每添加一个账号都会在这里显示一张账号小卡片并自动负载均衡（授权页请勾选「解锁资源」）。"
                  : "点击「+ 添加账号」弹窗填写邮箱与密码登录，每添加一个账号都会在这里显示一张账号小卡片并自动负载均衡。"}
              </p>
            </div>
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
            {accounts.map(acc => (
              <div
                key={`${acc.index}-${acc.key}`}
                data-account-card-index={acc.index}
                className="flex flex-col justify-between gap-2 rounded-xl border border-border/80 bg-background/95 p-3 shadow-xs"
              >
                <div className="space-y-1.5">
                  <div className="flex items-start justify-between gap-2">
                    <div className="min-w-0">
                      <div className="flex items-center gap-1.5">
                        <span className="truncate font-medium text-foreground" title={acc.title}>
                          {acc.title}
                        </span>
                        {acc.isPrimary && (
                          <span className="shrink-0 rounded bg-primary/12 px-1.5 py-0.5 text-[10px] font-medium text-primary">
                            主号
                          </span>
                        )}
                      </div>
                      {acc.subtitle && (
                        <div className="truncate font-mono text-[10px] text-muted-foreground" title={acc.subtitle}>
                          {acc.subtitle}
                        </div>
                      )}
                    </div>
                    <div className="flex shrink-0 items-center gap-1">
                      {acc.vipLabel && (
                        <Badge variant="primary" className="px-1.5 py-0 text-[10px]">
                          {acc.vipLabel}
                        </Badge>
                      )}
                      {acc.ok ? (
                        acc.inCooldown ? (
                          <Badge variant="warning" className="px-1.5 py-0 text-[10px]">
                            冷却 {acc.cooldownSec}s
                          </Badge>
                        ) : (
                          <Badge variant="success" className="px-1.5 py-0 text-[10px]">
                            <CheckCircle2 className="mr-0.5 h-2.5 w-2.5" />
                            可用
                          </Badge>
                        )
                      ) : (
                        <Badge variant="destructive" className="px-1.5 py-0 text-[10px]">
                          异常
                        </Badge>
                      )}
                    </div>
                  </div>

                  {acc.ok ? (
                    <div className="flex flex-wrap items-center gap-1.5 text-[11px] text-muted-foreground">
                      {acc.points !== null && (
                        <span className="rounded-md bg-muted/60 px-1.5 py-0.5 font-medium text-foreground">
                          积分 {acc.points}
                        </span>
                      )}
                      {acc.quotaText && (
                        <span className="rounded-md bg-muted/60 px-1.5 py-0.5">{acc.quotaText}</span>
                      )}
                      {acc.extraQuotaText && (
                        <span className="rounded-md bg-muted/60 px-1.5 py-0.5">{acc.extraQuotaText}</span>
                      )}
                      {acc.checkedInToday !== null && (
                        <span
                          title={acc.lastCheckinResult || undefined}
                          className={`rounded-md px-1.5 py-0.5 ${
                            acc.checkedInToday
                              ? "bg-emerald-500/12 text-emerald-600 dark:text-emerald-400"
                              : "bg-muted/60 text-muted-foreground"
                          }`}
                        >
                          {acc.checkedInToday ? "今日已签" : "今日未签"}
                        </span>
                      )}
                    </div>
                  ) : (
                    <div className="rounded-md bg-rose-500/10 px-2 py-1 text-[11px] text-rose-600 dark:text-rose-400">
                      {acc.error || "登录态已失效，请重新登录"}
                    </div>
                  )}
                </div>

                <div className="flex items-center justify-end gap-1.5 border-t border-border/60 pt-2">
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    className="h-6 px-2 text-[11px]"
                    onClick={() => void handleCardRelogin(acc)}
                  >
                    <RotateCw className="mr-1 h-3 w-3" />
                    {isOAuthPrimary ? "重新授权" : "重新登录"}
                  </Button>
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    className="h-6 px-2 text-[11px] text-rose-500 hover:bg-rose-500/10 hover:text-rose-600"
                    onClick={() => setRemoveTarget(acc)}
                  >
                    <Trash2 className="mr-1 h-3 w-3" />
                    移除
                  </Button>
                </div>
              </div>
            ))}
          </div>
        )}
      </div>

      {/* Login / Add Account Modal */}
      <Dialog
        open={addDialogOpen}
        onOpenChange={open => {
          if (addSubmitting) return
          setAddDialogOpen(open)
        }}
      >
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              {isOAuthPrimary ? <KeyRound className="h-4 w-4 text-primary" /> : <UserCheck className="h-4 w-4 text-primary" />}
              {isOAuthPrimary
                ? `添加${pluginDisplayName}账号（Token / 回调）`
                : addDialogReloginTarget
                  ? `重新登录${pluginDisplayName}账号`
                  : `添加${pluginDisplayName}账号`}
            </DialogTitle>
            <DialogDescription>
              {isOAuthPrimary
                ? "粘贴栖影授权后跳转的回调链接、授权码或 hdt_ Token，验证成功后自动新增一张账号小卡片。"
                : "输入账号邮箱与密码校验登录，验证成功后自动新增一张账号小卡片；重复登录同一邮箱则原地刷新凭证。"}
            </DialogDescription>
          </DialogHeader>

          <form
            className="space-y-3 text-xs"
            onSubmit={e => {
              e.preventDefault()
              void submitAddAccount()
            }}
          >
            {addError && (
              <div className="flex items-start gap-1.5 rounded-lg border border-rose-500/30 bg-rose-500/10 px-2.5 py-2 text-[11px] text-rose-600 dark:text-rose-400">
                <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                <span>{addError}</span>
              </div>
            )}

            {isOAuthPrimary ? (
              <>
                <div className="space-y-1">
                  <Label htmlFor="source-add-oauth-token" className="text-xs">
                    回调链接 / 授权码 / hdt_ Token <span className="text-rose-500">*</span>
                  </Label>
                  <Input
                    id="source-add-oauth-token"
                    type="password"
                    autoComplete="off"
                    placeholder="粘贴 http://.../callback?code=hdc_... 或 hdt_..."
                    value={addCallbackOrToken}
                    onChange={e => setAddCallbackOrToken(e.target.value)}
                    disabled={addSubmitting}
                    autoFocus
                  />
                </div>
                <div className="space-y-1">
                  <Label htmlFor="source-add-oauth-label" className="text-xs">
                    账号备注名（可选）
                  </Label>
                  <Input
                    id="source-add-oauth-label"
                    type="text"
                    placeholder="留空自动使用栖影昵称"
                    value={addLabel}
                    onChange={e => setAddLabel(e.target.value)}
                    disabled={addSubmitting}
                  />
                </div>
              </>
            ) : (
              <>
                <div className="space-y-1">
                  <Label htmlFor="source-add-email" className="text-xs">
                    登录邮箱
                  </Label>
                  <Input
                    id="source-add-email"
                    type="email"
                    autoComplete="username"
                    placeholder="example@domain.com"
                    value={addEmail}
                    onChange={e => setAddEmail(e.target.value)}
                    disabled={addSubmitting}
                    autoFocus={!addDialogReloginTarget}
                  />
                </div>
                <div className="space-y-1">
                  <Label htmlFor="source-add-password" className="text-xs">
                    登录密码
                  </Label>
                  <Input
                    id="source-add-password"
                    type="password"
                    autoComplete="current-password"
                    placeholder="请输入登录密码"
                    value={addPassword}
                    onChange={e => setAddPassword(e.target.value)}
                    disabled={addSubmitting}
                    autoFocus={Boolean(addDialogReloginTarget)}
                  />
                </div>
                <div className="rounded-lg border border-border/70 bg-muted/25 px-3 py-2">
                  <button
                    type="button"
                    className="flex w-full items-center justify-between text-left text-[11px] font-medium text-muted-foreground hover:text-foreground"
                    onClick={() => setAddShowTokenFallback(v => !v)}
                  >
                    <span className="flex items-center gap-1.5">
                      <ShieldCheck className="h-3.5 w-3.5" />
                      遇到人机校验失败？填入 portal_token Cookie 兜底
                    </span>
                    <span>{addShowTokenFallback ? "收起" : "展开"}</span>
                  </button>
                  {addShowTokenFallback && (
                    <div className="mt-2 space-y-1">
                      <Label htmlFor="source-add-cookie-token" className="text-[11px]">
                        portal_token（可选，填写后优先使用此凭证登录）
                      </Label>
                      <Input
                        id="source-add-cookie-token"
                        type="password"
                        autoComplete="off"
                        className="font-mono"
                        placeholder="粘贴 portal_token 值或完整 Cookie"
                        value={addToken}
                        onChange={e => setAddToken(e.target.value)}
                        disabled={addSubmitting}
                      />
                    </div>
                  )}
                </div>
              </>
            )}

            <DialogFooter className="pt-2">
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={addSubmitting}
                onClick={() => setAddDialogOpen(false)}
              >
                取消
              </Button>
              <Button type="submit" size="sm" disabled={addSubmitting}>
                {addSubmitting ? "校验登录中..." : "登录并添加"}
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>

      {/* Confirm Remove Account Modal */}
      <Dialog
        open={Boolean(removeTarget)}
        onOpenChange={open => {
          if (!open && !removing) setRemoveTarget(null)
        }}
      >
        <DialogContent className="max-w-sm">
          <DialogHeader>
            <DialogTitle>确认移除账号</DialogTitle>
            <DialogDescription>
              确定要移除账号「{removeTarget?.title || ""}」吗？移除后该账号的登录凭证和缓存会话会被删除，不影响其他已登录账号。
            </DialogDescription>
          </DialogHeader>
          <DialogFooter className="pt-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={removing}
              onClick={() => setRemoveTarget(null)}
            >
              取消
            </Button>
            <Button
              type="button"
              variant="destructive"
              size="sm"
              disabled={removing}
              onClick={() => void confirmRemoveAccount()}
            >
              {removing ? "移除中..." : "确认移除"}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  )
}
