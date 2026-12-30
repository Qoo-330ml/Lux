import fs from "node:fs";
import path from "node:path";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vite";

const webNodeModules = (pkg: string) => path.resolve(__dirname, "node_modules", pkg);
const hexWebPublicDir = path.resolve(__dirname, "../hex-web/public");

const STATIC_MIME_BY_EXT: Record<string, string> = {
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".webp": "image/webp",
  ".ico": "image/x-icon",
};

function copyMissingAssets(srcDir: string, dstDir: string) {
  if (!fs.existsSync(srcDir)) return;
  fs.mkdirSync(dstDir, { recursive: true });
  for (const entry of fs.readdirSync(srcDir, { withFileTypes: true })) {
    const srcPath = path.join(srcDir, entry.name);
    const dstPath = path.join(dstDir, entry.name);
    if (entry.isDirectory()) {
      copyMissingAssets(srcPath, dstPath);
    } else if (!fs.existsSync(dstPath)) {
      fs.copyFileSync(srcPath, dstPath);
    }
  }
}

function hexWebPublicAssetsPlugin(): Plugin {
  let outDir = path.resolve(__dirname, "dist");
  const webPublicDir = path.resolve(__dirname, "public");
  return {
    name: "lux-hex-web-public-assets",
    configResolved(config) {
      outDir = path.resolve(config.root, config.build.outDir);
    },
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        if (!req.url || (req.method !== "GET" && req.method !== "HEAD")) {
          next();
          return;
        }
        const rawPath = req.url.split("?")[0] || "";
        const rel = decodeURIComponent(rawPath).replace(/^\/+/, "");
        if (!rel || rel.includes("..")) {
          next();
          return;
        }
        const primary = path.resolve(webPublicDir, rel);
        if (primary.startsWith(webPublicDir) && fs.existsSync(primary) && fs.statSync(primary).isFile()) {
          next();
          return;
        }
        const fallback = path.resolve(hexWebPublicDir, rel);
        if (fallback.startsWith(hexWebPublicDir) && fs.existsSync(fallback) && fs.statSync(fallback).isFile()) {
          const ext = path.extname(fallback).toLowerCase();
          res.setHeader("Content-Type", STATIC_MIME_BY_EXT[ext] || "application/octet-stream");
          fs.createReadStream(fallback).pipe(res);
          return;
        }
        next();
      });
    },
    closeBundle() {
      copyMissingAssets(hexWebPublicDir, outDir);
    },
  };
}

export default defineConfig({
  plugins: [react(), tailwindcss(), hexWebPublicAssetsPlugin()],
  resolve: {
    dedupe: [
      "react",
      "react-dom",
      "react-router-dom",
      "@tanstack/react-query",
      "lucide-react",
    ],
    alias: [
      { find: "@", replacement: path.resolve(__dirname, "../hex-web/src") },
      { find: /^react$/, replacement: webNodeModules("react") },
      { find: /^react\/(.*)$/, replacement: `${webNodeModules("react")}/$1` },
      { find: /^react-dom$/, replacement: webNodeModules("react-dom") },
      { find: /^react-dom\/(.*)$/, replacement: `${webNodeModules("react-dom")}/$1` },
      { find: /^react-router-dom$/, replacement: webNodeModules("react-router-dom") },
      { find: /^@tanstack\/react-query$/, replacement: webNodeModules("@tanstack/react-query") },
      { find: /^@radix-ui\/react-dialog$/, replacement: webNodeModules("@radix-ui/react-dialog") },
      { find: /^@radix-ui\/react-label$/, replacement: webNodeModules("@radix-ui/react-label") },
      { find: /^@radix-ui\/react-select$/, replacement: webNodeModules("@radix-ui/react-select") },
      { find: /^@radix-ui\/react-separator$/, replacement: webNodeModules("@radix-ui/react-separator") },
      { find: /^@radix-ui\/react-slot$/, replacement: webNodeModules("@radix-ui/react-slot") },
      { find: /^@radix-ui\/react-tooltip$/, replacement: webNodeModules("@radix-ui/react-tooltip") },
      { find: /^lucide-react$/, replacement: webNodeModules("lucide-react") },
      { find: /^class-variance-authority$/, replacement: webNodeModules("class-variance-authority") },
      { find: /^clsx$/, replacement: webNodeModules("clsx") },
      { find: /^tailwind-merge$/, replacement: webNodeModules("tailwind-merge") },
      { find: /^qrcode$/, replacement: webNodeModules("qrcode") },
    ],
  },
  define: {
    "import.meta.env.VITE_LUX_EMBEDDED_HEX": JSON.stringify("1"),
  },
  server: {
    host: "127.0.0.1",
    port: 5173,
    fs: {
      allow: [".."],
    },
    proxy: {
      // `ws: true` forwards the `GET /api/v1/ws` upgrade (ADR-054); without it the dev server
      // answers the handshake itself and the realtime client silently falls back to polling.
      // Keep `changeOrigin` off (the default): the browser's Origin is this dev server, and the
      // upstream must receive the same Host header or the strict same-origin handshake check
      // rejects the upgrade. Turning it on rewrites Host to the API address and every connection
      // fails. The production proxy keeps `Host $http_host` for the same reason (LUX-896).
      "/api": {
        target: process.env.LUX_API_ORIGIN ?? "http://127.0.0.1:8097",
        ws: true,
      },
      "/health": process.env.LUX_API_ORIGIN ?? "http://127.0.0.1:8097",
    },
  },
  worker: {
    format: "es",
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
    rollupOptions: {
      output: {
        entryFileNames: "assets/[name]-[hash].js",
        chunkFileNames: "assets/[name]-[hash].js",
        assetFileNames: "assets/[name]-[hash][extname]",
        manualChunks(id) {
          if (!id.includes("node_modules")) return undefined;
          if (id.includes("@tanstack/react-virtual") || id.includes("@tanstack/virtual-core")) return "react-virtual";
          if (id.includes("@tanstack/react-query")) return "react-query";
          if (id.includes("@radix-ui") || id.includes("@floating-ui")) return "radix";
          if (id.includes("qrcode")) return "qrcode";
          if (id.includes("lucide-react")) return "icons";
          if (id.includes("react-router")) return "router";
          if (id.includes("react-dom")) return "react-dom";
          if (/[\\/]react[\\/]/.test(id)) return "react";
          return undefined;
        },
      },
    },
  },
});
