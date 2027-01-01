/*
 * Lux Plugin UI Kit v1 — theme bridge.
 *
 * Served by the host at `/api/v1/public/plugins/ui-kit/v1.js`. Load it synchronously in <head>
 * (before first paint) next to `/api/v1/public/plugins/ui-kit/v1.css`:
 *
 *   <link rel="stylesheet" href="/api/v1/public/plugins/ui-kit/v1.css">
 *   <script src="/api/v1/public/plugins/ui-kit/v1.js"></script>
 *
 * Resolution order for theme / accent:
 *   1. the embedding Lux page (same-origin parent `<html data-lux-theme data-lux-accent>`),
 *      kept in sync live through a MutationObserver;
 *   2. `?luxTheme=dark|light&luxAccent=<preset>` query parameters;
 *   3. the theme Lux persists in localStorage (`hexgate_theme`);
 *   4. Lux defaults (dark + silver).
 *
 * Exposes `window.LuxUiKit` with `{ version, theme, accent, embedded, autosize, onThemeChange(cb), toast(text, tone) }`.
 * The script never reads or transmits credentials and performs no network requests.
 */
(function () {
  "use strict";

  var THEMES = { dark: true, light: true };
  var ACCENTS = { silver: true, podcast: true, berry: true, ocean: true, amber: true, mint: true };
  var root = document.documentElement;
  var listeners = [];
  var state = { theme: "dark", accent: "silver" };

  function parentRoot() {
    try {
      if (window.parent && window.parent !== window && window.parent.document) {
        return window.parent.document.documentElement;
      }
    } catch (_error) {
      // Cross-origin parent: fall back to query / storage.
    }
    return null;
  }

  function queryValue(name) {
    try {
      return new URLSearchParams(window.location.search).get(name);
    } catch (_error) {
      return null;
    }
  }

  function storedTheme() {
    try {
      return window.localStorage.getItem("hexgate_theme");
    } catch (_error) {
      return null;
    }
  }

  function apply(theme, accent) {
    var nextTheme = THEMES[theme] ? theme : state.theme;
    var nextAccent = ACCENTS[accent] ? accent : state.accent;
    var changed = nextTheme !== state.theme || nextAccent !== state.accent;
    state.theme = nextTheme;
    state.accent = nextAccent;
    root.setAttribute("data-lux-theme", nextTheme);
    root.setAttribute("data-lux-accent", nextAccent);
    root.style.colorScheme = nextTheme;
    if (changed) {
      for (var i = 0; i < listeners.length; i += 1) {
        try {
          listeners[i]({ theme: nextTheme, accent: nextAccent });
        } catch (_error) {
          // Listener errors must not break theme sync.
        }
      }
    }
  }

  var host = parentRoot();
  var frame = null;
  try {
    frame = window.frameElement;
  } catch (_error) {
    frame = null;
  }
  var autosize = Boolean(host && frame && frame.getAttribute("data-lux-autosize") === "true");
  if (host) {
    root.setAttribute("data-lux-embedded", "true");
  }
  if (autosize) {
    root.setAttribute("data-lux-autosize", "true");
  }

  function syncFromHost() {
    if (!host) return;
    apply(host.getAttribute("data-lux-theme") || "dark", host.getAttribute("data-lux-accent") || "silver");
  }

  apply(
    queryValue("luxTheme") || storedTheme() || "dark",
    queryValue("luxAccent") || "silver"
  );
  syncFromHost();

  if (host && typeof MutationObserver === "function") {
    new MutationObserver(syncFromHost).observe(host, {
      attributes: true,
      attributeFilter: ["data-lux-theme", "data-lux-accent"],
    });
  }

  window.addEventListener("message", function (event) {
    if (event.origin !== window.location.origin) return;
    var data = event.data;
    if (data && data.type === "lux:theme") apply(data.theme, data.accent);
  });

  window.addEventListener("storage", function (event) {
    if (!host && event.key === "hexgate_theme" && event.newValue) apply(event.newValue, state.accent);
  });

  // An auto-height embedded frame has no own viewport, so pin toasts to the visible part of it.
  function placeToastRegion(region) {
    if (!autosize || typeof frame.getBoundingClientRect !== "function") return;
    var rect = frame.getBoundingClientRect();
    var hostHeight = window.parent.innerHeight || rect.bottom;
    var visibleBottom = Math.min(rect.bottom, hostHeight) - rect.top;
    var visibleTop = Math.max(0, -rect.top);
    var anchor = Math.max(visibleTop + 72, visibleBottom - 96);
    region.style.position = "absolute";
    region.style.bottom = "auto";
    region.style.top = Math.round(anchor) + "px";
    region.style.transform = "translate(-50%, -100%)";
  }

  function toast(text, tone) {
    if (!document.body) return;
    var region = document.querySelector(".lux-kit-toast-region");
    if (!region) {
      region = document.createElement("div");
      region.className = "lux-kit-toast-region";
      region.setAttribute("role", "status");
      region.setAttribute("aria-live", "polite");
      document.body.appendChild(region);
    }
    var item = document.createElement("div");
    item.className = "lux-kit-toast" + (tone ? " is-" + String(tone).replace(/[^a-z]/g, "") : "");
    item.textContent = String(text == null ? "" : text);
    region.appendChild(item);
    placeToastRegion(region);
    window.setTimeout(function () {
      if (item.parentNode) item.parentNode.removeChild(item);
    }, 3200);
  }

  window.LuxUiKit = {
    version: 1,
    get theme() {
      return state.theme;
    },
    get accent() {
      return state.accent;
    },
    embedded: Boolean(host),
    autosize: autosize,
    onThemeChange: function (callback) {
      if (typeof callback === "function") listeners.push(callback);
    },
    toast: toast,
  };
})();
