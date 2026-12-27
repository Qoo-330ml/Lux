import "./hex-theme.css";
import { lazy, Suspense, useCallback, useEffect, useState, type ReactNode } from "react";
import { ToastProvider } from "@/components/ui/toast";
import { startServerEvents, stopServerEvents } from "@/lib/sse";

const SmartLinkSubmitDialog = lazy(() => import("@/components/SmartLinkSubmitDialog"));

export function HexBridgeProvider({ children }: { children: ReactNode }) {
  const [linkSubmitOpen, setLinkSubmitOpen] = useState(false);
  const [linkSubmitMounted, setLinkSubmitMounted] = useState(false);

  const openLinkSubmit = useCallback((next: boolean) => {
    if (next) setLinkSubmitMounted(true);
    setLinkSubmitOpen(next);
  }, []);

  useEffect(() => {
    const handleOpen = () => openLinkSubmit(true);
    window.addEventListener("hexgate:open-link-submit", handleOpen);
    return () => window.removeEventListener("hexgate:open-link-submit", handleOpen);
  }, [openLinkSubmit]);

  return (
    <ToastProvider>
      {children}
      {linkSubmitMounted ? (
        <Suspense fallback={null}>
          <SmartLinkSubmitDialog
            open={linkSubmitOpen}
            onOpenChange={openLinkSubmit}
            onSubmitted={(res) => {
              window.dispatchEvent(new CustomEvent("hexgate:link-submitted", { detail: res }));
            }}
          />
        </Suspense>
      ) : null}
    </ToastProvider>
  );
}

export function HexAdminEventsBridge() {
  useEffect(() => {
    startServerEvents();
    return () => stopServerEvents();
  }, []);
  return null;
}
