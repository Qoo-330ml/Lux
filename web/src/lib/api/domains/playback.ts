import type {
  PlaybackState,
  PlaybackEventState,
  WebPlaybackCapabilities,
  WebPlaybackSession,
  WebPlaybackSessionStats,
  WebPlaybackBootstrap,
  AdminTranscodingStatus,
  AdminTranscodingSessions,
  AdminTranscodingHistoryPage,
  WebPlaybackRequestSelection,
  WebDanmakuInfo,
} from "../types";
import { CatalogApiClient } from "./catalog";

export class PlaybackApiClient extends CatalogApiClient {
  playback(itemId: string) {
    return this.request<PlaybackState>(
      `/api/v1/items/${encodeURIComponent(itemId)}/playback`,
    );
  }

  webDanmaku(itemId: string, sourceId?: string) {
    const query = sourceId ? `?sourceId=${encodeURIComponent(sourceId)}` : "";
    return this.request<WebDanmakuInfo>(
      `/api/v1/items/${encodeURIComponent(itemId)}/danmaku${query}`,
    );
  }

  createExternalPlayUrl(itemId: string, sourceId?: string) {
    const query = sourceId ? `?sourceId=${encodeURIComponent(sourceId)}` : "";
    return this.request<{ url: string; expiresAt: number }>(
      `/api/v1/items/${encodeURIComponent(itemId)}/external-play-url${query}`,
      { method: "POST" },
    );
  }

  /**
   * `selection` carries the optional request fields the player controls:
   * `audioStreamIndex`, `subtitleStreamIndex` and the manual quality ceiling
   * `maxHeight` (pixels, 144–4320). It is spread into the body as-is, so the
   * field names mirror `docs/API.md` rather than being remapped here. The legacy
   * `maxBitrate` field is still part of the API contract but the player no longer
   * sends it.
   */
  createWebPlaybackSession(
    itemId: string,
    sourceId: string,
    capabilities: WebPlaybackCapabilities,
    signal?: AbortSignal,
    selection?: WebPlaybackRequestSelection,
  ) {
    return this.request<WebPlaybackSession>("/api/v1/playback/sessions", {
      method: "POST",
      signal,
      body: JSON.stringify({ itemId, sourceId, capabilities, ...selection }),
    });
  }

  /** Same optional `selection` fields as `createWebPlaybackSession`, including `maxHeight`. */
  createWebPlaybackBootstrap(
    itemId: string,
    sourceId: string | undefined,
    capabilities: WebPlaybackCapabilities,
    signal?: AbortSignal,
    selection?: WebPlaybackRequestSelection,
  ) {
    return this.request<WebPlaybackBootstrap>("/api/v1/playback/bootstrap", {
      method: "POST",
      signal,
      body: JSON.stringify({ itemId, sourceId, capabilities, ...selection }),
    });
  }

  webPlaybackEvent(
    sessionId: string,
    input: {
      eventId: string;
      sequence: number;
      state: PlaybackEventState;
      positionTicks: number;
      durationTicks: number | null;
    },
    keepalive = false,
  ) {
    return this.request<{ accepted: boolean; duplicate: boolean; stale: boolean }>(
      `/api/v1/playback/sessions/${encodeURIComponent(sessionId)}/events`,
      {
        method: "POST",
        keepalive,
        body: JSON.stringify(input),
      },
    );
  }

  webPlaybackHeartbeat(sessionId: string) {
    return this.request<{ sessionId: string; expiresAt: number }>(
      `/api/v1/playback/sessions/${encodeURIComponent(sessionId)}/heartbeat`,
      { method: "POST", body: JSON.stringify({}) },
    );
  }

  webPlaybackStats(sessionId: string, signal?: AbortSignal) {
    return this.request<WebPlaybackSessionStats>(
      `/api/v1/playback/sessions/${encodeURIComponent(sessionId)}/stats`,
      { signal },
    );
  }

  adminTranscodingSessions(signal?: AbortSignal) {
    return this.request<AdminTranscodingSessions>(
      "/api/v1/admin/transcoding/sessions",
      { signal },
    );
  }

  adminTranscodingHistory(page = 1, pageSize = 10, signal?: AbortSignal) {
    return this.request<AdminTranscodingHistoryPage>(
      `/api/v1/admin/transcoding/history?page=${page}&pageSize=${pageSize}`,
      { signal },
    );
  }

  stopAdminTranscodingSession(sessionId: string) {
    return this.request<void>(
      `/api/v1/admin/transcoding/sessions/${encodeURIComponent(sessionId)}`,
      { method: "DELETE" },
    );
  }

  probeAdminTranscoding() {
    return this.request<{ transcodingStatus: AdminTranscodingStatus }>(
      "/api/v1/admin/settings/transcoding/probe",
      { method: "POST", body: JSON.stringify({}) },
    );
  }

  stopWebPlaybackSession(sessionId: string, keepalive = false) {
    return this.request<void>(
      `/api/v1/playback/sessions/${encodeURIComponent(sessionId)}`,
      { method: "DELETE", keepalive },
    );
  }

  setFavorite(itemId: string, favorite: boolean) {
    return this.request<void>(`/api/v1/items/${encodeURIComponent(itemId)}/favorite`, {
      method: "PUT",
      body: JSON.stringify({ favorite }),
    });
  }

  setPlayed(itemId: string, played: boolean) {
    return this.request<void>(`/api/v1/items/${encodeURIComponent(itemId)}/played`, {
      method: "PUT",
      body: JSON.stringify({ played }),
    });
  }

  progress(
    itemId: string,
    positionTicks: number,
    durationTicks: number | null,
    state: PlaybackEventState = "PLAYING",
    keepalive = false,
  ) {
    return this.request<void>(`/api/v1/items/${encodeURIComponent(itemId)}/progress`, {
      method: "POST",
      keepalive,
      body: JSON.stringify({ positionTicks, durationTicks, state }),
    });
  }
}
