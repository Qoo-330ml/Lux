import { useEffect } from "react";
import { startServerEvents, stopServerEvents } from "@/lib/sse";

export function HexAdminEventsBridge() {
  useEffect(() => {
    startServerEvents();
    return () => stopServerEvents();
  }, []);
  return null;
}
