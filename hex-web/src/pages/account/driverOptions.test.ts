import { describe, it } from "node:test"
import assert from "node:assert/strict"
import {
  extract115CookieUID,
  formatCloudDriverDisplayName,
  listCloudDriverOptions,
  resolveCloudDriverOptionValue,
  strip115CookieAppSuffix,
} from "../../lib/config.ts"

describe("listCloudDriverOptions 115 account deduplication", () => {
  it("extracts 115 UID and strips scanned app suffixes safely", () => {
    assert.equal(extract115CookieUID("UID=89231102_R1_1760012; CID=1"), "89231102")
    assert.equal(extract115CookieUID("CID=1; SEID=2"), "")
    assert.equal(strip115CookieAppSuffix("Qoo 微信小程序"), "Qoo")
    assert.equal(strip115CookieAppSuffix("Qoo 115 iOS"), "Qoo")
    assert.equal(strip115CookieAppSuffix("主号 QAndroid"), "主号")
    assert.equal(strip115CookieAppSuffix("微信小程序"), "微信小程序")
    assert.equal(strip115CookieAppSuffix("115主号"), "115主号")
  })

  it("merges multi-cookie entries of the same 115 UID into one option and maps legacy aliases", () => {
    const options = listCloudDriverOptions({
      cookies: {
        main_cookies: [
          { name: "Qoo 微信小程序", enabled: true, cookie: "UID=89231102_R1_1; CID=1" },
          { name: "Qoo 网页版", enabled: true, cookie: "UID=89231102_A1_2; CID=2" },
          { name: "Qoo 115 iOS", enabled: false, cookie: "UID=89231102_D1_3; CID=3" },
        ],
      },
      plugins: {
        instances: [
          { name: "alist-main", category: "storage", type: "openlist", enabled: true, base_url: "http://127.0.0.1:5244" },
        ],
      },
    })

    assert.equal(options.length, 2)
    assert.equal(options[0].value, "Qoo")
    assert.equal(options[0].label, "Qoo（115 账号）")
    assert.equal(options[0].cookieCount, 2)
    assert.equal(options[1].value, "alist-main")

    assert.equal(resolveCloudDriverOptionValue(options, "Qoo"), "Qoo")
    assert.equal(resolveCloudDriverOptionValue(options, "Qoo 微信小程序"), "Qoo")
    assert.equal(resolveCloudDriverOptionValue(options, "Qoo 网页版"), "Qoo")
    assert.equal(resolveCloudDriverOptionValue(options, "Qoo 115 iOS"), "Qoo")
    assert.equal(resolveCloudDriverOptionValue(options, "cookie:0"), "Qoo")
    assert.equal(resolveCloudDriverOptionValue(options, "uid:89231102"), "Qoo")
    assert.equal(formatCloudDriverDisplayName(options, "Qoo 网页版", "默认存储"), "Qoo")
    assert.equal(formatCloudDriverDisplayName(options, "", "默认存储"), "默认存储")
  })

  it("keeps distinct 115 UIDs separate and avoids display name collisions", () => {
    const options = listCloudDriverOptions({
      cookies: {
        main_cookies: [
          { name: "Qoo 微信小程序", enabled: true, cookie: "UID=1001_R1_1; CID=1" },
          { name: "Qoo 网页版", enabled: true, cookie: "UID=2002_A1_2; CID=2" },
        ],
      },
    })

    assert.equal(options.length, 2)
    assert.notEqual(options[0].value, options[1].value)
  })

  it("uses canonical pool slot names for unnamed 115 cookies and resolves legacy 管理员账号 aliases", () => {
    const options = listCloudDriverOptions({
      cookies: {
        main_cookies: [
          { name: "", enabled: false, cookie: "UID=9999_A1_0; CID=0" },
          { name: "", enabled: true, cookie: "UID=1001_A1_1; CID=1" },
          { name: "", enabled: true, cookie: "UID=1001_W1_2; CID=2" },
          { name: "", enabled: true, cookie: "UID=2002_A1_3; CID=3" },
        ],
      },
    })

    assert.equal(options.length, 2)
    assert.equal(options[0].value, "主账号 #2")
    assert.equal(options[0].label, "主账号 #2（115 账号）")
    assert.equal(options[1].value, "主账号 #4")
    assert.equal(options[1].label, "主账号 #4（115 账号）")

    // Legacy saved values (`管理员账号 #1`, `管理员账号 #2`) resolve cleanly to the canonical values
    assert.equal(resolveCloudDriverOptionValue(options, "管理员账号 #1"), "主账号 #2")
    assert.equal(resolveCloudDriverOptionValue(options, "管理员账号 #2"), "主账号 #4")
    assert.equal(resolveCloudDriverOptionValue(options, "主账号 #2"), "主账号 #2")
    assert.equal(formatCloudDriverDisplayName(options, "管理员账号 #1", "默认存储"), "主账号 #2")
  })
})
