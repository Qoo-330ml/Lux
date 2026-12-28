// Lux minimal network-first passthrough Service Worker.
// Keeps APIs, WebSockets, 302 redirects, HLS streams, and static bundles untouched
// so upgrades never serve stale assets and media playback incurs zero proxy overhead.

const OFFLINE_HTML = `<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0, viewport-fit=cover" />
  <meta name="theme-color" content="#000000" />
  <title>Lux - 正在重新连接</title>
  <style>
    :root { color-scheme: dark; }
    * { box-sizing: border-box; margin: 0; padding: 0; }
    body {
      min-height: 100dvh;
      display: grid;
      place-items: center;
      padding: max(24px, env(safe-area-inset-top)) 24px max(24px, env(safe-area-inset-bottom));
      background: radial-gradient(circle at 50% 24%, #1a1d26 0%, #090a0e 52%, #000000 100%);
      color: #f5f5f7;
      font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "PingFang SC", sans-serif;
      -webkit-font-smoothing: antialiased;
    }
    main {
      width: min(360px, 100%);
      padding: 28px 24px;
      border-radius: 22px;
      border: 1px solid rgba(255, 255, 255, 0.12);
      background: rgba(28, 28, 30, 0.84);
      text-align: center;
      box-shadow: 0 24px 64px rgba(0, 0, 0, 0.56);
    }
    h1 { font-size: 1.15rem; font-weight: 640; letter-spacing: -0.01em; }
    p { margin-top: 10px; color: rgba(235, 235, 245, 0.68); font-size: 0.88rem; line-height: 1.55; }
    button {
      margin-top: 20px;
      min-height: 42px;
      padding: 0 22px;
      border: 0;
      border-radius: 999px;
      background: #e5e7eb;
      color: #111318;
      font-size: 0.9rem;
      font-weight: 600;
      cursor: pointer;
    }
    button:active { transform: scale(0.97); }
  </style>
</head>
<body>
  <main>
    <h1>暂时无法连接 Lux 服务器</h1>
    <p>服务器可能正在重启或当前网络已断开，请稍后重试。</p>
    <button type="button" onclick="location.reload()">重新连接</button>
  </main>
</body>
</html>`;

self.addEventListener("install", () => {
  self.skipWaiting();
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.map((key) => caches.delete(key))))
      .then(() => self.clients.claim()),
  );
});

self.addEventListener("fetch", (event) => {
  const { request } = event;
  if (request.method !== "GET" || request.mode !== "navigate" || request.headers.has("range")) {
    return;
  }

  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;
  if (
    url.pathname.startsWith("/api/")
    || url.pathname.startsWith("/emby/")
    || url.pathname.startsWith("/hex/")
    || url.pathname === "/health"
  ) {
    return;
  }

  event.respondWith(
    fetch(request).catch(() => new Response(OFFLINE_HTML, {
      status: 503,
      headers: {
        "Content-Type": "text/html; charset=utf-8",
        "Cache-Control": "no-store",
      },
    })),
  );
});
