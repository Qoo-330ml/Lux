import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { baseRule, mediaStyles, stylesheet as allStyles } from "./style-source.mjs";

const stylesheet = allStyles;

test("login page floats a borderless liquid-glass card over a full-bleed cinema visual layer", () => {
  const visualRule = baseRule(".lux-auth-visual");
  const visualVeilRule = baseRule(".lux-auth-visual::after");
  const panelRule = baseRule(".lux-auth-panel");
  const cardRule = baseRule(".lux-auth-split-layout .lux-auth-card");
  const inputRule = baseRule(".lux-auth-split-layout .lux-auth-field input");
  const brandRule = baseRule(".lux-auth-brand-badge");

  assert.match(visualRule, /position:\s*fixed/);
  assert.match(visualRule, /inset:\s*0/);
  assert.match(visualRule, /width:\s*100%/);
  assert.match(visualVeilRule, /pointer-events:\s*none/);
  assert.match(panelRule, /width:\s*100%/);
  assert.match(panelRule, /pointer-events:\s*none/);
  assert.match(cardRule, /border:\s*0/);
  assert.match(cardRule, /backdrop-filter:\s*blur\(/);
  assert.match(cardRule, /pointer-events:\s*auto/);
  assert.match(inputRule, /border:\s*0/);
  assert.match(brandRule, /border:\s*0/);
  assert.match(brandRule, /background:\s*transparent/);
});

test("login keeps the full-bleed backdrop visible on narrow viewports and folds the brand mark into the card", () => {
  const mobileStyles = mediaStyles("(max-width: 1024px)");

  assert.doesNotMatch(mobileStyles, /\.lux-auth-visual\s*\{\s*display:\s*none/);
  assert.match(mobileStyles, /\.lux-auth-visual\s*\{\s*display:\s*flex/);
  assert.match(mobileStyles, /\.lux-auth-brand-badge\s*\{\s*display:\s*none/);
  assert.match(mobileStyles, /\.lux-auth-panel\s*\{[^}]*width:\s*100%/);
});

test("login background art fills the visual backdrop edge to edge", () => {
  const visualRule = baseRule(".lux-auth-visual");

  assert.match(visualRule, /min-height:\s*100dvh/);

  for (const [name, selector] of [
    ["poster wall", ".lux-auth-poster-wall"],
    ["hero image", ".lux-auth-hero-image"],
    ["single image", ".lux-auth-single-image"],
    ["single poster backdrop", ".lux-auth-single-poster-backdrop"],
  ]) {
    const rule = baseRule(selector);
    assert.match(rule, /position:\s*absolute/, `${name} must leave the flex flow`);
    assert.match(rule, /inset:\s*0/, `${name} must pin to the visual box`);
    assert.match(rule, /height:\s*100%/, `${name} must span the full visual height`);
    assert.match(rule, /object-fit:\s*cover/, `${name} must cover the visual box`);
  }

  // 单幅海报保持完整原比例、居中叠在模糊铺底之上，不再拉成 cover 裁切。
  const posterRule = baseRule(".lux-auth-single-poster");
  assert.match(posterRule, /position:\s*absolute/);
  assert.match(posterRule, /translate\(-50%,\s*-50%\)/);
  assert.match(posterRule, /max-width:\s*min\(76%,\s*560px\)/);
  assert.match(posterRule, /max-height:\s*82vh/);
  assert.doesNotMatch(posterRule, /object-fit:\s*cover/);

  // 单幅图改成绝对定位铺满后，署名叠加在视觉区上，不再需要居中的内容包裹层。
  assert.doesNotMatch(stylesheet, /\.lux-auth-single-image-content/);
});

test("login poster waterfall fills the full-bleed canvas edge to edge with 5 staggered borderless columns", () => {
  const waterfallRule = stylesheet.match(/\.lux-auth-poster-waterfall\s*\{([^}]*)\}/)?.[1] ?? "";
  const middleColumnRule = stylesheet.match(/\.lux-auth-poster-waterfall-column:nth-child\(2\)\s*\{([^}]*)\}/)?.[1] ?? "";
  const thirdColumnRule = stylesheet.match(/\.lux-auth-poster-waterfall-column:nth-child\(3\)\s*\{([^}]*)\}/)?.[1] ?? "";
  const fourthColumnRule = stylesheet.match(/\.lux-auth-poster-waterfall-column:nth-child\(4\)\s*\{([^}]*)\}/)?.[1] ?? "";
  const fifthColumnRule = stylesheet.match(/\.lux-auth-poster-waterfall-column:nth-child\(5\)\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(waterfallRule, /inset:\s*-16%\s+-10%/);
  assert.match(waterfallRule, /grid-template-columns:\s*repeat\(5,\s*minmax\(0,\s*var\(--lux-auth-poster-column-width,\s*26%\)\)\)/);
  assert.match(waterfallRule, /column-gap:\s*14px/);
  assert.match(waterfallRule, /row-gap:\s*14px/);
  assert.match(waterfallRule, /justify-content:\s*center/);
  assert.match(waterfallRule, /transform:\s*rotate\(9deg\)/);
  assert.match(stylesheet, /\.lux-auth-poster-waterfall-column\s*\{[^}]*align-items:\s*flex-end[^}]*gap:\s*14px/);
  assert.match(middleColumnRule, /margin-top:\s*-15%/);
  assert.match(thirdColumnRule, /margin-top:\s*-30%/);
  assert.match(fourthColumnRule, /margin-top:\s*-45%/);
  assert.match(fifthColumnRule, /margin-top:\s*-60%/);
  assert.match(stylesheet, /\.lux-auth-poster-waterfall img\s*\{[^}]*width:\s*100%/);
  assert.match(stylesheet, /\.lux-auth-poster-waterfall img\s*\{[^}]*border:\s*0/);
});
