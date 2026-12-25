import assert from "node:assert/strict";
import test from "node:test";
import { baseRule, stylesheet } from "./style-source.mjs";

test("browse page headings use editorial typography with hairline header separation", () => {
  const headingRule = baseRule(".lux-page-heading h1");
  const wrapRule = baseRule(".lux-browse-head-wrap");

  assert.match(headingRule, /font-family:\s*var\(--lux-editorial-font-family\)/);
  assert.match(wrapRule, /border-bottom:\s*1px solid var\(--lux-hairline\)/);
});

test("library browse pills and filter chips honor the active accent token", () => {
  const activePillRule = baseRule(".lux-browse-pill.is-active");
  const activeChipRule = baseRule(".lux-filter-chip.is-active");

  assert.match(activePillRule, /background:\s*var\(--lux-accent\)/);
  assert.match(activePillRule, /color:\s*var\(--lux-accent-foreground\)/);
  assert.doesNotMatch(activePillRule, /--lux-silver-accent/);

  assert.match(activeChipRule, /background:\s*var\(--lux-accent\)/);
  assert.match(activeChipRule, /color:\s*var\(--lux-accent-foreground\)/);
  assert.doesNotMatch(activeChipRule, /--lux-silver-accent/);
});

test("library filter popover uses frosted glass and search panel uses sleek input surface", () => {
  const filterPopoverRule = baseRule(".lux-library-filter-toolbar");
  const searchPanelRule = baseRule(".lux-search-panel");

  assert.match(filterPopoverRule, /backdrop-filter:\s*blur\(/);
  assert.match(filterPopoverRule, /var\(--lux-glass-surface-strong\)/);
  assert.match(searchPanelRule, /border-radius:\s*999px/);
  assert.match(searchPanelRule, /background:\s*var\(--lux-bg-pill\)/);
});

test("poster grids and editorial group headers stay consistent across browse pages", () => {
  const posterGridRule = baseRule(".lux-poster-grid");
  const historyGridRule = baseRule(".lux-history-grid");
  const searchSkeletonGridRule = baseRule(".lux-search-skeleton-poster-grid");
  const historyDayTitle = baseRule(".lux-history-day-title");
  const searchSectionTitle = baseRule(".lux-search-section-header h2");

  assert.match(posterGridRule, /minmax\(156px,\s*1fr\)/);
  assert.match(historyGridRule, /display:\s*flex/);
  assert.match(historyGridRule, /flex-direction:\s*column/);
  assert.match(searchSkeletonGridRule, /minmax\(150px,\s*1fr\)/);
  assert.match(historyDayTitle, /font-family:\s*var\(--lux-editorial-font-family\)/);
  assert.match(searchSectionTitle, /font-family:\s*var\(--lux-editorial-font-family\)/);
  assert.match(stylesheet, /\.lux-media-copy strong\s*\{[^}]*font-family:\s*var\(--lux-media-title-font-family\)/);
});
