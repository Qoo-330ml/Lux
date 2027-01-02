import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import test from "node:test";
import { mediaStyles, stylesheet as allStyles } from "./style-source.mjs";

test("detail copy aligns to the poster bottom with the logo above its title", () => {
  const source = readdirSync(new URL("../src/features/detail/", import.meta.url))
    .filter((name) => /^MediaDetail.*\.tsx$|^MediaEpisodesSection\.tsx$/.test(name))
    .map((name) => readFileSync(new URL(`../src/features/detail/${name}`, import.meta.url), "utf8")).join("\n");
  const stylesheet = allStyles;
  const titleRowStart = source.indexOf('className="lux-detail-title-row"');
  const titleRowEnd = source.indexOf("</div>", titleRowStart);
  const titleRow = titleRowStart >= 0 && titleRowEnd > titleRowStart ? source.slice(titleRowStart, titleRowEnd) : "";
  const detailGridRule = stylesheet.match(/\.lux-detail-grid\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.ok(titleRow.includes('className="lux-detail-logo"'), "the logo should be in the title row");
  assert.ok(titleRow.indexOf('className="lux-detail-logo"') < titleRow.indexOf("<h1>"), "the logo should precede the title");
  assert.match(detailGridRule, /align-items:\s*end/);
});

test("detail actions leave space below the overview", () => {
  const stylesheet = allStyles;
  const actionRule = stylesheet.match(/\.lux-detail-copy\s*>\s*\.lux-hero-actions\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(actionRule, /margin-top:\s*18px/);
});

test("detail actions center controls instead of stretching around tall artwork", () => {
  const source = readdirSync(new URL("../src/features/detail/", import.meta.url))
    .filter((name) => /^MediaDetail.*\.tsx$|^MediaEpisodesSection\.tsx$/.test(name))
    .map((name) => readFileSync(new URL(`../src/features/detail/${name}`, import.meta.url), "utf8")).join("\n");
  const stylesheet = allStyles;
  const actionRule = stylesheet.match(/^\.lux-hero-actions\s*\{([^}]*)\}/m)?.[1] ?? "";
  const artworkRule = stylesheet.match(/^\.lux-hero-actions\s*>\s*img,\s*\.lux-hero-actions\s*>\s*\.lux-theme-logo\s*\{([^}]*)\}/m)?.[1] ?? "";
  const actionsStart = source.indexOf('className="lux-hero-actions"');
  const actionsEnd = source.indexOf("{actionError", actionsStart);
  const actions = actionsStart >= 0 && actionsEnd > actionsStart ? source.slice(actionsStart, actionsEnd) : "";

  assert.match(actionRule, /align-items:\s*center/);
  assert.match(artworkRule, /display:\s*none/);
  assert.doesNotMatch(actions, /<img|LuxLogo|lux-detail-logo/);
});

test("mobile detail hero keeps the immersive poster compact", () => {
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const posterRule = mobileStyles.match(/\.lux-detail-poster\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(posterRule, /height:\s*clamp\(360px,\s*114vw,\s*490px\)/);
  assert.match(posterRule, /aspect-ratio:\s*auto/);
  assert.match(posterRule, /border:\s*0/);
  assert.match(posterRule, /border-radius:\s*0/);
});

test("mobile detail poster feathers cleanly with CSS mask-image instead of a heavy opaque veil", () => {
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const posterRule = mobileStyles.match(/\.lux-detail-poster\s*\{([^}]*)\}/)?.[1] ?? "";
  const posterFadeRule = mobileStyles.match(/\.lux-detail-poster::after\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(posterRule, /mask-image:\s*linear-gradient\(to top,/);
  assert.match(posterRule, /-webkit-mask-image:\s*linear-gradient\(to top,/);
  assert.match(posterFadeRule, /display:\s*none/);
});

test("mobile detail identity pulls above the poster edge", () => {
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const titleRowRule = mobileStyles.match(/\.lux-detail-title-row\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(titleRowRule, /margin-top:\s*-168px/);
});

test("mobile detail identity stays above the poster edge", () => {
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const titleRowRule = mobileStyles.match(/\.lux-detail-title-row\s*\{([^}]*)\}/)?.[1] ?? "";
  const copyRule = mobileStyles.match(/\.lux-detail-copy\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(copyRule, /position:\s*relative/);
  assert.match(copyRule, /z-index:\s*2/);
  assert.match(titleRowRule, /position:\s*relative/);
  assert.match(titleRowRule, /z-index:\s*2/);
});

test("mobile detail header floats transparent frosted circular controls without a dark fog wall", () => {
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const mobileHeaderRule = mobileStyles.match(/\.lux-detail-mobile-header\s*\{([^}]*)\}/)?.[1] ?? "";
  const mobileFadeRule = mobileStyles.match(/\.lux-detail-mobile-header::before\s*\{([^}]*)\}/)?.[1] ?? "";
  const mobileBackRule = mobileStyles.match(/\.lux-detail-mobile-back\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(mobileHeaderRule, /isolation:\s*isolate/);
  assert.match(mobileFadeRule, /display:\s*none/);
  assert.match(mobileBackRule, /backdrop-filter:\s*blur\(18px\)/);
  assert.match(mobileBackRule, /border-radius:\s*50%/);
  assert.match(stylesheet, /\.lux-detail-mobile-header\s*>\s*\*\s*\{[^}]*z-index:\s*1/);
});

test("detail grid uses prototype 200px poster column proportions", () => {
  const stylesheet = allStyles;
  const detailGridRule = stylesheet.match(/\.lux-detail-grid\s*\{([^}]*)\}/)?.[1] ?? "";
  const episodeGridRule = stylesheet.match(/\.lux-detail-page-episode \.lux-detail-grid\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(detailGridRule, /grid-template-columns:\s*200px\s+minmax\(0,\s*1fr\)/);
  assert.match(episodeGridRule, /grid-template-columns:\s*minmax\(240px,\s*320px\)\s+minmax\(0,\s*1fr\)/);
});

test("active React pages do not render global back controls", () => {
  const sources = [
    "../src/features/detail/MediaDetailPage.tsx",
    "../src/features/admin/AdminLayout.tsx",
  ].map((path) => readFileSync(new URL(path, import.meta.url), "utf8")).join("\n");

  assert.doesNotMatch(sources, /className="lux-detail-back"|className="lux-admin-back"/);
});

test("detail page uses an editorial title and a three-line expandable overview", () => {
  const stylesheet = allStyles;

  assert.match(stylesheet, /\.lux-detail-title-row h1\s*\{[^}]*font-size:\s*clamp\(2rem,\s*3\.6vw,\s*2\.75rem\)/);
  assert.match(stylesheet, /\.lux-detail-overview-text\s*\{[^}]*max-height:\s*calc\(1\.66em\s*\*\s*3\)/);
  assert.match(stylesheet, /\.lux-detail-overview-more\.is-underlined\s*\{[^}]*text-decoration:\s*underline/);
});

test("detail copy keeps a comfortable editorial reading measure for its overview", () => {
  const stylesheet = allStyles;
  const overviewRule = stylesheet.match(/\.lux-detail-overview\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(overviewRule, /max-width:\s*68ch/);
});

test("media stream cards keep a compact width on wide detail pages", () => {
  const stylesheet = allStyles;
  const streamGridRule = stylesheet.match(/\.lux-media-stream-grid\s*\{([^}]*)\}/)?.[1] ?? "";
  const streamCardRule = stylesheet.match(/\.lux-media-stream-card\s*\{([^}]*)\}/)?.[1] ?? "";
  const scrollViewportRule = stylesheet.match(/^\.lux-horizontal-scroll-viewport\s*\{([^}]*)\}/m)?.[1] ?? "";

  assert.match(streamGridRule, /display:\s*flex/);
  assert.match(streamGridRule, /flex-wrap:\s*nowrap/);
  assert.match(scrollViewportRule, /overflow-x:\s*auto/);
  assert.match(streamCardRule, /flex:\s*0\s*0\s*264px/);
});

test("shared horizontal rails hide native scrollbars while preserving horizontal scrolling", () => {
  const stylesheet = allStyles;
  const scrollViewportRule = stylesheet.match(/^\.lux-horizontal-scroll-viewport\s*\{([^}]*)\}/m)?.[1] ?? "";
  const webkitScrollbarRule = stylesheet.match(/\.lux-horizontal-scroll-viewport::\-webkit-scrollbar\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(scrollViewportRule, /overflow-x:\s*auto/);
  assert.match(scrollViewportRule, /scrollbar-width:\s*none/);
  assert.match(scrollViewportRule, /-ms-overflow-style:\s*none/);
  assert.match(webkitScrollbarRule, /display:\s*none/);
});

test("shared horizontal scroll arrows use theme-adaptive liquid-glass circles", () => {
  const stylesheet = allStyles;
  const arrowRule = stylesheet.match(/\.lux-horizontal-scroll-arrow\s*\{([^}]*)\}/)?.[1] ?? "";
  const revealRule = stylesheet.match(/:where\(\.lux-horizontal-scroll-rail:hover\)\s+\.lux-horizontal-scroll-arrow,\s*\.lux-horizontal-scroll-arrow:focus-visible\s*\{([^}]*)\}/)?.[1] ?? "";
  const hoverRule = stylesheet.match(/\.lux-horizontal-scroll-arrow:hover\s*\{([^}]*)\}/)?.[1] ?? "";
  const arrowIconRule = stylesheet.match(/\.lux-horizontal-scroll-arrow\s+svg\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(arrowRule, /width:\s*42px/);
  assert.match(arrowRule, /height:\s*42px/);
  assert.match(arrowRule, /opacity:\s*0/);
  assert.match(arrowRule, /pointer-events:\s*none/);
  assert.match(arrowRule, /background:\s*var\(--lux-glass-surface-strong\)/);
  assert.match(arrowRule, /box-shadow:\s*0 10px 26px rgba\(0,0,0,\.22\)/);
  assert.match(arrowRule, /backdrop-filter:\s*blur\(22px\)/);
  assert.match(revealRule, /opacity:\s*1/);
  assert.match(revealRule, /pointer-events:\s*auto/);
  assert.match(arrowIconRule, /width:\s*20px/);
  assert.match(arrowIconRule, /height:\s*20px/);
  assert.match(hoverRule, /scale\(1\.06\)/);
  assert.match(stylesheet, /@media \(max-width: 720px\) \{[\s\S]*?\.lux-horizontal-scroll-arrow\s*\{\s*display:\s*none;/);
  assert.match(stylesheet, /@media \(hover: none\), \(pointer: coarse\) \{[\s\S]*?\.lux-horizontal-scroll-arrow,\s*\.lux-hero-arrows\s*\{\s*display:\s*none;/);
});

test("media cast has no separator line", () => {
  const stylesheet = allStyles;
  const castRule = stylesheet.match(/\.lux-media-cast\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.doesNotMatch(castRule, /border-top/);
});

test("media metadata uses an unframed surface with compact spacing", () => {
  const stylesheet = allStyles;
  const component = readFileSync(new URL("../src/features/detail/MediaNfoPanel.tsx", import.meta.url), "utf8");
  const taxonomyRule = stylesheet.match(/\.lux-media-nfo-taxonomy\s*\{([^}]*)\}/)?.[1] ?? "";
  const secondaryRule = stylesheet.match(/\.lux-media-nfo-secondary\s*\{([^}]*)\}/)?.[1] ?? "";
  const linksRule = stylesheet.match(/\.lux-media-nfo-links\s*\{([^}]*)\}/)?.[1] ?? "";
  const taglineRule = stylesheet.match(/\.lux-media-nfo-tagline\s*\{([^}]*)\}/)?.[1] ?? "";
  const lightOverlayRule = stylesheet.match(/html\[data-lux-theme="light"\]\s+\.lux-detail-overlay\s*\{([^}]*)\}/)?.[1] ?? "";

  const contentRule = stylesheet.match(/\.lux-media-nfo-content\s*\{([^}]*)\}/)?.[1] ?? "";
  assert.match(component, /className="lux-media-nfo-content"/);
  assert.match(contentRule, /gap:\s*0\.75rem/);
  assert.doesNotMatch(component, /lux-surface-panel|lux-media-nfo-card/);
  assert.doesNotMatch(stylesheet, /\.lux-media-nfo-card/);
  assert.doesNotMatch(component, /lux-media-nfo-taxonomy[^\"]*border-b/);
  assert.doesNotMatch(component, /lux-media-nfo-secondary[^\"]*border-t/);
  assert.doesNotMatch(taxonomyRule, /border-bottom/);
  assert.match(taxonomyRule, /padding-bottom:\s*4px/);
  assert.doesNotMatch(secondaryRule, /border-top/);
  assert.match(secondaryRule, /padding:\s*4px 0 0/);
  assert.doesNotMatch(linksRule, /border-top/);
  assert.match(linksRule, /padding:\s*0/);
  assert.match(taglineRule, /font-size:\s*1\.02rem/);
  assert.match(taglineRule, /font-style:\s*italic/);
  assert.doesNotMatch(component, /lux-media-nfo-tagline[^\"]*text-xs/);
  assert.match(lightOverlayRule, /var\(--lux-hero-tint-top,\s*#ffffff\)\s+42%/);
  assert.match(lightOverlayRule, /rgba\(255,255,255,0\)\s+36%/);
});

test("media file address and summary share one surface with an unboxed toggle", () => {
  const stylesheet = allStyles;
  const fileFactsRule = stylesheet.match(/^\.lux-media-file-facts\s*\{([^}]*)\}/m)?.[1] ?? "";
  const addressRule = stylesheet.match(/^\.lux-media-address-row\s*\{([^}]*)\}/m)?.[1] ?? "";
  const toggleRule = stylesheet.match(/^\.lux-media-details-toggle\s*\{([^}]*)\}/m)?.[1] ?? "";

  assert.match(fileFactsRule, /display:\s*grid/);
  assert.match(addressRule, /grid-template-columns:\s*minmax\(0,\s*1fr\)\s+auto/);
  assert.doesNotMatch(addressRule, /border-top/);
  assert.doesNotMatch(addressRule, /border:\s*1px solid/);
  assert.match(toggleRule, /border:\s*0/);
  assert.match(toggleRule, /background:\s*transparent/);
});

test("series seasons follow the cast without a separator line", () => {
  const stylesheet = allStyles;
  const seriesChildrenRule = stylesheet.match(/\.lux-series-children(?:,\s*\.lux-season-episodes,\s*\.lux-episode-rail)?\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.doesNotMatch(seriesChildrenRule, /border-top/);
});

test("season poster placeholder styles do not stretch rating or episode badges", () => {
  const stylesheet = allStyles;
  const source = readdirSync(new URL("../src/features/detail/", import.meta.url))
    .filter((name) => /^MediaDetail.*\.tsx$|^MediaEpisodesSection\.tsx$/.test(name))
    .map((name) => readFileSync(new URL(`../src/features/detail/${name}`, import.meta.url), "utf8")).join("\n");

  assert.match(stylesheet, /\.lux-season-card-art\s*>\s*\.lux-season-card-placeholder\s*\{/);
  assert.doesNotMatch(stylesheet, /\.lux-season-card-art\s*>\s*span\s*\{/);
  assert.match(source, /className="lux-season-card-placeholder"/);
});

test("detail lower sections use the full content width", () => {
  const stylesheet = allStyles;
  const castRule = stylesheet.match(/\.lux-media-cast\s*\{([^}]*)\}/)?.[1] ?? "";
  const infoRule = stylesheet.match(/\.lux-media-info\s*\{([^}]*)\}/)?.[1] ?? "";
  const infoExtraRule = stylesheet.match(/\.lux-media-info-extra\s*\{([^}]*)\}/)?.[1] ?? "";
  const sourceSelectorRule = stylesheet.match(/\.lux-source-selector\s*\{([^}]*)\}/)?.[1] ?? "";
  const seriesChildrenRule = stylesheet.match(/\.lux-series-children\s*\{([^}]*)\}/)?.[1] ?? "";
  const hierarchyRule = stylesheet.match(/\.lux-season-episodes, \.lux-episode-rail\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(castRule, /max-width:\s*none/);
  assert.match(infoRule, /max-width:\s*none/);
  assert.match(infoExtraRule, /max-width:\s*none/);
  assert.match(sourceSelectorRule, /max-width:\s*none/);
  assert.match(seriesChildrenRule, /max-width:\s*none/);
  assert.match(hierarchyRule, /max-width:\s*none/);
});

test("media detail track selectors fit without overlap and use compact controls", () => {
  const stylesheet = allStyles;
  const selectorsRule = stylesheet.match(/^\.lux-track-selectors\s*\{([^}]*)\}/m)?.[1] ?? "";
  const selectorRule = stylesheet.match(/^\.lux-track-selector\s*\{([^}]*)\}/m)?.[1] ?? "";
  const selectRule = stylesheet.match(/^\.lux-track-select\s*\{([^}]*)\}/m)?.[1] ?? "";
  const triggerRule = stylesheet.match(/^\.lux-track-select \.lux-select-trigger\s*\{([^}]*)\}/m)?.[1] ?? "";
  const valueRule = stylesheet.match(/^\.lux-track-select \.lux-select-value\s*\{([^}]*)\}/m)?.[1] ?? "";
  const baseValueRule = stylesheet.match(/^\.lux-select-value\s*\{([^}]*)\}/m)?.[1] ?? "";
  const headingRule = stylesheet.match(/^\.lux-track-selector \.lux-section-heading h2\s*\{([^}]*)\}/m)?.[1] ?? "";
  const countRule = stylesheet.match(/^\.lux-track-selector \.lux-section-heading span\s*\{([^}]*)\}/m)?.[1] ?? "";
  const menuOptionRule = stylesheet.match(/^\.lux-select-menu\.lux-track-select-menu \.lux-select-option\s*\{([^}]*)\}/m)?.[1] ?? "";

  assert.match(selectorsRule, /grid-template-columns:\s*repeat\(auto-fit,\s*minmax\(min\(100%,\s*280px\),\s*1fr\)\)/);
  assert.match(selectorsRule, /width:\s*min\(100%,\s*572px\)/);
  assert.match(selectorRule, /min-width:\s*0/);
  assert.match(selectorRule, /width:\s*100%/);
  assert.match(selectorRule, /max-width:\s*280px/);
  assert.match(selectRule, /min-width:\s*0/);
  assert.match(triggerRule, /box-sizing:\s*border-box/);
  assert.match(triggerRule, /min-height:\s*38px/);
  assert.match(triggerRule, /font-size:\s*\.74rem/);
  assert.match(valueRule, /flex:\s*1 1 0/);
  assert.match(baseValueRule, /min-width:\s*0/);
  assert.match(baseValueRule, /overflow:\s*hidden/);
  assert.match(baseValueRule, /text-overflow:\s*ellipsis/);
  assert.match(headingRule, /font-size:\s*\.76rem/);
  assert.match(countRule, /font-size:\s*\.64rem/);
  assert.match(menuOptionRule, /font-size:\s*\.72rem/);
});

test("mobile detail pages use a full-bleed portrait poster and keep the logo above bilingual titles", () => {
  const source = readdirSync(new URL("../src/features/detail/", import.meta.url))
    .filter((name) => /^MediaDetail.*\.tsx$|^MediaEpisodesSection\.tsx$/.test(name))
    .map((name) => readFileSync(new URL(`../src/features/detail/${name}`, import.meta.url), "utf8")).join("\n");
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const posterRule = mobileStyles.match(/\.lux-detail-poster\s*\{([^}]*)\}/)?.[1] ?? "";
  const posterColumnRule = mobileStyles.match(/\.lux-detail-poster-column\s*\{([^}]*)\}/)?.[1] ?? "";
  const contentRule = mobileStyles.match(/\.lux-detail-content\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(source, /className="lux-detail-mobile-header"/);
  assert.match(source, /className="lux-detail-title-row" data-has-logo=\{logoUrl \? "true" : undefined\}/);
  assert.match(contentRule, /width:\s*100%/);
  assert.match(posterColumnRule, /width:\s*100%/);
  assert.match(posterRule, /border:\s*0/);
  assert.match(posterRule, /border-radius:\s*0/);
  assert.match(posterRule, /box-shadow:\s*none/);
  assert.match(mobileStyles, /\.lux-detail-backdrop\s*\{[^}]*display:\s*none/);
  assert.doesNotMatch(mobileStyles, /\.lux-detail-title-row\[data-has-logo="true"\]\s+h1\s*\{[^}]*display:\s*none/);
  assert.match(stylesheet, /\.lux-detail-title-names\s*\{[^}]*display:\s*flex/);
});

test("detail logos use a separate row above the bilingual title group", () => {
  const source = readdirSync(new URL("../src/features/detail/", import.meta.url))
    .filter((name) => /^MediaDetail.*\.tsx$|^MediaEpisodesSection\.tsx$/.test(name))
    .map((name) => readFileSync(new URL(`../src/features/detail/${name}`, import.meta.url), "utf8")).join("\n");
  const stylesheet = allStyles;
  const titleRowStart = source.indexOf('className="lux-detail-title-row"');
  const logoStart = source.indexOf('className="lux-detail-logo"', titleRowStart);
  const titleNamesStart = source.indexOf('className="lux-detail-title-names"', titleRowStart);
  const titleNamesEnd = source.indexOf("</div>", titleNamesStart);
  const titleNames = titleNamesStart >= 0 && titleNamesEnd > titleNamesStart
    ? source.slice(titleNamesStart, titleNamesEnd)
    : "";
  const titleRowRule = stylesheet.match(/\.lux-detail-title-row\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.ok(logoStart >= titleRowStart && titleNamesStart > logoStart);
  assert.ok(titleNames.includes("<h1>") && titleNames.includes('className="lux-detail-original-title"'));
  assert.match(titleRowRule, /flex-direction:\s*column/);
  assert.match(stylesheet, /\.lux-detail-title-names\s*\{[^}]*display:\s*flex/);
});

test("series seasons sit between cast and stills with a gap before more information", () => {
  const source = readdirSync(new URL("../src/features/detail/", import.meta.url))
    .filter((name) => /^MediaDetail.*\.tsx$|^MediaEpisodesSection\.tsx$/.test(name))
    .map((name) => readFileSync(new URL(`../src/features/detail/${name}`, import.meta.url), "utf8")).join("\n");
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const desktopSeasonRule = stylesheet.match(/\.lux-detail-series-seasons\s*\{([^}]*)\}/)?.[1] ?? "";
  const desktopNfoRule = stylesheet.match(/\.lux-detail-nfo\s*\{([^}]*)\}/)?.[1] ?? "";
  const mobileSeasonRule = mobileStyles.match(/\.lux-detail-series-seasons\s*\{([^}]*)\}/)?.[1] ?? "";
  const mobileNfoRule = mobileStyles.match(/\.lux-detail-nfo\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(source, /className="lux-detail-series-seasons"/);
  assert.match(desktopSeasonRule, /order:\s*2/);
  assert.match(desktopNfoRule, /margin-top:\s*38px/);
  assert.match(mobileSeasonRule, /order:\s*3/);
  assert.match(mobileNfoRule, /margin-top:\s*32px/);
});

test("mobile episode details switch their landscape hero to a portrait poster when available", () => {
  const source = readdirSync(new URL("../src/features/detail/", import.meta.url))
    .filter((name) => /^MediaDetail.*\.tsx$|^MediaEpisodesSection\.tsx$/.test(name))
    .map((name) => readFileSync(new URL(`../src/features/detail/${name}`, import.meta.url), "utf8")).join("\n");
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");

  assert.match(source, /className="lux-detail-poster-landscape"/);
  assert.match(source, /className="lux-detail-poster-portrait"/);
  assert.match(source, /isEpisode && poster \? " has-portrait" : ""/);
  assert.match(mobileStyles, /\.lux-detail-poster\.is-landscape\s*\{[^}]*aspect-ratio:\s*2\s*\/\s*3/);
  assert.match(mobileStyles, /\.lux-detail-poster\.is-landscape\.has-portrait \.lux-detail-poster-landscape\s*\{[^}]*display:\s*none/);
  assert.match(mobileStyles, /\.lux-detail-poster\.is-landscape\.has-portrait \.lux-detail-poster-portrait\s*\{[^}]*display:\s*block/);
});

test("mobile episode detail uses a single-column hero grid", () => {
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const episodeGridRule = mobileStyles.match(/\.lux-detail-page-episode\s+\.lux-detail-grid\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(episodeGridRule, /grid-template-columns:\s*1fr/);
});

test("mobile detail sections put hierarchy before cast and metadata", () => {
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");

  assert.match(mobileStyles, /\.lux-detail-sections\s*\{[^}]*display:\s*flex/);
  assert.match(mobileStyles, /\.lux-detail-hierarchy\s*\{[^}]*order:\s*1/);
  assert.match(mobileStyles, /\.lux-detail-cast\s*\{[^}]*order:\s*2/);
  assert.match(mobileStyles, /\.lux-detail-nfo\s*\{[^}]*order:\s*3/);
  assert.match(mobileStyles, /\.lux-detail-copy\s*>\s*\.lux-hero-actions\s*>\s*\.lux-media-actions:not\(\.lux-detail-inline-menu\)\s*\{[^}]*display:\s*none/);
  assert.match(stylesheet, /@media \(max-width: 560px\) \{\s*html\[data-lux-theme="light"\] \.lux-detail-poster\s*\{[^}]*border:\s*0[^}]*box-shadow:\s*none/);
});

test("mobile detail actions stack a full-width play CTA above a flexible balanced icon row", () => {
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const actionRule = mobileStyles.match(/\.lux-detail-copy\s*>\s*\.lux-hero-actions\s*\{([^}]*)\}/)?.[1] ?? "";
  const primaryRule = mobileStyles.match(/\.lux-detail-copy\s*>\s*\.lux-hero-actions\s*>\s*\.lux-button-primary\s*\{([^}]*)\}/)?.[1] ?? "";
  const hierarchyRule = mobileStyles.match(/\.lux-detail-hierarchy\s*>\s*\.lux-series-children,\s*\.lux-detail-hierarchy\s*>\s*\.lux-season-episodes,\s*\.lux-detail-hierarchy\s*>\s*\.lux-episode-rail\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(actionRule, /display:\s*flex/);
  assert.match(actionRule, /flex-wrap:\s*wrap/);
  assert.match(actionRule, /justify-content:\s*center/);
  assert.doesNotMatch(actionRule, /repeat\(4,/);
  assert.match(actionRule, /column-gap:\s*8px/);
  assert.match(actionRule, /row-gap:\s*14px/);
  assert.match(primaryRule, /flex:\s*1\s+0\s+100%/);
  assert.match(primaryRule, /width:\s*100%/);
  assert.match(primaryRule, /border-radius:\s*999px/);
  assert.match(hierarchyRule, /margin-top:\s*0/);
  assert.match(hierarchyRule, /padding-top:\s*0/);
});

test("mobile detail actions fit a compact more action beside favorite and watched", () => {
  const source = readdirSync(new URL("../src/features/detail/", import.meta.url))
    .filter((name) => /^MediaDetail.*\.tsx$|^MediaEpisodesSection\.tsx$/.test(name))
    .map((name) => readFileSync(new URL(`../src/features/detail/${name}`, import.meta.url), "utf8")).join("\n");
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const actionRule = mobileStyles.match(/\.lux-detail-copy\s*>\s*\.lux-hero-actions\s*\{([^}]*)\}/)?.[1] ?? "";
  const inlineMenuRule = mobileStyles.match(/\.lux-detail-inline-menu\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(source, /className="lux-detail-inline-menu"/);
  assert.match(source, /showLabel/);
  assert.match(actionRule, /display:\s*flex/);
  assert.match(actionRule, /column-gap:\s*8px/);
  assert.match(inlineMenuRule, /display:\s*flex/);
});

test("light-theme mobile detail brand switches to dark text when no poster artwork is present", () => {
  const stylesheet = allStyles;
  assert.match(
    stylesheet,
    /html\[data-lux-theme="light"\]\s+\.lux-detail-page:not\(:has\(\.lux-detail-poster img\)\)\s+\.lux-detail-mobile-brand\s*\{[^}]*color:\s*var\(--lux-text\)[^}]*text-shadow:\s*none/,
  );
});

test("mobile detail lower sections use tighter vertical spacing", () => {
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const castRule = mobileStyles.match(/\.lux-media-cast\s*\{([^}]*)\}/)?.[1] ?? "";
  const nfoRule = mobileStyles.match(/\.lux-media-nfo\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(castRule, /margin-top:\s*32px/);
  assert.match(castRule, /padding-top:\s*12px/);
  assert.match(nfoRule, /margin-top:\s*32px/);
  assert.match(nfoRule, /padding-top:\s*12px/);
});

test("mobile detail lower sections reuse the page gutter", () => {
  const stylesheet = allStyles;
  const mobileStyles = mediaStyles("@media (max-width: 560px)");
  const sectionRule = mobileStyles.match(/\.lux-detail-sections\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(sectionRule, /width:\s*92%/);
  assert.match(sectionRule, /margin-inline:\s*auto/);
});

test("detail section headings share the same editorial type scale", () => {
  const stylesheet = allStyles;
  const headingRule = stylesheet.match(/\.lux-detail-page \.lux-media-cast-heading h2,\s*\.lux-detail-page \.lux-media-stills-heading h2,\s*\.lux-detail-page \.lux-section-heading h2,\s*\.lux-detail-page \.lux-media-nfo-heading h2,\s*\.lux-detail-page \.lux-media-nfo-media-heading h3\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.ok(headingRule, "cast, stills, detail sections, more information, and media file headings share one rule");
  assert.match(headingRule, /font-size:\s*1\.25rem/);
  assert.match(headingRule, /font-weight:\s*700/);
  assert.match(headingRule, /letter-spacing:\s*-\.025em/);
});

test("detail backdrop uses a feathered viewport band fading seamlessly into the tinted canvas", () => {
  const hero = readFileSync(new URL("../src/features/detail/MediaDetailHero.tsx", import.meta.url), "utf8");
  const backdropRule = allStyles.match(/\.lux-detail-backdrop\s*\{([^}]*)\}/)?.[1] ?? "";
  const frameRule = allStyles.match(/\.lux-detail-backdrop-frame\s*\{([^}]*)\}/)?.[1] ?? "";
  const overlayRule = allStyles.match(/\.lux-detail-overlay\s*\{([^}]*)\}/)?.[1] ?? "";

  assert.match(hero, /className="lux-detail-backdrop-frame"/);
  assert.match(frameRule, /top:\s*0/);
  assert.match(frameRule, /height:\s*clamp\(420px,\s*52vh,\s*520px\)/);
  assert.match(frameRule, /mask-image:\s*linear-gradient\(to top,/);
  assert.match(backdropRule, /width:\s*100%/);
  assert.match(backdropRule, /height:\s*100%/);
  assert.match(backdropRule, /object-fit:\s*cover/);
  assert.match(overlayRule, /inset:\s*0/);
  assert.match(overlayRule, /var\(--lux-hero-tint-top,\s*#000000\)/);
});
