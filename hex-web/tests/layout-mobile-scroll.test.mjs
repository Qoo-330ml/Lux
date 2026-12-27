import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import test from "node:test"

const layout = readFileSync(new URL("../src/components/Layout.tsx", import.meta.url), "utf8")

test("mobile layout scrolls content without moving the bottom navigation", () => {
  assert.match(layout, /className="relative flex h-dvh overflow-hidden/)
  assert.match(layout, /<main className="flex-1 overflow-y-auto/)
  assert.match(layout, /<nav\s+className="absolute left-8 right-8/)
})
