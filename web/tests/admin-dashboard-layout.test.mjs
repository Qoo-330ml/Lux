import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { baseRule, mediaStyles, stylesheet as allStyles } from "./style-source.mjs";

const stylesheet = allStyles;

function extractBlock(source, marker) {
  const markerIndex = source.indexOf(marker);
  if (markerIndex < 0) return "";

  const openingBrace = source.indexOf("{", markerIndex);
  if (openingBrace < 0) return "";

  let depth = 0;
  for (let index = openingBrace; index < source.length; index += 1) {
    if (source[index] === "{") depth += 1;
    if (source[index] === "}") {
      depth -= 1;
      if (depth === 0) return source.slice(openingBrace + 1, index);
    }
  }

  return "";
}

test("admin console uses the prototype 1200px editorial container rhythm", () => {
  const layoutRule = stylesheet.match(/\.lux-admin-layout\s*\{([^}]*)\}/)?.[1] ?? "";
  const sidebarRule = stylesheet.match(/\.lux-admin-sidebar\s*\{([^}]*)\}/)?.[1] ?? "";
  const contentRule = stylesheet.match(/\.lux-admin-content\s*\{([^}]*)\}/)?.[1] ?? "";
  const headingRule = stylesheet.match(/\.lux-admin-page-heading\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(layoutRule, /width:\s*100%/);
  assert.match(layoutRule, /max-width:\s*1280px/);
  assert.match(layoutRule, /padding:\s*62px\s+34px\s+72px/);
  assert.match(sidebarRule, /background:\s*transparent/);
  assert.match(sidebarRule, /border-right:\s*0/);
  assert.match(contentRule, /min-width:\s*0/);
  assert.match(headingRule, /margin-bottom:\s*24px/);
  assert.match(headingRule, /border-bottom:\s*1px solid var\(--lux-hairline\)/);
});

test("phone admin content uses the available width with safe-area-aware gutters", () => {
  const phoneStyles = mediaStyles("@media (max-width: 560px)");
  const adminLayoutRule = extractBlock(phoneStyles, ".lux-admin-layout");
  const adminContentRule = extractBlock(phoneStyles, ".lux-admin-content");
  const tabletStyles = mediaStyles("@media (max-width: 900px)");
  const tabletAdminLayoutRule = extractBlock(tabletStyles, ".lux-admin-layout");

  assert.match(adminLayoutRule, /width:\s*100%/);
  assert.match(
    adminLayoutRule,
    /padding:\s*calc\(var\(--lux-header-height\)\s*\+\s*10px\)\s+max\(14px,\s*env\(safe-area-inset-right\)\)\s+64px\s+max\(14px,\s*env\(safe-area-inset-left\)\)/,
  );
  assert.match(adminContentRule, /padding:\s*0/);
  assert.doesNotMatch(tabletAdminLayoutRule, /width:\s*100%/);
});

test("dashboard omits redundant status and quick-link panel styles", () => {
  assert.doesNotMatch(stylesheet, /\.lux-admin-dashboard-grid\s*\{/);
  assert.doesNotMatch(stylesheet, /\.lux-admin-check-list\s*\{/);
  assert.doesNotMatch(stylesheet, /\.lux-admin-quick-links\s*\{/);
});

test("dashboard overview uses modern bento box grid rhythm", () => {
  const cardRule = stylesheet.match(/\.lux-admin-overview-card\s*\{([^}]*)\}/)?.[1] ?? "";
  const bentoGridRule = stylesheet.match(/\.lux-bento-grid\s*\{([^}]*)\}/)?.[1] ?? "";
  const bentoCardRule = stylesheet.match(/\.lux-bento-card\s*\{([^}]*)\}/)?.[1] ?? "";
  const bentoHeroRule = stylesheet.match(/\.lux-bento-card-hero\s*\{([^}]*)\}/)?.[1] ?? "";
  const heroRuntimeRule = stylesheet.match(/\.lux-bento-hero-runtime\s*\{([^}]*)\}/)?.[1] ?? "";
  const mediaCountRule = stylesheet.match(/\.lux-bento-card-media-count\s*\{([^}]*)\}/)?.[1] ?? "";
  const bentoIconTileRule = stylesheet.match(/\.lux-bento-icon-tile\s*\{([^}]*)\}/)?.[1] ?? "";
  const bentoValueRule = stylesheet.match(/\.lux-bento-metric-body\s+strong\s*\{([^}]*)\}/)?.[1] ?? "";
  const bentoStorageRule = stylesheet.match(/\.lux-bento-icon-tile\.is-storage\s*\{([^}]*)\}/)?.[1] ?? "";
  const identityRule = stylesheet.match(/(?:^|\n)\.lux-admin-overview-identity\s*\{([^}]*)\}/)?.[1] ?? "";
  const nameRule = stylesheet.match(/(?:^|\n)\.lux-admin-overview-server-name\s*\{([^}]*)\}/)?.[1] ?? "";
  const dialogRule = stylesheet.match(/\.lux-server-name-dialog\s*\{([^}]*)\}/)?.[1] ?? "";
  const dialogFormRule = stylesheet.match(/\.lux-server-name-dialog-form\s*\{([^}]*)\}/)?.[1] ?? "";
  const infoCopyRule = stylesheet.match(/\.lux-admin-overview-info\s*>\s*span:last-child\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(cardRule, /padding:\s*0/);
  assert.match(cardRule, /border:\s*0/);
  assert.match(cardRule, /border-radius:\s*0/);
  assert.match(cardRule, /background:\s*transparent/);
  assert.match(cardRule, /box-shadow:\s*none/);
  assert.match(bentoGridRule, /display:\s*grid/);
  assert.match(bentoGridRule, /grid-template-columns:\s*repeat\(6,\s*minmax\(0,\s*1fr\)\)/);
  assert.match(bentoCardRule, /display:\s*flex/);
  assert.match(bentoCardRule, /flex-direction:\s*column/);
  assert.match(bentoCardRule, /border-radius:\s*14px/);
  assert.match(bentoCardRule, /background:\s*var\(--lux-canvas-card\)/);
  assert.match(bentoCardRule, /box-shadow:\s*none/);
  assert.match(bentoHeroRule, /grid-column:\s*span 3/);
  assert.match(bentoHeroRule, /min-height:\s*128px/);
  assert.match(heroRuntimeRule, /white-space:\s*nowrap/);
  assert.doesNotMatch(stylesheet, /\.lux-bento-hero-icon\s*\{/);
  assert.doesNotMatch(stylesheet, /\.lux-bento-hero-footer\s*\{/);
  assert.match(mediaCountRule, /grid-column:\s*span 1/);
  assert.match(mediaCountRule, /min-height:\s*116px/);
  assert.doesNotMatch(stylesheet, /\.lux-bento-card-media\s*\{/);
  assert.doesNotMatch(stylesheet, /\.lux-bento-media-subcard\s*\{/);
  assert.match(bentoIconTileRule, /display:\s*grid/);
  assert.match(bentoIconTileRule, /border-radius:\s*8px/);
  assert.match(bentoValueRule, /color:\s*var\(--lux-overview-value\)/);
  assert.match(bentoStorageRule, /color:\s*var\(--lux-overview-storage\)/);
  assert.match(identityRule, /display:\s*block/);
  assert.match(infoCopyRule, /display:\s*inline-flex/);
  assert.match(infoCopyRule, /align-items:\s*center/);
  assert.match(nameRule, /overflow:\s*hidden/);
  assert.match(dialogRule, /width:\s*min\(568px,\s*calc\(100vw\s*-\s*20px\)\)/);
  assert.match(dialogRule, /min-height:\s*316px/);
  assert.match(dialogRule, /border-radius:\s*var\(--lux-radius-xl\)/);
  assert.match(dialogFormRule, /display:\s*flex/);
  assert.doesNotMatch(stylesheet, /\.lux-admin-overview-device\s*\{/);
  assert.doesNotMatch(stylesheet, /\.lux-admin-overview-info-icon/);
  assert.doesNotMatch(stylesheet, /\.lux-admin-overview-top\s*\{/);
  assert.doesNotMatch(stylesheet, /\.lux-admin-overview-metrics\s*\{/);
});

test("mobile dashboard shows the three counts in one row above a single resource card", () => {
  const phone = mediaStyles("@media (max-width: 640px)");
  assert.match(extractBlock(phone, ".lux-bento-grid"), /grid-template-columns:\s*repeat\(6,\s*minmax\(0,\s*1fr\)\)/);
  assert.match(phone, /\.lux-bento-card-hero,\s*\.lux-bento-card-resources\s*\{\s*grid-column:\s*span 6;/);
  assert.match(phone, /\.lux-bento-card-media-count,\s*\.lux-bento-card-users\s*\{[^}]*grid-column:\s*span 2;/);
  assert.match(stylesheet, /\.lux-bento-card-media-count\s*\{\s*grid-column:\s*span 1;/);
});

test("desktop dashboard lays the resource card out as three columns", () => {
  assert.match(extractBlock(stylesheet, ".lux-bento-card-resources {"), /grid-column:\s*span 6/);
  assert.match(extractBlock(stylesheet, ".lux-bento-resource-list {"), /grid-template-columns:\s*repeat\(3,\s*minmax\(0,\s*1fr\)\)/);
  assert.doesNotMatch(stylesheet, /\.lux-bento-card-(?:cpu|mem|storage)\s*\{/);
});

test("light mode uses the grouped settings canvas with Inset Grouped admin cards", () => {
  const lightAdminStyles = stylesheet.slice(stylesheet.indexOf("/* The admin console uses the Apple Settings grouped canvas"));

  assert.match(lightAdminStyles, /html\[data-lux-theme="light"\] \.lux-app\.is-admin-route \{[^}]*background:\s*var\(--lux-canvas-grouped\)/);
  assert.match(lightAdminStyles, /html\[data-lux-theme="light"\] \.lux-admin-layout \{[^}]*background:\s*transparent/);
  assert.match(lightAdminStyles, /html\[data-lux-theme="light"\] \.lux-admin-sidebar \{[^}]*background:\s*transparent/);
  assert.match(lightAdminStyles, /html\[data-lux-theme="light"\] \.lux-admin-panel,[\s\S]*?html\[data-lux-theme="light"\] \.lux-bento-card[\s\S]*?\{[^}]*background:\s*var\(--lux-canvas-card\)/);
  assert.match(lightAdminStyles, /html\[data-lux-theme="light"\] \.lux-admin-overview-card \{[^}]*--lux-overview-value:\s*var\(--lux-text\)/);
});

test("now-playing cards use theme tokens and compact proportions", () => {
  const cardRule = baseRule(".lux-now-playing-card");
  const gridRule = baseRule(".lux-now-playing-grid");
  const bodyRule = baseRule(".lux-now-playing-body");
  const factsRule = baseRule(".lux-now-playing-facts");
  const networkRule = baseRule(".lux-now-playing-network");
  const clientRule = baseRule(".lux-now-playing-client");
  const networkFieldRule = baseRule(".lux-now-playing-network-field");
  const accountRule = baseRule(".lux-now-playing-account");
  const factCopyRule = baseRule(".lux-now-playing-fact-copy");
  const lightRule = baseRule('html[data-lux-theme="light"] .lux-now-playing-card');

  const posterRule = baseRule(".lux-now-playing-poster");

  assert.match(cardRule, /background:\s*var\(--lux-now-card-bg\)/);
  assert.match(gridRule, /grid-template-columns:\s*repeat\(auto-fill,\s*minmax\(min\(100%,\s*310px\),\s*336px\)\)/);
  assert.match(gridRule, /width:\s*100%/);
  assert.match(bodyRule, /gap:\s*12px/);
  assert.match(bodyRule, /padding:\s*14px\s+14px\s+0/);
  assert.match(posterRule, /width:\s*70px/);
  assert.match(posterRule, /height:\s*98px/);
  assert.match(factsRule, /display:\s*flex/);
  assert.match(factsRule, /flex-direction:\s*column/);
  assert.match(factCopyRule, /display:\s*flex/);
  assert.match(factCopyRule, /align-items:\s*baseline/);
  assert.match(factsRule, /background:\s*transparent/);
  assert.match(networkRule, /background:\s*transparent/);
  assert.match(clientRule, /border-left:\s*0/);
  assert.match(networkFieldRule, /padding:\s*5px\s+0/);
  assert.match(accountRule, /flex-direction:\s*column/);
  assert.doesNotMatch(networkRule, /border-top:\s*1px/);
  assert.doesNotMatch(stylesheet, /\.lux-now-playing-fact \+ \.lux-now-playing-fact \{[^}]*border-left:\s*1px/);
  assert.doesNotMatch(stylesheet, /\.lux-now-playing-network-field \+ \.lux-now-playing-network-field \{[^}]*border-left:\s*1px/);
  assert.match(stylesheet, /html\[data-lux-theme="light"\]\s+\.lux-now-playing-card[\s\S]*?background:\s*var\(--lux-canvas-card\)/);
});

test("fused Hexgate styles align with Apple Settings pills, borderless dark cards, and Lux accent tokens", () => {
  const hexThemeCss = readFileSync(new URL("../src/features/hex/hex-theme.css", import.meta.url), "utf8");
  const subtabsRule = extractBlock(stylesheet, ".lux-admin-hex-subtabs {");

  assert.match(hexThemeCss, /--hg-brand-accent:\s*var\(--lux-accent,/);
  assert.match(hexThemeCss, /--hg-brand-accent-fg:\s*var\(--lux-accent-foreground,/);
  assert.doesNotMatch(hexThemeCss, /html:not\(\[data-lux-theme="light"\]\)\s+\.hg-inset-group/);
  assert.match(subtabsRule, /border-radius:\s*999px/);
  assert.doesNotMatch(stylesheet, /\.lux-admin-hex-subtab\.is-active::after\s*\{/);
});
