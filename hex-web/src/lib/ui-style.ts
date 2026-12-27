export const uiStyles = {
  glassPanel:
    "rounded-[14px] border border-transparent dark:border-white/[0.06] bg-[var(--hg-settings-group)] text-card-foreground transition-colors",
  glassSubtle:
    "rounded-[14px] border border-transparent dark:border-white/[0.06] bg-[var(--hg-settings-group)] transition-colors",
  surfaceInset:
    "rounded-[10px] bg-black/[0.045] dark:bg-white/[0.07]",
  alert:
    "rounded-[14px] border px-4 py-3 text-[13px] leading-relaxed",
  empty:
    "rounded-[14px] bg-[var(--hg-settings-group)] px-6 py-10 text-center text-[13px] text-muted-foreground",
  tableWrap:
    "w-full max-w-full overflow-x-auto border-y border-border bg-transparent [-webkit-overflow-scrolling:touch]",
  tableHead:
    "border-b border-border/80 bg-transparent text-[11.5px] font-semibold tracking-[0.01em] text-muted-foreground",
  tableRow:
    "border-b border-border/70 transition-colors last:border-0 hover:bg-[var(--color-surface-hover)]",
  badge:
    "inline-flex shrink-0 whitespace-nowrap items-center gap-1.5 rounded-full px-2.5 py-0.5 text-[11.5px] font-medium leading-4",
  filterShell:
    "flex min-w-0 items-center gap-2",
  segmentShell:
    "inline-flex max-w-full items-center overflow-x-auto no-scrollbar rounded-[10px] bg-secondary p-[3px] gap-0.5",
} as const
