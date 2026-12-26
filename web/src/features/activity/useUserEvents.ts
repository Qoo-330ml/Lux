import { useQueryClient, type QueryKey } from "@tanstack/react-query";
import { useCallback, useEffect, useRef, useState } from "react";
import { clearHomeCarouselCache } from "../home/carousel";
import { queryKeys } from "../../lib/api/query-keys";
import { realtimeConnectionState, subscribeRealtime } from "../../lib/realtime/client";
import type { InvalidateFrame, RealtimeConnectionState } from "../../lib/realtime/types";

export type { RealtimeConnectionState } from "../../lib/realtime/types";

type UserEvent = {
  scope: "home" | "item" | "library" | "favorites" | "progress";
  itemId?: string;
};

export function useUserEvents() {
  const queryClient = useQueryClient();
  const [connectionState, setConnectionState] = useState<RealtimeConnectionState>(realtimeConnectionState);
  const pendingRefreshes = useRef(new Set<string>());
  const hadConnectionError = useRef(false);
  const mountedRef = useRef(true);
  const mountGenerationRef = useRef(0);
  const refreshQueries = useCallback((queryKey: QueryKey) => {
    if (!mountedRef.current) return;
    const queries = queryClient.getQueryCache().findAll({ queryKey });
    if (!queries.length) {
      void queryClient.invalidateQueries({
        queryKey,
        refetchType: "none",
      });
      return;
    }
    for (const query of queries) {
      const filters = { queryKey: query.queryKey, exact: true };
      if (queryKey[0] === "home" && query.state.error && query.state.data === undefined) {
        void queryClient.invalidateQueries({ ...filters, refetchType: "none" });
      } else if (query.state.fetchStatus === "fetching") {
        if (pendingRefreshes.current.has(query.queryHash)) continue;
        pendingRefreshes.current.add(query.queryHash);
        const generation = mountGenerationRef.current;
        void queryClient
          .invalidateQueries(filters, { cancelRefetch: false })
          .finally(() => {
            if (!mountedRef.current || mountGenerationRef.current !== generation) return;
            pendingRefreshes.current.delete(query.queryHash);
            const current = queryClient.getQueryCache().find({
              queryKey: query.queryKey,
              exact: true,
            });
            if (current?.state.data !== undefined && !current.state.error) {
              void queryClient.invalidateQueries(filters);
            }
          });
      } else {
        void queryClient.invalidateQueries(filters, { cancelRefetch: false });
      }
    }
  }, [queryClient]);

  useEffect(() => {
    mountedRef.current = true;
    const generation = ++mountGenerationRef.current;
    const pending = pendingRefreshes.current;

    const invalidate = (event: UserEvent) => {
      if (!mountedRef.current || mountGenerationRef.current !== generation) return;
      // Progress ticks only move the user's resume pointer and the playing
      // item's playback state; refreshing the whole media surface for every
      // 10s report is what the server-side per-user filtering exists to avoid.
      if (event.scope === "progress") {
        refreshQueries(queryKeys.homeContinueWatching);
        refreshQueries(queryKeys.watchHistory);
        refreshQueries(event.itemId ? queryKeys.playback(event.itemId) : queryKeys.playbackRoot);
        return;
      }
      clearHomeCarouselCache();
      // Legacy home notifications also cover metadata, images and user state.
      // The server may send scope-only events; IDs narrow updates when available.
      const itemId = event.scope === "item" ? event.itemId : undefined;
      // ADR-054 D14: the server never sends `libraryId`, so a library event always widens to
      // the whole `["library"]` prefix. The old per-library narrowing branch was unreachable
      // and is deleted rather than migrated.
      void queryClient.invalidateQueries({
        queryKey: queryKeys.libraryRoot,
        refetchType: "active",
      });
      const keys: QueryKey[] = [
        queryKeys.home, queryKeys.libraries,
        itemId ? queryKeys.item(itemId) : queryKeys.itemRoot,
        itemId ? queryKeys.itemImages(itemId) : queryKeys.itemImagesRoot,
        itemId ? queryKeys.playback(itemId) : queryKeys.playbackRoot,
        queryKeys.childrenRoot, queryKeys.favorites, queryKeys.watchHistory, queryKeys.collectionRoot, queryKeys.personRoot,
      ];
      for (const key of keys) refreshQueries(key);
    };

    const unsubscribe = subscribeRealtime(queryClient, {
      // ADR-054 D15①: a first connection has nothing to catch up on. Only a connection that
      // had dropped (and therefore may have missed invalidations) forces one full home refresh.
      onReady: () => {
        const reconnecting = hadConnectionError.current;
        hadConnectionError.current = false;
        if (reconnecting) invalidate({ scope: "home" });
      },
      onInvalidate: (frame) => {
        const payload = parseUserEvent(frame);
        if (payload) invalidate(payload);
      },
      // A failed attempt before the first `ready` never changes the connection state, so the
      // "we were down, the next ready has catching up to do" flag is driven by the failure
      // signal instead (ADR-054 D15①).
      onConnectionFailure: () => {
        hadConnectionError.current = true;
      },
      onStateChange: (state) => {
        if (mountedRef.current && mountGenerationRef.current === generation) {
          setConnectionState(state);
        }
      },
    });
    // A sibling subscriber may already own a connected socket when this hook mounts.
    setConnectionState(realtimeConnectionState());
    return () => {
      if (mountGenerationRef.current === generation) {
        mountedRef.current = false;
        mountGenerationRef.current += 1;
        pending.clear();
      }
      unsubscribe();
    };
  }, [refreshQueries, queryClient]);

  return connectionState;
}

function parseUserEvent(frame: InvalidateFrame): UserEvent | null {
  if (frame.channel !== "user") return null;
  const scope = frame.scope;
  if (!["home", "item", "library", "favorites", "progress"].includes(scope)) return null;
  if (frame.itemId !== undefined
    && (typeof frame.itemId !== "string" || !frame.itemId.trim() || frame.itemId.length > 256)) {
    return null;
  }
  return { scope: scope as UserEvent["scope"], itemId: frame.itemId };
}
