/**
 * 账号页（`Account.tsx`）用到的类型定义。
 */
import type { CookieEntry } from "@/lib/config"

export type CookieType = "main_cookies" | "guest_cookies"

export type SignInResult = {
  success: boolean
  points: number
  msg: string
  results?: { name: string; success: boolean; points: number; msg?: string; error?: string }[]
}

export type EmbyUserAccount = {
  emby_user_id: string
  emby_user_name: string
  display_name?: string
  is_disabled?: boolean
  last_login_at?: string
}

export type EmbyUserGroup = {
  id: string
  name: string
  members: string[]
}

/** 扫码弹窗定位目标：index 为 null 时表示扫码成功后追加新条 Cookie */
export type CookieTarget = {
  type: CookieType
  index: number | null
  title?: string
  usedApps?: string[]
  /** 为已有访客小号「追加终端 Cookie」时继承其分组属性（公共池/绑定用户/清理策略） */
  templateEntry?: CookieEntry
}

/** 多端 Cookie 凭据抽屉目标 */
export type CredentialsTarget = {
  type: CookieType
  /** 对于主账号始终读取全部 main_cookies；对于访客小号，指向该账号分组的主索引（抽屉内会动态按 UID 聚合其所有兄弟 Cookie） */
  index: number
  /** 默认展开编辑的 Cookie 全局索引 */
  expandedIndex?: number
}
