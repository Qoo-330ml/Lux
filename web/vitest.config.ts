import path from "node:path";
import { defineConfig } from "vitest/config";

const webNodeModules = (pkg: string) => path.resolve(__dirname, "node_modules", pkg);

export default defineConfig({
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
  test: {
    include: ["tests/**/*.test.ts", "tests/**/*.test.tsx"],
  },
});
