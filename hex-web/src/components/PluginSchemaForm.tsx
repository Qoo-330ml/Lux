import { useCallback, useEffect, useMemo, useState } from "react"
import {
  ChevronDown,
  ChevronRight,
  Eye,
  EyeOff,
  Loader2,
  RefreshCw,
  ShieldCheck,
} from "lucide-react"
import { apiQuery } from "@/lib/query"
import { useToast } from "@/lib/toast"
import { getErrorMessage } from "@/lib/config"
import type {
  PluginManifest,
  PluginSchemaField,
  PluginSchemaOption,
  PluginSettingsSchema,
} from "@/lib/config"
import {
  isSecretSchemaField,
  normalizeFieldOptions,
  PLUGIN_SECRET_MASK,
  resolveEffectiveSettingsSchema,
} from "@/lib/pluginBridge"
import { cn } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Textarea } from "@/components/ui/textarea"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { Badge } from "@/components/ui/badge"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"

export interface PluginSchemaFormProps {
  pluginId: string
  instanceId?: string
  manifest?: Pick<PluginManifest, "settings_schema" | "config_schema"> | null
  schema?: PluginSettingsSchema | null
  values: Record<string, unknown>
  /** Field keys known to have a saved secret on the server (enables on-demand reveal). */
  savedSecretKeys?: string[]
  disabled?: boolean
  saving?: boolean
  submitLabel?: string
  onChange: (nextValues: Record<string, unknown>) => void
  onSubmit?: (values: Record<string, unknown>) => void | Promise<void>
  className?: string
}

interface SecretRevealResponse {
  plugin_id: string
  instance_id: string
  key: string
  has_value: boolean
  value: string
}

interface FormOptionsResponse {
  ok: boolean
  field_key?: string
  options: PluginSchemaOption[]
  message?: string
}

export default function PluginSchemaForm({
  pluginId,
  instanceId,
  manifest,
  schema,
  values,
  savedSecretKeys = [],
  disabled = false,
  saving = false,
  submitLabel,
  onChange,
  onSubmit,
  className,
}: PluginSchemaFormProps) {
  const { toast } = useToast()

  const effectiveSchema = useMemo<PluginSettingsSchema>(() => {
    if (schema && Array.isArray(schema.sections) && schema.sections.length > 0) {
      return schema
    }
    return resolveEffectiveSettingsSchema(manifest)
  }, [schema, manifest])

  const savedSecretSet = useMemo(() => new Set(savedSecretKeys), [savedSecretKeys])

  const [collapsedSections, setCollapsedSections] = useState<Record<string, boolean>>({})
  const [revealedSecrets, setRevealedSecrets] = useState<Record<string, string>>({})
  const [revealingKey, setRevealingKey] = useState("")
  const [dynamicOptions, setDynamicOptions] = useState<Record<string, PluginSchemaOption[]>>({})
  const [loadingOptionsKey, setLoadingOptionsKey] = useState("")

  // Initialize collapsed defaults whenever schema changes
  useEffect(() => {
    const initial: Record<string, boolean> = {}
    for (const sec of effectiveSchema.sections) {
      if (sec.collapsible && sec.collapsed) {
        initial[sec.id] = true
      }
    }
    setCollapsedSections(initial)
  }, [effectiveSchema])

  // Clear revealed plaintext secrets on unmount or plugin/instance change
  useEffect(() => {
    setRevealedSecrets({})
    return () => {
      setRevealedSecrets({})
    }
  }, [pluginId, instanceId])

  const updateField = useCallback(
    (key: string, value: unknown) => {
      onChange({
        ...values,
        [key]: value,
      })
    },
    [onChange, values],
  )

  const handleToggleRevealSecret = useCallback(
    async (field: PluginSchemaField) => {
      const key = field.key
      if (key in revealedSecrets) {
        setRevealedSecrets(prev => {
          const next = { ...prev }
          delete next[key]
          return next
        })
        return
      }
      if (!instanceId || !savedSecretSet.has(key)) {
        // Local newly-typed value reveal toggle
        setRevealedSecrets(prev => ({
          ...prev,
          [key]: String(values[key] ?? ""),
        }))
        return
      }
      setRevealingKey(key)
      try {
        const qs = instanceId ? `?instance_id=${encodeURIComponent(instanceId)}` : ""
        const resp = await apiQuery<SecretRevealResponse>(
          `/api/plugins/${encodeURIComponent(pluginId)}/secrets/${encodeURIComponent(key)}${qs}`,
        )
        setRevealedSecrets(prev => ({ ...prev, [key]: resp.value || "" }))
        if (resp.has_value && (values[key] === "" || values[key] === undefined || values[key] === PLUGIN_SECRET_MASK)) {
          updateField(key, resp.value)
        }
      } catch (err) {
        toast({ variant: "error", text: getErrorMessage(err, `读取敏感字段 ${field.label} 失败`) })
      } finally {
        setRevealingKey("")
      }
    },
    [instanceId, pluginId, revealedSecrets, savedSecretSet, toast, updateField, values],
  )

  const handleFetchDynamicOptions = useCallback(
    async (field: PluginSchemaField) => {
      setLoadingOptionsKey(field.key)
      try {
        const resp = await apiQuery<FormOptionsResponse>(
          `/api/plugins/${encodeURIComponent(pluginId)}/form-options`,
          {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              field_key: field.key,
              instance_id: instanceId || "",
              action: field.options_action || "form_options",
              current_values: values,
            }),
          },
        )
        const list = Array.isArray(resp.options) ? resp.options : []
        setDynamicOptions(prev => ({ ...prev, [field.key]: list }))
        if (list.length === 0) {
          toast({ variant: "info", text: resp.message || `${field.label} 暂无可用动态选项` })
        }
      } catch (err) {
        toast({ variant: "error", text: getErrorMessage(err, `拉取 ${field.label} 选项失败`) })
      } finally {
        setLoadingOptionsKey("")
      }
    },
    [instanceId, pluginId, toast, values],
  )

  const renderField = (field: PluginSchemaField) => {
    if (field.type === "hidden" || field.hidden) {
      return null
    }
    const rawVal = values[field.key]
    const isFieldDisabled = disabled || saving || Boolean(field.read_only)
    const isSecret = isSecretSchemaField(field)

    if (field.type === "switch" || field.type === "boolean") {
      return (
        <div
          key={field.key}
          className="flex items-start justify-between gap-3 rounded-xl border border-border/60 bg-background/45 px-3.5 py-2.5"
        >
          <div className="space-y-0.5">
            <Label className="text-xs font-medium text-foreground">{field.label}</Label>
            {field.help && <p className="text-[11px] text-muted-foreground">{field.help}</p>}
          </div>
          <Switch
            checked={Boolean(rawVal ?? field.default ?? false)}
            disabled={isFieldDisabled}
            onCheckedChange={checked => updateField(field.key, checked)}
          />
        </div>
      )
    }

    if (field.type === "select") {
      const mergedOptions = dynamicOptions[field.key] ?? normalizeFieldOptions(field)
      const strVal = String(rawVal ?? field.default ?? mergedOptions[0]?.value ?? "")
      const hasDynamic = Boolean(field.options_action)
      return (
        <div key={field.key} className="space-y-1.5">
          <div className="flex items-center justify-between gap-2">
            <Label className="text-xs">
              {field.label}
              {field.required && <span className="text-destructive ml-0.5">*</span>}
            </Label>
            {hasDynamic && (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="h-6 px-2 text-[11px]"
                disabled={isFieldDisabled || loadingOptionsKey === field.key}
                onClick={() => void handleFetchDynamicOptions(field)}
              >
                {loadingOptionsKey === field.key ? (
                  <Loader2 className="h-3 w-3 animate-spin mr-1" />
                ) : (
                  <RefreshCw className="h-3 w-3 mr-1" />
                )}
                加载选项
              </Button>
            )}
          </div>
          <Select
            value={strVal}
            disabled={isFieldDisabled || mergedOptions.length === 0}
            onValueChange={v => updateField(field.key, v)}
          >
            <SelectTrigger>
              <SelectValue placeholder={field.placeholder || (hasDynamic ? "点击右上角加载动态选项" : "请选择")} />
            </SelectTrigger>
            <SelectContent>
              {mergedOptions.map(opt => (
                <SelectItem key={opt.value} value={opt.value}>
                  {opt.label}
                  {opt.description ? ` · ${opt.description}` : ""}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          {field.help && <p className="text-[11px] text-muted-foreground">{field.help}</p>}
        </div>
      )
    }

    if (field.type === "multiselect") {
      const mergedOptions = dynamicOptions[field.key] ?? normalizeFieldOptions(field)
      const selectedList: string[] = Array.isArray(rawVal)
        ? rawVal.map(String)
        : typeof rawVal === "string" && rawVal.trim() !== ""
          ? rawVal.split(",").map(s => s.trim()).filter(Boolean)
          : []
      const selectedSet = new Set(selectedList)
      const hasDynamic = Boolean(field.options_action)

      const toggleOption = (val: string) => {
        const next = new Set(selectedSet)
        if (next.has(val)) {
          next.delete(val)
        } else {
          next.add(val)
        }
        updateField(field.key, Array.from(next))
      }

      return (
        <div key={field.key} className="space-y-1.5">
          <div className="flex items-center justify-between gap-2">
            <Label className="text-xs">
              {field.label}
              {field.required && <span className="text-destructive ml-0.5">*</span>}
            </Label>
            {hasDynamic && (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="h-6 px-2 text-[11px]"
                disabled={isFieldDisabled || loadingOptionsKey === field.key}
                onClick={() => void handleFetchDynamicOptions(field)}
              >
                {loadingOptionsKey === field.key ? (
                  <Loader2 className="h-3 w-3 animate-spin mr-1" />
                ) : (
                  <RefreshCw className="h-3 w-3 mr-1" />
                )}
                刷新选项
              </Button>
            )}
          </div>
          {mergedOptions.length > 0 ? (
            <div className="flex flex-wrap gap-1.5 rounded-xl border border-border/60 bg-background/45 p-2.5">
              {mergedOptions.map(opt => {
                const active = selectedSet.has(opt.value)
                return (
                  <button
                    key={opt.value}
                    type="button"
                    disabled={isFieldDisabled}
                    onClick={() => toggleOption(opt.value)}
                    className={cn(
                      "rounded-full border px-2.5 py-1 text-[11px] transition-colors",
                      active
                        ? "border-primary/40 bg-primary/15 text-primary font-medium"
                        : "border-border/70 bg-background/60 text-muted-foreground hover:text-foreground",
                    )}
                  >
                    {opt.label}
                  </button>
                )
              })}
            </div>
          ) : (
            <Input
              value={selectedList.join(", ")}
              disabled={isFieldDisabled}
              placeholder={field.placeholder || "多个值用英文逗号分隔"}
              onChange={e =>
                updateField(
                  field.key,
                  e.target.value
                    .split(",")
                    .map(s => s.trim())
                    .filter(Boolean),
                )
              }
            />
          )}
          {field.help && <p className="text-[11px] text-muted-foreground">{field.help}</p>}
        </div>
      )
    }

    if (field.type === "textarea") {
      return (
        <div key={field.key} className="space-y-1.5">
          <Label className="text-xs">
            {field.label}
            {field.required && <span className="text-destructive ml-0.5">*</span>}
          </Label>
          <Textarea
            rows={3}
            disabled={isFieldDisabled}
            value={String(rawVal ?? "")}
            placeholder={field.placeholder || ""}
            onChange={e => updateField(field.key, e.target.value)}
          />
          {field.help && <p className="text-[11px] text-muted-foreground">{field.help}</p>}
        </div>
      )
    }

    if (isSecret) {
      const isRevealed = field.key in revealedSecrets
      const hasSaved = savedSecretSet.has(field.key)
      const strVal = String(rawVal ?? "")
      const displayVal = isRevealed ? (strVal || revealedSecrets[field.key] || "") : strVal

      return (
        <div key={field.key} className="space-y-1.5">
          <div className="flex items-center justify-between gap-2">
            <Label className="text-xs flex items-center gap-1.5">
              <span>{field.label}</span>
              {field.required && <span className="text-destructive">*</span>}
              {hasSaved && (
                <Badge variant="outline" className="h-4 px-1.5 text-[10px] font-normal gap-0.5">
                  <ShieldCheck className="h-2.5 w-2.5" />
                  已托管
                </Badge>
              )}
            </Label>
          </div>
          <div className="relative flex items-center gap-1.5">
            <Input
              type={isRevealed ? "text" : "password"}
              disabled={isFieldDisabled}
              value={displayVal}
              placeholder={hasSaved ? "已保存密钥（留空保持不变，点右侧可按需查看）" : field.placeholder || ""}
              onChange={e => updateField(field.key, e.target.value)}
              className="pr-9"
            />
            <Button
              type="button"
              variant="ghost"
              size="icon"
              className="absolute right-1 h-7 w-7 text-muted-foreground hover:text-foreground"
              disabled={revealingKey === field.key}
              title={isRevealed ? "隐藏密钥" : "按需解密查看"}
              onClick={() => void handleToggleRevealSecret(field)}
            >
              {revealingKey === field.key ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : isRevealed ? (
                <EyeOff className="h-3.5 w-3.5" />
              ) : (
                <Eye className="h-3.5 w-3.5" />
              )}
            </Button>
          </div>
          {field.help && <p className="text-[11px] text-muted-foreground">{field.help}</p>}
        </div>
      )
    }

    const inputType = field.type === "number" ? "number" : field.type === "url" ? "url" : "text"
    return (
      <div key={field.key} className="space-y-1.5">
        <Label className="text-xs">
          {field.label}
          {field.required && <span className="text-destructive ml-0.5">*</span>}
        </Label>
        <Input
          type={inputType}
          disabled={isFieldDisabled}
          min={field.min}
          max={field.max}
          step={field.step}
          pattern={field.pattern}
          value={String(rawVal ?? "")}
          placeholder={field.placeholder || ""}
          onChange={e =>
            updateField(
              field.key,
              field.type === "number"
                ? e.target.value === ""
                  ? ""
                  : Number(e.target.value)
                : e.target.value,
            )
          }
        />
        {Array.isArray(field.presets) && field.presets.length > 0 && (
          <div className="flex flex-wrap gap-1.5 pt-0.5">
            {field.presets.map(preset => (
              <button
                key={`${preset.label}-${preset.value}`}
                type="button"
                disabled={isFieldDisabled}
                onClick={() => updateField(field.key, preset.value)}
                className="rounded-full border border-border/70 bg-background/60 px-2 py-0.5 text-[11px] text-muted-foreground hover:border-primary/40 hover:text-foreground transition-colors"
              >
                {preset.label}
              </button>
            ))}
          </div>
        )}
        {field.help && <p className="text-[11px] text-muted-foreground">{field.help}</p>}
      </div>
    )
  }

  const handleFormSubmit = (e: React.FormEvent) => {
    e.preventDefault()
    if (onSubmit) {
      void onSubmit(values)
    }
  }

  if (effectiveSchema.sections.length === 0) {
    return (
      <div className={cn("rounded-2xl border border-border/60 bg-card/60 p-4 text-xs text-muted-foreground", className)}>
        该插件未声明额外配置项。
      </div>
    )
  }

  return (
    <form onSubmit={handleFormSubmit} className={cn("space-y-4", className)}>
      {effectiveSchema.sections.map(section => {
        const isCollapsed = Boolean(section.collapsible && collapsedSections[section.id])
        return (
          <div
            key={section.id}
            className="rounded-2xl border border-border/60 bg-card/55 backdrop-blur-md p-4 space-y-3"
          >
            <div className="flex items-center justify-between gap-2">
              <div className="space-y-0.5">
                <h4 className="text-xs font-semibold text-foreground">{section.title}</h4>
                {section.description && (
                  <p className="text-[11px] text-muted-foreground">{section.description}</p>
                )}
              </div>
              {section.collapsible && (
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  className="h-7 px-2 text-xs text-muted-foreground"
                  onClick={() =>
                    setCollapsedSections(prev => ({ ...prev, [section.id]: !prev[section.id] }))
                  }
                >
                  {isCollapsed ? (
                    <ChevronRight className="h-3.5 w-3.5" />
                  ) : (
                    <ChevronDown className="h-3.5 w-3.5" />
                  )}
                </Button>
              )}
            </div>
            {!isCollapsed && (
              <div className="space-y-3">
                {section.fields.map(field => renderField(field))}
              </div>
            )}
          </div>
        )
      })}
      {onSubmit && (
        <div className="flex justify-end">
          <Button type="submit" size="sm" disabled={disabled || saving}>
            {saving && <Loader2 className="h-3.5 w-3.5 animate-spin mr-1.5" />}
            {submitLabel || "保存配置"}
          </Button>
        </div>
      )}
    </form>
  )
}
