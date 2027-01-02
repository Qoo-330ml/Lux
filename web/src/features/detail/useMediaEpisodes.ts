import { useEffect, useMemo, useState } from "react";
import { useInfiniteQuery, useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import type { HomeResponse, MediaItem, PageResponse } from "../../lib/api/types";
import { playbackPositionTicks } from "../../lib/media/display";
import { useRealtimeConnectionState } from "../../lib/realtime/connection-context";

const MAX_RESUME_SCAN_REQUESTS = 10;
const EMPTY_MEDIA_ITEMS: MediaItem[] = [];

function isPlayableEpisode(episode: MediaItem) {
  return episode.itemType === "EPISODE" && (episode.mediaSources?.length ?? 0) > 0;
}

export function findUnplayedPlayableEpisode(episodes: MediaItem[]): MediaItem | undefined {
  const playableEpisodes = episodes.filter(isPlayableEpisode);
  const inProgress = playableEpisodes
    .filter((episode) => !episode.userData?.isPlayed && playbackPositionTicks(episode) > 0)
    .sort((left, right) => (right.userData?.lastPlayedAt ?? 0) - (left.userData?.lastPlayedAt ?? 0))[0];
  if (inProgress) return inProgress;
  return playableEpisodes.find((episode) => !episode.userData?.isPlayed);
}

export function selectNextPlayableEpisode(episodes: MediaItem[]): MediaItem | undefined {
  return findUnplayedPlayableEpisode(episodes) ?? episodes.find(isPlayableEpisode);
}

function findCachedContinueWatchingEpisode(
  item: MediaItem,
  loadedEpisodes: MediaItem[],
  continueWatchingItems: MediaItem[],
): MediaItem | undefined {
  const isSeries = item.itemType === "SERIES";
  const isSeason = item.itemType === "SEASON";
  if (!isSeries && !isSeason) return undefined;
  const loadedById = new Map(loadedEpisodes.map((episode) => [episode.id, episode]));
  const candidates = continueWatchingItems
    .filter((entry) => {
      if (entry.itemType !== "EPISODE" || entry.userData?.isPlayed) return false;
      const belongsToItem = isSeries ? entry.seriesId === item.id : entry.parentId === item.id;
      if (!belongsToItem) return false;
      const loaded = loadedById.get(entry.id);
      if (loaded) {
        return !loaded.userData?.isPlayed && isPlayableEpisode(loaded);
      }
      return entry.mediaSources === undefined || entry.mediaSources.length > 0;
    })
    .sort((left, right) => (right.userData?.lastPlayedAt ?? 0) - (left.userData?.lastPlayedAt ?? 0));
  const best = candidates[0];
  return best ? (loadedById.get(best.id) ?? best) : undefined;
}

export function useMediaEpisodes(item: MediaItem) {
  const queryClient = useQueryClient();
  const isSeries = item.itemType === "SERIES";
  const isSeason = item.itemType === "SEASON";
  const isEpisode = item.itemType === "EPISODE";
  const realtimeState = useRealtimeConnectionState();
  const refetchInterval = realtimeState === "connected" ? false : queryRefreshIntervals.mediaSurface;
  const [selectedSeasonId, setSelectedSeasonId] = useState<string | undefined>(undefined);

  useEffect(() => {
    setSelectedSeasonId(undefined);
  }, [item.id]);

  const seasons = useQuery({
    queryKey: queryKeys.children(item.id, "SEASON"),
    queryFn: () => api.children(item.id, { itemType: "SEASON" }),
    enabled: isSeries,
    refetchInterval,
    refetchIntervalInBackground: false,
  });
  const seasonItems = seasons.data?.items ?? EMPTY_MEDIA_ITEMS;
  const activeSeason = seasonItems.find((season) => season.id === selectedSeasonId) ?? seasonItems[0];
  const activeSeasonId = activeSeason?.id;
  const singleSeason = seasonItems.length === 1 ? seasonItems[0] : undefined;
  const hierarchySeriesId = !isSeries ? item.seriesId ?? item.parentId ?? undefined : undefined;
  const episodeSeriesId = isSeries ? item.id : hierarchySeriesId;
  const episodeSeasonId = isSeries
    ? activeSeasonId
    : isSeason
      ? item.id
      : isEpisode
        ? item.parentId ?? undefined
        : undefined;
  const episodes = useInfiniteQuery({
    queryKey: queryKeys.children(episodeSeriesId ?? item.id, "EPISODE", episodeSeasonId),
    queryFn: ({ pageParam }) => api.children(episodeSeriesId ?? item.id, {
      page: pageParam,
      itemType: "EPISODE",
      seasonId: episodeSeasonId,
    }),
    initialPageParam: 1,
    getNextPageParam: (lastPage) => {
      const page = lastPage.page ?? 1;
      const pageSize = lastPage.pageSize ?? 100;
      const total = lastPage.total ?? 0;
      const itemsLength = lastPage.items?.length ?? 0;
      return itemsLength > 0 && page * pageSize < total ? page + 1 : undefined;
    },
    enabled: Boolean(episodeSeriesId) && Boolean(episodeSeasonId) && Boolean(isSeries || isSeason || isEpisode),
    refetchInterval,
    refetchIntervalInBackground: false,
  });
  const episodePages = episodes.data?.pages;
  const episodePageCount = Array.isArray(episodePages) ? episodePages.length : 0;
  const episodeItems = useMemo(
    () => (Array.isArray(episodePages) && episodePages.length > 0
      ? episodePages.flatMap((page) => page.items ?? EMPTY_MEDIA_ITEMS)
      : EMPTY_MEDIA_ITEMS),
    [episodePages],
  );
  const episodeQueryEnabled = Boolean(episodeSeriesId && episodeSeasonId && (isSeries || isSeason || isEpisode));
  const pending = (isSeries && seasons.isPending) || (episodes.isPending && episodeQueryEnabled);

  const cachedContinueWatching = useMemo(() => {
    const continuePage = queryClient.getQueryData<PageResponse<MediaItem>>(queryKeys.homeContinueWatching);
    const homeData = queryClient.getQueryData<HomeResponse>(queryKeys.home);
    const entries = [
      ...(continuePage?.items ?? []),
      ...(homeData?.continueWatching ?? []),
    ];
    return findCachedContinueWatchingEpisode(item, episodeItems, entries);
  }, [episodeItems, item, queryClient]);

  const localUnplayed = useMemo(() => findUnplayedPlayableEpisode(episodeItems), [episodeItems]);
  const localFirstPlayable = useMemo(() => episodeItems.find(isPlayableEpisode), [episodeItems]);
  const hasMoreSeasonsToCheck = isSeries && seasonItems.length > 1;
  const needsResumeScan = Boolean(
    (isSeries || isSeason)
    && !pending
    && !cachedContinueWatching
    && !localUnplayed
    && episodeSeriesId
    && (episodes.hasNextPage || hasMoreSeasonsToCheck),
  );
  const seasonOrderKey = seasonItems.map((season) => season.id).join(",");

  const resumeLookup = useQuery({
    queryKey: [
      ...queryKeys.children(episodeSeriesId ?? item.id, "EPISODE", isSeries ? "all" : episodeSeasonId),
      "resume-lookup",
      activeSeasonId ?? "none",
      episodePageCount,
      seasonOrderKey,
    ] as const,
    enabled: needsResumeScan,
    retry: false,
    refetchInterval: false,
    queryFn: async () => {
      if (!episodeSeriesId) return { episode: null as MediaItem | null };
      let requestsUsed = 0;
      let fallbackPlayable: MediaItem | undefined;

      const scanSeason = async (seasonId: string, startPage: number): Promise<MediaItem | undefined> => {
        let page = startPage;
        while (requestsUsed < MAX_RESUME_SCAN_REQUESTS) {
          requestsUsed += 1;
          const response = await api.children(episodeSeriesId, {
            page,
            itemType: "EPISODE",
            seasonId,
          });
          const items = response.items ?? [];
          if (!fallbackPlayable) {
            fallbackPlayable = items.find(isPlayableEpisode);
          }
          const found = findUnplayedPlayableEpisode(items);
          if (found) return found;
          const responsePage = response.page ?? page;
          const pageSize = response.pageSize ?? 100;
          const total = response.total ?? 0;
          if (items.length === 0 || responsePage * pageSize >= total) {
            break;
          }
          page = responsePage + 1;
        }
        return undefined;
      };

      if (episodes.hasNextPage && episodeSeasonId) {
        const foundInCurrentSeason = await scanSeason(episodeSeasonId, episodePageCount + 1);
        if (foundInCurrentSeason) return { episode: foundInCurrentSeason };
      }

      if (isSeries && seasonItems.length > 1) {
        const activeIndex = seasonItems.findIndex((season) => season.id === activeSeasonId);
        const remainingSeasons = activeIndex >= 0
          ? [...seasonItems.slice(activeIndex + 1), ...seasonItems.slice(0, activeIndex)]
          : seasonItems.filter((season) => season.id !== activeSeasonId);
        for (const season of remainingSeasons) {
          if (requestsUsed >= MAX_RESUME_SCAN_REQUESTS) break;
          const foundInSeason = await scanSeason(season.id, 1);
          if (foundInSeason) return { episode: foundInSeason };
        }
      }

      return { episode: fallbackPlayable ?? null };
    },
  });

  const nextPlayablePending = pending || (needsResumeScan && resumeLookup.isPending);
  const nextPlayableEpisode = cachedContinueWatching
    ?? localUnplayed
    ?? resumeLookup.data?.episode
    ?? (nextPlayablePending ? undefined : localFirstPlayable);

  return useMemo(() => ({
    seasons,
    seasonItems,
    activeSeason,
    selectedSeasonId: activeSeasonId,
    selectSeason: setSelectedSeasonId,
    singleSeason,
    episodes,
    episodeItems,
    pending,
    nextPlayableEpisode,
    nextPlayablePending,
  }), [
    seasons,
    seasonItems,
    activeSeason,
    activeSeasonId,
    singleSeason,
    episodes,
    episodeItems,
    pending,
    nextPlayableEpisode,
    nextPlayablePending,
  ]);
}
