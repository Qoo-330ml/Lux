import { useEffect, useMemo, useState } from "react"
import { Check, Copy, ExternalLink, ListFilter, QrCode, Rss, Trash2 } from "lucide-react"
import { apiFetch, isUnifiedLuxSpa } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { invalidatePluginInstanceCache } from "@/lib/pluginActionCache"
import { useToast } from "@/lib/toast"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Textarea } from "@/components/ui/textarea"
import { Label } from "@/components/ui/label"
import { Badge } from "@/components/ui/badge"
import { Switch } from "@/components/ui/switch"
import SlidePanel from "@/components/SlidePanel"
import PluginAuthModal from "@/components/PluginAuthModal"
import PluginSchemaForm from "@/components/PluginSchemaForm"
import { JoinedTGChannelsDialog, type JoinedTGChannel } from "./SourceAuxDialogs"
import SourceMultiAccountSection from "./SourceMultiAccountSection"
import {
  groupPluginConfigFields,
  hasOAuthFlowAuth,
  maskRSSURL,
  TOP_LEVEL_FIELDS,
  type PluginConfigField,
  type SourceEditorDraft,
} from "./sourcePluginUtils"
import type { PluginAuthFlowSpec } from "./types"

type Props = {
  draft: SourceEditorDraft | null
  copiedRSSKey: string
  onCopyRSSLink: (key: string, url: string) => void
  onClose: () => void
  onSaved: () => Promise<void> | void
  onDeleted: () => Promise<void> | void
  onCatalogRefresh: () => void
}

export default function SourceInstanceEditorDrawer({
  draft,
  copiedRSSKey,
  onCopyRSSLink,
  onClose,
  onSaved,
  onDeleted,
  onCatalogRefresh,
}: Props) {
  const { toast } = useToast()
  const open = Boolean(draft)
  const selectedPlugin = draft?.plugin ?? null
  const editingId = draft?.editingId ?? ""

  const [name, setName] = useState("")
  const [enabled, setEnabled] = useState(true)
  const [useProxy, setUseProxy] = useState(false)
  const [minInterval, setMinInterval] = useState("1.5")
  const [jitterRatio, setJitterRatio] = useState("0.2")
  const [fieldValues, setFieldValues] = useState<Record<string, string | number | boolean>>({})
  const [hasToken, setHasToken] = useState(false)
  const [hasPassword, setHasPassword] = useState(false)
  const [hasPasskey, setHasPasskey] = useState(false)
  const [autoRSSURL, setAutoRSSURL] = useState("")
  const [legacyUsername, setLegacyUsername] = useState("")
  const [discoveringFormRSS, setDiscoveringFormRSS] = useState(false)
  const [saving, setSaving] = useState(false)
  const [activeInstanceId, setActiveInstanceId] = useState("")
  const [accountsRefreshNonce, setAccountsRefreshNonce] = useState(0)
  const [accountSubDialogOpen, setAccountSubDialogOpen] = useState(false)

  const [authModalFlow, setAuthModalFlow] = useState<PluginAuthFlowSpec | null>(null)
  const [authModalInstanceId, setAuthModalInstanceId] = useState("")
  const [oauthAccountLabel, setOAuthAccountLabel] = useState("")
  const [channelPickerOpen, setChannelPickerOpen] = useState(false)
  const [loadingChannels, setLoadingChannels] = useState(false)
  const [joinedChannels, setJoinedChannels] = useState<JoinedTGChannel[]>([])

  const oauthFlow = useMemo(
    () => selectedPlugin?.manifest.auth_flows?.find(f => f.kind === "oauth") ?? null,
    [selectedPlugin],
  )
  const supportsMultiAccount = useMemo(() => {
    const actions = selectedPlugin?.manifest.actions || []
    return actions.some(a => a.id === "add_account") && actions.some(a => a.id === "remove_account")
  }, [selectedPlugin])

  useEffect(() => {
    if (!draft) return
    setActiveInstanceId(draft.editingId)
    setName(draft.name)
    setEnabled(draft.enabled)
    setUseProxy(Boolean(draft.useProxy))
    setMinInterval(draft.minInterval)
    setJitterRatio(draft.jitterRatio)
    setFieldValues(draft.fieldValues)
    setHasToken(draft.hasToken)
    setHasPassword(draft.hasPassword)
    setHasPasskey(draft.hasPasskey)
    setAutoRSSURL(draft.autoRSSURL)
    setLegacyUsername(draft.legacyUsername || "")
    setAuthModalFlow(null)
    setAuthModalInstanceId("")
    setAccountSubDialogOpen(false)
    setAccountsRefreshNonce(0)
    const labelKey =
      draft.plugin?.manifest.auth_flows?.find(f => f.kind === "oauth")?.account_label_field ||
      "channel_account_label"
    setOAuthAccountLabel(String(draft.fieldValues[labelKey] ?? "").trim())
    setChannelPickerOpen(false)
  }, [draft])

  const groupedFormFields = useMemo(
    () => groupPluginConfigFields(selectedPlugin),
    [selectedPlugin],
  )

  const existingChannelSet = useMemo(() => {
    const raw = String(fieldValues.channels ?? "")
    const parts = raw
      .split(/[,;\n，]+/)
      .map(s => s.trim().toLowerCase())
      .filter(Boolean)
    return new Set(parts)
  }, [fieldValues.channels])

  const hasTGAuthConfigured =
    selectedPlugin?.id === "tg" &&
    (hasToken ||
      String(fieldValues.token ?? "").trim() !== "" ||
      Number(fieldValues.api_id) > 0)

  const oauthChannelSchemaField = useMemo(() => {
    if (!oauthFlow?.channel_field) return null
    return (
      selectedPlugin?.manifest.config_schema?.fields?.find(
        f => f.key === oauthFlow.channel_field,
      ) ?? null
    )
  }, [oauthFlow, selectedPlugin])

  const oauthChannelOptions = useMemo(() => {
    if (!oauthChannelSchemaField) return []
    if (Array.isArray(oauthChannelSchemaField.option_items) && oauthChannelSchemaField.option_items.length > 0) {
      return oauthChannelSchemaField.option_items
    }
    return (oauthChannelSchemaField.options || []).map(v => ({ value: v, label: v, description: "" }))
  }, [oauthChannelSchemaField])

  const activeOAuthChannel = oauthFlow?.channel_field
    ? String(
        fieldValues[oauthFlow.channel_field] ??
          oauthChannelSchemaField?.default ??
          oauthChannelOptions[0]?.value ??
          "",
      ).trim()
    : ""
  const activeOAuthChannelOption =
    oauthChannelOptions.find(opt => opt.value === activeOAuthChannel) ?? oauthChannelOptions[0] ?? null
  const hasOAuthAuth = hasOAuthFlowAuth(oauthFlow, fieldValues)
  const oauthAuthorizedChannel = String(fieldValues.channel_authorized_channel ?? "").trim().toLowerCase()
  const oauthBadgeLabel =
    (!oauthAuthorizedChannel || oauthAuthorizedChannel === activeOAuthChannel.toLowerCase()) && oauthAccountLabel
      ? oauthAccountLabel
      : activeOAuthChannelOption?.label || activeOAuthChannel || "已授权"

  const buildInstancePayload = (targetId: string) => {
    if (!selectedPlugin) return null
    const extra: Record<string, unknown> = {}
    const payload: Record<string, unknown> = {
      id: targetId || undefined,
      name: name.trim(),
      category: "source",
      type: selectedPlugin.id,
      enabled,
      use_proxy: useProxy,
      host_policy: {
        min_interval_sec: Number(minInterval) || 1.5,
        jitter_ratio: Number(jitterRatio) || 0.2,
        max_concurrent: 2,
      },
      extra,
    }
    for (const f of selectedPlugin.manifest.config_schema?.fields || []) {
      const isHidden = f.type === "hidden" || Boolean(f.hidden)
      if (isHidden && targetId) {
        continue
      }
      const v = fieldValues[f.key]
      if (TOP_LEVEL_FIELDS.has(f.key)) {
        if (f.type === "password" && v === "") continue
        payload[f.key] = v
      } else {
        if (isHidden && (v === undefined || v === null || v === "")) continue
        extra[f.key] = f.type === "number" ? Number(v) || 0 : v
      }
    }
    if (!("username" in payload) && legacyUsername) {
      payload.username = legacyUsername
    }
    return payload
  }

  const ensureInstanceSaved = async (): Promise<string | null> => {
    if (activeInstanceId) return activeInstanceId
    if (!selectedPlugin) return null
    if (!name.trim()) {
      toast({ variant: "error", text: "请先填写实例名称" })
      return null
    }
    const payload = buildInstancePayload("")
    if (!payload) return null
    setSaving(true)
    try {
      const res = await apiFetch(`/api/plugins/${encodeURIComponent(selectedPlugin.id)}/instances`, {
        method: "POST",
        body: JSON.stringify(payload),
      })
      const savedJson = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(savedJson.error || "自动创建实例失败")
      }
      const createdId = String(savedJson?.id || savedJson?.instance?.id || "").trim()
      if (!createdId) {
        throw new Error("创建实例成功但未返回实例 ID")
      }
      setActiveInstanceId(createdId)
      await onSaved()
      return createdId
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "创建实例失败") })
      return null
    } finally {
      setSaving(false)
    }
  }

  const saveInstance = async () => {
    if (!selectedPlugin) return
    if (!name.trim()) {
      toast({ variant: "error", text: "实例名称不能为空" })
      return
    }
    const targetId = activeInstanceId || editingId
    const payload = buildInstancePayload(targetId)
    if (!payload) return
    setSaving(true)
    try {
      const endpoint = targetId
        ? `/api/plugins/${encodeURIComponent(selectedPlugin.id)}/instances/${encodeURIComponent(targetId)}`
        : `/api/plugins/${encodeURIComponent(selectedPlugin.id)}/instances`
      const res = await apiFetch(endpoint, {
        method: targetId ? "PUT" : "POST",
        body: JSON.stringify(payload),
      })
      const savedJson = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(savedJson.error || "保存资源源失败")
      }
      const savedAutoRSS =
        selectedPlugin.id === "pt" && typeof savedJson?.instance?.extra?.auto_rss_url === "string"
          ? savedJson.instance.extra.auto_rss_url.trim()
          : ""
      toast({
        variant: "success",
        text: savedAutoRSS ? "资源源实例已保存，并已自动生成 RSS 链接" : "资源源实例已保存",
      })
      onClose()
      await onSaved()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "保存失败") })
    } finally {
      setSaving(false)
    }
  }

  const deleteInstance = async () => {
    const targetId = activeInstanceId || editingId
    if (!targetId || !selectedPlugin) return
    const label = name || targetId
    if (!window.confirm(`确定删除资源源「${label}」吗？`)) return
    try {
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(selectedPlugin.id)}/instances/${encodeURIComponent(targetId)}`,
        { method: "DELETE" },
      )
      if (!res.ok) throw new Error("删除失败")
      invalidatePluginInstanceCache(selectedPlugin.id, targetId)
      toast({ variant: "success", text: `已删除源实例 ${label}` })
      onClose()
      await onDeleted()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "删除失败") })
    }
  }

  const discoverFormRSS = async () => {
    if (!selectedPlugin || selectedPlugin.id !== "pt") return
    const formToken = String(fieldValues.token ?? "").trim()
    const formPasskey = String(fieldValues.passkey ?? "").trim()
    const useSavedInstance = Boolean(editingId) && formToken === "" && formPasskey === ""
    if (!useSavedInstance && formToken === "" && formPasskey === "") {
      toast({ variant: "error", text: "请先填写 Cookie 或 Passkey，再提取自动 RSS" })
      return
    }
    setDiscoveringFormRSS(true)
    try {
      const res = useSavedInstance
        ? await apiFetch(
            `/api/plugins/pt/instances/${encodeURIComponent(editingId)}/actions/discover_rss`,
            { method: "POST", body: JSON.stringify({ params: { force: true, use_proxy: useProxy } }) },
          )
        : await apiFetch("/api/plugins/pt/actions/discover_rss", {
            method: "POST",
            body: JSON.stringify({
              params: {
                name: name.trim(),
                site_id: String(fieldValues.site_id ?? "").trim(),
                driver: String(fieldValues.driver ?? "nexusphp").trim(),
                base_url: String(fieldValues.base_url ?? "").trim(),
                api_url: String(fieldValues.api_url ?? "").trim(),
                token: formToken,
                passkey: formPasskey,
                rss_url: String(fieldValues.rss_url ?? "").trim(),
                feed_mode: String(fieldValues.feed_mode ?? "auto").trim(),
                auto_confirm_announcement: fieldValues.auto_confirm_announcement !== false,
                user_agent: String(fieldValues.user_agent ?? "").trim(),
                site_config_yaml: String(fieldValues.site_config_yaml ?? ""),
                use_proxy: useProxy,
              },
            }),
          })
      const json = await res.json().catch(() => ({}))
      if (!res.ok || json.ok === false) {
        throw new Error(json.error || json.message || `提取 RSS 失败 (HTTP ${res.status})`)
      }
      const data = (json.data || {}) as Record<string, unknown>
      const pk = typeof data.passkey === "string" ? data.passkey.trim() : ""
      const autoURL = typeof data.auto_rss_url === "string" ? data.auto_rss_url.trim() : ""
      if (pk) {
        if (!useSavedInstance) {
          setFieldValues(prev => ({ ...prev, passkey: pk }))
        }
        setHasPasskey(true)
      }
      if (autoURL) {
        setAutoRSSURL(autoURL)
      }
      toast({
        variant: "success",
        text: json.message || (autoURL ? "已自动提取 Passkey 并生成 RSS 链接" : "探测完成"),
      })
      if (useSavedInstance) {
        onCatalogRefresh()
      }
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "自动提取 RSS 失败") })
    } finally {
      setDiscoveringFormRSS(false)
    }
  }

  const openAuthWizard = (flow: PluginAuthFlowSpec, explicitInstanceId?: string) => {
    if (!selectedPlugin) return
    if (selectedPlugin.id === "tg") {
      const apiId = Number(fieldValues.api_id) || 0
      const apiHash = String(fieldValues.api_hash ?? "").trim()
      if (apiId <= 0 || !apiHash) {
        toast({ variant: "error", text: "请先填写 Telegram API ID 和 API Hash（在 my.telegram.org 申请）" })
        return
      }
    }
    setAuthModalInstanceId(explicitInstanceId ?? activeInstanceId ?? editingId ?? "")
    setAuthModalFlow(flow)
  }

  const fetchJoinedChannels = async () => {
    if (!selectedPlugin) return
    const formToken = String(fieldValues.token ?? "").trim()
    const apiId = Number(fieldValues.api_id) || 0
    const apiHash = String(fieldValues.api_hash ?? "").trim()
    const proxyUrl = String(fieldValues.proxy_url ?? "").trim()

    let endpoint: string
    let params: Record<string, unknown>
    if (formToken) {
      if (apiId <= 0 || !apiHash) {
        toast({ variant: "error", text: "请先填写 API ID 和 API Hash" })
        return
      }
      endpoint = `/api/plugins/${encodeURIComponent(selectedPlugin.id)}/actions/list_channels`
      params = { api_id: apiId, api_hash: apiHash, token: formToken, proxy_url: proxyUrl, use_proxy: useProxy }
    } else if (editingId && hasToken) {
      endpoint = `/api/plugins/${encodeURIComponent(selectedPlugin.id)}/instances/${encodeURIComponent(editingId)}/actions/list_channels`
      params = { use_proxy: useProxy }
    } else {
      toast({ variant: "error", text: "请先完成 Telegram 扫码登录（或填入 Session）后再读取已加入频道" })
      return
    }

    setLoadingChannels(true)
    try {
      const res = await apiFetch(endpoint, { method: "POST", body: JSON.stringify({ params }) })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(data.error || "拉取已加入频道失败")
      }
      const list = (data.data?.channels || []) as JoinedTGChannel[]
      setJoinedChannels(list)
      setChannelPickerOpen(true)
      if (list.length === 0) {
        toast({ variant: "info", text: "当前账号未发现已加入的频道或群组" })
      }
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "读取已加入频道失败") })
    } finally {
      setLoadingChannels(false)
    }
  }

  const appendPickedChannels = (pickedTargets: string[]) => {
    if (pickedTargets.length === 0) return
    const existing = String(fieldValues.channels ?? "")
      .split(/[,;\n，]+/)
      .map(s => s.trim())
      .filter(Boolean)
    const seen = new Set(existing.map(s => s.toLowerCase()))
    const merged = [...existing]
    let added = 0
    for (const target of pickedTargets) {
      const key = target.trim().toLowerCase()
      if (!key || seen.has(key)) continue
      seen.add(key)
      merged.push(target.trim())
      added++
    }
    setFieldValues(prev => ({ ...prev, channels: merged.join(",") }))
    toast({ variant: "success", text: added > 0 ? `已追加 ${added} 个频道到频道列表` : "所选频道均已在列表中" })
  }

  const renderConfigField = (f: PluginConfigField) => {
    if (f.type === "hidden" || f.hidden) return null
    return (
    <div key={f.key} className="space-y-1">
      <div className="flex items-center justify-between gap-2">
        <Label className="text-xs">
          {f.label}
          {f.required ? <span className="ml-1 text-rose-500">*</span> : null}
        </Label>
        {f.key === "token" && hasToken && String(fieldValues.token ?? "") === "" && (
          <span className="text-[11px] text-emerald-600 dark:text-emerald-400">已保存（留空不变）</span>
        )}
        {f.key === "password" && hasPassword && String(fieldValues.password ?? "") === "" && (
          <span className="text-[11px] text-emerald-600 dark:text-emerald-400">已保存（留空不变）</span>
        )}
        {f.key === "passkey" && hasPasskey && String(fieldValues.passkey ?? "") === "" && (
          <span className="text-[11px] text-emerald-600 dark:text-emerald-400">已保存（留空不变）</span>
        )}
      </div>
      {f.type === "select" ? (
        <select
          className="h-9 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
          value={String(fieldValues[f.key] ?? f.default ?? "")}
          onChange={e => setFieldValues(prev => ({ ...prev, [f.key]: e.target.value }))}
        >
          {Array.isArray(f.option_items) && f.option_items.length > 0
            ? f.option_items.map(opt => (
                <option key={opt.value} value={opt.value}>{opt.label}</option>
              ))
            : (f.options || []).map(opt => (
                <option key={opt} value={opt}>{opt}</option>
              ))}
        </select>
      ) : f.type === "boolean" ? (
        <div className="pt-0.5">
          <Switch
            checked={Boolean(fieldValues[f.key])}
            onCheckedChange={checked => setFieldValues(prev => ({ ...prev, [f.key]: checked }))}
          />
        </div>
      ) : f.type === "textarea" ? (
        <Textarea
          rows={3}
          className="min-h-[72px] font-mono text-xs"
          placeholder={f.placeholder}
          value={String(fieldValues[f.key] ?? "")}
          onChange={e => setFieldValues(prev => ({ ...prev, [f.key]: e.target.value }))}
        />
      ) : (
        <Input
          type={f.type === "password" ? "password" : f.type === "number" ? "number" : "text"}
          placeholder={f.placeholder}
          value={String(fieldValues[f.key] ?? "")}
          onChange={e => setFieldValues(prev => ({ ...prev, [f.key]: e.target.value }))}
        />
      )}
      {f.presets && f.presets.length > 0 && (
        <div className="flex flex-wrap items-center gap-1.5 pt-1">
          <span className="text-[11px] text-muted-foreground">推荐：</span>
          {f.presets.map(preset => {
            const active = String(fieldValues[f.key] ?? "").trim() === preset.value.trim()
            return (
              <Button
                key={preset.label}
                type="button"
                size="sm"
                variant={active ? "default" : "outline"}
                className="h-6 px-2 text-[11px]"
                title={preset.description || preset.value}
                onClick={() => setFieldValues(prev => ({ ...prev, [f.key]: preset.value }))}
              >
                {preset.label}
              </Button>
            )
          })}
        </div>
      )}
      {f.help && <p className="text-[11px] text-muted-foreground">{f.help}</p>}
    </div>
    )
  }

  return (
    <>
      <SlidePanel
        open={open}
        onClose={() => {
          if (authModalFlow || channelPickerOpen || accountSubDialogOpen) return
          onClose()
        }}
        title={activeInstanceId ? `编辑：${name || "资源源"}` : `新增 ${selectedPlugin?.manifest.display_name || "资源源"}`}
        description="所有凭据仅保存在本机配置中"
        width="576px"
      >
        <div className="flex flex-col gap-4 pb-2 text-xs">
          {/* Core Identity & Switch */}
          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1">
              <Label className="text-xs">实例名称</Label>
              <Input value={name} onChange={e => setName(e.target.value)} />
            </div>
            <div className="flex items-end pb-1.5">
              <label className="flex items-center gap-2">
                <Switch checked={enabled} onCheckedChange={setEnabled} />
                <span>启用该资源源</span>
              </label>
            </div>
          </div>

          <label className="flex cursor-pointer items-center justify-between gap-3 rounded-xl border border-border/70 bg-muted/25 px-3 py-2.5">
            <div>
              <div className="font-medium text-foreground">使用系统代理</div>
              <div className="text-[11px] text-muted-foreground">
                {isUnifiedLuxSpa()
                  ? "默认直连；开启后该资源源走 Lux「服务器设置 → 网络代理设置」（若填写了独立代理地址则优先使用独立代理）"
                  : "默认直连；开启后该资源源走「系统设置 → 出站 HTTP 代理」（若填写了独立代理地址则优先使用独立代理）"}
              </div>
            </div>
            <Switch checked={useProxy} onCheckedChange={setUseProxy} />
          </label>

          {/* Multi-Account Cards & Popup Login (Manifest-driven: add_account + remove_account) */}
          {supportsMultiAccount && selectedPlugin ? (
            <SourceMultiAccountSection
              plugin={selectedPlugin}
              instanceId={activeInstanceId}
              oauthFlow={oauthFlow}
              refreshNonce={accountsRefreshNonce}
              onEnsureInstance={ensureInstanceSaved}
              onOpenOAuth={targetId => {
                if (targetId && targetId !== activeInstanceId) {
                  setActiveInstanceId(targetId)
                }
                if (oauthFlow) {
                  openAuthWizard(oauthFlow, targetId)
                }
              }}
              onConfigPatched={patch => {
                if ("username" in patch) {
                  setLegacyUsername(typeof patch.username === "string" ? patch.username : "")
                }
                const extraPatch =
                  patch.extra && typeof patch.extra === "object"
                    ? (patch.extra as Record<string, unknown>)
                    : null
                if (extraPatch) {
                  const knownFieldKeys = new Set(
                    (selectedPlugin.manifest.config_schema?.fields || []).map(f => f.key),
                  )
                  const labelKey = oauthFlow?.account_label_field || "oauth_account_label"
                  setFieldValues(prev => {
                    const next = { ...prev }
                    for (const [k, v] of Object.entries(extraPatch)) {
                      if (!knownFieldKeys.has(k)) continue
                      if (v === "__CLEAR__" || v === null || v === undefined) {
                        next[k] = ""
                      } else if (typeof v === "string" || typeof v === "number" || typeof v === "boolean") {
                        next[k] = v
                      }
                    }
                    return next
                  })
                  if (labelKey in extraPatch) {
                    const rawLbl = extraPatch[labelKey]
                    setOAuthAccountLabel(
                      rawLbl === "__CLEAR__" || rawLbl === null || rawLbl === undefined
                        ? ""
                        : String(rawLbl).trim(),
                    )
                  }
                }
              }}
              onAccountsChanged={() => {
                void onSaved()
              }}
              onSubDialogOpenChange={setAccountSubDialogOpen}
            />
          ) : oauthFlow ? (
            /* Generic Plugin OAuth Login Card (Single-account Manifest-driven) */
            <div className="space-y-2.5 rounded-xl border border-border/80 bg-muted/25 p-3.5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="font-medium text-foreground">
                  {oauthFlow.title || "账号 OAuth 授权"}
                </span>
                {hasOAuthAuth ? (
                  <Badge variant="success">
                    已授权 · {oauthBadgeLabel}
                  </Badge>
                ) : (
                  <Badge variant="outline">未登录</Badge>
                )}
              </div>
              {oauthFlow.channel_field && oauthChannelOptions.length > 0 && (
                <div className="space-y-1">
                  <Label className="text-xs">{oauthChannelSchemaField?.label || "接入渠道"}</Label>
                  <select
                    className="h-9 w-full rounded-xl border border-input bg-background px-2.5 text-xs"
                    value={activeOAuthChannel}
                    onChange={e =>
                      setFieldValues(prev => ({
                        ...prev,
                        [oauthFlow.channel_field!]: e.target.value,
                      }))
                    }
                  >
                    {oauthChannelOptions.map(opt => (
                      <option key={opt.value} value={opt.value}>
                        {opt.label}
                      </option>
                    ))}
                  </select>
                  {activeOAuthChannelOption?.description && (
                    <p className="text-[11px] text-muted-foreground">{activeOAuthChannelOption.description}</p>
                  )}
                </div>
              )}
              <p className="text-[11px] text-muted-foreground">
                {hasOAuthAuth
                  ? "当前已完成 OAuth 授权，可直接用于搜源与插件动作；切换渠道或账号时可点击下方重新授权。"
                  : oauthFlow.description ||
                    "点击下方按钮前往网页完成授权，授权成功后凭据会自动同步回本机配置。"}
              </p>
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  type="button"
                  size="sm"
                  variant={hasOAuthAuth ? "outline" : "default"}
                  className="h-8 px-3 text-xs"
                  onClick={() => openAuthWizard(oauthFlow)}
                >
                  <ExternalLink className="mr-1.5 h-3.5 w-3.5" />
                  {hasOAuthAuth
                    ? `重新授权${activeOAuthChannel ? `（${activeOAuthChannel}）` : ""}`
                    : `${oauthFlow.title || "一键授权"}${activeOAuthChannel ? `（${activeOAuthChannel}）` : ""}`}
                </Button>
              </div>
            </div>
          ) : null}

          {/* Structured SettingsSchema (Phase 6) or Legacy Primary Plugin Fields */}
          {selectedPlugin?.manifest.settings_schema && selectedPlugin.manifest.settings_schema.sections.length > 0 ? (
            <PluginSchemaForm
              pluginId={selectedPlugin.id}
              instanceId={activeInstanceId || undefined}
              schema={selectedPlugin.manifest.settings_schema}
              values={fieldValues}
              savedSecretKeys={[
                ...(hasToken ? ["token"] : []),
                ...(hasPassword ? ["password"] : []),
                ...(hasPasskey ? ["passkey"] : []),
              ]}
              onChange={nextVals => {
                const normalized: Record<string, string | number | boolean> = {}
                for (const [k, v] of Object.entries(nextVals)) {
                  if (Array.isArray(v)) {
                    normalized[k] = v.map(String).join(",")
                  } else if (typeof v === "boolean" || typeof v === "number" || typeof v === "string") {
                    normalized[k] = v
                  } else if (v !== undefined && v !== null) {
                    normalized[k] = String(v)
                  }
                }
                setFieldValues(normalized)
              }}
            />
          ) : (
            groupedFormFields.primary.map(renderConfigField)
          )}

          {/* PT Auto RSS Helper (Inline when NexusPHP) */}
          {selectedPlugin?.id === "pt" && String(fieldValues.driver ?? "nexusphp") !== "mteam_api" && (
            <div className="space-y-2 rounded-xl border border-border/80 bg-muted/25 p-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="flex items-center gap-1.5 font-medium text-foreground">
                  <Rss className="h-3.5 w-3.5 text-emerald-500" />
                  自动提取 Passkey &amp; RSS
                </span>
                {String(fieldValues.rss_url ?? "").trim() !== "" ? (
                  <Badge variant="success">使用自定义 RSS</Badge>
                ) : autoRSSURL ? (
                  <Badge variant="success">已生成自动 RSS</Badge>
                ) : hasPasskey || String(fieldValues.passkey ?? "").trim() !== "" ? (
                  <Badge variant="success">已配置 Passkey</Badge>
                ) : (
                  <Badge variant="outline">保存时自动提取</Badge>
                )}
              </div>
              {autoRSSURL && (
                <div className="flex items-center justify-between gap-2 rounded-lg border border-border/70 bg-background/80 px-2.5 py-1.5 text-[11px]">
                  <span className="truncate font-mono text-foreground" title={maskRSSURL(autoRSSURL)}>
                    {maskRSSURL(autoRSSURL)}
                  </span>
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    className="h-6 shrink-0 px-2 text-[11px]"
                    onClick={() => onCopyRSSLink("modal-auto-rss", autoRSSURL)}
                  >
                    {copiedRSSKey === "modal-auto-rss" ? (
                      <>
                        <Check className="mr-1 h-3 w-3 text-emerald-500" />
                        已复制
                      </>
                    ) : (
                      <>
                        <Copy className="mr-1 h-3 w-3" />
                        复制
                      </>
                    )}
                  </Button>
                </div>
              )}
              <Button
                type="button"
                size="sm"
                variant="outline"
                className="h-7 px-2.5 text-xs"
                disabled={discoveringFormRSS}
                onClick={() => void discoverFormRSS()}
              >
                <Rss className="mr-1.5 h-3.5 w-3.5" />
                {discoveringFormRSS ? "提取中..." : "立即从 Cookie 提取 RSS"}
              </Button>
            </div>
          )}

          {/* Telegram Optional Private Channel & MTProto Login Section */}
          {selectedPlugin?.id === "tg" && (
            <AdvancedSection
              title="私密频道与 MTProto 登录（可选）"
              summary={
                hasToken || String(fieldValues.token ?? "").trim() !== ""
                  ? "已就绪登录会话"
                  : "仅抓取公开频道无需登录"
              }
              defaultOpen={hasTGAuthConfigured}
            >
              <div className="space-y-3">
                <p className="text-[11px] text-muted-foreground">
                  如需抓取私密邀请链接、勾选已加入频道或启用秒级实时监听，填好 API ID / API Hash 后扫码登录即可。
                </p>
                {groupedFormFields.tgAuth.map(renderConfigField)}
                <div className="flex flex-wrap items-center gap-2 pt-1">
                  {(selectedPlugin?.manifest.auth_flows || []).map(flow => (
                    <Button
                      key={flow.id}
                      type="button"
                      size="sm"
                      variant="outline"
                      className="h-7 px-2.5 text-xs"
                      onClick={() => openAuthWizard(flow)}
                    >
                      <QrCode className="mr-1.5 h-3.5 w-3.5" />
                      {flow.title}
                    </Button>
                  ))}
                  {selectedPlugin?.manifest.actions?.some(a => a.id === "list_channels") && (
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      className="h-7 px-2.5 text-xs"
                      disabled={loadingChannels}
                      onClick={() => void fetchJoinedChannels()}
                    >
                      <ListFilter className="mr-1.5 h-3.5 w-3.5" />
                      {loadingChannels ? "读取中..." : "读取已加入频道"}
                    </Button>
                  )}
                </div>
              </div>
            </AdvancedSection>
          )}

          {/* Advanced Manifest Options + Host Rate-Limit Tuning */}
          <AdvancedSection
            title="高级参数与限流策略"
            summary={`间隔 ${minInterval}s · 抖动 ${Math.round((Number(jitterRatio) || 0) * 100)}%${groupedFormFields.advanced.length > 0 ? ` · ${groupedFormFields.advanced.length} 项扩展` : ""}`}
          >
            <div className="space-y-3">
              {groupedFormFields.advanced.map(renderConfigField)}

              <div className="grid gap-3 rounded-xl border border-border/70 bg-muted/25 p-3 sm:grid-cols-2">
                <div className="space-y-1">
                  <Label className="text-xs">最小请求间隔（秒）</Label>
                  <Input type="number" step="0.5" min="0" value={minInterval} onChange={e => setMinInterval(e.target.value)} />
                </div>
                <div className="space-y-1">
                  <Label className="text-xs">随机抖动比例（0–1）</Label>
                  <Input type="number" step="0.05" min="0" max="1" value={jitterRatio} onChange={e => setJitterRatio(e.target.value)} />
                </div>
              </div>
            </div>
          </AdvancedSection>

          {/* Drawer Action Footer */}
          <div className="flex items-center justify-between gap-2 border-t border-border pt-3">
            {activeInstanceId && selectedPlugin ? (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="text-rose-500 hover:bg-rose-500/10 hover:text-rose-600"
                onClick={() => void deleteInstance()}
              >
                <Trash2 className="mr-1.5 h-3.5 w-3.5" />
                删除实例
              </Button>
            ) : (
              <span />
            )}
            <div className="flex items-center gap-2">
              <Button type="button" variant="outline" size="sm" onClick={onClose}>
                取消
              </Button>
              <Button type="button" size="sm" onClick={() => void saveInstance()} disabled={saving}>
                {saving ? "保存中..." : "保存实例"}
              </Button>
            </div>
          </div>
        </div>
      </SlidePanel>

      {/* Interactive Auth Flow Modal (QR Login + 2FA, Manifest-driven OAuth) */}
      <PluginAuthModal
        open={Boolean(authModalFlow && selectedPlugin)}
        pluginId={selectedPlugin?.id || ""}
        flow={authModalFlow}
        startParams={(() => {
          const targetId = authModalInstanceId || activeInstanceId || editingId || ""
          if (authModalFlow?.kind === "oauth") {
            const params: Record<string, unknown> = {
              instance_id: targetId,
              callback_origin: window.location.origin,
              use_proxy: useProxy,
            }
            for (const [k, v] of Object.entries(fieldValues)) {
              params[k] = typeof v === "string" ? v.trim() : v
            }
            return params
          }
          return {
            instance_id: targetId,
            api_id: Number(fieldValues.api_id) || 0,
            api_hash: String(fieldValues.api_hash ?? "").trim(),
            proxy_url: String(fieldValues.proxy_url ?? "").trim(),
            use_proxy: useProxy,
          }
        })()}
        onClose={() => {
          setAuthModalFlow(null)
          setAuthModalInstanceId("")
        }}
        onCompleted={result => {
          const targetId = authModalInstanceId || activeInstanceId || editingId
          if (authModalFlow?.kind === "oauth") {
            const account = String(result.account || result.nickname || result.username || "").trim()
            const persistExtra =
              result.persist_extra && typeof result.persist_extra === "object"
                ? (result.persist_extra as Record<string, unknown>)
                : null
            const knownFieldKeys = new Set(
              (selectedPlugin?.manifest.config_schema?.fields || []).map(f => f.key),
            )
            setFieldValues(prev => {
              const next: Record<string, string | number | boolean> = { ...prev }
              if (persistExtra) {
                for (const [k, v] of Object.entries(persistExtra)) {
                  if (typeof v === "string" || typeof v === "number" || typeof v === "boolean") {
                    next[k] = v
                  }
                }
              }
              for (const [k, v] of Object.entries(result)) {
                if (!knownFieldKeys.has(k)) continue
                if (typeof v === "string" || typeof v === "number" || typeof v === "boolean") {
                  if (v !== "") next[k] = v
                }
              }
              return next
            })
            if (account) {
              setOAuthAccountLabel(account)
            }
            if (targetId) {
              setAccountsRefreshNonce(n => n + 1)
              void onSaved()
            }
            const pluginLabel = selectedPlugin?.manifest.display_name || selectedPlugin?.id || "插件"
            toast({
              variant: "success",
              text: targetId
                ? `${pluginLabel} 授权成功（${account || "已授权"}），授权信息已自动保存`
                : `${pluginLabel} 授权成功（${account || "已授权"}），点击底部「保存实例」即可生效`,
            })
            return
          }
          const token = String(result.token || "")
          const account = String(result.account || "")
          if (token) {
            setFieldValues(prev => ({ ...prev, token }))
          }
          toast({
            variant: "success",
            text: account
              ? `登录成功（${account}），会话已自动填入，记得保存实例`
              : "登录成功，会话已自动填入，记得保存实例",
          })
        }}
      />

      {/* Joined Channels Picker Dialog */}
      <JoinedTGChannelsDialog
        open={channelPickerOpen}
        onOpenChange={setChannelPickerOpen}
        channels={joinedChannels}
        existingChannelSet={existingChannelSet}
        onConfirm={appendPickedChannels}
      />
    </>
  )
}
