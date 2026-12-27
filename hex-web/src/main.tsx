import { StrictMode } from "react"
import { createRoot } from "react-dom/client"
import { QueryClientProvider } from "@tanstack/react-query"
import App from "./App"
import "./index.css"
import { installAppUpdateChecker } from "@/lib/app-update"
import { queryClient } from "@/lib/query"
import { initializeTheme } from "@/lib/utils"

initializeTheme()
installAppUpdateChecker()

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <QueryClientProvider client={queryClient}>
      <App />
    </QueryClientProvider>
  </StrictMode>,
)
