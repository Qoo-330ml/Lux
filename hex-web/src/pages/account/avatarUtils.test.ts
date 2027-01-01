import { describe, it } from "node:test"
import assert from "node:assert/strict"
import { normalize115Uid, resolve115AvatarPath } from "../../features/account/avatarUtils.ts"

describe("avatarUtils", () => {
  it("normalizes strict numeric 115 UIDs", () => {
    assert.equal(normalize115Uid("4577361"), "4577361")
    assert.equal(normalize115Uid(4577361), "4577361")
    assert.equal(normalize115Uid("  1182480 "), "1182480")
    assert.equal(normalize115Uid("abc"), "")
    assert.equal(normalize115Uid("4577361/../../etc"), "")
    assert.equal(normalize115Uid(""), "")
    assert.equal(normalize115Uid(null), "")
  })

  it("preserves same-origin proxy paths and safe data:image URIs", () => {
    assert.equal(
      resolve115AvatarPath("/api/115/avatar/4577361?v=abcdef123456", "4577361"),
      "/api/115/avatar/4577361?v=abcdef123456",
    )
    assert.equal(
      resolve115AvatarPath("/api/hex/115/avatar/4577361?v=abcdef123456", ""),
      "/api/hex/115/avatar/4577361?v=abcdef123456",
    )
    assert.equal(
      resolve115AvatarPath("data:image/png;base64,iVBORw0KGgo=", ""),
      "data:image/png;base64,iVBORw0KGgo=",
    )
  })

  it("upgrades legacy cached external 115/WeChat avatar URLs to same-origin proxy when uid is known", () => {
    assert.equal(
      resolve115AvatarPath("https://thirdwx.qlogo.cn/mmopen/vi_32/demo/132", "4577361"),
      "/api/115/avatar/4577361",
    )
    assert.equal(
      resolve115AvatarPath("http://photo.115.com/avatar/1.jpg", 4577361),
      "/api/115/avatar/4577361",
    )
    assert.equal(
      resolve115AvatarPath("//face.115.com/avatar/1.png", "1182480"),
      "/api/115/avatar/1182480",
    )
  })

  it("blocks raw external URLs without valid uid and rejects unsafe schemes", () => {
    assert.equal(resolve115AvatarPath("https://thirdwx.qlogo.cn/mmopen/demo", ""), null)
    assert.equal(resolve115AvatarPath("https://thirdwx.qlogo.cn/mmopen/demo", "not-a-uid"), null)
    assert.equal(resolve115AvatarPath("data:text/html,<script>alert(1)</script>", "4577361"), null)
    assert.equal(resolve115AvatarPath("javascript:alert(1)", "4577361"), null)
    assert.equal(resolve115AvatarPath("", "4577361"), null)
  })
})
