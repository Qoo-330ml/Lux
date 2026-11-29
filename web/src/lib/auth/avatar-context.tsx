import { createContext, useContext } from "react";

export type AvatarContextValue = {
  avatarUrl: string | null;
  setAvatarUrl: (url: string) => void;
};

export const EMPTY_AVATAR_CONTEXT: AvatarContextValue = {
  avatarUrl: null,
  setAvatarUrl: () => {},
};

export const AvatarContext = createContext<AvatarContextValue | null>(null);

export function useAvatar(): AvatarContextValue {
  return useContext(AvatarContext) ?? EMPTY_AVATAR_CONTEXT;
}
