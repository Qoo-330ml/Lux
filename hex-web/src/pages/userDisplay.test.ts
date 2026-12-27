import assert from "node:assert/strict"
import test from "node:test"
import { humanEmbyUserName, humanUserName } from "../lib/userDisplay.ts"

test("does not expose an Emby user ID as a human-readable name", () => {
  assert.equal(humanUserName("user-1", "user-1", "Alice"), "Alice")
  assert.equal(humanUserName("user-1", "user-1"), "未知用户")
  assert.equal(humanEmbyUserName({ emby_user_id: "user-1", emby_user_name: "user-1", display_name: "Alice" }), "Alice")
})
