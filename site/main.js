document.querySelectorAll('.copy').forEach((btn) => {
  btn.addEventListener('click', async () => {
    let target = null;
    if (btn.dataset.copy) {
      target = document.getElementById(btn.dataset.copy);
    } else if (btn.dataset.copyGroup) {
      const group = document.querySelector(`[data-tab-group="${CSS.escape(btn.dataset.copyGroup)}"]`);
      target = group?.querySelector('.wiki-tab-panel.active pre');
    }
    if (!target) return;
    const orig = btn.textContent;
    try {
      await navigator.clipboard.writeText(target.innerText);
      btn.textContent = '已复制';
    } catch {
      btn.textContent = '复制失败';
    }
    setTimeout(() => { btn.textContent = orig; }, 1600);
  });
});

// Wiki tabs (e.g., PostgreSQL vs SQLite compose YAML)
document.querySelectorAll('[data-tab-group]').forEach((group) => {
  const buttons = group.querySelectorAll('.wiki-tab-btn');
  const panels = group.querySelectorAll('.wiki-tab-panel');
  buttons.forEach((btn) => {
    btn.addEventListener('click', () => {
      const targetId = btn.dataset.target;
      buttons.forEach((b) => b.setAttribute('aria-selected', b === btn ? 'true' : 'false'));
      panels.forEach((p) => p.classList.toggle('active', p.id === targetId));
    });
  });
});

// Wiki search & scroll-spy
(() => {
  const searchInput = document.getElementById('wiki-search-input');
  const clearBtn = document.getElementById('wiki-search-clear');
  const metaEl = document.getElementById('wiki-search-meta');
  const emptyEl = document.getElementById('wiki-empty');
  const chapters = Array.from(document.querySelectorAll('.wiki-chapter'));
  const tocLinks = Array.from(document.querySelectorAll('.wiki-toc a[href^="#"]'));
  if (!chapters.length) return;

  const defaultMeta = metaEl ? metaEl.textContent : '';

  if (searchInput) {
    const filter = () => {
      const q = searchInput.value.trim().toLowerCase();
      if (clearBtn) clearBtn.classList.toggle('visible', q.length > 0);
      let visibleCount = 0;
      const visibleIds = new Set();

      chapters.forEach((ch) => {
        const match = !q || ch.textContent.toLowerCase().includes(q);
        ch.classList.toggle('is-hidden', !match);
        if (match) {
          visibleCount += 1;
          visibleIds.add(ch.id);
        }
      });

      tocLinks.forEach((a) => {
        const id = a.getAttribute('href').slice(1);
        a.classList.toggle('is-hidden', q.length > 0 && !visibleIds.has(id));
      });

      if (metaEl) {
        metaEl.textContent = q ? `匹配到 ${visibleCount} / ${chapters.length} 个章节` : defaultMeta;
      }
      if (emptyEl) {
        emptyEl.classList.toggle('visible', visibleCount === 0);
      }
    };

    searchInput.addEventListener('input', filter);
    if (clearBtn) {
      clearBtn.addEventListener('click', () => {
        searchInput.value = '';
        filter();
        searchInput.focus();
      });
    }
  }

  if (tocLinks.length && 'IntersectionObserver' in window) {
    const linkMap = new Map(tocLinks.map((a) => [a.getAttribute('href').slice(1), a]));
    const setActive = (id) => {
      tocLinks.forEach((a) => a.classList.toggle('active', a.getAttribute('href') === `#${id}`));
    };
    const observer = new IntersectionObserver(
      (entries) => {
        const visible = entries
          .filter((e) => e.isIntersecting)
          .sort((a, b) => a.boundingClientRect.top - b.boundingClientRect.top);
        if (visible.length && linkMap.has(visible[0].target.id)) {
          setActive(visible[0].target.id);
        }
      },
      { rootMargin: '-84px 0px -65% 0px', threshold: 0 }
    );
    chapters.forEach((ch) => observer.observe(ch));
  }
})();

// Native <dialog> lightbox with closedby fallback
(() => {
  const dialog = document.getElementById('wiki-lightbox');
  if (!dialog) return;

  const imgEl = document.getElementById('wiki-lb-img');
  const capEl = document.getElementById('wiki-lb-cap');
  const countEl = document.getElementById('wiki-lb-count');
  const prevBtn = document.getElementById('wiki-lb-prev');
  const nextBtn = document.getElementById('wiki-lb-next');
  const closeBtn = document.getElementById('wiki-lb-close');
  const galleryBtn = document.getElementById('wiki-gallery-btn');
  const triggers = Array.from(document.querySelectorAll('.wiki-shot-btn'));
  if (!triggers.length) return;

  let current = 0;

  const render = (index) => {
    current = (index + triggers.length) % triggers.length;
    const btn = triggers[current];
    const img = btn.querySelector('img');
    imgEl.src = img.currentSrc || img.src;
    imgEl.alt = img.alt;
    capEl.textContent = btn.dataset.caption || img.alt;
    countEl.textContent = `${current + 1} / ${triggers.length}`;
  };

  const openAt = (index) => {
    render(index);
    if (!dialog.open) dialog.showModal();
  };

  triggers.forEach((btn, idx) => {
    btn.addEventListener('click', () => openAt(idx));
  });

  if (galleryBtn) {
    galleryBtn.addEventListener('click', () => openAt(0));
  }
  prevBtn?.addEventListener('click', () => render(current - 1));
  nextBtn?.addEventListener('click', () => render(current + 1));
  closeBtn?.addEventListener('click', () => dialog.close());

  dialog.addEventListener('keydown', (e) => {
    if (e.key === 'ArrowLeft') {
      e.preventDefault();
      render(current - 1);
    } else if (e.key === 'ArrowRight') {
      e.preventDefault();
      render(current + 1);
    }
  });

  // Fallback light-dismiss for browsers without <dialog closedby="any"> (e.g. Safari)
  if (!('closedBy' in HTMLDialogElement.prototype)) {
    const outside = (e) => {
      const r = dialog.getBoundingClientRect();
      return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
    };
    let pressedOutside = false;
    dialog.addEventListener('pointerdown', (e) => { pressedOutside = outside(e); });
    dialog.addEventListener('pointerup', (e) => {
      if (pressedOutside && outside(e)) dialog.close();
    });
  }
})();
