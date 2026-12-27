import path from "node:path";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

const webNodeModules = (pkg: string) => path.resolve(__dirname, "node_modules", pkg);

export default defineConfig({
  plugins: [react(), tailwindcss()],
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
