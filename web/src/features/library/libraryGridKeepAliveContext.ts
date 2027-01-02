import { createContext, useContext, useEffect } from "react";

export type SetCardKeepAlive = (itemId: string, pinned: boolean) => void;

export const LibraryGridKeepAliveContext = createContext<SetCardKeepAlive | null>(null);

/**
 * Pins a virtualized card inside `LibraryGrid` while it owns an open portaled dialog or menu,
 * preventing viewport resizes or scrolling from unmounting the card and losing unsaved modal drafts.
 */
export function useLibraryGridKeepAlive(itemId: string, pinned: boolean) {
  const setKeepAlive = useContext(LibraryGridKeepAliveContext);

  useEffect(() => {
    if (!setKeepAlive || !pinned) return undefined;
    setKeepAlive(itemId, true);
    return () => setKeepAlive(itemId, false);
  }, [itemId, pinned, setKeepAlive]);
}
