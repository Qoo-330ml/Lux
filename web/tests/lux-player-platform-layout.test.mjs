import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { stylesheet as allStyles } from "./style-source.mjs";

const styles = allStyles;

test("LuxPlayer reserves dynamic viewport and safe-area space for mobile controls", () => {
  assert.match(styles, /\.lux-player-page \{[^}]*height: 100dvh/);
  assert.match(styles, /\.lux-player-frame \{[^}]*top: env\(safe-area-inset-top\)/);
  assert.match(styles, /\.lux-player-topbar \{[^}]*top: calc\(24px \+ env\(safe-area-inset-top\)\)/);
  assert.match(styles, /\.lux-player-controls-wrap \{[^}]*bottom: calc\(10px \+ env\(safe-area-inset-bottom\)\)/);
  assert.match(styles, /\.lux-player-settings-drawer \{[^}]*padding: calc\(28px \+ env\(safe-area-inset-top\)\) calc\(22px \+ env\(safe-area-inset-right\)\) calc\(22px \+ env\(safe-area-inset-bottom\)\)/);
});

test("LuxPlayer keeps danmaku out of the title and control safe zones", () => {
  assert.match(
    styles,
    /\.lux-player-danmaku-overlay \{[^}]*inset: clamp\(88px, 12vh, 120px\) 0 clamp\(92px, 18vh, 156px\) 0/,
  );
});

test("LuxPlayer mini progress stays at the edge without taking pointer focus", () => {
  assert.match(styles, /\.lux-player-mini-progress \{[^}]*bottom: calc\(4px \+ env\(safe-area-inset-bottom\)\)/);
  assert.match(styles, /\.lux-player-mini-progress \{[^}]*pointer-events: none/);
});

test("LuxPlayer chapter markers overlay the shared timeline instead of adding a second rail", () => {
  assert.match(styles, /\.lux-player-chapter-rail \{[^}]*position: absolute/);
  assert.match(styles, /\.lux-player-chapter-rail \{[^}]*pointer-events: none/);
});

test("LuxPlayer does not force the keyboard shortcut entry on touch devices", () => {
  assert.match(
    styles,
    /@media \(pointer: coarse\) \{\s*\.lux-player-controls \.lux-player-shortcut-help-btn \{ display: none; \}/,
  );
});

test("LuxPlayer loading and error states center their content across the full viewport", () => {
  const stateRule = styles.match(/\.lux-player-page-loading, \.lux-player-page-error \{([^}]*)\}/)?.[1] ?? "";

  assert.match(stateRule, /display:\s*flex/);
  assert.match(stateRule, /flex-direction:\s*column/);
  assert.match(stateRule, /align-items:\s*center/);
  assert.match(stateRule, /justify-content:\s*center/);
});

test("LuxPlayer isolates dark-stage tokens, keeps blocking layers un-trapped, and scrolls long track popovers", () => {
  assert.match(styles, /\.lux-player-page, \.lux-player-page-error, \.lux-player-page-loading \{[^}]*color-scheme:\s*dark/s);
  const frameRule = styles.match(/\.lux-player-frame \{([^}]*)\}/)?.[1] ?? "";
  assert.doesNotMatch(frameRule, /\bz-index:/);
  const popoverRule = styles.match(/\.lux-player-track-popover \{([^}]*)\}/)?.[1] ?? "";
  assert.match(popoverRule, /overflow-y:\s*auto/);
  assert.match(styles, /\.lux-player-page\.controls-hidden \.lux-player-skip-intro/);
});

test("LuxPlayer stacks top banners with safe-area insets and compacts narrow control bars without duplicate CSS rules", () => {
  const playerCss = readFileSync(new URL("../src/features/player/player.css", import.meta.url), "utf8");
  const noticeCss = readFileSync(
    new URL("../src/features/player/components/player-playback-notice.css", import.meta.url),
    "utf8",
  );

  // Unified non-overlapping vertical banner stack with top + horizontal safe-area insets.
  const stackRule = playerCss.match(/\.lux-player-top-banners \{([^}]*)\}/)?.[1] ?? "";
  assert.match(stackRule, /flex-direction:\s*column/);
  assert.match(stackRule, /safe-area-inset-top/);
  assert.match(stackRule, /safe-area-inset-left/);
  assert.match(stackRule, /safe-area-inset-right/);
  assert.match(noticeCss, /\.lux-player-notice-banner \{[^}]*safe-area-inset-top/);
  assert.match(noticeCss, /\.lux-player-top-banners > \.lux-player-notice-banner \{[^}]*position:\s*static/);

  // Narrow screens compact action buttons and safely right-align the right strip.
  assert.match(playerCss, /@media \(max-width: 720px\) \{[\s\S]*?\.lux-player-action-btn \{[^}]*clamp\(/);
  assert.match(playerCss, /@media \(max-width: 560px\) \{[\s\S]*?\.lux-player-controls-right \{[^}]*safe flex-end/);
  assert.match(playerCss, /@media \(max-width: 560px\) \{[\s\S]*?\.lux-player-action-btn \{[^}]*clamp\(/);

  // Deduplicated base rules in player.css.
  assert.equal((playerCss.match(/\.lux-player-settings-close \{/g) ?? []).length, 1);
  assert.equal((playerCss.match(/\.lux-player-info-action \{/g) ?? []).length, 1);
  assert.equal((playerCss.match(/\.lux-player-info-group \+ \.lux-player-info-group \{/g) ?? []).length, 1);
});
