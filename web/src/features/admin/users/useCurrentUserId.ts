import { useQuery } from "@tanstack/react-query";
import { api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";

/**
 * 读取共享缓存中的当前登录用户 ID，不触发额外网络请求，便于管理端防护当前登录管理员误操作自身。
 */
export function useCurrentUserId(): string | undefined {
  const me = useQuery({
    queryKey: queryKeys.me,
    queryFn: () => api.me(),
    enabled: false,
  });
  return me.data?.user?.id;
}
