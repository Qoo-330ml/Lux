import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { stylesheet as allStyles } from "./style-source.mjs";

const stylesheet = allStyles;
const mobileRules = stylesheet.match(/@media \(max-width: 720px\) \{([\s\S]*?)\n\}/)?.[1] ?? "";
const menuRule = mobileRules.match(/\.lux-library-action-menu\s*\{([^}]*)\}/)?.[1] ?? "";
const contextMenuRule = mobileRules.match(/\.lux-library-action-menu\.is-context\s*\{([^}]*)\}/)?.[1] ?? "";
const hoverPointerBlock = stylesheet.match(/@media \(hover: hover\) and \(pointer: fine\) \{([\s\S]*?)\n\}/)?.[1] ?? "";

test("mobile library action menu remains inside the dynamic viewport", () => {
  assert.match(menuRule, /position:\s*fixed/);
  assert.match(menuRule, /bottom:\s*calc\(16px \+ env\(safe-area-inset-bottom\)\)/);
  assert.match(menuRule, /left:\s*16px/);
  assert.match(menuRule, /right:\s*16px/);
  assert.match(menuRule, /max-height:\s*calc\(100dvh - 32px - env\(safe-area-inset-bottom\)\)/);
  assert.match(menuRule, /overflow-y:\s*auto/);
  assert.match(menuRule, /overscroll-behavior:\s*contain/);
  assert.match(contextMenuRule, /left:\s*16px/);
  assert.match(contextMenuRule, /right:\s*16px/);
  assert.match(contextMenuRule, /top:\s*auto/);
});

test("mobile library action menu keeps touch targets at least 44 pixels tall", () => {
  assert.match(mobileRules, /\.lux-library-action-menu button\s*\{[^}]*min-height:\s*var\(--lux-button-height-touch\)/);
});

test("admin library card hover transform is gated to hover-capable fine pointers and expanded trigger stays visible", () => {
  assert.match(hoverPointerBlock, /\.lux-admin-library-card:hover\s*\{[^}]*transform:\s*translateY\(-2px\)/);
  assert.match(stylesheet, /\.lux-admin-library-overflow\[aria-expanded="true"\]\s*\{[^}]*opacity:\s*1/);
});
