import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { stylesheet as allStyles } from "./style-source.mjs";

const stylesheet = allStyles;

function lightThemeRule(selector: string) {
  const escapedSelector = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const rules = [...stylesheet.matchAll(
    new RegExp(`html\\[data-lux-theme="light"\\] ${escapedSelector}(?:\\s*,[^{}]+)?\\s*\\{([^}]*)\\}`, "g"),
  )];
  return rules.at(-1)?.[1] ?? "";
}

function lightThemeRootRule() {
  const rules = [...stylesheet.matchAll(/html\[data-lux-theme="light"\]\s*\{([^}]*)\}/g)];
  return rules.at(-1)?.[1] ?? "";
}

function cssRule(selector: string) {
  const escapedSelector = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  return stylesheet.match(new RegExp(`(?:^|\\n)${escapedSelector}\\s*\\{([^}]*)\\}`))?.[1] ?? "";
}

function contrastRatio(foreground: string, background: string) {
  const luminance = (color: string) => {
    const channels = color.match(/[\da-f]{2}/gi)?.map((channel) => parseInt(channel, 16) / 255) ?? [];
    const [red = 0, green = 0, blue = 0] = channels.map((channel) =>
      channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4,
    );
    return 0.2126 * red + 0.7152 * green + 0.0722 * blue;
  };
  const values = [luminance(foreground), luminance(background)].sort((left, right) => right - left);
  return (values[0] + 0.05) / (values[1] + 0.05);
}

function lightStatusColor(name: string) {
  return lightThemeRootRule().match(new RegExp(`${name}:\\s*(#[\\da-f]{6})`, "i"))?.[1] ?? "";
}

// Composite the rule's translucent badge background over the light detail
// surface so contrast is measured on the color the user actually sees.
function composedBadgeBackground(rule: string) {
  const surface = [0xf4, 0xf3, 0xf1];
  const match = rule.match(/background:\s*rgba\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*([\d.]+)\s*\)/);
  if (!match) return "#f4f3f1";
  const alpha = Number(match[4]);
  const tint = [match[1], match[2], match[3]].map(Number);
  const composed = tint.map((channel, index) => Math.round(channel * alpha + surface[index] * (1 - alpha)));
  return `#${composed.map((channel) => channel.toString(16).padStart(2, "0")).join("")}`;
}

describe("light theme contrast", () => {
  it("keeps home content text readable on the light tinted background", () => {
    expect(lightThemeRootRule()).toContain("--lux-hero-tint-top: #ffffff");
    expect(lightThemeRootRule()).toContain("--lux-bg: #ffffff");
    expect(lightThemeRule(".lux-home-content")).toContain("background: transparent");
    expect(lightThemeRule(".lux-section-heading h2")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-library-card strong")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-media-copy strong")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-empty-card")).toContain("color: var(--lux-muted)");
  });

  it("uses a light tinted hero stage and readable dark hero copy without fog walls", () => {
    expect(lightThemeRule(".lux-hero-overlay")).toContain("background: transparent");
    expect(lightThemeRule(".lux-hero-overlay")).not.toContain("rgba(0,0,0");
    expect(lightThemeRule(".lux-hero-title")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-hero-copy p")).toContain("color: var(--lux-muted)");
    expect(lightThemeRule(".lux-header::before")).toBe("");
  });

  it("uses light surfaces and dark text throughout the admin dashboard", () => {
    expect(lightThemeRule(".lux-admin-sidebar")).toContain("background:");
    expect(lightThemeRule(".lux-admin-page-heading h1")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-admin-panel")).toContain("background:");
    expect(lightThemeRule(".lux-admin-panel-heading h2")).toContain("color: var(--lux-text)");
  });

  it("keeps auxiliary admin states readable in light mode", () => {
    expect(lightThemeRule(".lux-admin-empty h2")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-admin-plugin-content h2")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-admin-plugin-icon")).toContain("color: var(--lux-text)");
  });

  it("keeps the sidebar and mobile liquid-glass tabbar readable in light mode", () => {
    expect(lightThemeRule(".lux-sidebar")).toContain("background: var(--lux-sidebar-bg)");
    expect(lightThemeRule(".lux-nav-link")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-nav-link:hover")).toContain("background: rgba(28,28,34");
    expect(lightThemeRule(".lux-mobile-tabbar-pill")).toContain("background: var(--lux-glass-surface-strong)");
    expect(lightThemeRule(".lux-mobile-tab")).toContain("color: var(--lux-muted)");
    expect(lightThemeRule(".lux-mobile-tab.is-active")).toContain("color: var(--lux-text)");
  });

  it("keeps light-theme header controls readable on editorial and immersive surfaces", () => {
    expect(lightThemeRule(".lux-icon-button")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-icon-button:hover")).toContain("background: rgba(28,28,34");
    expect(lightThemeRule(".lux-app.is-immersive-route .lux-header:not(.is-scrolled) .lux-icon-button")).toContain("color: #ffffff");
    expect(lightThemeRule(".lux-app.is-immersive-route .lux-header:not(.is-scrolled) .lux-icon-button")).toContain("background: rgba(14,14,18");
  });

  it("keeps portaled media action menus readable in light mode", () => {
    expect(lightThemeRule(".lux-media-action-menu")).toContain("background: var(--lux-glass-surface-strong)");
    expect(lightThemeRule(".lux-media-action-menu")).toContain("border-color: var(--lux-glass-border)");
    expect(lightThemeRule(".lux-media-action-menu-heading strong")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-media-action-menu-heading > span")).toContain("background: var(--lux-bg-pill)");
    expect(lightThemeRule(".lux-media-action svg")).toContain("color: var(--lux-muted)");
    expect(lightThemeRule(".lux-media-action:hover")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-media-action:focus-visible")).toContain("background: var(--lux-surface-hover)");
  });

  it("uses frosted floating mobile detail header controls without a dark fog mask", () => {
    const mask = lightThemeRule(".lux-detail-mobile-header::before");
    expect(mask).toContain("display: none");
    expect(mask).not.toContain("rgba(5,5,6");
    expect(mask).not.toContain("rgba(0,0,0");
    expect(lightThemeRule(".lux-detail-mobile-brand")).toContain("text-shadow:");
    expect(lightThemeRule(".lux-detail-mobile-back")).toContain("color: #fff");
    expect(lightThemeRule(".lux-detail-mobile-back")).toContain("background: rgba(14,14,18");
    expect(lightThemeRule(".lux-detail-mobile-header .lux-media-actions-trigger")).toContain("color: #fff");
    expect(lightThemeRule(".lux-detail-mobile-header .lux-media-actions-trigger")).toContain("background: rgba(14,14,18");
  });

  it("uses light surfaces and readable controls in media editor dialogs", () => {
    expect(lightThemeRule(".lux-media-editor")).toContain("background: rgba(255,255,255");
    expect(lightThemeRule(".lux-dialog")).toContain("background: rgba(255, 255, 255");
    expect(lightThemeRule(".lux-media-editor-header h2")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-media-editor-close:hover")).toContain("color: var(--lux-text)");
    expect(lightThemeRule('.lux-metadata-field input:not([type="checkbox"]):not([type="radio"])')).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-image-type-tabs button:hover")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-image-result:hover")).toContain("color: var(--lux-text)");
  });

  it("keeps mobile detail actions readable on light surfaces", () => {
    expect(lightThemeRule(".lux-detail-copy > .lux-hero-actions > .lux-detail-action-control")).toContain("background: transparent");
    expect(lightThemeRule(".lux-detail-copy > .lux-hero-actions > .lux-detail-action-control:hover")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-detail-action-icon")).toContain("background: rgba(28,28,34,.04)");
    expect(lightThemeRule(".lux-detail-copy > .lux-hero-actions > .lux-detail-watched-status.is-played")).toContain("color: var(--lux-status-success)");
    expect(lightThemeRule(".lux-detail-inline-menu .lux-media-actions-trigger:hover")).toContain("color: var(--lux-text)");
  });

  it("uses dark text for failed page state headings", () => {
    expect(lightThemeRule(".lux-state-screen h1")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-page-state h1")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-admin-page-state h1")).toContain("color: var(--lux-text)");
  });

  it("uses contrast-safe colors for feedback and task statuses", () => {
    for (const token of ["--lux-status-danger", "--lux-status-success", "--lux-status-warning", "--lux-status-active", "--lux-status-info"]) {
      const color = lightStatusColor(token);
      expect(color, `${token} should be defined in the light theme`).toMatch(/^#[\da-f]{6}$/i);
      expect(contrastRatio(color, "#ffffff"), `${token} should meet 4.5:1 on pure white editorial canvas`).toBeGreaterThanOrEqual(4.5);
      expect(contrastRatio(color, "#f2f2f7"), `${token} should meet 4.5:1 on grouped light surface`).toBeGreaterThanOrEqual(4.5);
    }
    expect(lightThemeRule(".lux-error-copy")).toContain("color: var(--lux-status-danger)");
    expect(lightThemeRule(".lux-success-copy")).toContain("color: var(--lux-status-success)");
    expect(lightThemeRule(".lux-account-notice")).toContain("color: var(--lux-status-warning)");
    expect(lightThemeRule(".lux-operations-log-level")).toContain("color: var(--lux-status-success)");
    expect(lightThemeRule(".lux-operations-log-row.is-warn .lux-operations-log-level")).toContain("color: var(--lux-status-warning)");
    expect(lightThemeRule(".lux-operations-log-row.is-error .lux-operations-log-level")).toContain("color: var(--lux-status-danger)");
    expect(lightThemeRule(".status-running")).toContain("color: var(--lux-status-active)");
    expect(lightThemeRule(".status-queued")).toContain("color: var(--lux-status-active)");
    expect(lightThemeRule(".status-completed")).toContain("color: var(--lux-status-success)");
    expect(lightThemeRule(".status-completed-with-issues")).toContain("color: var(--lux-status-warning)");
    expect(lightThemeRule(".status-failed")).toContain("color: var(--lux-status-danger)");
    expect(lightThemeRule(".status-cancelled")).toContain("color: var(--lux-muted)");
    expect(lightThemeRule(".status-cancelled")).toContain("background: rgba(28,28,34,.07)");
    expect(lightThemeRule(".lux-user-badge.is-ok")).toContain("color: var(--lux-status-success)");
    expect(lightThemeRule(".lux-user-badge.is-warn")).toContain("color: var(--lux-status-warning)");
    expect(lightThemeRule(".lux-notification-result")).toContain("color: var(--lux-status-success)");
    expect(lightThemeRule(".lux-job-icon.is-active")).toContain("color: var(--lux-status-active)");
  });

  it("keeps dialog copy, plugin controls, and admin statuses theme-aware", () => {
    expect(cssRule(":root")).toContain("--lux-status-success: #30d158");
    expect(cssRule(":root")).toContain("--lux-status-danger: #ff6961");
    expect(cssRule(":root")).toContain("--lux-danger: var(--lux-status-danger)");
    expect(cssRule(":root")).toContain("--lux-success: var(--lux-status-success)");

    expect(cssRule(".lux-delete-dialog-body p")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-button-danger")).toContain("background: #c9342c");
    expect(contrastRatio("#ffffff", "#c9342c")).toBeGreaterThanOrEqual(4.5);
    expect(stylesheet).not.toContain("#a13d53");
    expect(cssRule(".lux-subtitle-option:hover")).toContain("color: var(--lux-text)");
    expect(cssRule(".lux-subtitle-option.is-active")).toContain("color: var(--lux-text)");
    expect(cssRule('.lux-subtitle-form input[type="text"], .lux-subtitle-form input:not([type])')).toContain(
      "color: var(--lux-text)",
    );
    expect(cssRule('.lux-subtitle-form input[type="text"], .lux-subtitle-form input:not([type])')).toContain(
      "background: var(--lux-bg-pill)",
    );

    expect(cssRule(".lux-admin-plugin-toggle strong")).toContain("color: var(--lux-text)");
    expect(cssRule(".lux-admin-plugin-image-field")).toContain("background: color-mix(in srgb, var(--lux-text)");
    expect(cssRule(".lux-admin-plugin-dialog-form .lux-admin-plugin-toggle")).toContain(
      "background: color-mix(in srgb, var(--lux-text)",
    );
    expect(stylesheet).toMatch(
      /\.lux-admin-plugin-install-status:focus-visible,[\s\S]*?\.lux-admin-plugin-dialog-close:focus-visible \{\s*outline: 2px solid var\(--lux-focus-ring\);/,
    );

    expect(cssRule(".lux-admin-transcoding-state.is-ok")).toContain("color: var(--lux-status-success)");
    expect(cssRule(".lux-admin-transcoding-state.is-error")).toContain("color: var(--lux-status-danger)");
    expect(cssRule(".lux-tc-session-state.is-finished")).toContain("color: var(--lux-status-warning)");
    expect(cssRule(".lux-tc-history-main .lux-tc-history-reason")).toContain("color: var(--lux-status-danger)");
    expect(cssRule(".lux-tc-outcome.is-ok")).toContain("color: var(--lux-status-success)");
    expect(cssRule(".lux-tc-outcome.is-error")).toContain("color: var(--lux-status-danger)");
    expect(cssRule(".lux-now-playing-kv-value.is-direct")).toContain("color: var(--lux-status-success)");
    expect(cssRule(".lux-now-playing-kv-value.is-transcode")).toContain("color: var(--lux-status-warning)");
    expect(cssRule(".lux-now-playing-kv-value.is-source")).toContain("color: var(--lux-status-info)");
    expect(cssRule(".lux-danger-icon")).toContain("color: var(--lux-status-danger)");
  });

  it("uses semantic colors for user batch results without inline overrides", () => {
    expect(cssRule(".lux-users-selection-results li.is-success")).toContain("color: var(--lux-success)");
    expect(cssRule(".lux-users-selection-results li.is-failure")).toContain("color: var(--lux-danger)");
    expect(cssRule('.lux-users-card-body [role="status"] li.is-success')).toContain("color: var(--lux-success)");
    expect(cssRule('.lux-users-card-body [role="status"] li.is-failure')).toContain("color: var(--lux-danger)");

    const usersPage = readFileSync(new URL("../src/features/admin/AdminUsersPage.tsx", import.meta.url), "utf8");
    expect(usersPage).not.toContain('style={{ color: result.success ? "#9bdcb3"');
    expect(usersPage).not.toContain("var(--lux-danger, #ee9eaa)");
  });

  it("uses light gradients with preserved shimmer sizing for loading skeletons", () => {
    const skeleton = lightThemeRule(".lux-skeleton-block");
    expect(skeleton).toContain("background: linear-gradient(");
    expect(skeleton).toContain("background-size: 200% 100%");
    expect(skeleton).not.toContain("#101014");
    expect(lightThemeRule(".lux-skeleton-row")).toContain("background: linear-gradient(");
    expect(lightThemeRule(".lux-skeleton-row")).toContain("background-size: 200% 100%");
    expect(lightThemeRule(".lux-skeleton-line")).toContain("background: linear-gradient(");
    expect(lightThemeRule(".lux-library-page-skeleton-card")).toContain("background: linear-gradient(");
    expect(lightThemeRule(".lux-library-page-skeleton-card")).toContain("background-size: 200% 100%");
    expect(lightThemeRule(".lux-library-page-skeleton-card")).not.toContain("#101014");
  });

  it("provides global fallbacks for page-scoped tokens and excludes checkboxes/radios from light setting-field inputs", () => {
    expect(cssRule(".lux-setting-divider")).toContain("var(--lux-settings-line, var(--lux-hairline))");
    expect(cssRule(".lux-library-advanced-panel")).toContain("var(--lux-library-muted, var(--lux-muted))");
    expect(lightThemeRule('.lux-setting-field input:not([type="checkbox"]):not([type="radio"])')).toContain("background: rgba(28,28,34,.035)");
    expect(stylesheet).not.toMatch(/html\[data-lux-theme="light"\] \.lux-setting-field input(?::focus)?\s*[,{]/);
  });

  it("uses light surfaces for missing media and library covers", () => {
    expect(lightThemeRule(".lux-media-placeholder")).toContain("color: var(--lux-muted)");
    expect(lightThemeRule(".lux-media-placeholder")).toContain("linear-gradient(");
    expect(lightThemeRule(".lux-media-placeholder")).not.toContain("#27272c");
    expect(lightThemeRule(".lux-admin-library-cover-placeholder")).toContain("color: var(--lux-subtle)");
    expect(lightThemeRule(".lux-admin-library-cover-placeholder")).toContain("linear-gradient(");
    expect(lightThemeRule(".lux-admin-library-cover-placeholder")).not.toContain("#27272c");
  });

  it("uses dark focus rings on light surfaces while retaining the player ring", () => {
    expect(cssRule(":root")).toContain("--lux-focus-ring: #fff");
    expect(lightThemeRootRule()).toContain("--lux-focus-ring: #1d1d1f");
    expect(cssRule(":focus-visible")).toContain("outline: 2px solid var(--lux-focus-ring)");
    expect(lightThemeRule(".lux-library-strategy-toggle input:focus-visible + span + i")).toContain("outline: 2px solid var(--lux-focus-ring)");
    expect(lightThemeRule(".lux-thumbnail-scraping-mode input:focus-visible + span")).toContain("outline: 2px solid var(--lux-focus-ring)");
    expect(stylesheet).toContain(".lux-player-center-control:focus-visible { outline: 3px solid rgba(255,255,255,.78)");
  });

  it("keeps the plugin configuration dialog readable in light mode", () => {
    expect(lightThemeRule(".lux-admin-plugin-dialog")).toContain("background: var(--lux-glass-surface-strong)");
    expect(lightThemeRule(".lux-admin-plugin-dialog-heading h2")).toContain("color: var(--lux-text)");
    expect(lightThemeRule('.lux-admin-plugin-dialog-form input:not([type="checkbox"]):not([type="radio"])')).toContain("color: var(--lux-text)");
    expect(lightThemeRule('.lux-admin-plugin-dialog-form input:not([type="checkbox"]):not([type="radio"])')).toContain("background: var(--lux-input-bg)");
  });

  it("keeps the media detail page light and readable", () => {
    expect(lightThemeRule(".lux-detail-page")).toContain("background: var(--lux-bg)");
    expect(lightThemeRule(".lux-detail-tint-bg")).toContain("var(--lux-hero-tint-top, #ffffff)");
    expect(lightThemeRule(".lux-detail-overlay")).toContain("var(--lux-hero-tint-top, #ffffff)");
    expect(lightThemeRule(".lux-detail-overlay")).not.toContain("rgba(5,5,6");
    expect(lightThemeRule(".lux-detail-copy h1")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-detail-overview")).toContain("color: var(--lux-muted)");
  });

  it("keeps detail versions and media cards readable in light mode", () => {
    expect(lightThemeRule(".lux-select-trigger")).toContain("background: var(--lux-bg-pill)");
    expect(lightThemeRule('.lux-select-option[aria-selected="true"]')).toContain("color: var(--lux-accent)");
    expect(lightThemeRule(".lux-media-info-row")).toContain("background: rgba(255,255,255");
    expect(lightThemeRule(".lux-media-info-row > strong")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-media-file-facts")).toContain("background: var(--lux-bg-pill)");
    expect(lightThemeRule(".lux-media-stream-card")).toContain("background: var(--lux-bg-pill)");
    expect(lightThemeRule(".lux-media-stream-heading h3")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-season-tab.is-active")).toContain("color: var(--lux-accent-foreground)");
    expect(lightThemeRule(".lux-episode-link")).toContain("background: var(--lux-bg-pill)");
  });

  it("keeps detail metadata and technical source readable in light mode", () => {
    expect(lightThemeRule(".lux-media-nfo-media-heading h3")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-media-nfo-rating-val strong")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-media-nfo-grid .lux-media-nfo-row")).toContain("background: transparent");
    expect(lightThemeRule(".lux-badge-accent")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-media-nfo-collection-card")).toContain("background: var(--lux-glass-surface)");
    expect(lightThemeRule(".lux-media-nfo-collection-card .lux-collection-name")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-media-nfo-provider-badge strong")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-media-address-value")).toContain("color: var(--lux-text)");
    expect(lightThemeRule(".lux-media-file-facts #fact-container")).toContain("color: var(--lux-muted)");
    expect(lightThemeRule(".lux-media-stream-badges span.is-default")).toContain("color: var(--lux-muted)");
  });

  it("keeps the detail source badges colored in light mode", () => {
    const variants = [
      ".lux-detail-badge.is-4k",
      ".lux-detail-badge.is-1080p",
      ".lux-detail-badge.is-hdr",
      ".lux-detail-badge.is-audio",
    ];
    const colors = new Set<string>();

    for (const variant of variants) {
      const rule = lightThemeRule(variant);
      expect(rule, `${variant} needs a light-theme color rule`).toContain("color:");
      const color = rule.match(/(?:^|;)\s*color:\s*(#[\da-f]{6})/i)?.[1] ?? "";
      expect(color, `${variant} should keep its own hue in light mode`).toMatch(/^#[\da-f]{6}$/i);
      expect(
        color.toLowerCase(),
        `${variant} must not fall back to the neutral light pill color`,
      ).not.toBe("#18181b");
      expect(
        contrastRatio(color, composedBadgeBackground(rule)),
        `${variant} should meet 4.5:1 on its tinted light badge background`,
      ).toBeGreaterThanOrEqual(4.5);
      colors.add(color.toLowerCase());
    }

    expect(colors.size, "each badge variant should use a distinct hue").toBe(variants.length);
  });

  it("scopes light-theme badge pill surfaces to their usage families", () => {
    // A bare `html[data-lux-theme="light"] .lux-badge-pill` rule (0,2,1) outranks
    // every `.lux-badge-pill` modifier and the `:hover` state, so it silently
    // swallows variant colors and kills hover feedback. Each family keeps its own
    // light surface instead.
    expect(stylesheet).not.toMatch(/html\[data-lux-theme="light"\] \.lux-badge-pill\s*(?:,|\{)/);

    const families = [
      ".lux-detail-badge",
      ".lux-media-nfo-studios .lux-badge-pill",
      ".lux-media-nfo-links-list .lux-badge-pill",
      ".lux-media-nfo-provider-badge",
    ];
    for (const family of families) {
      expect(lightThemeRule(family), `${family} needs its own light pill surface`).toMatch(
        /background:\s*(?:var\(--lux-glass-surface\)|rgba\(28,28,34)/,
      );
    }
  });

  it("defines dual-canvas tokens and contrast-safe podcast accent pairs in dark and light modes", () => {
    const darkRoot = cssRule(":root");
    const lightRoot = lightThemeRootRule();

    for (const token of [
      "--lux-canvas-editorial",
      "--lux-canvas-grouped",
      "--lux-canvas-card",
      "--lux-sidebar-bg",
      "--lux-glass-surface",
      "--lux-hairline",
      "--lux-podcast-accent",
    ]) {
      expect(darkRoot, `${token} should exist in :root`).toContain(token);
      expect(lightRoot, `${token} should exist in light theme`).toContain(token);
    }

    const darkPodcast = darkRoot.match(/--lux-podcast-accent:\s*(#[\da-f]{6})/i)?.[1] ?? "";
    const darkPodcastFg = darkRoot.match(/--lux-podcast-foreground:\s*(#[\da-f]{6})/i)?.[1] ?? "";
    const lightPodcast = lightRoot.match(/--lux-podcast-accent:\s*(#[\da-f]{6})/i)?.[1] ?? "";

    expect(contrastRatio(darkPodcast, "#050506")).toBeGreaterThanOrEqual(4.5);
    expect(contrastRatio(darkPodcastFg, darkPodcast)).toBeGreaterThanOrEqual(4.5);
    expect(contrastRatio(lightPodcast, "#ffffff")).toBeGreaterThanOrEqual(4.5);
    expect(contrastRatio(lightPodcast, "#f4f3f1")).toBeGreaterThanOrEqual(4.5);
    expect(contrastRatio(lightPodcast, "#f2f2f7")).toBeGreaterThanOrEqual(4.5);
    expect(contrastRatio("#ffffff", lightPodcast)).toBeGreaterThanOrEqual(4.5);
  });

  it("maintains >= 4.5:1 contrast for avatar initial monograms across dark and light accent presets", () => {
    const darkRoot = cssRule(":root");
    const lightRoot = lightThemeRootRule();

    const mixSrgb = (hexA: string, weightA: number, hexB: string) => {
      const parse = (hex: string) => hex.match(/[\da-f]{2}/gi)!.map((c) => parseInt(c, 16));
      const a = parse(hexA);
      const b = parse(hexB);
      const w = weightA / 100;
      const mixed = a.map((channel, i) => Math.round(channel * w + b[i] * (1 - w)));
      return `#${mixed.map((channel) => channel.toString(16).padStart(2, "0")).join("")}`;
    };

    const parseMix = (rootRule: string, token: string) => {
      const match = rootRule.match(
        new RegExp(`${token}:\\s*color-mix\\(in srgb,\\s*var\\(--lux-accent\\)\\s*(\\d+)%,\\s*(#[\\da-f]{6})\\)`, "i"),
      );
      expect(match, `${token} should define an sRGB color-mix`).not.toBeNull();
      return { percent: Number(match![1]), base: match![2] };
    };

    const darkFg = darkRoot.match(/--lux-avatar-fg:\s*(#[\da-f]{6})/i)?.[1] ?? "";
    const lightFg = lightRoot.match(/--lux-avatar-fg:\s*(#[\da-f]{6})/i)?.[1] ?? "";
    expect(darkFg).toMatch(/^#[\da-f]{6}$/i);
    expect(lightFg).toMatch(/^#[\da-f]{6}$/i);

    const darkStart = parseMix(darkRoot, "--lux-avatar-bg-start");
    const darkEnd = parseMix(darkRoot, "--lux-avatar-bg-end");
    const lightStart = parseMix(lightRoot, "--lux-avatar-bg-start");
    const lightEnd = parseMix(lightRoot, "--lux-avatar-bg-end");

    const darkSilver = darkRoot.match(/--lux-silver-accent:\s*(#[\da-f]{6})/i)?.[1] ?? "";
    const lightSilver = lightRoot.match(/--lux-silver-accent:\s*(#[\da-f]{6})/i)?.[1] ?? "";
    const sharedAccents = ["#d247bf", "#4f8cff", "#d99a47", "#54c59b"];

    for (const accent of [darkSilver, "#bf5af2", ...sharedAccents]) {
      expect(contrastRatio(darkFg, mixSrgb(accent, darkStart.percent, darkStart.base))).toBeGreaterThanOrEqual(4.5);
      expect(contrastRatio(darkFg, mixSrgb(accent, darkEnd.percent, darkEnd.base))).toBeGreaterThanOrEqual(4.5);
    }
    for (const accent of [lightSilver, "#872ec4", ...sharedAccents]) {
      expect(contrastRatio(lightFg, mixSrgb(accent, lightStart.percent, lightStart.base))).toBeGreaterThanOrEqual(4.5);
      expect(contrastRatio(lightFg, mixSrgb(accent, lightEnd.percent, lightEnd.base))).toBeGreaterThanOrEqual(4.5);
    }

    for (const selector of [".lux-avatar", ".lux-sidebar-user-avatar", ".lux-account-avatar", ".lux-account-page .lux-settings-avatar"]) {
      const rule = cssRule(selector);
      expect(rule, `${selector} should use --lux-avatar-fg`).toContain("color: var(--lux-avatar-fg)");
      expect(rule, `${selector} should use --lux-avatar-bg-start`).toContain("var(--lux-avatar-bg-start)");
      expect(rule, `${selector} should use --lux-avatar-bg-end`).toContain("var(--lux-avatar-bg-end)");
    }
  });
});
