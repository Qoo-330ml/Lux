import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { stylesheet as allStyles } from "./style-source.mjs";

const stylesheet = allStyles;
const homePageSource = readFileSync(new URL("../src/features/home/HomePage.tsx", import.meta.url), "utf8");
const heroCarouselSource = readFileSync(new URL("../src/features/home/HeroCarousel.tsx", import.meta.url), "utf8");

test("hero carousel derives its slide index from the list instead of remounting", () => {
  assert.doesNotMatch(homePageSource, /<HeroCarousel key=/);
  assert.match(heroCarouselSource, /const \[slideKeyState, setSlideKeyState\] = useState\(slideKey\)/);
  assert.match(heroCarouselSource, /if \(slideKeyState !== slideKey\) \{[\s\S]*?setActiveIndex\(0\);/);
});

test("hero carousel centers copy, dots, and hover arrows over a feathered tinted backdrop", () => {
  const heroRule = stylesheet.match(/\.lux-hero\s*\{([^}]*)\}/)?.[1] ?? "";
  const copyRule = stylesheet.match(/\.lux-hero-copy\s*\{([^}]*)\}/)?.[1] ?? "";
  const controlsRule = stylesheet.match(/\.lux-hero-carousel-controls\s*\{([^}]*)\}/)?.[1] ?? "";
  const stageRule = stylesheet.match(/\.lux-hero-art-stage\s*\{([^}]*)\}/)?.[1] ?? "";
  const overlayRule = stylesheet.match(/\.lux-hero-overlay\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(heroRule, /flex-direction:\s*column/);
  assert.match(heroRule, /align-items:\s*center/);
  assert.match(copyRule, /align-items:\s*center/);
  assert.match(copyRule, /text-align:\s*center/);
  assert.match(controlsRule, /justify-content:\s*center/);
  assert.match(stageRule, /mask-image:\s*linear-gradient\(to top,/);
  assert.match(overlayRule, /background:\s*transparent/);
  assert.match(stylesheet, /\.lux-home-tint-bg\s*\{[^}]*var\(--lux-hero-tint-top\)/);
});

test("hero carousel uses distance-scaled circular dots and tinted hover arrows", () => {
  const dotCircleRule = stylesheet.match(/\.lux-hero-dot-circle\s*\{([^}]*)\}/)?.[1] ?? "";
  const arrowRule = stylesheet.match(/\.lux-hero-arrow\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(dotCircleRule, /width:\s*var\(--lux-hero-dot-size/);
  assert.match(dotCircleRule, /border-radius:\s*50%/);
  assert.match(stylesheet, /\.lux-hero-dot\.is-active\.is-paused\s+\.lux-hero-dot-circle/);
  assert.match(arrowRule, /border-radius:\s*50%/);
  assert.match(arrowRule, /backdrop-filter:\s*blur\(18px\)/);
  assert.match(stylesheet, /\.lux-hero:hover\s+\.lux-hero-arrow,\s*\.lux-hero-arrow:focus-visible\s*\{[^}]*opacity:\s*1/);
});

test("hero keeps a compact vertical footprint across responsive breakpoints", () => {
  assert.match(stylesheet, /\.lux-hero\s*\{[^}]*min-height:\s*clamp\(440px,\s*58vh,\s*540px\)/);
  assert.match(stylesheet, /@media \(max-width: 900px\) \{[\s\S]*?\.lux-hero\s*\{\s*min-height:\s*460px/);
  assert.match(stylesheet, /@media \(max-width: 560px\) \{[\s\S]*?\.lux-hero\s*\{\s*min-height:\s*440px/);
  assert.match(stylesheet, /@media \(max-width: 560px\) \{[\s\S]*?\.lux-hero-arrows\s*\{\s*display:\s*none/);
});

test("hero logos fit centered inside the compact title area without distortion", () => {
  const logoRule = stylesheet.match(/\.lux-hero-logo\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(logoRule, /max-height:\s*76px/);
  assert.match(logoRule, /object-fit:\s*contain/);
  assert.match(logoRule, /object-position:\s*center\s+bottom/);
});

test("hero text titles clamp overflow cleanly", () => {
  const titleRule = stylesheet.match(/\.lux-hero-title\s*\{([^}]*)\}/)?.[1] ?? "";
  const titleTextRule = stylesheet.match(/\.lux-hero-title-text\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(titleRule, /--lux-hero-title-line-height:\s*1\.05em/);
  assert.match(titleTextRule, /-webkit-line-clamp:\s*3/);
  assert.match(titleTextRule, /overflow-wrap:\s*anywhere/);
});

test("hero text titles provide two smaller readable size levels", () => {
  assert.match(stylesheet, /\.lux-hero-title--compact\s*\{[^}]*font-size:/);
  assert.match(stylesheet, /\.lux-hero-title--small\s*\{[^}]*font-size:/);
});

test("hero slide copy and backdrops use CSS animations with reduced-motion support", () => {
  const backdropRule = stylesheet.match(/\.lux-hero-backdrop-animated\s*\{([^}]*)\}/)?.[1] ?? "";
  const copyRule = stylesheet.match(/\.lux-hero-copy-animated\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(backdropRule, /animation:\s*lux-hero-backdrop-in\s*\.55s\s*ease-out\s*both/);
  assert.match(copyRule, /animation:\s*lux-hero-copy-in\s*\.38s\s*ease\s*both/);
  assert.match(stylesheet, /@keyframes lux-hero-backdrop-in\s*\{\s*from\s*\{[^}]*opacity:\s*0[^}]*transform:\s*scale\(1\.04\)[^}]*\}\s*to\s*\{[^}]*opacity:\s*1[^}]*transform:\s*scale\(1\.015\)/);
  assert.match(stylesheet, /@keyframes lux-hero-copy-in\s*\{\s*from\s*\{[^}]*opacity:\s*0[^}]*translateY\(18px\)[^}]*\}\s*to\s*\{[^}]*opacity:\s*1[^}]*translateY\(0\)/);
  assert.match(stylesheet, /@media \(prefers-reduced-motion: reduce\) \{\s*\*, \*::before, \*::after \{[^}]*animation-duration:\s*\.01ms !important;[^}]*transition-duration:\s*\.01ms !important;/);
});

test("login panel entrance uses the same reduced-motion-safe CSS path", () => {
  const authCardRule = stylesheet.match(/\.lux-auth-card-animated\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(authCardRule, /animation:\s*lux-auth-card-in\s*\.35s\s*var\(--lux-ease\)\s*both/);
  assert.match(stylesheet, /@keyframes lux-auth-card-in\s*\{\s*from\s*\{[^}]*opacity:\s*0[^}]*translateY\(14px\)[^}]*\}\s*to\s*\{[^}]*opacity:\s*1[^}]*translateY\(0\)/);
});
