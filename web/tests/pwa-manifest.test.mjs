import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const indexHtml = readFileSync(new URL("../index.html", import.meta.url), "utf8");
const manifestRaw = readFileSync(new URL("../public/manifest.webmanifest", import.meta.url), "utf8");
const swSource = readFileSync(new URL("../public/sw.js", import.meta.url), "utf8");

function readPngDimensions(relativePath) {
  const bytes = readFileSync(new URL(`../public/${relativePath}`, import.meta.url));
  assert.deepEqual(
    Array.from(bytes.subarray(0, 8)),
    [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a],
    `${relativePath} must be a valid PNG file`,
  );
  return {
    width: bytes.readUInt32BE(16),
    height: bytes.readUInt32BE(20),
  };
}

test("index.html declares complete PWA manifest, iOS standalone meta, and apple-touch-icon", () => {
  assert.match(indexHtml, /<link rel="manifest" href="\/manifest\.webmanifest" \/>/);
  assert.match(indexHtml, /<link rel="apple-touch-icon" sizes="180x180" href="\/apple-touch-icon\.png" \/>/);
  assert.match(indexHtml, /<meta name="apple-mobile-web-app-capable" content="yes" \/>/);
  assert.match(indexHtml, /<meta name="mobile-web-app-capable" content="yes" \/>/);
  assert.match(indexHtml, /<meta name="apple-mobile-web-app-status-bar-style" content="black-translucent" \/>/);
  assert.match(indexHtml, /<meta name="apple-mobile-web-app-title" content="Lux" \/>/);
  assert.match(indexHtml, /<meta name="theme-color" content="#000000" \/>/);
});

test("manifest.webmanifest defines standalone Lux PWA metadata and verified PNG icons", () => {
  const manifest = JSON.parse(manifestRaw);
  assert.equal(manifest.name, "Lux");
  assert.equal(manifest.short_name, "Lux");
  assert.equal(manifest.display, "standalone");
  assert.equal(manifest.start_url, "/");
  assert.equal(manifest.background_color, "#000000");
  assert.equal(manifest.theme_color, "#000000");

  assert.deepEqual(readPngDimensions("apple-touch-icon.png"), { width: 180, height: 180 });
  for (const icon of manifest.icons) {
    assert.equal(icon.type, "image/png");
    const [expectedW, expectedH] = icon.sizes.split("x").map(Number);
    const actual = readPngDimensions(icon.src.replace(/^\//, ""));
    assert.deepEqual(actual, { width: expectedW, height: expectedH });
  }
  assert.ok(manifest.icons.some((icon) => icon.purpose === "maskable" && icon.sizes === "512x512"));
  assert.ok(manifest.icons.some((icon) => icon.purpose === "any" && icon.sizes === "512x512"));
});

test("service worker leaves API, Emby, Hex, and Range media requests untouched", () => {
  assert.match(swSource, /request\.headers\.has\("range"\)/);
  assert.match(swSource, /url\.pathname\.startsWith\("\/api\/"\)/);
  assert.match(swSource, /url\.pathname\.startsWith\("\/emby\/"\)/);
  assert.match(swSource, /url\.pathname\.startsWith\("\/hex\/"\)/);
});
