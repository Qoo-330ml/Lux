import assert from "node:assert/strict"
import fs from "node:fs"
import path from "node:path"
import test from "node:test"
import { fileURLToPath } from "node:url"

import {
  ANIME_SITE_ICON_MAP,
  groupPluginConfigFields,
  PT_SITE_ICON_MAP,
  resolveSourceIconAsset,
} from "./sourcePluginUtils.ts"

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const publicDir = path.resolve(__dirname, "../../../public")

test("all mapped static source icon files exist in frontend/public", () => {
  const allSrcs = new Set<string>([
    "/icons.png",
    "/source-icons/tg.svg",
    "/source-icons/pansou.png",
    "/source-icons/dian115.svg",
    "/source-icons/hdhaven.png",
    ...Object.values(ANIME_SITE_ICON_MAP).map(a => a.src),
    ...Object.values(PT_SITE_ICON_MAP),
  ])

  for (const rel of allSrcs) {
    const abs = path.join(publicDir, rel.replace(/^\/+/, ""))
    assert.equal(fs.existsSync(abs), true, `Missing static source icon asset: ${rel}`)
    assert.ok(fs.statSync(abs).size > 100, `Icon asset looks empty: ${rel}`)
  }
})

test("resolveSourceIconAsset resolves built-in sources, anime sites, PT sites, domains, and fallbacks", () => {
  assert.deepEqual(resolveSourceIconAsset({ type: "hexpool" }), {
    src: "/icons.png",
    frame: "full",
  })
  assert.deepEqual(resolveSourceIconAsset({ type: "hexpool_rapid" }), {
    src: "/icons.png",
    frame: "full",
  })
  assert.deepEqual(resolveSourceIconAsset({ type: "tg" }), {
    src: "/source-icons/tg.svg",
    frame: "padded",
  })
  assert.deepEqual(resolveSourceIconAsset({ type: "pansou" }), {
    src: "/source-icons/pansou.png",
    frame: "full",
  })
  assert.deepEqual(resolveSourceIconAsset({ type: "dian115" }), {
    src: "/source-icons/dian115.svg",
    frame: "full",
  })
  assert.deepEqual(resolveSourceIconAsset({ type: "hdhaven" }), {
    src: "/source-icons/hdhaven.png",
    frame: "padded",
  })

  // Anime sites: explicit site key & URL inference
  assert.equal(resolveSourceIconAsset({ type: "anime", animeSite: "nyaa" })?.src, "/source-icons/nyaa.png")
  assert.equal(resolveSourceIconAsset({ type: "anime", animeSite: "dmhy" })?.src, "/source-icons/dmhy.png")
  assert.equal(resolveSourceIconAsset({ type: "anime", baseUrl: "https://nyaa.si/?page=rss" })?.src, "/source-icons/nyaa.png")
  assert.equal(resolveSourceIconAsset({ type: "anime" })?.src, "/source-icons/mikan.png")

  // PT sites: explicit siteId, alias, domain fallback, and generic/unknown fallback
  assert.equal(resolveSourceIconAsset({ type: "pt", siteId: "mteam" })?.src, "/source-icons/pt-mteam.png")
  assert.equal(resolveSourceIconAsset({ type: "pt", siteId: "m-team" })?.src, "/source-icons/pt-mteam.png")
  assert.equal(resolveSourceIconAsset({ type: "pt", siteId: "HDSky" })?.src, "/source-icons/pt-hdsky.png")
  assert.equal(resolveSourceIconAsset({ type: "pt", baseUrl: "https://kp.m-team.cc" })?.src, "/source-icons/pt-mteam.png")
  assert.equal(resolveSourceIconAsset({ type: "pt" }), null)
  assert.equal(resolveSourceIconAsset({ type: "pt", siteId: "unknown_custom_pt" }), null)

  // External plugin manifest icon
  assert.deepEqual(
    resolveSourceIconAsset({
      type: "custom_plugin",
      manifest: { ui_entry: { entry_path: "index.html", icon: "/third-party-tools/plugin/custom/icon.svg" } },
    }),
    { src: "/third-party-tools/plugin/custom/icon.svg", frame: "padded" },
  )
  assert.equal(resolveSourceIconAsset({ type: "custom_plugin" }), null)
})

test("groupPluginConfigFields excludes hidden and type=hidden fields from rendered groups", () => {
  const grouped = groupPluginConfigFields({
    id: "hdhaven",
    running: true,
    manifest: {
      id: "hdhaven",
      category: "source",
      display_name: "栖影 HDHaven",
      version: "0.3.2",
      api_version: "vfs.v1",
      capabilities: [],
      config_schema: {
        fields: [
          { key: "base_url", label: "站点地址", type: "url" },
          { key: "accounts", label: "附加账号池", type: "hidden", secret: true, hidden: true, advanced: true },
          { key: "internal_flag", label: "内部标记", type: "text", hidden: true },
          { key: "timeout_sec", label: "超时", type: "number", advanced: true },
        ],
      },
    },
  })

  assert.deepEqual(
    grouped.primary.map(f => f.key),
    ["base_url"],
  )
  assert.deepEqual(
    grouped.advanced.map(f => f.key),
    ["timeout_sec"],
  )
  assert.deepEqual(grouped.tgAuth, [])
})
