import { QueryClientContext } from "@tanstack/react-query";
import { createContext, useContext } from "react";
import { queryKeys } from "../api/query-keys";
import type { AuthSession, LuxUser } from "../api/types";

const UNPROVIDED = Symbol("CurrentUserContext.UNPROVIDED");

export const CurrentUserContext = createContext<LuxUser | null | typeof UNPROVIDED>(UNPROVIDED);

/**
 * Reads the authenticated user from `CurrentUserContext` without attaching
 * per-card TanStack Query observers or global `QueryCache` subscriptions.
 *
 * When rendered outside `CurrentUserContext.Provider` (for example in isolated
 * tests that only wrap a component in `QueryClientProvider`), falls back to a
 * one-shot cache lookup from `QueryClientContext`.
 */
export function useCurrentUser(): LuxUser | undefined {
  const fromContext = useContext(CurrentUserContext);
  const queryClient = useContext(QueryClientContext);
  if (fromContext !== UNPROVIDED) {
    return fromContext ?? undefined;
  }
  return queryClient?.getQueryData<AuthSession>(queryKeys.me)?.user;
}
