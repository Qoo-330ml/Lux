import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import path from 'path'

export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: {
    alias: {
      '@': path.resolve(__dirname, './src'),
    },
  },
  server: {
    proxy: {
      '/api/hex': 'http://localhost:8097',
      '/api': 'http://localhost:2084',
    },
  },
  base: process.env.HEX_WEB_BASE || '/hex/',
  build: {
    rolldownOptions: {
      output: {
        codeSplitting: {
          includeDependenciesRecursively: false,
          groups: [
            {
              name: 'vendor-react',
              test: /[\\/]node_modules[\\/](react|react-dom|scheduler|react-router|react-router-dom)[\\/]/,
              priority: 40,
            },
            {
              name: 'vendor-query',
              test: /[\\/]node_modules[\\/]@tanstack[\\/]/,
              priority: 30,
            },
            {
              name: 'vendor-radix',
              test: /[\\/]node_modules[\\/](@radix-ui|@floating-ui|react-remove-scroll|react-remove-scroll-bar|use-sidecar|use-callback-ref|aria-hidden|react-style-singleton|get-nonce|detect-node-es)[\\/]/,
              priority: 20,
            },
            {
              name: 'vendor-icons',
              test: /[\\/]node_modules[\\/]lucide-react[\\/]/,
              priority: 15,
            },
            {
              name: 'ui-primitives',
              test: /[\\/]src[\\/]components[\\/]ui[\\/]/,
              priority: 12,
            },
            {
              name: 'vendor-qrcode',
              test: /[\\/]node_modules[\\/](qrcode|dijkstrajs|pngjs)[\\/]/,
              priority: 10,
            },
          ],
        },
      },
    },
  },
})
