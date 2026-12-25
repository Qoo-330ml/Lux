import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { stylesheet as allStyles } from "./style-source.mjs";

const stylesheet = allStyles;
const mediaSource = readFileSync(new URL("../src/features/home/media.tsx", import.meta.url), "utf8");
const mediaVisualSource = readFileSync(new URL("../src/features/home/media-card-visual.tsx", import.meta.url), "utf8");
const homeSource = readFileSync(new URL("../src/features/home/HomePage.tsx", import.meta.url), "utf8");

test("home media actions are hidden until the poster is hovered and sit in its lower-right corner", () => {
  const actionsRule = stylesheet.match(/\.lux-media-art-shell\s*>\s*\.lux-media-actions\s*\{([^}]*)\}/)?.[1] ?? "";
  const triggerRule = stylesheet.match(/\.lux-media-art-shell\s*>\s*\.lux-media-actions\s+\.lux-media-actions-trigger\s*\{([^}]*)\}/)?.[1] ?? "";
  const triggerSurfaceRule = stylesheet.match(/\.lux-media-art-shell\s*>\s*\.lux-media-actions\s+\.lux-media-actions-trigger::before\s*\{([^}]*)\}/)?.[1] ?? "";
  const visibleRule = stylesheet.match(/\.lux-media-art-shell:hover\s*>\s*\.lux-media-actions,\s*\.lux-media-art-shell:focus-within\s*>\s*\.lux-media-actions\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(readFileSync(new URL("../src/features/home/media-card-overlay.tsx", import.meta.url), "utf8"), /className="lux-media-art-shell"/);
  assert.match(mediaVisualSource, /<Rating value=\{item\.rating\} placement="card" \/>/);
  assert.doesNotMatch(mediaVisualSource, /compactRating/);
  assert.match(actionsRule, /top:\s*auto/);
  assert.match(actionsRule, /right:\s*9px/);
  assert.match(actionsRule, /bottom:\s*9px/);
  assert.match(triggerRule, /width:\s*44px/);
  assert.match(triggerRule, /height:\s*44px/);
  assert.match(triggerSurfaceRule, /width:\s*32px/);
  assert.match(triggerSurfaceRule, /height:\s*32px/);
  assert.match(actionsRule, /opacity:\s*0/);
  assert.match(actionsRule, /pointer-events:\s*none/);
  assert.match(visibleRule, /opacity:\s*1/);
  assert.match(visibleRule, /pointer-events:\s*auto/);
});

test("detail ratings stay upper-right while home and library card ratings move upper-left", () => {
  const ratingRule = stylesheet.match(/\.lux-rating\s*\{([^}]*)\}/)?.[1] ?? "";
  const cardRatingRule = stylesheet.match(/\.lux-card-rating\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(ratingRule, /position:\s*absolute/);
  assert.match(ratingRule, /top:\s*8px/);
  assert.match(ratingRule, /right:\s*8px/);
  assert.match(cardRatingRule, /left:\s*8px/);
  assert.match(cardRatingRule, /right:\s*auto/);
  assert.match(ratingRule, /background:\s*rgba\(14,14,18,\.68\)/);
  assert.match(ratingRule, /backdrop-filter:\s*blur\(12px\)/);
});

test("series cards render the episode count in the poster upper-right corner", () => {
  assert.equal((`${mediaSource}\n${mediaVisualSource}`.match(/<EpisodeCount item=\{item\} \/>/g) ?? []).length, 2);

  const episodeCountRule = stylesheet.match(/\.lux-media-episode-count\s*\{([^}]*)\}/)?.[1] ?? "";
  assert.match(episodeCountRule, /position:\s*absolute/);
  assert.match(episodeCountRule, /top:\s*8px/);
  assert.match(episodeCountRule, /right:\s*8px/);
});

test("homepage library cards use a compact prototype editorial grid", () => {
  const libraryRailRule = stylesheet.match(/\.lux-library-rail\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(libraryRailRule, /display:\s*grid/);
  assert.match(libraryRailRule, /grid-template-columns:\s*repeat\(auto-fill,\s*minmax\(min\(210px,\s*100%\),\s*1fr\)\)/);
  assert.match(libraryRailRule, /width:\s*100%/);
  assert.match(libraryRailRule, /min-width:\s*0/);

  const continueCardRule = stylesheet.match(/\.lux-continue-card\s*\{([^}]*)\}/)?.[1] ?? "";
  assert.match(continueCardRule, /flex:\s*0 0 264px/);
  assert.match(mediaSource, /className="lux-continue-card"/);
});

test("homepage library cards stay compact in one horizontal row with shared scroll buttons on mobile", () => {
  const mobileRules = stylesheet.match(/@media \(max-width: 700px\)\s*\{([\s\S]*?)\n\}/)?.[1] ?? "";
  const mobileLibraryRule = mobileRules.match(/\.lux-library-rail\s*\{([^}]*)\}/)?.[1] ?? "";
  const mobileLibraryCardRule = mobileRules.match(/\.lux-library-card\s*\{([^}]*)\}/)?.[1] ?? "";
  const libraryCardRule = stylesheet.match(/\.lux-library-card\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(homeSource, /<HorizontalScrollRail className="lux-home-rail" ariaLabel="我的媒体库">/);
  assert.match(mobileLibraryRule, /display:\s*flex/);
  assert.match(mobileLibraryRule, /width:\s*max-content/);
  assert.match(mobileLibraryRule, /min-width:\s*100%/);
  assert.match(mobileLibraryCardRule, /flex:\s*0 0 min\(180px,\s*56vw\)/);
  assert.match(libraryCardRule, /flex:\s*0 0 210px/);
});

test("continue-watching titles shrink before the remaining-time label", () => {
  const copyItemRule = stylesheet.match(/\.lux-continue-copy\s*>\s*div\s*\{([^}]*)\}/)?.[1] ?? "";
  const titleRule = stylesheet.match(/\.lux-continue-copy\s+strong\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(copyItemRule, /min-width:\s*0/);
  assert.match(titleRule, /overflow:\s*hidden/);
  assert.match(titleRule, /text-overflow:\s*ellipsis/);
  assert.match(titleRule, /white-space:\s*nowrap/);
});
