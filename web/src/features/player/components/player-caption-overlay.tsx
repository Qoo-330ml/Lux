import { useEffect, useMemo, useRef, useState, type CSSProperties } from "react";
import {
  activeCaptionCues,
  CAPTION_LIMITS,
  type LuxCaptionCue,
} from "../caption-parser";
import {
  parseCaptionWorkerRequest,
  type CaptionWorkerResponse,
} from "../caption-parser-worker";
import { offsetCaptionCues } from "../caption-offset";
import type { PlayerOverlayCaptionSource } from "./player-captions";

type PlayerCaptionOverlayProps = {
  source: PlayerOverlayCaptionSource | null;
  currentTime: number;
  captionOffset?: number;
  captionDuration?: number | null;
  lifecycleKey?: string;
  runtimeCues?: readonly LuxCaptionCue[];
  onStatusChange?: (status: string | null) => void;
};

export function PlayerCaptionOverlay({
  source,
  currentTime,
  captionOffset = 0,
  captionDuration = null,
  lifecycleKey = "",
  runtimeCues = [],
  onStatusChange,
}: PlayerCaptionOverlayProps) {
  const [cues, setCues] = useState<LuxCaptionCue[]>([]);
  const [loading, setLoading] = useState(false);
  const generationRef = useRef(0);
  const shiftedCues = useMemo(
    () => offsetCaptionCues(source ? cues : runtimeCues, captionOffset, captionDuration),
    [captionDuration, captionOffset, cues, runtimeCues, source],
  );
  const activeCues = useMemo(() => activeCaptionCues(shiftedCues, currentTime), [currentTime, shiftedCues]);

  useEffect(() => {
    const generation = ++generationRef.current;
    const controller = new AbortController();
    let worker: Worker | null = null;
    let disposed = false;
    setCues([]);
    setLoading(false);
    if (!source) {
      return () => {
        disposed = true;
        generationRef.current += 1;
        controller.abort();
      };
    }
    onStatusChange?.("字幕加载中…");

    const isStale = () => disposed || controller.signal.aborted || generation !== generationRef.current;

    const fail = (message: string) => {
      if (isStale()) return;
      setLoading(false);
      setCues([]);
      onStatusChange?.(message);
    };

    const load = async () => {
      setLoading(true);
      try {
        const response = await fetch(source.src, {
          credentials: "same-origin",
          signal: controller.signal,
        });
        if (isStale()) return;
        if (!response.ok) throw new Error("subtitle-request-failed");
        const text = await readCaptionResponse(response, controller.signal);
        if (isStale()) return;
        const request = {
          type: "PARSE" as const,
          requestId: generation,
          format: source.format,
          text,
        };
        const complete = (result: CaptionWorkerResponse) => {
          if (isStale() || result.requestId !== generation) return;
          setLoading(false);
          if (result.type === "FAILED") {
            fail(result.message);
          } else {
            setCues(result.cues);
            onStatusChange?.(result.cues.length === 0 ? "字幕内容为空" : null);
          }
        };
        if (typeof Worker === "undefined") {
          complete(parseCaptionWorkerRequest(request));
          return;
        }
        const activeWorker = new Worker(new URL("../caption-parser-worker.ts", import.meta.url), { type: "module" });
        if (isStale()) {
          activeWorker.terminate();
          return;
        }
        worker = activeWorker;
        activeWorker.onmessage = (event: MessageEvent<CaptionWorkerResponse>) => {
          activeWorker.terminate();
          if (worker === activeWorker) worker = null;
          complete(event.data);
        };
        activeWorker.onerror = () => {
          activeWorker.terminate();
          if (worker === activeWorker) worker = null;
          fail("字幕解析失败");
        };
        activeWorker.postMessage(request);
      } catch (error) {
        if (!isStale()) {
          const message = error instanceof Error
            && (error.message === "字幕文件过大" || error.message === "字幕内容编码无效")
            ? error.message
            : "字幕加载失败";
          fail(message);
        }
      }
    };
    void load();
    return () => {
      disposed = true;
      generationRef.current += 1;
      controller.abort();
      worker?.terminate();
      worker = null;
    };
  }, [lifecycleKey, onStatusChange, source?.format, source?.id, source?.src]);

  if (loading || activeCues.length === 0 || (!source && runtimeCues.length === 0)) return null;
  return (
    <div className="lux-player-caption-overlay" aria-label="字幕" aria-live="polite">
      {activeCues.map((cue) => (
        <span
          className="lux-player-caption-text"
          key={cue.id}
          style={captionPositionStyle(cue)}
        >
          {cue.runs?.length
            ? cue.runs.map((run, index) => (
              <span key={`${cue.id}-run-${index}`} style={captionRunStyle(run)}>{run.text}</span>
            ))
            : cue.text}
        </span>
      ))}
    </div>
  );
}

function captionPositionStyle(cue: { alignment?: number; position?: { x: number; y: number }; style?: { marginL?: number; marginR?: number; marginV?: number } }): CSSProperties {
  const style: CSSProperties = {};
  if (cue.position && Number.isFinite(cue.position.x) && Number.isFinite(cue.position.y)) {
    style.position = "absolute";
    style.left = `${Math.max(0, Math.min(100, cue.position.x))}%`;
    style.top = `${Math.max(0, Math.min(100, cue.position.y))}%`;
    style.transform = "translate(-50%, -50%)";
  } else if (cue.alignment && cue.alignment >= 1 && cue.alignment <= 9) {
    const column = (cue.alignment - 1) % 3;
    style.alignSelf = column === 0 ? "flex-start" : column === 2 ? "flex-end" : "center";
    style.textAlign = column === 0 ? "left" : column === 2 ? "right" : "center";
    if (cue.alignment >= 7) {
      style.position = "absolute";
      style.top = "calc(6% + env(safe-area-inset-top))";
      if (column === 0) {
        style.left = "calc(8% + env(safe-area-inset-left))";
      } else if (column === 2) {
        style.right = "calc(8% + env(safe-area-inset-right))";
      } else {
        style.left = "50%";
        style.transform = "translateX(-50%)";
      }
    } else if (cue.alignment >= 4) {
      style.position = "absolute";
      style.top = "50%";
      if (column === 0) {
        style.left = "calc(8% + env(safe-area-inset-left))";
        style.transform = "translateY(-50%)";
      } else if (column === 2) {
        style.right = "calc(8% + env(safe-area-inset-right))";
        style.transform = "translateY(-50%)";
      } else {
        style.left = "50%";
        style.transform = "translate(-50%, -50%)";
      }
    }
  }
  if (cue.style?.marginL !== undefined) style.marginLeft = `${Math.max(0, Math.min(10_000, cue.style.marginL))}px`;
  if (cue.style?.marginR !== undefined) style.marginRight = `${Math.max(0, Math.min(10_000, cue.style.marginR))}px`;
  if (!cue.position && cue.style?.marginV !== undefined) {
    if (cue.alignment && cue.alignment >= 7) {
      style.marginTop = `${Math.max(0, Math.min(10_000, cue.style.marginV))}px`;
    } else if (!cue.alignment || cue.alignment <= 3) {
      style.marginBottom = `${Math.max(0, Math.min(10_000, cue.style.marginV))}px`;
    }
  }
  return style;
}

function captionRunStyle(run: { color?: string; bold?: boolean; italic?: boolean }): CSSProperties {
  const style: CSSProperties = {};
  if (run.color && /^rgba\(\d{1,3}, \d{1,3}, \d{1,3}, (?:(?:0|1)(?:\.\d+)?|0?\.\d+)\)$/u.test(run.color)) style.color = run.color;
  if (run.bold === true) style.fontWeight = 700;
  if (run.italic === true) style.fontStyle = "italic";
  return style;
}

async function readCaptionResponse(response: Response, signal: AbortSignal) {
  const declaredLength = response.headers.get("content-length");
  if (declaredLength && Number(declaredLength) > CAPTION_LIMITS.maxBytes) {
    throw new Error("字幕文件过大");
  }
  if (!response.body) {
    if (typeof response.arrayBuffer === "function") {
      const bytes = new Uint8Array(await response.arrayBuffer());
      if (bytes.byteLength > CAPTION_LIMITS.maxBytes) throw new Error("字幕文件过大");
      try {
        return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
      } catch {
        throw new Error("字幕内容编码无效");
      }
    }
    const text = await response.text();
    if (new TextEncoder().encode(text).byteLength > CAPTION_LIMITS.maxBytes) throw new Error("字幕文件过大");
    return text;
  }
  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    while (true) {
      if (signal.aborted) throw new DOMException("Aborted", "AbortError");
      const result = await reader.read();
      if (result.done) break;
      total += result.value.byteLength;
      if (total > CAPTION_LIMITS.maxBytes) throw new Error("字幕文件过大");
      chunks.push(result.value);
    }
  } catch (error) {
    await reader.cancel().catch(() => undefined);
    throw error;
  } finally {
    reader.releaseLock();
  }
  const bytes = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    throw new Error("字幕内容编码无效");
  }
}
