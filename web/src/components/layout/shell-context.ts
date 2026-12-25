import { createContext, useContext } from "react";

type ShellContextValue = {
  /** True when LuxShell provides the unified desktop sidebar (avoids double sidebars in /admin). */
  hasUnifiedSidebar: boolean;
};

export const ShellContext = createContext<ShellContextValue>({
  hasUnifiedSidebar: false,
});

export function useShellContext(): ShellContextValue {
  return useContext(ShellContext);
}
