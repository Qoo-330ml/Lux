import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { stylesheet as allStyles } from "./style-source.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const styles = allStyles;
const operationsPage = readFileSync(resolve(here, "../src/features/admin/AdminOperationsPage.tsx"), "utf8");

test("admin pages expose visible Apple Settings headings and loading states", () => {
  const headingRule = styles.match(/\.lux-admin-page-heading\s*\{([^}]*)\}/)?.[1] ?? "";
  const headingTitleRule = styles.match(/\.lux-admin-page-heading h1\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.doesNotMatch(styles, /\.lux-admin-page-heading\s*>\s*div:first-child\s*\{[^}]*clip:\s*rect\(0 0 0 0\)/);
  assert.doesNotMatch(styles, /\.lux-admin-page-heading:not\(:has\(> \.lux-button/);
  assert.match(headingRule, /justify-content:\s*space-between/);
  assert.match(headingRule, /border-bottom:\s*1px solid var\(--lux-hairline\)/);
  assert.match(headingTitleRule, /font-size:\s*clamp\(1\.85rem,\s*2\.8vw,\s*2\.125rem\)/);
  assert.match(operationsPage, /aria-busy=\{!error\}/);
  assert.match(operationsPage, /className="lux-spinner"/);
});
