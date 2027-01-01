/* Lux API Directory interactive explorer (CSP script-src 'self' compliant). */
(function () {
  "use strict";

  const catalog = window.LUX_API_CATALOG;
  if (!catalog || !Array.isArray(catalog.endpoints)) return;

  const CAT_LABELS = {
    lux_core: { name: "Lux 原生核心", short: "原生独立", cls: "cat-core" },
    emby: { name: "Emby 兼容层", short: "Emby 兼容", cls: "cat-emby" },
    lux_hex: { name: "云盘与 302 扩展", short: "扩展独立", cls: "cat-hex" },
  };

  const AUTH_LABELS = {
    public: { label: "公开", cls: "auth-public" },
    setup: { label: "初始化", cls: "auth-setup" },
    user: { label: "登录用户", cls: "auth-user" },
    emby: { label: "Emby 令牌", cls: "auth-emby" },
    admin: { label: "管理员", cls: "auth-admin" },
    token: { label: "作用域/回调令牌", cls: "auth-token" },
  };

  const els = {
    catTabs: document.querySelectorAll("[data-api-cat]"),
    methodBtns: document.querySelectorAll("[data-api-method]"),
    authSelect: document.getElementById("apiAuthFilter"),
    searchInput: document.getElementById("apiSearchInput"),
    clearBtn: document.getElementById("apiSearchClear"),
    toggleAllBtn: document.getElementById("apiToggleAll"),
    statsLine: document.getElementById("apiFilterStats"),
    sidebarList: document.getElementById("apiGroupNav"),
    groupsContainer: document.getElementById("apiGroupsContainer"),
    emptyState: document.getElementById("apiEmptyState"),
  };

  if (!els.groupsContainer) return;

  const state = {
    cat: "all",
    method: "ALL",
    auth: "all",
    query: "",
  };

  const groupById = new Map();
  for (const g of catalog.groups) {
    groupById.set(g.id, g);
  }
  for (const ep of catalog.endpoints) {
    const g = groupById.get(ep.g);
    ep._hay = (
      ep.p +
      " " +
      ep.d +
      " " +
      ep.m.join(" ") +
      " " +
      (g ? g.title + " " + g.sub : "") +
      (ep.e ? " /emby" : "")
    ).toLowerCase();
  }

  function escapeHtml(str) {
    return String(str)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function matchesCat(ep, cat) {
    if (cat === "all") return true;
    if (cat === "independent") return ep.c === "lux_core" || ep.c === "lux_hex";
    return ep.c === cat;
  }

  function matchesFilter(ep) {
    if (!matchesCat(ep, state.cat)) return false;
    if (state.method !== "ALL" && !ep.m.includes(state.method)) return false;
    if (state.auth !== "all" && ep.a !== state.auth) return false;
    if (state.query) {
      const terms = state.query.split(/\s+/).filter(Boolean);
      for (const t of terms) {
        if (!ep._hay.includes(t)) return false;
      }
    }
    return true;
  }

  function renderMethods(methods) {
    return methods
      .map((m) => `<span class="api-method m-${m.toLowerCase()}">${escapeHtml(m)}</span>`)
      .join("");
  }

  function renderAuth(auth) {
    const info = AUTH_LABELS[auth] || { label: auth, cls: "auth-user" };
    return `<span class="api-auth ${info.cls}">${escapeHtml(info.label)}</span>`;
  }

  function renderCatBadge(catKey) {
    const info = CAT_LABELS[catKey] || { short: catKey, cls: "cat-core" };
    return `<span class="api-cat-pill ${info.cls}">${escapeHtml(info.short)}</span>`;
  }

  function syncToggleAllButton() {
    if (!els.toggleAllBtn) return;
    const allDetails = els.groupsContainer.querySelectorAll("details.api-group");
    const allOpen =
      allDetails.length > 0 && Array.prototype.every.call(allDetails, (d) => d.open);
    els.toggleAllBtn.setAttribute("aria-expanded", allOpen ? "true" : "false");
    els.toggleAllBtn.textContent = allOpen ? "全部折叠" : "全部展开";
  }

  function render() {
    const filtered = catalog.endpoints.filter(matchesFilter);
    const totalOps = filtered.reduce((acc, e) => acc + e.m.length, 0);

    const buckets = new Map();
    for (const ep of filtered) {
      if (!buckets.has(ep.g)) buckets.set(ep.g, []);
      buckets.get(ep.g).push(ep);
    }

    const activeGroups = catalog.groups.filter((g) => buckets.has(g.id));

    if (els.statsLine) {
      els.statsLine.textContent = `当前显示 ${filtered.length} / ${catalog.meta.totalPaths} 个路由路径 · ${totalOps} 个 HTTP 操作 · ${activeGroups.length} 个功能分组`;
    }

    if (els.sidebarList) {
      els.sidebarList.innerHTML = activeGroups
        .map((g) => {
          const count = buckets.get(g.id).length;
          const catInfo = CAT_LABELS[g.cat] || { cls: "cat-core" };
          return `<a class="api-nav-item ${catInfo.cls}" href="#grp-${escapeHtml(g.id)}" data-jump-group="${escapeHtml(g.id)}"><span class="api-nav-title">${escapeHtml(g.title)}</span><span class="api-nav-count">${count}</span></a>`;
        })
        .join("");
    }

    if (activeGroups.length === 0) {
      els.groupsContainer.innerHTML = "";
      if (els.emptyState) els.emptyState.hidden = false;
      syncToggleAllButton();
      return;
    }

    if (els.emptyState) els.emptyState.hidden = true;

    const autoOpenAll = Boolean(state.query) || activeGroups.length <= 4;
    const htmlParts = activeGroups.map((g, idx) => {
      const rows = buckets.get(g.id);
      const groupOps = rows.reduce((acc, r) => acc + r.m.length, 0);
      const openAttr = autoOpenAll || idx < 3 ? " open" : "";
      const deferredClass = idx >= 2 ? " api-group-deferred" : "";
      const captionId = `cap-${g.id}`;

      const trHtml = rows
        .map((ep) => {
          const embyDual = ep.e
            ? '<span class="api-dual-tag" title="同时支持根路径与 /emby 前缀，且大小写不敏感">双前缀 /emby</span>'
            : "";
          return (
            `<tr>` +
            `<th scope="row" class="col-method"><div class="api-methods">${renderMethods(ep.m)}</div></th>` +
            `<td class="col-path"><div class="api-path-cell"><code class="api-path">${escapeHtml(ep.p)}</code>${embyDual}<button class="api-copy-btn" type="button" data-copy-path="${escapeHtml(ep.p)}" aria-label="复制路径 ${escapeHtml(ep.p)}">复制</button></div></td>` +
            `<td class="col-auth">${renderAuth(ep.a)}</td>` +
            `<td class="col-desc">${escapeHtml(ep.d)}</td>` +
            `</tr>`
          );
        })
        .join("");

      return (
        `<details class="api-group${deferredClass}" id="grp-${escapeHtml(g.id)}"${openAttr}>` +
        `<summary class="api-group-summary">` +
        `<span class="api-group-chevron" aria-hidden="true"></span>` +
        `<span class="api-group-heading">` +
        `<span class="api-group-title">${escapeHtml(g.title)}</span>` +
        `<span class="api-group-sub">${escapeHtml(g.sub)}</span>` +
        `</span>` +
        `<span class="api-group-meta">` +
        `${renderCatBadge(g.cat)}` +
        `<span class="api-group-count">${rows.length} 路径 / ${groupOps} 操作</span>` +
        `</span>` +
        `</summary>` +
        `<div class="api-group-body">` +
        `<div class="api-table-wrap" tabindex="0" role="region" aria-labelledby="${escapeHtml(captionId)}">` +
        `<table class="api-table">` +
        `<caption id="${escapeHtml(captionId)}" class="sr-only">${escapeHtml(g.title)} 接口列表</caption>` +
        `<thead><tr><th>方法</th><th>接口路径</th><th>鉴权级别</th><th>功能说明</th></tr></thead>` +
        `<tbody>${trHtml}</tbody>` +
        `</table>` +
        `</div>` +
        `</div>` +
        `</details>`
      );
    });

    els.groupsContainer.innerHTML = htmlParts.join("");
    syncToggleAllButton();
  }

  els.catTabs.forEach((btn) => {
    btn.addEventListener("click", () => {
      state.cat = btn.getAttribute("data-api-cat") || "all";
      els.catTabs.forEach((b) => {
        const active = b === btn;
        b.classList.toggle("is-active", active);
        b.setAttribute("aria-pressed", active ? "true" : "false");
      });
      render();
    });
  });

  els.methodBtns.forEach((btn) => {
    btn.addEventListener("click", () => {
      state.method = btn.getAttribute("data-api-method") || "ALL";
      els.methodBtns.forEach((b) => {
        const active = b === btn;
        b.classList.toggle("is-active", active);
        b.setAttribute("aria-pressed", active ? "true" : "false");
      });
      render();
    });
  });

  if (els.authSelect) {
    els.authSelect.addEventListener("change", () => {
      state.auth = els.authSelect.value || "all";
      render();
    });
  }

  let searchTimer = null;
  if (els.searchInput) {
    els.searchInput.addEventListener("input", () => {
      clearTimeout(searchTimer);
      searchTimer = setTimeout(() => {
        state.query = els.searchInput.value.trim().toLowerCase();
        if (els.clearBtn) els.clearBtn.hidden = !state.query;
        render();
      }, 90);
    });
  }

  if (els.clearBtn) {
    els.clearBtn.addEventListener("click", () => {
      if (els.searchInput) {
        els.searchInput.value = "";
        els.searchInput.focus();
      }
      state.query = "";
      els.clearBtn.hidden = true;
      render();
    });
  }

  if (els.toggleAllBtn) {
    els.toggleAllBtn.addEventListener("click", () => {
      const expand = els.toggleAllBtn.getAttribute("aria-expanded") !== "true";
      els.groupsContainer.querySelectorAll("details.api-group").forEach((d) => {
        d.open = expand;
      });
      syncToggleAllButton();
    });
  }

  els.groupsContainer.addEventListener(
    "toggle",
    (e) => {
      if (e.target && e.target.matches && e.target.matches("details.api-group")) {
        syncToggleAllButton();
      }
    },
    true
  );

  if (els.sidebarList) {
    els.sidebarList.addEventListener("click", (e) => {
      const link = e.target.closest("[data-jump-group]");
      if (!link) return;
      const gid = link.getAttribute("data-jump-group");
      const target = document.getElementById("grp-" + gid);
      if (target && target.tagName === "DETAILS") {
        target.open = true;
        syncToggleAllButton();
      }
    });
  }

  els.groupsContainer.addEventListener("click", (e) => {
    const btn = e.target.closest("[data-copy-path]");
    if (!btn) return;
    const path = btn.getAttribute("data-copy-path") || "";
    if (!path) return;
    const done = () => {
      const prev = btn.textContent;
      btn.textContent = "已复制";
      btn.classList.add("is-copied");
      setTimeout(() => {
        btn.textContent = prev || "复制";
        btn.classList.remove("is-copied");
      }, 1200);
    };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(path).then(done).catch(() => {});
    } else {
      const ta = document.createElement("textarea");
      ta.value = path;
      ta.setAttribute("readonly", "");
      ta.style.position = "fixed";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      ta.select();
      try {
        document.execCommand("copy");
        done();
      } catch (_) {}
      document.body.removeChild(ta);
    }
  });

  const resetBtn = document.getElementById("apiResetFilters");
  if (resetBtn) {
    resetBtn.addEventListener("click", () => {
      state.cat = "all";
      state.method = "ALL";
      state.auth = "all";
      state.query = "";
      if (els.searchInput) els.searchInput.value = "";
      if (els.clearBtn) els.clearBtn.hidden = true;
      if (els.authSelect) els.authSelect.value = "all";
      els.catTabs.forEach((b) => {
        const active = b.getAttribute("data-api-cat") === "all";
        b.classList.toggle("is-active", active);
        b.setAttribute("aria-pressed", active ? "true" : "false");
      });
      els.methodBtns.forEach((b) => {
        const active = b.getAttribute("data-api-method") === "ALL";
        b.classList.toggle("is-active", active);
        b.setAttribute("aria-pressed", active ? "true" : "false");
      });
      render();
    });
  }

  render();
})();
