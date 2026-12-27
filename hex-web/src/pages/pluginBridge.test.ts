import test from "node:test"
import assert from "node:assert/strict"
import {
  isSecretSchemaField,
  normalizeFieldOptions,
  PLUGIN_SANDBOX_ATTR,
  resolveEffectiveSettingsSchema,
  validateBridgeSaveConfigPayload,
} from "../lib/pluginBridge.ts"

test("enforces strict iframe sandbox flags without allow-same-origin", () => {
  const tokens = PLUGIN_SANDBOX_ATTR.split(/\s+/)
  assert.ok(tokens.includes("allow-scripts"))
  assert.ok(tokens.includes("allow-downloads"))
  assert.ok(tokens.includes("allow-forms"))
  assert.ok(!tokens.includes("allow-same-origin"))
  assert.ok(!tokens.includes("allow-top-navigation"))
})

test("blocks Bridge save_config attempts to mutate enabled, permissions, or host_policy", () => {
  const forbiddenCases = [
    { enabled: false },
    { enabled: true, base_url: "https://ok.example" },
    { host_policy: { qps: 100 } },
    { permissions: ["admin"] },
    { id: "hijack" },
    { type: "other" },
    { category: "storage" },
    { extra: { enabled: false } },
    { extra: { permissions: ["*"] } },
    { extra: { host_policy: {} } },
  ]
  for (const payload of forbiddenCases) {
    const res = validateBridgeSaveConfigPayload(payload)
    assert.equal(res.ok, false, `expected rejection for ${JSON.stringify(payload)}`)
  }
})

test("allows benign config updates through Bridge save_config", () => {
  const res = validateBridgeSaveConfigPayload({
    base_url: "https://plugin.example.com",
    extra: { interval_sec: 30, notify_channel: "default" },
  })
  assert.equal(res.ok, true)
  if (res.ok) {
    assert.equal(res.sanitized.base_url, "https://plugin.example.com")
  }
})

test("falls back from settings_schema to legacy config_schema cleanly", () => {
  const structured = resolveEffectiveSettingsSchema({
    settings_schema: {
      version: 1,
      sections: [{ id: "sec1", title: "高级", fields: [{ key: "k1", label: "K1", type: "text" }] }],
    },
  })
  assert.equal(structured.sections.length, 1)
  assert.equal(structured.sections[0].id, "sec1")

  const legacy = resolveEffectiveSettingsSchema({
    config_schema: {
      fields: [{ key: "token", label: "Token", type: "password" }],
    },
  })
  assert.equal(legacy.sections.length, 1)
  assert.equal(legacy.sections[0].fields[0].key, "token")
  assert.equal(isSecretSchemaField(legacy.sections[0].fields[0]), true)
})

test("normalizes both option_items and legacy string options", () => {
  assert.deepEqual(
    normalizeFieldOptions({
      key: "a",
      label: "A",
      type: "select",
      options: ["one", "two"],
    }),
    [
      { label: "one", value: "one" },
      { label: "two", value: "two" },
    ],
  )

  assert.deepEqual(
    normalizeFieldOptions({
      key: "b",
      label: "B",
      type: "select",
      option_items: [{ label: "电影库", value: "lib1", description: "4K" }],
    }),
    [{ label: "电影库", value: "lib1", description: "4K" }],
  )
})
