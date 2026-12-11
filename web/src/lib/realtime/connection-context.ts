import { createContext, useContext } from "react";
import type { RealtimeConnectionState } from "./types";

export type { RealtimeConnectionState } from "./types";

export const RealtimeConnectionContext = createContext<RealtimeConnectionState>("disconnected");

export function useRealtimeConnectionState(): RealtimeConnectionState {
  return useContext(RealtimeConnectionContext);
}
