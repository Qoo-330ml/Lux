import { useCallback, useSyncExternalStore } from "react"

export function useMediaQuery(query: string, defaultMatches = true): boolean {
  const subscribe = useCallback(
    (onStoreChange: () => void) => {
      if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
        return () => {}
      }
      const mql = window.matchMedia(query)
      mql.addEventListener("change", onStoreChange)
      return () => mql.removeEventListener("change", onStoreChange)
    },
    [query],
  )

  const getSnapshot = useCallback(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
      return defaultMatches
    }
    return window.matchMedia(query).matches
  }, [query, defaultMatches])

  const getServerSnapshot = useCallback(() => defaultMatches, [defaultMatches])

  return useSyncExternalStore(subscribe, getSnapshot, getServerSnapshot)
}

/** Matches Tailwind `md:` breakpoint (`>= 768px`). */
export function useIsDesktop(): boolean {
  return useMediaQuery("(min-width: 768px)", true)
}

/** Matches Tailwind `lg:` breakpoint (`>= 1024px`). */
export function useIsLargeScreen(): boolean {
  return useMediaQuery("(min-width: 1024px)", true)
}
