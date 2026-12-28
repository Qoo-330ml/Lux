import { useEffect, useState } from "react"
import { AlertCircle, Loader2 } from "lucide-react"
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
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { Textarea } from "@/components/ui/textarea"
import {
  PRODUCT_TYPE_META,
  centsToYuan,
  createAdminPayProduct,
  parseJSONStringArray,
  updateAdminPayProduct,
  yuanStringToCents,
  type AdminPaymentProduct,
  type AdminProductPayload,
  type EmbyLibraryItem,
  type EmbyUserGroupItem,
  type PaymentProductType,
} from "@/lib/payment"
import { isEmbeddedInLux } from "@/lib/utils"

interface ProductEditorDialogProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  product: AdminPaymentProduct | null
  groups: EmbyUserGroupItem[]
  libraries: EmbyLibraryItem[]
  onSaved: (saved: AdminPaymentProduct) => void
}

const PRODUCT_TYPES: PaymentProductType[] = ["plan_renew", "permanent", "plan_new", "whitelist"]

export function ProductEditorDialog({
  open,
  onOpenChange,
  product,
  groups,
  libraries,
  onSaved,
}: ProductEditorDialogProps) {
  const isEdit = Boolean(product)

  const [id, setId] = useState("")
  const embedded = isEmbeddedInLux()
  const brand = embedded ? "Lux" : "Emby"
  const [name, setName] = useState("")
  const [productType, setProductType] = useState<PaymentProductType>("plan_renew")
  const [priceYuan, setPriceYuan] = useState("15.00")
  const [durationDays, setDurationDays] = useState("30")
  const [groupId, setGroupId] = useState("")
  const [libraryScope, setLibraryScope] = useState<"all" | "selected">("all")
  const [allowedLibraryIds, setAllowedLibraryIds] = useState<string[]>([])
  const [badge, setBadge] = useState("")
  const [description, setDescription] = useState("")
  const [featuresText, setFeaturesText] = useState("")
  const [stock, setStock] = useState("0")
  const [perUserLimit, setPerUserLimit] = useState("0")
  const [sortOrder, setSortOrder] = useState("10")
  const [enabled, setEnabled] = useState(true)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState("")

  useEffect(() => {
    if (!open) return
    setError("")
    if (product) {
      setId(product.id)
      setName(product.name)
      setProductType(product.product_type)
      setPriceYuan(centsToYuan(product.price_cents))
      setDurationDays(String(product.duration_days || 0))
      setGroupId(product.group_id || "")
      setLibraryScope(product.library_scope === "selected" ? "selected" : "all")
      setAllowedLibraryIds(parseJSONStringArray(product.allowed_library_ids_json))
      setBadge(product.badge || "")
      setDescription(product.description || "")
      setFeaturesText(parseJSONStringArray(product.features_json).join("\n"))
      setStock(String(product.stock || 0))
      setPerUserLimit(String(product.per_user_limit || 0))
      setSortOrder(String(product.sort_order || 0))
      setEnabled(product.enabled)
    } else {
      setId("")
      setName("")
      setProductType("plan_renew")
      setPriceYuan("15.00")
      setDurationDays("30")
      setGroupId("")
      setLibraryScope("all")
      setAllowedLibraryIds([])
      setBadge("")
      setDescription("")
      setFeaturesText("支持全部媒体库\n支付后自动延长有效期")
      setStock("0")
      setPerUserLimit("0")
      setSortOrder("10")
      setEnabled(true)
    }
  }, [open, product])

  const needsDuration = productType === "plan_renew" || productType === "plan_new"
  const supportsLibraryScope = productType === "plan_new"
  const supportsGroup = productType === "plan_new" || productType === "whitelist"

  const toggleLibrary = (libId: string) => {
    setAllowedLibraryIds(prev =>
      prev.includes(libId) ? prev.filter(x => x !== libId) : [...prev, libId]
    )
  }

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault()
    setError("")

    const cleanId = id.trim()
    if (!isEdit && (!cleanId || !/^[a-zA-Z0-9._-]{2,64}$/.test(cleanId))) {
      setError("商品 ID 需为 2~64 位英文字母、数字或 . _ -（例如 month_30）")
      return
    }
    if (!name.trim()) {
      setError("请输入套餐名称")
      return
    }
    const priceCents = yuanStringToCents(priceYuan)
    if (priceCents === null || priceCents < 1 || priceCents > 100000) {
      setError("售价需在 ¥0.01 至 ¥1000.00 之间（最多两位小数）")
      return
    }
    const parsedDays = needsDuration ? Number.parseInt(durationDays, 10) : 0
    if (needsDuration && (!Number.isFinite(parsedDays) || parsedDays <= 0)) {
      setError("续费与开号套餐的有效天数必须大于 0")
      return
    }
    const parsedStock = Number.parseInt(stock, 10) || 0
    const parsedLimit = Number.parseInt(perUserLimit, 10) || 0
    const parsedSort = Number.parseInt(sortOrder, 10) || 0
    if (parsedStock < 0 || parsedLimit < 0) {
      setError("库存与限购不能为负数")
      return
    }
    if (supportsLibraryScope && libraryScope === "selected" && allowedLibraryIds.length === 0) {
      setError("按指定媒体库开号时，请至少勾选一个媒体库")
      return
    }

    const features = featuresText
      .split("\n")
      .map(s => s.trim())
      .filter(Boolean)

    const payload: AdminProductPayload = {
      id: cleanId,
      name: name.trim(),
      description: description.trim(),
      product_type: productType,
      price_cents: priceCents,
      currency: "CNY",
      duration_days: needsDuration ? parsedDays : 0,
      group_id: supportsGroup ? groupId.trim() : "",
      library_scope: supportsLibraryScope ? libraryScope : "all",
      allowed_library_ids: supportsLibraryScope && libraryScope === "selected" ? allowedLibraryIds : [],
      badge: badge.trim(),
      features,
      enabled,
      sort_order: parsedSort,
      stock: parsedStock,
      per_user_limit: parsedLimit,
    }

    setSaving(true)
    try {
      const saved = isEdit && product
        ? await updateAdminPayProduct(product.id, payload)
        : await createAdminPayProduct(payload)
      onSaved(saved)
      onOpenChange(false)
    } catch (err) {
      setError(err instanceof Error ? err.message : "保存套餐失败")
    } finally {
      setSaving(false)
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle>{isEdit ? `编辑套餐 · ${product?.name}` : "新建支付套餐"}</DialogTitle>
          <DialogDescription>
            价格由服务端统一锁定（单位：元，自动按整数分存储），客户端无法篡改。
          </DialogDescription>
        </DialogHeader>

        <form onSubmit={handleSubmit} className="space-y-4">
          <div className="grid gap-3.5 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="prod-id">商品 ID {!isEdit && <span className="text-destructive">*</span>}</Label>
              <Input
                id="prod-id"
                value={id}
                onChange={e => setId(e.target.value)}
                disabled={isEdit}
                placeholder="例如 quarter_90"
                autoCorrect="off"
                autoCapitalize="none"
                spellCheck={false}
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="prod-type">商品类型</Label>
              <Select value={productType} onValueChange={v => setProductType(v as PaymentProductType)}>
                <SelectTrigger id="prod-type">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {PRODUCT_TYPES.map(t => (
                    <SelectItem key={t} value={t}>
                      {PRODUCT_TYPE_META[t].label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="prod-name">套餐名称 <span className="text-destructive">*</span></Label>
              <Input
                id="prod-name"
                value={name}
                onChange={e => setName(e.target.value)}
                placeholder="例如 季度会员"
                required
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="prod-badge">推荐徽标（选填）</Label>
              <Input
                id="prod-badge"
                value={badge}
                onChange={e => setBadge(e.target.value)}
                placeholder="例如 最受欢迎 / 省 15%"
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="prod-price">售价（元，0.01~1000.00） <span className="text-destructive">*</span></Label>
              <Input
                id="prod-price"
                inputMode="decimal"
                value={priceYuan}
                onChange={e => setPriceYuan(e.target.value)}
                placeholder="15.00"
                required
              />
            </div>

            {needsDuration ? (
              <div className="space-y-1.5">
                <Label htmlFor="prod-days">有效天数 <span className="text-destructive">*</span></Label>
                <Input
                  id="prod-days"
                  type="number"
                  min={1}
                  value={durationDays}
                  onChange={e => setDurationDays(e.target.value)}
                  placeholder="30"
                  required
                />
              </div>
            ) : (
              <div className="space-y-1.5">
                <Label>有效期规则</Label>
                <div className="flex h-9 items-center rounded-xl border border-border bg-secondary/50 px-3 text-xs text-muted-foreground">
                  发放后设为永久有效（不过期）
                </div>
              </div>
            )}

            <div className="space-y-1.5">
              <Label htmlFor="prod-stock">总库存（0 = 不限量）</Label>
              <Input
                id="prod-stock"
                type="number"
                min={0}
                value={stock}
                onChange={e => setStock(e.target.value)}
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="prod-limit">单用户限购（0 = 不限）</Label>
              <Input
                id="prod-limit"
                type="number"
                min={0}
                value={perUserLimit}
                onChange={e => setPerUserLimit(e.target.value)}
              />
            </div>
          </div>

          {supportsGroup && (
            <div className="space-y-1.5">
              <Label htmlFor="prod-group">自动加入 {brand} 用户组（选填）</Label>
              {groups.length > 0 ? (
                <Select
                  value={groupId || "__none__"}
                  onValueChange={v => setGroupId(v === "__none__" ? "" : v)}
                >
                  <SelectTrigger id="prod-group">
                    <SelectValue placeholder="不指定用户组" />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="__none__">不指定用户组</SelectItem>
                    {groups.map(g => (
                      <SelectItem key={g.id} value={g.id}>
                        {g.name} ({g.id})
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              ) : (
                <Input
                  id="prod-group"
                  value={groupId}
                  onChange={e => setGroupId(e.target.value)}
                  placeholder={`输入 ${brand} 用户组 ID（留空则不加入）`}
                />
              )}
            </div>
          )}

          {supportsLibraryScope && (
            <div className="space-y-2 rounded-xl border border-border bg-secondary/40 p-3.5">
              <div className="flex items-center justify-between gap-3">
                <Label>新开账号媒体库权限</Label>
                <div className="flex items-center gap-2 text-xs">
                  <button
                    type="button"
                    onClick={() => setLibraryScope("all")}
                    className={`rounded-lg px-2.5 py-1 cursor-pointer transition-colors ${
                      libraryScope === "all"
                        ? "bg-primary text-primary-foreground font-medium"
                        : "bg-card text-muted-foreground"
                    }`}
                  >
                    全部媒体库
                  </button>
                  <button
                    type="button"
                    onClick={() => setLibraryScope("selected")}
                    className={`rounded-lg px-2.5 py-1 cursor-pointer transition-colors ${
                      libraryScope === "selected"
                        ? "bg-primary text-primary-foreground font-medium"
                        : "bg-card text-muted-foreground"
                    }`}
                  >
                    仅指定媒体库
                  </button>
                </div>
              </div>
              {libraryScope === "selected" && (
                <div className="pt-1">
                  {libraries.length > 0 ? (
                    <div className="grid gap-1.5 sm:grid-cols-2">
                      {libraries.map(lib => {
                        const checked = allowedLibraryIds.includes(lib.id)
                        return (
                          <label
                            key={lib.id}
                            className="flex items-center gap-2 rounded-lg border border-border bg-card px-2.5 py-1.5 text-xs cursor-pointer"
                          >
                            <input
                              type="checkbox"
                              checked={checked}
                              onChange={() => toggleLibrary(lib.id)}
                              className="accent-primary"
                            />
                            <span className="truncate">{lib.name}</span>
                          </label>
                        )
                      })}
                    </div>
                  ) : (
                    <p className="text-xs text-muted-foreground">
                      {embedded
                        ? "当前 Lux 尚未创建媒体库，请先在媒体库管理中新建或切回“全部媒体库”。"
                        : "未拉取到 Emby 媒体库列表，请先确认 Emby 配置或切回“全部媒体库”。"}
                    </p>
                  )}
                </div>
              )}
            </div>
          )}

          <div className="space-y-1.5">
            <Label htmlFor="prod-desc">套餐简介</Label>
            <Input
              id="prod-desc"
              value={description}
              onChange={e => setDescription(e.target.value)}
              placeholder="一句话说明套餐定位"
            />
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="prod-features">权益卖点（每行一条）</Label>
            <Textarea
              id="prod-features"
              rows={3}
              value={featuresText}
              onChange={e => setFeaturesText(e.target.value)}
              placeholder={"支持全部 4K 媒体库\n支付后自动到账"}
            />
          </div>

          <div className="flex flex-wrap items-center justify-between gap-4 border-t border-border pt-3">
            <div className="flex items-center gap-2.5">
              <Label htmlFor="prod-sort" className="text-xs text-muted-foreground">排序权重</Label>
              <Input
                id="prod-sort"
                type="number"
                value={sortOrder}
                onChange={e => setSortOrder(e.target.value)}
                className="w-20 h-8"
              />
            </div>
            <div className="flex items-center gap-2.5">
              <Label htmlFor="prod-enabled" className="text-xs">上架展示到 /pay</Label>
              <Switch id="prod-enabled" checked={enabled} onCheckedChange={setEnabled} />
            </div>
          </div>

          {error && (
            <div
              role="alert"
              className="flex items-start gap-2 rounded-xl border border-destructive/30 bg-destructive/8 px-3 py-2 text-xs text-destructive"
            >
              <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
              <span>{error}</span>
            </div>
          )}

          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => onOpenChange(false)} disabled={saving}>
              取消
            </Button>
            <Button type="submit" disabled={saving}>
              {saving && <Loader2 className="h-4 w-4 animate-spin" />}
              {isEdit ? "保存修改" : "创建套餐"}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}
