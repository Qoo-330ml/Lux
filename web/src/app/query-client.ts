import { MutationCache, QueryCache, QueryClient } from "@tanstack/react-query";
import { ApiError } from "../lib/api/transport";
import { queryKeys } from "../lib/api/query-keys";

const UNAUTHORIZED_EXEMPT_QUERY_ROOTS: readonly string[] = [
  queryKeys.me[0],
  queryKeys.setup[0],
  queryKeys.loginBackground[0],
];

export function shouldRetryQuery(failureCount: number, error: unknown): boolean {
  if (error instanceof ApiError && error.status >= 400 && error.status < 500) {
    return false;
  }
  return failureCount < 1;
}

export function createAppQueryClient(): QueryClient {
  let queryClient: QueryClient;

  const handleUnauthorizedError = (error: unknown, queryRoot?: string) => {
    if (!(error instanceof ApiError) || error.status !== 401) return;
    if (queryRoot && UNAUTHORIZED_EXEMPT_QUERY_ROOTS.includes(queryRoot)) return;
    const meQuery = queryClient.getQueryCache().find({ queryKey: queryKeys.me, exact: true });
    if (!meQuery || !meQuery.state.data) return;
    if (meQuery.state.fetchStatus === "fetching") return;
    if (meQuery.state.error instanceof ApiError && meQuery.state.error.status === 401) return;
    void queryClient.invalidateQueries({ queryKey: queryKeys.me });
  };

  queryClient = new QueryClient({
    queryCache: new QueryCache({
      onError: (error, query) => {
        handleUnauthorizedError(error, String(query.queryKey[0] ?? ""));
      },
    }),
    mutationCache: new MutationCache({
      onError: (error) => {
        handleUnauthorizedError(error);
      },
    }),
    defaultOptions: {
      queries: {
        staleTime: 60_000,
        retry: shouldRetryQuery,
        refetchOnWindowFocus: false,
      },
    },
  });

  return queryClient;
}
