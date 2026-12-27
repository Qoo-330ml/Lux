import { useOutletContext } from "react-router-dom"
import type { ProfileData } from "@/lib/config"

export type LayoutOutletContext = {
  profile: ProfileData
  openCmdk: () => void
  openLinkSubmit: () => void
}

export function useLayoutContext(): LayoutOutletContext | null {
  return useOutletContext<LayoutOutletContext | null>() ?? null
}
