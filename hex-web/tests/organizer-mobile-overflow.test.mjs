import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import test from "node:test"

const organizer = readFileSync(new URL("../src/pages/Organizer.tsx", import.meta.url), "utf8")

test("keeps the STRM selector from collapsing on mobile", () => {
  assert.match(organizer, /className="flex w-full min-w-0 flex-none items-center gap-2 sm:w-auto sm:flex-1"/)
  assert.match(organizer, /<SelectTrigger className="min-w-0 overflow-hidden whitespace-nowrap"\>/)
})
