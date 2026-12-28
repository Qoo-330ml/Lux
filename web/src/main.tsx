import { QueryClientProvider } from "@tanstack/react-query";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter } from "react-router-dom";
import { bindSharedQueryClient } from "@/lib/query";
import { App } from "./app/App";
import { createAppQueryClient } from "./app/query-client";
import { LuxConfirmProvider } from "./components/ui";
import { applyAccountTheme, readAccountSettings } from "./features/account/account-settings";
import { registerLuxServiceWorker } from "./lib/pwa";
import "./react.css";

const root = document.getElementById("root");
if (!root) {
  throw new Error("Lux Web root element is missing");
}

applyAccountTheme(readAccountSettings().theme);
registerLuxServiceWorker();

const queryClient = createAppQueryClient();
bindSharedQueryClient(queryClient);

createRoot(root).render(
  <StrictMode>
    <QueryClientProvider client={queryClient}>
      <LuxConfirmProvider>
        <BrowserRouter>
          <App />
        </BrowserRouter>
      </LuxConfirmProvider>
    </QueryClientProvider>
  </StrictMode>,
);
