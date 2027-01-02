import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { mediaStyles, stylesheet } from "./style-source.mjs";

const shellSource = readFileSync(new URL("../src/components/layout/LuxShell.tsx", import.meta.url), "utf8");

test("LuxShell marks both admin and account routes for the grouped settings canvas", () => {
  assert.match(shellSource, /const isAccountRoute = location\.pathname === "\/account"/);
  assert.match(shellSource, /isAccountRoute \? "is-account-route" : ""/);
  assert.match(
    stylesheet,
    /\.lux-app\.is-admin-route,\s*\.lux-app\.is-account-route\s*\{[^}]*background:\s*var\(--lux-canvas-grouped\)/,
  );
  assert.match(
    stylesheet,
    /html\[data-lux-theme="light"\]\s+\.lux-app\.is-admin-route,\s*html\[data-lux-theme="light"\]\s+\.lux-app\.is-account-route\s*\{[^}]*background:\s*var\(--lux-canvas-grouped\)/,
  );
});

test("admin and account panels adopt Inset Grouped rounded card surfaces", () => {
  const adminLayoutRule = stylesheet.match(/\.lux-admin-layout\s*\{([^}]*)\}/)?.[1] ?? "";
  const adminPanelRule = stylesheet.match(/\.lux-admin-panel\s*\{([^}]*)\}/)?.[1] ?? "";
  const accountSectionRule = stylesheet.match(/\.lux-account-settings-section\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(stylesheet, /\.lux-app\.is-admin-route\s*\{[^}]*background:\s*var\(--lux-canvas-grouped\)/);
  assert.match(adminLayoutRule, /background:\s*transparent/);
  assert.match(adminPanelRule, /border:\s*0/);
  assert.match(adminPanelRule, /border-radius:\s*14px/);
  assert.match(adminPanelRule, /background:\s*var\(--lux-canvas-card\)/);

  assert.match(accountSectionRule, /border:\s*0/);
  assert.match(accountSectionRule, /border-radius:\s*14px/);
  assert.match(accountSectionRule, /background:\s*var\(--lux-canvas-card\)/);
});

test("admin and account headings share the editorial title font while preserving responsive scale", () => {
  const adminHeading = stylesheet.match(/\.lux-admin-page-heading h1\s*\{([^}]*)\}/)?.[1] ?? "";
  const accountHeading = stylesheet.match(/\.lux-account-page-heading h1\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(adminHeading, /font-family:\s*var\(--lux-editorial-font-family\)/);
  assert.match(adminHeading, /font-size:\s*clamp\(1\.85rem,\s*2\.8vw,\s*2\.125rem\)/);
  assert.match(accountHeading, /font-family:\s*var\(--lux-editorial-font-family\)/);
  assert.match(accountHeading, /font-size:\s*clamp\(1\.85rem,\s*2\.8vw,\s*2\.125rem\)/);
});

test("mobile admin tab bar and more sheet match the v3 liquid glass surface", () => {
  const mobileAdmin = mediaStyles("@media (max-width: 900px)");
  const tabbarRule = [...mobileAdmin.matchAll(/(?:^|\n)\s*\.lux-admin-tabbar\s*\{([^}]*)\}/g)].map((m) => m[1]).join("\n");
  const tabbarVeilRule = [...mobileAdmin.matchAll(/(?:^|\n)\s*\.lux-admin-tabbar-veil\s*\{([^}]*)\}/g)].map((m) => m[1]).join("\n");
  const tabActiveRule = [...mobileAdmin.matchAll(/(?:^|\n)\s*\.lux-admin-tab\.is-active\s*\{([^}]*)\}/g)].map((m) => m[1]).join("\n");
  const moreSheetRule = [...mobileAdmin.matchAll(/(?:^|\n)\s*\.lux-admin-more-sheet\s*\{([^}]*)\}/g)].map((m) => m[1]).join("\n");

  assert.match(tabbarRule, /border:\s*0/);
  assert.match(tabbarRule, /border-radius:\s*var\(--lux-radius-pill\)/);
  assert.match(tabbarRule, /background:\s*var\(--lux-glass-surface-strong\)/);
  assert.match(tabbarRule, /backdrop-filter:\s*blur\(28px\)\s*saturate\(190%\)/);
  assert.match(tabbarVeilRule, /pointer-events:\s*none/);
  assert.match(tabActiveRule, /background:\s*transparent/);
  assert.match(moreSheetRule, /background:\s*var\(--lux-glass-surface-strong\)/);
  assert.match(moreSheetRule, /backdrop-filter:\s*blur\(28px\)\s*saturate\(180%\)/);
});
