import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [react()],
  server: {
    host: "127.0.0.1",
    port: 5173,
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
