import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { stylesheet as allStyles } from "./style-source.mjs";

const stylesheet = allStyles;
const accountStyles = stylesheet.slice(stylesheet.indexOf("/* Account settings"));
const accountPageSource = readFileSync(new URL("../src/features/account/AccountPage.tsx", import.meta.url), "utf8");

test("account settings uses single-column Apple Settings layout without nested sidebar", () => {
  const pageRule = accountStyles.match(/\.lux-account-page\s*\{([^}]*)\}/)?.[1] ?? "";
  const headingRule = accountStyles.match(/\.lux-account-page-heading\s*\{([^}]*)\}/)?.[1] ?? "";
  const settingsGridRule = accountStyles.match(/\.lux-account-settings-grid\s*\{([^}]*)\}/)?.[1] ?? "";
  const sidebarRule = accountStyles.match(/\.lux-account-settings-sidebar\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(pageRule, /max-width:\s*920px/);
  assert.match(headingRule, /border-bottom:\s*1px solid var\(--lux-hairline\)/);
  assert.match(settingsGridRule, /grid-template-columns:\s*minmax\(0,\s*1fr\)/);
  assert.match(settingsGridRule, /transform:\s*none/);
  assert.match(sidebarRule, /transform:\s*none/);
  assert.doesNotMatch(settingsGridRule, /208px/);
});

test("account settings sections use Apple Settings Inset Grouped rounded cards", () => {
  const contentRule = accountStyles.match(/\.lux-account-settings-content\s*\{([^}]*)\}/)?.[1] ?? "";
  const sectionRule = accountStyles.match(/\.lux-account-settings-section\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(contentRule, /gap:\s*20px/);
  assert.match(sectionRule, /border:\s*0/);
  assert.match(sectionRule, /border-radius:\s*14px/);
  assert.match(sectionRule, /background:\s*var\(--lux-canvas-card\)/);
  assert.match(accountStyles, /html\[data-lux-theme="light"\]\s+\.lux-account-settings-section[\s\S]*?\{[^}]*box-shadow:/);
});

test("account settings keeps editorial heading scale and sticky segmented pill nav", () => {
  const headingRule = accountStyles.match(/\.lux-account-page-heading\s*\{([^}]*)\}/)?.[1] ?? "";
  const headingTitleRule = accountStyles.match(/\.lux-account-page-heading h1\s*\{([^}]*)\}/)?.[1] ?? "";
  const navRule = accountStyles.match(/\.lux-account-settings-nav\s*\{([^}]*)\}/)?.[1] ?? "";
  const mobileSidebarRule = accountStyles.match(/@media \(max-width: 900px\) \{[\s\S]*?\.lux-account-settings-sidebar\s*\{([^}]*)\}/)?.[1] ?? "";
  const mobileGridRule = accountStyles.match(/@media \(max-width: 900px\) \{\s*\.lux-account-settings-grid\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(headingRule, /margin-right:\s*0/);
  assert.match(headingTitleRule, /font-size:\s*clamp\(1\.85rem,\s*2\.8vw,\s*2\.125rem\)/);
  assert.match(navRule, /border-radius:\s*999px/);
  assert.match(mobileGridRule, /transform:\s*none/);
  assert.match(mobileSidebarRule, /transform:\s*none/);
  assert.match(
    accountPageSource,
    /<\/aside>\s*<nav className="lux-account-settings-nav"/,
    "sticky segmented nav must be a direct child of .lux-account-settings-grid instead of trapped inside <aside>",
  );
});

test("account settings uses one compact height for action buttons", () => {
  const compactButtonRule = stylesheet.match(/\.lux-button-compact\s*\{([^}]*)\}/)?.[1] ?? "";
  const uploadRule = stylesheet.match(/\.lux-upload-button\s*\{([^}]*)\}/)?.[1] ?? "";
  const avatarUploadRule = accountStyles.match(/\.lux-account-avatar-actions \.lux-upload-button\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(compactButtonRule, /min-height:\s*var\(--lux-button-height-compact\)/);
  assert.match(compactButtonRule, /font-size:\s*\.76rem/);
  assert.match(uploadRule, /min-height:\s*var\(--lux-button-height-compact\)/);
  assert.match(avatarUploadRule, /margin-top:\s*0/);
  assert.doesNotMatch(accountStyles, /\.lux-account-page \.lux-button\s*\{/);
  assert.doesNotMatch(accountStyles, /\.lux-account-avatar-actions \.lux-button\s*\{[^}]*min-height:\s*33px/);
  assert.doesNotMatch(accountStyles, /\.lux-account-password-button\s*\{[^}]*min-height:\s*37px/);
  assert.doesNotMatch(accountStyles, /\.lux-account-footer-card \.lux-button\s*\{[^}]*min-height:\s*36px/);
});

test("narrow-screen library rows constrain headings so text never overlaps reorder arrows", () => {
  const mobileBlock = accountStyles.match(/@media \(max-width: 560px\) \{([\s\S]*)\}\s*$/)?.[1] ?? "";
  assert.match(mobileBlock, /\.lux-account-library-copy\s*\{[^}]*flex-direction:\s*column;[^}]*align-items:\s*stretch;[^}]*overflow:\s*hidden;/);
  assert.match(mobileBlock, /\.lux-account-library-copy strong,\s*\.lux-account-library-copy span\s*\{[^}]*max-width:\s*100%/);
  assert.match(accountStyles, /\.lux-password-footer \.lux-error-copy\s*\{[^}]*margin:\s*0;/);
});
