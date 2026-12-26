import type { PlaybackEngine, PlaybackEngineStats, PlaybackPerformance, PlaybackSnapshot } from "./playback-engine";
import type Hls from "hls.js";
export { canUseHls } from "./hls-capabilities";

const HLS_MIME = "application/vnd.apple.mpegurl";

export class HlsVideoEngine implements PlaybackEngine {
  readonly kind = "native" as const;
  readonly performance: PlaybackPerformance | null = null;
  error: Error | null = null;
  private hls: Hls | null = null;
  private generation = 0;
  private detachListeners: (() => void) | null = null;
  private cancelPendingLoad: (() => void) | null = null;

  constructor(readonly element: HTMLVideoElement) {}

  async setSource(source: string, poster?: string | null) {
    this.cleanupActiveHls();
    const generation = ++this.generation;
    this.error = null;
    this.element.poster = poster ?? "";
    if (this.element.canPlayType(HLS_MIME) !== "") {
      this.element.src = source;
      this.element.load();
      return;
    }
    const { default: Hls } = await import("hls.js/light");
    if (generation !== this.generation) return;
    if (Hls.isSupported()) {
      const hls = new Hls({
        enableWorker: true,
        lowLatencyMode: false,
        backBufferLength: 90,
      });
      this.hls = hls;
      await new Promise<void>((resolve, reject) => {
        let settled = false;
        const onManifest = () => {
          if (settled || generation !== this.generation) return;
          settled = true;
          this.cancelPendingLoad = null;
          hls.off(Hls.Events.MANIFEST_PARSED, onManifest);
          // Keep the ERROR listener active for the lifetime of the HLS instance so mid-playback
          // fatal network/media failures surface to the runtime instead of hanging silently.
          this.detachListeners = () => {
            hls.off(Hls.Events.ERROR, onError);
          };
          resolve();
        };
        const onError = (_event: string, data: { fatal?: boolean; details?: string }) => {
          if (!data.fatal || generation !== this.generation) return;
          const cause = new Error(`HLS 加载失败${data.details ? `：${data.details}` : ""}`);
          this.error = cause;
          if (!settled) {
            settled = true;
            this.cancelPendingLoad = null;
            this.detachListeners?.();
            this.detachListeners = null;
            reject(cause);
            return;
          }
          // Mid-playback fatal failure: tear down the broken HLS worker/instance and notify the
          // video element so `LegacyPlaybackEngineAdapter` transitions the runtime into ERROR.
          this.detachListeners?.();
          this.detachListeners = null;
          if (this.hls === hls) {
            this.hls = null;
          }
          hls.destroy();
          this.element.dispatchEvent(new Event("error"));
        };
        this.detachListeners = () => {
          hls.off(Hls.Events.MANIFEST_PARSED, onManifest);
          hls.off(Hls.Events.ERROR, onError);
        };
        this.cancelPendingLoad = () => {
          if (settled) return;
          settled = true;
          this.cancelPendingLoad = null;
          this.detachListeners?.();
          this.detachListeners = null;
          resolve();
        };
        hls.on(Hls.Events.MANIFEST_PARSED, onManifest);
        hls.on(Hls.Events.ERROR, onError);
        hls.loadSource(source);
        hls.attachMedia(this.element);
      });
      return;
    }
    throw new Error("当前浏览器不支持 HLS");
  }

  private cleanupActiveHls() {
    this.cancelPendingLoad?.();
    this.cancelPendingLoad = null;
    this.detachListeners?.();
    this.detachListeners = null;
    this.hls?.destroy();
    this.hls = null;
  }

  play() {
    return this.element.play();
  }

  pause() {
    this.element.pause();
  }

  seek(seconds: number) {
    if (Number.isFinite(seconds) && seconds >= 0) this.element.currentTime = seconds;
  }

  stats(): PlaybackEngineStats | null {
    const hls = this.hls;
    if (!hls) return null;
    const level = hls.currentLevel >= 0 ? hls.levels[hls.currentLevel] : undefined;
    const bandwidth = hls.bandwidthEstimate;
    return {
      bandwidthBitsPerSecond: Number.isFinite(bandwidth) && bandwidth > 0 ? bandwidth : null,
      levelBitrate: level && Number.isFinite(level.bitrate) && level.bitrate > 0 ? level.bitrate : null,
      levelLabel: level && level.width > 0 && level.height > 0 ? `${level.width}×${level.height}` : null,
    };
  }

  snapshot(): PlaybackSnapshot {
    return {
      currentTime: Number.isFinite(this.element.currentTime) ? Math.max(0, this.element.currentTime) : 0,
      duration: Number.isFinite(this.element.duration) ? Math.max(0, this.element.duration) : null,
      ended: this.element.ended,
    };
  }

  destroy() {
    this.generation += 1;
    this.cleanupActiveHls();
    this.element.pause();
    this.element.removeAttribute("src");
    this.element.removeAttribute("poster");
    this.element.load();
  }
}
