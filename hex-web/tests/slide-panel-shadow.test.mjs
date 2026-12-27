import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import test from "node:test"

const slidePanel = readFileSync(new URL("../src/components/SlidePanel.tsx", import.meta.url), "utf8")

test("closed SlidePanel hides visibility and removes elevated shadow so no right-edge shadow leaks", () => {
  assert.match(slidePanel, /open\s*\?\s*"visible translate-x-0 border-l border-\[var\(--hg-hairline-strong\)\] opacity-100 shadow-\[var\(--hg-shadow-elevated\)\]"/)
  assert.match(slidePanel, /:\s*"invisible pointer-events-none translate-x-full border-l-0 opacity-0 shadow-none"/)
  assert.doesNotMatch(slidePanel, /flex-col border-l border-\[var\(--hg-hairline-strong\)\] bg-background shadow-\[var\(--hg-shadow-elevated\)\]/)
})
