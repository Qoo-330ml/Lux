/**
 * lib/query.ts —— 前端统一请求层（TanStack Query v5）
 *
 * 目标：把「每个页面自己 apiFetch + useState + useEffect」收敛成一套带缓存/去重/取消的请求层。
 *
 * ## 错误语义（与迁移前保持一致，别在页面里再判 response.ok）
 * - 底层仍然是 `apiFetch`（lib/utils.ts）：自动补 `Authorization`，遇到 401 会清 token 并跳
 *   `/login`，所以**未登录跳转逻辑没有被吞掉**；本层只是把它的异常继续抛给 TanStack Query。
 * - 非 2xx 响应统一抛 `ApiError`（带 status / payload），消息优先取后端 `error` 字段，
 *   页面继续用 `getErrorMessage(err, "自定义兜底文案")` 取 `err.message` 展示即可。
 * - 页面不要再自己写 `if (!res.ok) throw`，也不要手动 `loadXxx()` 重新拉数据。
 * - 2xx 但响应体非空且不是合法 JSON 时抛 `ApiError("响应格式异常")`（带 status），
 *   不再静默当成 `undefined`；空响应体（204 / 空字符串）仍返回 `undefined`。
 *
 * ## 【必须遵守】整份写回类页面的新鲜灌入约定
 * 凡是「从 GET 拉回一整份配置 → 放到本地 state 里编辑 → 用 PUT/POST 把**整份**写回」的页面
 * （如 EconomyAdmin 的 settings / config），**禁止**用缓存快照当本地副本的来源，否则会出现
 * 「改 A → 离开 → 30s 内回来 → 改 B → 保存」把旧快照整份写回、静默回退刚保存的修改。要求：
 * 1. 该 query 设置 `staleTime: 0` + `refetchOnMount: "always"`，保证每次挂载都重新取数据；
 * 2. 种子 effect 只接受**本次挂载之后完成**的 fetch：`query.isFetchedAfterMount &&
 *    query.dataUpdatedAt > mountedAt`（挂载时间用 `useState(() => Date.now())` 记一次）。
 *    refetch 失败时 `dataUpdatedAt` 不前移，因此不会拿旧快照灌入 —— 此时本地副本保持未灌入，
 *    自动保存保持关闭（fail-safe，不要让默认值被当成用户编辑写回）；
 * 3. 整份写回成功后 `invalidateQueries` 该 query（缓存与新值对齐，但**不要**重新灌入本地副本，
 *    否则会覆盖用户正在编辑的内容）；自动保存的 `enabled` 用「已灌入」门闩（如 seededOverview）；
 * 4. 显式「刷新」按钮允许覆盖本地副本，但必须：等本次刷新后的 fetch 完成后才灌入
 *    （记录点击时间戳，比较 `dataUpdatedAt`），且只在自动保存空闲（idle/saved）时覆盖，
 *    否则保留本地编辑并提示用户；刷新点击之后若发生过保存，也要放弃这次覆盖（否则慢响应可能
 *    把刚保存的内容回退）。
 *    这套判定已抽成纯函数 `decideWholeDocumentSeed()`（lib/wholeDocumentSeed.ts，含单测），
 *    迁移同类页面时直接复用，不要各自手写差不多的 if。
 * 反例/安全模式：只读页面（WatchCalendar）、或只提交差异字段的页面（UserList 提交 disabled /
 * expires_at / IP 阈值 / 增减量，RuleGroups 由用户显式打开编辑弹窗后提交表单）不需要这套门闩。
 *
 * ## 默认策略（queryClient）
 * - `staleTime: 30s`：30 秒内重复进入同一页面直接命中缓存（路由来回切换不重复请求）。
 * - `gcTime: 5min`：无观察者的数据保留 5 分钟，给「返回上一页」留缓存。
 * - `retry`：只对**网络错误（fetch 的 TypeError）和 5xx** 重试 1 次；401/4xx/解析错误不重试。
 * - `refetchOnWindowFocus: false`：后台标签页切回来不主动打请求（避免无谓流量）。
 * - mutation `retry: false`：写操作重试会重复副作用。
 *
 * ## 会话边界（登出 / 换账号必须清缓存）
 * 登出与登录都是 SPA 内跳转（不整页刷新），所以缓存会跨会话保留：`AccountMenu.handleLogout()`
 * 在 `clearToken()` 之后、`Login.handleSubmit()` 在 `setToken()` 之前都调用了
 * `clearApiQueryCache()`。新增任何「SPA 内切换身份」的入口（如切换角色、无感换号）时必须同样清理。
 * 401 路径无需处理：`apiFetch` 用 `window.location.href` 整页跳转，缓存随页面销毁。
 *
 * ## 用法
 * ```ts
 * // 1) 查询（自动传 AbortSignal：组件卸载 / key 变化会取消在途请求）
 * const usersQuery = useApiQuery<{ data: EmbyUser[] }>("/api/users/emby")
 * if (usersQuery.isPending) return <Skeleton />
 * if (usersQuery.isError) return <ErrorNotice onRetry={() => usersQuery.refetch()} />
 * const users = usersQuery.data?.data ?? []
 *
 * // 2) 写操作：成功后失效对应 key（自动 refetch 活跃查询），不要再手动 loadXxx()
 * const saveConfig = useApiMutation(
 *   (payload: ConfigData) => apiQuery("/api/config", {
 *     method: "PUT",
 *     body: JSON.stringify(payload),
 *   }),
 *   { invalidate: [queryKeys.ruleGroups.root] },
 * )
 * await saveRuleGroup.mutateAsync(payload) // 抛错交给页面 try/catch + getErrorMessage
 * ```
 */
import {
  QueryClient,
  useMutation,
  useQuery,
  useQueryClient,
  type UseMutationOptions,
  type UseMutationResult,
  type UseQueryOptions,
  type UseQueryResult,
} from "@tanstack/react-query"
import { apiFetch } from "@/lib/utils"

/** 所有 queryKey 的统一前缀，便于整体清空（如切换账号时） */
export const QUERY_ROOT = "hexgate"

/** 缓存新鲜期：30 秒内重复进入同一路由不再请求 */
export const QUERY_STALE_TIME = 30_000

/** 无观察者后缓存保留时长 */
export const QUERY_GC_TIME = 5 * 60_000

/** 非 2xx 响应：保留状态码与后端返回体，消息与页面原有 `data.error || "..."` 语义一致 */
export class ApiError extends Error {
  readonly status: number
  readonly payload: unknown

  constructor(message: string, status: number, payload?: unknown) {
    super(message)
    this.name = "ApiError"
    this.status = status
    this.payload = payload
  }
}

function errorName(error: unknown): string {
  if (typeof error === "object" && error !== null && "name" in error) {
    return String((error as { name?: unknown }).name)
  }
  return ""
}

function serverMessage(payload: unknown): string | undefined {
  if (!payload || typeof payload !== "object") return undefined
  const record = payload as Record<string, unknown>
  for (const key of ["error", "message", "detail"]) {
    const value = record[key]
    if (typeof value === "string" && value.trim() !== "") return value
  }
  return undefined
}

/** 请求被取消（卸载 / 换 key / 主动 cancel）——既不算成功也不算失败，不重试 */
export function isAbortError(error: unknown): boolean {
  const name = errorName(error)
  return name === "AbortError" || name === "CancelledError"
}

/**
 * 重试判定：只对网络错误与 5xx 重试。
 * - `TypeError`：fetch 在网络不可用 / 连接中断时抛出的错误
 * - `ApiError`：仅 5xx 可重试（4xx 是业务错误，重试无意义）
 * - 其余（含 401「未授权」、AbortError、JSON 解析错误）一律不重试
 */
export function isRetryableError(error: unknown): boolean {
  if (isAbortError(error)) return false
  if (error instanceof ApiError) return error.status >= 500 && error.status <= 599
  return error instanceof TypeError
}

function createQueryClient() {
  return new QueryClient({
    defaultOptions: {
      queries: {
        staleTime: QUERY_STALE_TIME,
        gcTime: QUERY_GC_TIME,
        // 只重试 1 次：failureCount 从 0 开始，因此是「首次失败后再试一次」
        retry: (failureCount, error) => failureCount < 1 && isRetryableError(error),
        // 后台标签页切回前台不主动请求
        refetchOnWindowFocus: false,
      },
      mutations: {
        retry: false,
      },
    },
  })
}

/** 应用级 QueryClient（在 main.tsx 通过 QueryClientProvider 注入，单 SPA 下可绑定宿主 QueryClient） */
export let queryClient = createQueryClient()

export function bindSharedQueryClient(client: QueryClient) {
  queryClient = client
}

/** 整体清空缓存：登出 / 切换账号时调用，避免上一个账号的数据残留 */
export function clearApiQueryCache() {
  queryClient.removeQueries({ queryKey: [QUERY_ROOT] })
}

/**
 * queryKey 工厂约定：`[QUERY_ROOT, 领域, 资源, ...参数]`
 * - **参数必须进 key**（月份、用户 ID 等），否则换参数会读到旧缓存；
 * - **失效用领域前缀**：`invalidate: [queryKeys.users.groups.root]` 一次性命中该领域全部查询；
 *   `root` 是数组常量，`list()/emby()` 等是带参数的具体 key。
 * - 新增接口时在对应领域里补一个方法，不要在页面里手写字面量 key。
 */
export const queryKeys = {
  users: {
    root: [QUERY_ROOT, "users"] as const,
    emby: () => [QUERY_ROOT, "users", "emby"] as const,
    groups: () => [QUERY_ROOT, "users", "groups"] as const,
  },
  /** 播放记录：按 emby_user_id 分 key，避免失效 users.* 时连带失效 */
  playback: {
    root: [QUERY_ROOT, "playback"] as const,
    byUser: (embyUserId: string) => [QUERY_ROOT, "playback", embyUserId] as const,
  },
  invites: {
    root: [QUERY_ROOT, "invites"] as const,
    list: () => [QUERY_ROOT, "invites", "list"] as const,
  },
  economy: {
    root: [QUERY_ROOT, "economy"] as const,
    overview: () => [QUERY_ROOT, "economy", "overview"] as const,
  },
  ruleGroups: {
    root: [QUERY_ROOT, "ruleGroups"] as const,
    list: () => [QUERY_ROOT, "ruleGroups", "list"] as const,
    sites: () => [QUERY_ROOT, "ruleGroups", "sites"] as const,
  },
  watchCalendar: {
    root: [QUERY_ROOT, "watchCalendar"] as const,
    detail: () => [QUERY_ROOT, "watchCalendar", "detail"] as const,
  },
}

/**
 * 临时/一次性请求的兜底 key：`[QUERY_ROOT, path]`。
 * 能用 queryKeys 工厂就优先用工厂，避免同一个 path 出现两种写法导致失效失效。
 */
export function apiQueryKey(path: string): readonly [string, string] {
  return [QUERY_ROOT, path]
}

export type ApiQueryRequest = Omit<RequestInit, "signal"> & { signal?: AbortSignal }

/**
 * 命令式请求封装（与 hook 共用同一套错误语义），用于：
 * - 在 useApiMutation 里作为 mutationFn；
 * - 非组件环境（事件回调里的一次性请求）也可以直接用。
 * 注意：`apiFetch` 已处理 401，本函数只负责「非 2xx 抛 ApiError」与 JSON 解析。
 */
export async function apiQuery<T>(path: string, request?: ApiQueryRequest): Promise<T> {
  const response = await apiFetch(path, request)
  const raw = await response.text()
  let payload: unknown
  if (raw) {
    try {
      payload = JSON.parse(raw)
    } catch {
      // 2xx 却解析不出 JSON：说明响应不符合约定，明确报错，避免页面拿到 undefined 静默渲染空白
      if (response.ok) throw new ApiError("响应格式异常", response.status, raw)
      payload = undefined
    }
  }
  if (!response.ok) {
    throw new ApiError(serverMessage(payload) ?? `请求失败（${response.status}）`, response.status, payload)
  }
  return payload as T
}

export type ApiQueryOptions<TData> = Omit<
  UseQueryOptions<TData, Error, TData, readonly unknown[]>,
  "queryKey" | "queryFn"
> & {
  /** 覆盖默认 key（默认 `[QUERY_ROOT, path]`），建议用 `queryKeys` 工厂 */
  key?: readonly unknown[]
  /** 追加到 fetch 的 RequestInit；`signal` 由本 hook 注入，不要自己传 */
  request?: ApiQueryRequest
}

/**
 * GET 查询 hook。
 *
 * - `signal`：TanStack Query 的 `signal` 会透传给 fetch —— 组件卸载（最后一个观察者移除）或
 *   key 变化时旧请求会被 abort，因此不会出现「旧响应覆盖新响应」。
 * - 相同 key 的并发调用会被去重（严格模式下 effect 双跑也不会发两次请求）。
 * - 返回值是标准 `UseQueryResult`：`data / isPending / isError / error / refetch`。
 */
export function useApiQuery<TData = unknown>(
  path: string,
  options: ApiQueryOptions<TData> = {},
): UseQueryResult<TData, Error> {
  const { key, request, ...rest } = options
  return useQuery<TData, Error, TData, readonly unknown[]>({
    queryKey: key ?? apiQueryKey(path),
    queryFn: ({ signal }) => apiQuery<TData>(path, { ...request, signal }),
    ...rest,
  })
}

export type ApiMutationOptions<TData, TVariables> = Omit<
  UseMutationOptions<TData, Error, TVariables>,
  "mutationFn"
> & {
  /**
   * mutation 成功后自动失效（并 refetch 活跃的）查询 key 列表。
   * 传领域 `root` 常量即可覆盖该领域下全部查询。
   */
  invalidate?: readonly (readonly unknown[])[]
}

/**
 * 写操作 hook。成功后按 `invalidate` 失效缓存，页面**不要再手动 `loadXxx()`**。
 *
 * 错误不做统一提示：调用方 `try { await mutation.mutateAsync(...) } catch (err) { toast(getErrorMessage(err)) }`，
 * 以保留每个页面原有的文案与 toast 位置。
 */
export function useApiMutation<TData = unknown, TVariables = void>(
  fn: (variables: TVariables) => Promise<TData> | TData,
  options: ApiMutationOptions<TData, TVariables> = {},
): UseMutationResult<TData, Error, TVariables> {
  const client = useQueryClient()
  const { invalidate, onSuccess, ...rest } = options

  return useMutation<TData, Error, TVariables>({
    ...rest,
    mutationFn: async (variables: TVariables) => fn(variables),
    onSuccess: async (data, variables, onMutateResult, context) => {
      if (invalidate?.length) {
        await Promise.all(invalidate.map(queryKey => client.invalidateQueries({ queryKey })))
      }
      if (onSuccess) await onSuccess(data, variables, onMutateResult, context)
    },
  })
}
