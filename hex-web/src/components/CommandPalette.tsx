import { useEffect, useMemo, useRef, useState } from "react"
import { createPortal } from "react-dom"
import { useNavigate } from "react-router-dom"
import {
  Bell,
  Cloud,
  CreditCard,
  Download,
  ExternalLink,
  FolderOpen,
  Globe,
  Layers,
  LayoutDashboard,
  Link2,
  Moon,
  Puzzle,
  ScrollText,
  Search,
  Settings,
  Sparkles,
  Sun,
  Tv,
  Workflow,
  type LucideIcon,
} from "lucide-react"
import EpisodePlanDrawer from "@/components/EpisodePlanDrawer"
import { useTheme } from "@/lib/theme"
import { cn } from "@/lib/utils"

type CommandItem = {
  id: string
  label: string
  group: string
  icon: LucideIcon
  keywords?: string
  run: () => void
}

type CommandPaletteProps = {
  open: boolean
  onOpenChange: (open: boolean) => void
  onOpenLinkSubmit?: () => void
}

export default function CommandPalette({ open, onOpenChange, onOpenLinkSubmit }: CommandPaletteProps) {
  const navigate = useNavigate()
  const { colorMode, setColorMode } = useTheme()
  const [query, setQuery] = useState("")
  const [selectedIndex, setSelectedIndex] = useState(0)
  const [planDrawerOpen, setPlanDrawerOpen] = useState(false)
  const inputRef = useRef<HTMLInputElement>(null)

  const isDark =
    colorMode === "dark" ||
    (colorMode === "system" &&
      typeof window !== "undefined" &&
      window.matchMedia("(prefers-color-scheme: dark)").matches)

  const commands = useMemo<CommandItem[]>(() => {
    const go = (path: string) => () => {
      onOpenChange(false)
      navigate(path)
    }
    return [
      { id: "nav-home", label: "主页（总览）", group: "导航", icon: LayoutDashboard, keywords: "dashboard overview 首页 控制台", run: go("/") },
      { id: "nav-discover", label: "订阅发现（追更 · 聚合搜索）", group: "导航", icon: Sparkles, keywords: "subscriptions 追更 订阅 搜索 补搜", run: go("/discover") },
      { id: "nav-emby", label: "Emby（活跃审计 · 直链缓存 · 片头片尾 · 用户 · 接入风控）", group: "运维与资料库", icon: Tv, keywords: "emby monitor users 活跃 审计 直链 缓存 片头片尾 用户 邀请码 302 预热 风控", run: go("/emby") },
      { id: "nav-storage", label: "存储与文件（115 号池 · WebDAV / OpenList）", group: "运维与资料库", icon: Cloud, keywords: "115 cookie 扫码 openlist webdav storage 存储池 qps 签到 同播", run: go("/storage") },
      { id: "nav-files", label: "文件管理（本地目录 · 云端存储）", group: "运维与资料库", icon: FolderOpen, keywords: "files 文件 管理 文件夹 网盘 本地", run: go("/storage?tab=files") },
      { id: "nav-pipeline", label: "媒体管线（STRM 生成 · 识别整理 · 上传监控）", group: "运维与资料库", icon: Workflow, keywords: "pipeline strm organizer upload 整理 上传 管线 识别 刮削", run: go("/pipeline") },
      { id: "nav-downloaders", label: "下载器（任务控制台 · qB / TR 实例与硬链）", group: "运维与资料库", icon: Download, keywords: "downloader qbittorrent transmission torrent seed qb tr 下载器 种子 保种 限速 硬链 实例", run: go("/downloaders") },
      { id: "nav-payments", label: "支付与积分（套餐 · 订单 · 积分运营 · 对账）", group: "运维与资料库", icon: CreditCard, keywords: "pay payment order product xorpay refund points checkin shop coupon airdrop reconcile 支付 订单 套餐 退款 通道 收款 积分 签到 商城 红包 空投 对账", run: go("/payments") },
      { id: "nav-logs", label: "系统日志（实时追踪 · 异常排查）", group: "运维与资料库", icon: ScrollText, keywords: "logs 日志 调试 报错 追踪", run: go("/logs") },

      { id: "set-root", label: "打开系统设置（运维与配置中心）", group: "系统配置", icon: Settings, keywords: "settings config 设置 配置 运维 资料库", run: go("/settings") },
      { id: "set-general", label: "设置 · 基础与偏好（网络 / TMDB / 外观 / 管理员）", group: "系统配置", icon: Globe, keywords: "ip host domain proxy webhook api key tmdb admin profile password avatar theme about version 网络 代理 域名 管理员 密码 头像 主题 关于", run: go("/settings/general") },
      { id: "set-emby", label: "Emby · 接入与风控（302 预热 / 删除联动 / 并发风控）", group: "系统配置", icon: Tv, keywords: "emby 302 预热 删除 风控 ip 并发 客户端 白名单 影子库 webhook", run: go("/emby?tab=settings") },
      { id: "set-downloaders", label: "下载器 · 实例与硬链配置（qBittorrent / Transmission）", group: "系统配置", icon: Download, keywords: "downloader qbittorrent transmission 下载器 硬链 实例 配置", run: go("/downloaders?tab=config") },
      { id: "set-notify", label: "设置 · 通知通道（SMTP / Bark / 企微 / Webhook）", group: "系统配置", icon: Bell, keywords: "notify notification bark smtp email serverchan wechat webhook 通知 邮件 推送", run: go("/settings/notify") },
      { id: "set-extensions", label: "设置 · 订阅源与插件（模块开关 / 资源源 / HexPool / 插件包）", group: "系统配置", icon: Puzzle, keywords: "source plugin pansou tg pt anime mikan nyaa dmhy hexpool 协作 插件 订阅源", run: go("/settings/extensions") },
      { id: "set-hexpool", label: "设置 · HexPool 协作（接入配置 / 资源搜索 / 共享）", group: "系统配置", icon: Puzzle, keywords: "hexpool 秒传 协作 共享 传输记录 网关 节点", run: go("/settings/hexpool") },

      {
        id: "act-smart-link",
        label: "智能链接探测提交（磁力 / ED2K / 种子 / 115 分享）",
        group: "快捷动作",
        icon: Link2,
        keywords: "link inspect submit magnet ed2k torrent 115 链接 磁力 离线 分享 解析",
        run: () => {
          onOpenChange(false)
          onOpenLinkSubmit?.()
        },
      },
      {
        id: "act-episode-plans",
        label: "三坐标整理计划（逐集勾选 / 拆季映射）",
        group: "快捷动作",
        icon: Layers,
        keywords: "plan episode organizer split 三坐标 整理 计划 拆季 选集",
        run: () => {
          onOpenChange(false)
          setPlanDrawerOpen(true)
        },
      },
      {
        id: "act-public-pay",
        label: "打开公开购买页（/pay）",
        group: "快捷动作",
        icon: ExternalLink,
        keywords: "pay store shop checkout 购买 续费 开号 自助",
        run: () => {
          onOpenChange(false)
          window.open("/pay", "_blank", "noopener,noreferrer")
        },
      },
      {
        id: "act-public-my",
        label: "打开用户积分中心（/my）",
        group: "快捷动作",
        icon: Sparkles,
        keywords: "my portal points checkin shop 个人中心 积分 签到 商城 红包",
        run: () => {
          onOpenChange(false)
          window.open("/my", "_blank", "noopener,noreferrer")
        },
      },
      {
        id: "act-theme",
        label: isDark ? "切换为浅色外观 (Light)" : "切换为深色外观 (Dark)",
        group: "快捷动作",
        icon: isDark ? Sun : Moon,
        keywords: "theme dark light 外观 深色 浅色",
        run: () => {
          setColorMode(isDark ? "light" : "dark")
          onOpenChange(false)
        },
      },
    ]
  }, [isDark, navigate, onOpenChange, onOpenLinkSubmit, setColorMode])

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase()
    if (!q) return commands
    return commands.filter(item =>
      item.label.toLowerCase().includes(q) ||
      item.group.toLowerCase().includes(q) ||
      (item.keywords && item.keywords.toLowerCase().includes(q))
    )
  }, [commands, query])

  useEffect(() => {
    if (!open) return
    setQuery("")
    setSelectedIndex(0)
    const timer = window.setTimeout(() => inputRef.current?.focus(), 10)
    return () => window.clearTimeout(timer)
  }, [open])

  useEffect(() => {
    if (!open) return
    const handleKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        onOpenChange(false)
      } else if (e.key === "ArrowDown") {
        e.preventDefault()
        setSelectedIndex(i => (filtered.length ? (i + 1) % filtered.length : 0))
      } else if (e.key === "ArrowUp") {
        e.preventDefault()
        setSelectedIndex(i => (filtered.length ? (i - 1 + filtered.length) % filtered.length : 0))
      } else if (e.key === "Enter" && filtered[selectedIndex]) {
        e.preventDefault()
        filtered[selectedIndex].run()
      }
    }
    window.addEventListener("keydown", handleKey)
    return () => window.removeEventListener("keydown", handleKey)
  }, [filtered, open, onOpenChange, selectedIndex])

  return (
    <>
      {open && createPortal(
        <div
          data-ui-slot="dialog-overlay"
          className="fixed inset-0 z-[1300] flex items-start justify-center bg-black/48 px-3 pt-[8vh] sm:px-4 sm:pt-[12vh] backdrop-blur-md"
          onMouseDown={(e) => {
            if (e.target === e.currentTarget) onOpenChange(false)
          }}
        >
          <div data-ui-slot="dialog" className="hg-glass w-full max-w-[560px] overflow-hidden rounded-[22px] border border-[var(--hg-hairline-strong)] text-popover-foreground shadow-[var(--hg-shadow-elevated)]">
            <div className="flex h-13 items-center gap-2.5 sm:gap-3 border-b border-border px-4">
              <Search className="h-4 w-4 shrink-0 text-primary" />
              <input
                ref={inputRef}
                value={query}
                onChange={(e) => {
                  setQuery(e.target.value)
                  setSelectedIndex(0)
                }}
                placeholder="搜索页面、设置分区或快捷操作..."
                className="h-full min-w-0 flex-1 bg-transparent text-[15px] sm:text-[14.5px] text-foreground outline-none placeholder:text-muted-foreground"
              />
              <button
                type="button"
                onClick={() => onOpenChange(false)}
                className="rounded-lg border border-border bg-secondary px-2 py-0.5 text-[11px] text-muted-foreground sm:hidden"
              >
                取消
              </button>
              <kbd className="hidden rounded-md border border-border bg-secondary px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground sm:inline-block">
                ESC
              </kbd>
            </div>

            <div className="max-h-[65dvh] sm:max-h-96 overflow-y-auto p-2">
              {filtered.length === 0 ? (
                <div className="py-10 text-center text-[13px] text-muted-foreground">没有找到匹配的页面或设置项</div>
              ) : (
                filtered.map((item, idx) => {
                  const Icon = item.icon
                  const active = idx === selectedIndex
                  return (
                    <button
                      key={item.id}
                      type="button"
                      onMouseEnter={() => setSelectedIndex(idx)}
                      onClick={item.run}
                      className={cn(
                        "flex w-full items-center justify-between rounded-xl px-3 py-2.5 text-left text-[13.5px] transition-colors cursor-pointer",
                        active
                          ? "bg-[var(--color-surface-active)] font-medium text-primary"
                          : "text-foreground/85 hover:text-foreground"
                      )}
                    >
                      <span className="flex min-w-0 items-center gap-2.5">
                        <Icon className="h-4 w-4 shrink-0 opacity-85" />
                        <span className="truncate">{item.label}</span>
                      </span>
                      <span className="ml-3 shrink-0 text-[11.5px] text-muted-foreground">{item.group}</span>
                    </button>
                  )
                })
              )}
            </div>

            <div className="hidden sm:flex items-center justify-between border-t border-border bg-[hsl(var(--bg-main)/0.35)] px-4 py-2 text-[11.5px] text-muted-foreground">
              <span>↑↓ 选择 · Enter 直达 · ESC 关闭</span>
              <span className="font-mono">Hexgate Command</span>
            </div>
          </div>
        </div>,
        document.body
      )}
      <EpisodePlanDrawer open={planDrawerOpen} onOpenChange={setPlanDrawerOpen} />
    </>
  )
}
