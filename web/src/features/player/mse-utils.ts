export function waitForMediaSourceOpen(
  mediaSource: MediaSource,
  errorMessage = "MediaSource 初始化失败",
): Promise<void> {
  if (mediaSource.readyState === "open") return Promise.resolve();
  return new Promise<void>((resolve, reject) => {
    const onOpen = () => {
      cleanup();
      resolve();
    };
    const onError = () => {
      cleanup();
      reject(new Error(errorMessage));
    };
    const cleanup = () => {
      mediaSource.removeEventListener("sourceopen", onOpen);
      mediaSource.removeEventListener("error", onError);
    };
    mediaSource.addEventListener("sourceopen", onOpen, { once: true });
    mediaSource.addEventListener("error", onError, { once: true });
  });
}

export function startsWithStartCode(data: Uint8Array): boolean {
  return (
    data.byteLength >= 4
    && data[0] === 0
    && data[1] === 0
    && (data[2] === 1 || (data[2] === 0 && data[3] === 1))
  );
}
