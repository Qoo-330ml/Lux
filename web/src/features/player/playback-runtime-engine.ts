import type { MediaSource, WebPlaybackPlan } from "../../lib/api/types";
import { videoStreamFacts } from "./client-decode-caps";
import type { PlaybackEngine } from "./playback-engine";
import {
  clientDecodeRequiresServerFallback,
  resolveClientDecode,
} from "./playback-selection";

export const HEVC_RUNTIME_ASSETS = {
  workerUrl: "/hevc/transcode-worker.js",
  wasmUrl: "/hevc/hevc-decode.js",
  wasmModuleUrl: "/hevc/hevc-decode-module.js",
  wasmBinaryUrl: "/hevc/hevc-decode.wasm",
};

/** Engine failures arrive as `Error` or as the runtime's `{ code, message }` error payload. */
export function playbackFailureDetail(cause: unknown): string | undefined {
  if (cause instanceof Error) return cause.message;
  if (cause && typeof cause === "object" && typeof (cause as { message?: unknown }).message === "string") {
    return (cause as { message: string }).message;
  }
  return typeof cause === "string" ? cause : undefined;
}

/** Chromium's count of decoded audio bytes; `undefined` when the browser does not expose it. */
export function nativeAudioDecodedBytes(element: HTMLVideoElement): number | undefined {
  const value = (element as HTMLVideoElement & { webkitAudioDecodedByteCount?: unknown })
    .webkitAudioDecodedByteCount;
  return typeof value === "number" ? value : undefined;
}

/**
 * Safari's audio track list length; `undefined` when it cannot be used as a silence signal.
 *
 * Chromium reports the truthful decoded-byte counter above, so its track list is ignored, and an
 * element that has not reached `HAVE_CURRENT_DATA` is still buffering rather than decoding silence.
 */
export function nativeAudioTrackCount(element: HTMLVideoElement): number | undefined {
  if (typeof nativeAudioDecodedBytes(element) === "number") return undefined;
  if (element.readyState < 2) return undefined;
  const length = (element as HTMLVideoElement & { audioTracks?: { length?: unknown } })
    .audioTracks?.length;
  return typeof length === "number" ? length : undefined;
}

export type ResolvedPlaybackEngine =
  | { status: "cancelled" }
  | { status: "server-fallback"; rejected: string }
  | { status: "ready"; engine: PlaybackEngine; isClientEngine: boolean };

type ResolvePlaybackEngineOptions = {
  playbackPlan: WebPlaybackPlan | undefined;
  source: MediaSource | undefined;
  initialEngine: PlaybackEngine;
  isCancelled: () => boolean;
  onClientEngineLoading: () => void;
};

/**
 * Resolves and dynamically imports the concrete playback engine (HLS, client MKV/HEVC, or native)
 * for the current plan while respecting effect cancellation.
 */
export async function resolvePlaybackEngine({
  playbackPlan,
  source,
  initialEngine,
  isCancelled,
  onClientEngineLoading,
}: ResolvePlaybackEngineOptions): Promise<ResolvedPlaybackEngine> {
  if (playbackPlan?.type === "SERVER_HLS") {
    initialEngine.destroy();
    const { HlsVideoEngine } = await import("./hls-playback-engine");
    if (isCancelled()) return { status: "cancelled" };
    return {
      status: "ready",
      engine: new HlsVideoEngine(initialEngine.element),
      isClientEngine: false,
    };
  }

  const decision = await resolveClientDecode(source, initialEngine.element);
  if (isCancelled()) return { status: "cancelled" };

  if (decision.engine !== null) {
    onClientEngineLoading();
    initialEngine.destroy();
    if (decision.engine === "client-mkv") {
      const { ClientMkvEngine } = await import("./mkv-playback-engine");
      if (isCancelled()) return { status: "cancelled" };
      const videoStream = source?.streams?.find(
        (stream) => (stream.type ?? "").toUpperCase() === "VIDEO",
      );
      const inputCodec = videoStream?.codec ?? "";
      const facts = videoStreamFacts(videoStream);
      return {
        status: "ready",
        engine: new ClientMkvEngine(initialEngine.element, HEVC_RUNTIME_ASSETS, inputCodec, facts),
        isClientEngine: true,
      };
    }

    const { ClientHevcEngine } = await import("./hevc-playback-engine");
    if (isCancelled()) return { status: "cancelled" };
    return {
      status: "ready",
      engine: new ClientHevcEngine(initialEngine.element, HEVC_RUNTIME_ASSETS),
      isClientEngine: true,
    };
  }

  if (clientDecodeRequiresServerFallback(decision) && playbackPlan?.type === "DIRECT") {
    return { status: "server-fallback", rejected: decision.rejected };
  }

  return { status: "ready", engine: initialEngine, isClientEngine: false };
}
