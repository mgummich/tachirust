(() => {
  "use strict";

  const state = {
    tab: "library",
    categories: [],
    selectedCat: null,
    sources: [],
    sourceFilters: [],
    filterValues: {},
    browsePage: 1,
    browseHasNext: false,
    currentManga: null,
    currentChapters: [],
    downloadsPaused: false,
    authEnabled: false,
    sseStarted: false,
    libraryReqSeq: 0,
    searchTimer: null,
    reader: {
      chapter: null,
      pages: [],
      pageIndex: 0,
      mode: localStorage.getItem("tr_reader_mode") || "webtoon",
      fit: localStorage.getItem("tr_reader_fit") || "fit-width",
      observer: null,
    },
  };

  const $ = (id) => document.getElementById(id);

  function el(tag, attrs = {}, children = []) {
    const node = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs)) {
      if (v === null || v === undefined) continue;
      if (k === "className") node.className = v;
      else if (k === "text") node.textContent = String(v);
      else if (k.startsWith("on") && typeof v === "function") {
        node.addEventListener(k.slice(2).toLowerCase(), v);
      } else {
        node.setAttribute(k, String(v));
      }
    }
    for (const child of children) {
      if (child === null || child === undefined) continue;
      node.appendChild(typeof child === "string" ? document.createTextNode(child) : child);
    }
    return node;
  }

  function toast(msg) {
    const t = $("toast");
    t.textContent = msg;
    t.classList.remove("hidden");
    clearTimeout(toast._timer);
    toast._timer = setTimeout(() => t.classList.add("hidden"), 3200);
  }

  function buildCoverWrap(imageUrl, title, badgeText, extraImgAttrs = {}) {
    const cover = el("div", { className: "cover-wrap" });
    if (imageUrl) {
      const img = el("img", Object.assign({ src: imageUrl, loading: "lazy", alt: title }, extraImgAttrs));
      img.addEventListener("error", () => img.replaceWith(el("div", { className: "cover-fallback", text: title })));
      cover.appendChild(img);
    } else {
      cover.appendChild(el("div", { className: "cover-fallback", text: title }));
    }
    if (badgeText) {
      cover.appendChild(el("span", { className: "badge-top", text: badgeText }));
    }
    return cover;
  }

  function buildListRow(title, subtitle, trailing, rowAttrs = {}, subtitleAttrs = {}) {
    return el("div", Object.assign({ className: "list-row" }, rowAttrs), [
      el("div", {}, [
        el("div", { className: "row-title", text: title }),
        el("div", Object.assign({ className: "muted", text: subtitle }, subtitleAttrs)),
      ]),
      trailing,
    ]);
  }

  async function api(path, opts = {}) {
    const headers = Object.assign(
      { Accept: "application/json", "X-Requested-With": "TachiRustWebUI" },
      opts.headers || {}
    );
    if (opts.json !== undefined) {
      headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(opts.json);
    }
    const resp = await fetch(path, Object.assign({}, opts, { headers }));
    if (resp.status === 401 && path !== "/api/v1/auth/login") {
      $("login-modal").classList.remove("hidden");
      throw new Error("Authentication required");
    }
    if (resp.status === 204) return null;
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      throw new Error(data.detail || data.title || `HTTP ${resp.status}`);
    }
    return data;
  }

  function switchTab(tab) {
    state.tab = tab;
    document.querySelectorAll(".nav-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.tab === tab);
    });
    for (const name of ["library", "history", "browse", "detail", "downloads", "plugins"]) {
      $(`view-${name}`).classList.toggle("hidden", name !== tab);
    }
    if (tab === "library") loadLibrary({ refreshCats: true });
    if (tab === "history") loadHistory();
    if (tab === "browse") loadSourcesAndBrowse();
    if (tab === "downloads") loadDownloads();
    if (tab === "plugins") loadPluginsTab();
  }

  async function refreshHealth() {
    try {
      const h = await api("/api/v1/health");
      $("health-badge").textContent = `v${h.version} • ${h.registered_sources} sources`;
      $("nav-dl-count").textContent = String(h.queued_downloads);
    } catch {
      $("health-badge").textContent = "Offline";
    }
  }

  // ---------------- LIBRARY ----------------
  function renderCategoryBar() {
    const bar = $("cat-bar");
    bar.replaceChildren();
    const mkChip = (id, label) =>
      el("button", {
        className: `chip ${state.selectedCat === id ? "active" : ""}`,
        type: "button",
        text: label,
        onClick: () => {
          state.selectedCat = id;
          renderCategoryBar();
          loadLibrary();
        },
      });

    bar.appendChild(mkChip(null, "All"));
    for (const c of state.categories) {
      bar.appendChild(mkChip(c.id, `${c.name} (${c.manga_count})`));
    }
    bar.appendChild(mkChip(0, "Uncategorized"));
  }

  async function refreshCategories() {
    state.categories = await api("/api/v1/categories");
    renderCategoryBar();
  }

  async function loadLibrary({ refreshCats = false } = {}) {
    const reqSeq = ++state.libraryReqSeq;
    const params = new URLSearchParams({ in_library: "true" });
    const q = $("lib-search").value.trim();
    if (q) params.set("q", q);
    if (state.selectedCat !== null) params.set("category_id", String(state.selectedCat));
    if ($("lib-unread").checked) params.set("unread_only", "true");
    if ($("lib-downloaded").checked) params.set("downloaded_only", "true");
    if ($("lib-tracked").checked) params.set("tracked_only", "true");
    const st = $("lib-status").value;
    if (st) params.set("status", st);
    const [sortBy, sortDesc] = ($("lib-sort").value || "title:false").split(":");
    params.set("sort_by", sortBy);
    params.set("sort_desc", sortDesc);

    const [mangas] = await Promise.all([
      api(`/api/v1/mangas?${params}`),
      refreshCats || state.categories.length === 0 ? refreshCategories() : Promise.resolve(),
    ]);
    if (reqSeq !== state.libraryReqSeq) return;

    const grid = $("library-grid");
    grid.replaceChildren();
    if (mangas.length === 0) {
      grid.appendChild(el("p", { className: "muted", text: "No library series matched. Browse sources to add manga!" }));
      return;
    }
    for (const m of mangas) {
      const coverUrl = m.cover_url || m.has_custom_cover ? `/api/v1/mangas/${m.id}/cover` : null;
      const badge = m.unread_count > 0 ? `${m.unread_count} unread` : null;
      grid.appendChild(
        el("article", { className: "manga-card", onClick: () => openMangaDetail(m.id) }, [
          buildCoverWrap(coverUrl, m.title, badge),
          el("div", { className: "card-title", text: m.title }),
        ])
      );
    }
  }

  // ---------------- BROWSE ----------------
  const ALL_SOURCES_VALUE = "__all__";

  function buildCatalogCard(slug, item) {
    const remoteCover = item.cover_url && item.cover_url.startsWith("http") ? item.cover_url : null;
    const cover = buildCoverWrap(remoteCover, item.title, "+ Import", { referrerpolicy: "no-referrer" });
    return el(
      "article",
      {
        className: "manga-card",
        onClick: async () => {
          try {
            toast(`Importing ${item.title}…`);
            const m = await api(`/api/v1/sources/${encodeURIComponent(slug)}/import`, {
              method: "POST",
              json: { source_key: item.source_key, add_to_library: true },
            });
            openMangaDetail(m.id);
          } catch (e) {
            toast(`Import failed: ${e.message}`);
          }
        },
      },
      [cover, el("div", { className: "card-title", text: item.title })]
    );
  }

  async function loadSourcesAndBrowse() {
    state.sources = await api("/api/v1/sources");
    const sel = $("browse-source");
    const prev = sel.value;
    sel.replaceChildren();
    sel.appendChild(el("option", { value: ALL_SOURCES_VALUE, text: "All Sources (Global Search)" }));
    for (const s of state.sources) {
      sel.appendChild(el("option", { value: s.slug, text: `${s.name} [${s.lang}] (${s.driver_kind})` }));
    }
    if (prev === ALL_SOURCES_VALUE || (prev && state.sources.some((s) => s.slug === prev))) {
      sel.value = prev;
    } else if (state.sources.length > 0) {
      sel.value = state.sources[0].slug;
    }
    await loadSourceFilters();
    await runBrowse(1);
  }

  async function loadSourceFilters() {
    const slug = $("browse-source").value;
    const bar = $("browse-filters");
    bar.replaceChildren();
    state.sourceFilters = [];
    state.filterValues = {};
    if (!slug || slug === ALL_SOURCES_VALUE) {
      if (slug === ALL_SOURCES_VALUE) $("browse-mode").value = "search";
      return;
    }
    try {
      state.sourceFilters = await api(`/api/v1/sources/${encodeURIComponent(slug)}/filters`);
    } catch {
      return;
    }
    for (const f of state.sourceFilters) {
      if (f.kind === "select" || f.kind === "sort") {
        const s = el("select", {
          className: "select compact",
          onChange: (ev) => {
            state.filterValues[f.id] = ev.target.value;
          },
        });
        for (const opt of f.options || []) {
          const item = el("option", { value: opt.value, text: opt.label });
          if (String(f.default_value ?? "") === opt.value) item.selected = true;
          s.appendChild(item);
        }
        bar.appendChild(el("label", { className: "filter-item" }, [el("span", { text: `${f.name}:` }), s]));
      } else if (f.kind === "check") {
        const chk = el("input", {
          type: "checkbox",
          onChange: (ev) => {
            state.filterValues[f.id] = ev.target.checked;
          },
        });
        if (f.default_value === true) chk.checked = true;
        bar.appendChild(el("label", { className: "filter-item" }, [chk, el("span", { text: f.name })]));
      }
    }
  }

  async function runBrowse(page) {
    const slug = $("browse-source").value;
    if (!slug) return;
    state.browsePage = Math.max(1, page);
    const mode = $("browse-mode").value;
    const q = $("browse-query").value.trim();
    const grid = $("browse-grid");

    if (slug === ALL_SOURCES_VALUE) {
      grid.classList.add("global-groups");
      grid.replaceChildren();
      if (!q) {
        state.browseHasNext = false;
        $("browse-page-label").textContent = `Page ${state.browsePage}`;
        $("btn-page-prev").disabled = true;
        $("btn-page-next").disabled = true;
        grid.appendChild(
          el("p", { className: "muted", text: "Enter a keyword above and click Fetch to search across all sources." })
        );
        return;
      }
      const res = await api("/api/v1/sources/search-all", {
        method: "POST",
        json: { query: q, page: state.browsePage },
      });
      state.browseHasNext = res.results.some((r) => r.has_next_page);
      $("browse-page-label").textContent = `Page ${state.browsePage}`;
      $("btn-page-prev").disabled = state.browsePage <= 1;
      $("btn-page-next").disabled = !state.browseHasNext;

      for (const group of res.results) {
        if (!group.error && group.entries.length === 0) continue;
        const headBadge = group.error
          ? el("span", { className: "danger-text", text: group.error })
          : el("span", { className: "pill", text: `${group.entries.length} result(s) • ${group.duration_ms} ms` });
        const innerGrid = el("div", { className: "manga-grid" });
        for (const item of group.entries) {
          innerGrid.appendChild(buildCatalogCard(group.source.slug, item));
        }
        grid.appendChild(
          el("section", { className: "global-source-group" }, [
            el("div", { className: "global-source-head" }, [
              el("strong", { text: `${group.source.name} [${group.source.lang}]` }),
              headBadge,
            ]),
            group.entries.length > 0 ? innerGrid : null,
          ])
        );
      }
      if (grid.children.length === 0) {
        grid.appendChild(el("p", { className: "muted", text: `No matches found for "${q}" across installed sources.` }));
      }
      return;
    }

    grid.classList.remove("global-groups");
    const activeFilters = Object.entries(state.filterValues)
      .filter(([, v]) => v !== "" && v !== undefined && v !== null)
      .map(([id, value]) => ({ id, value }));

    let res;
    if (mode === "search" || q || activeFilters.length > 0) {
      res = await api(`/api/v1/sources/${encodeURIComponent(slug)}/search`, {
        method: "POST",
        json: { q, page: state.browsePage, filters: activeFilters },
      });
    } else {
      res = await api(`/api/v1/sources/${encodeURIComponent(slug)}/listings/${mode}?page=${state.browsePage}`);
    }

    state.browseHasNext = Boolean(res.has_next_page);
    $("browse-page-label").textContent = `Page ${state.browsePage}`;
    $("btn-page-prev").disabled = state.browsePage <= 1;
    $("btn-page-next").disabled = !state.browseHasNext;

    grid.replaceChildren();
    for (const item of res.entries) {
      grid.appendChild(buildCatalogCard(slug, item));
    }
  }

  // ---------------- SERIES DETAIL ----------------
  async function openMangaDetail(mangaId) {
    for (const name of ["library", "history", "browse", "downloads", "plugins"]) {
      $(`view-${name}`).classList.add("hidden");
    }
    $("view-detail").classList.remove("hidden");

    const [manga, chapters, categories, tracks, trackers] = await Promise.all([
      api(`/api/v1/mangas/${mangaId}`),
      api(`/api/v1/mangas/${mangaId}/chapters`),
      api("/api/v1/categories"),
      api(`/api/v1/mangas/${mangaId}/tracks`),
      api("/api/v1/trackers"),
    ]);
    state.currentManga = manga;
    state.currentChapters = chapters;
    state.categories = categories;

    const hdr = $("detail-header");
    hdr.replaceChildren();
    const coverImg = manga.cover_url || manga.has_custom_cover
      ? el("img", {
          className: "detail-cover",
          src: `/api/v1/mangas/${manga.id}/cover?t=${manga.updated_at}`,
          alt: manga.title,
        })
      : el("div", { className: "detail-cover cover-fallback", text: manga.title });

    const coverInput = el("input", {
      type: "file",
      accept: "image/*",
      className: "hidden",
      onChange: async (ev) => {
        const f = ev.target.files[0];
        if (!f) return;
        try {
          await api(`/api/v1/mangas/${manga.id}/cover`, {
            method: "PUT",
            headers: { "Content-Type": f.type || "application/octet-stream" },
            body: f,
          });
          toast("Updated custom cover");
          openMangaDetail(manga.id);
        } catch (e) {
          toast(`Cover upload failed: ${e.message}`);
        }
      },
    });

    const catAssigned = new Set(manga.category_ids || []);
    const catPanel = el("div", { className: "sub-panel" }, [
      el("div", { className: "muted", style: "font-size:12px", text: "Categories (click to toggle):" }),
      el(
        "div",
        { className: "chip-bar", style: "margin:0" },
        categories.length === 0
          ? [el("span", { className: "muted", style: "font-size:12px", text: "No categories created yet." })]
          : categories.map((cat) =>
              el("button", {
                className: `chip ${catAssigned.has(cat.id) ? "active" : ""}`,
                type: "button",
                text: cat.name,
                onClick: async () => {
                  const next = new Set(catAssigned);
                  if (next.has(cat.id)) next.delete(cat.id);
                  else next.add(cat.id);
                  await api(`/api/v1/mangas/${manga.id}/categories`, {
                    method: "PUT",
                    json: { category_ids: Array.from(next) },
                  });
                  openMangaDetail(manga.id);
                },
              })
            )
      ),
    ]);

    const connectedTrackers = trackers.filter((t) => t.connected);
    const trackRows = tracks.map((tr) =>
      el("div", { className: "form-row", style: "align-items:center" }, [
        el("span", { className: "pill accent", text: tr.tracker_id }),
        el("span", { text: `${tr.title} • Ch. ${tr.last_chapter_read} • Score ${tr.score}` }),
        el("button", {
          className: "btn secondary",
          type: "button",
          text: "Score",
          onClick: async () => {
            const raw = window.prompt("New score (0–10):", String(tr.score || 0));
            if (raw === null) return;
            const sc = Number(raw);
            if (Number.isNaN(sc)) return;
            await api(`/api/v1/mangas/${manga.id}/tracks`, {
              method: "PUT",
              json: Object.assign({}, tr, { score: sc }),
            });
            openMangaDetail(manga.id);
          },
        }),
        el("button", {
          className: "btn danger",
          type: "button",
          text: "Unbind",
          onClick: async () => {
            await api(`/api/v1/mangas/${manga.id}/tracks/${encodeURIComponent(tr.tracker_id)}`, {
              method: "DELETE",
            });
            openMangaDetail(manga.id);
          },
        }),
      ])
    );

    const bindRow =
      connectedTrackers.length > 0
        ? el("div", { className: "form-row" }, [
            ...connectedTrackers.map((ct) =>
              el("button", {
                className: "btn secondary",
                type: "button",
                text: `+ Bind ${ct.name}`,
                onClick: async () => {
                  const q = window.prompt(`Search ${ct.name}:`, manga.title);
                  if (!q || !q.trim()) return;
                  try {
                    const hits = await api(
                      `/api/v1/trackers/${encodeURIComponent(ct.tracker_id)}/search?q=${encodeURIComponent(q.trim())}`
                    );
                    if (hits.length === 0) return toast(`No results on ${ct.name}`);
                    const pick = hits[0];
                    await api(`/api/v1/mangas/${manga.id}/tracks`, {
                      method: "PUT",
                      json: {
                        tracker_id: ct.tracker_id,
                        remote_id: pick.remote_id,
                        remote_url: pick.remote_url,
                        title: pick.title,
                        total_chapters: pick.total_chapters || 0,
                        status: 1,
                        score: 0,
                      },
                    });
                    toast(`Bound to ${pick.title}`);
                    openMangaDetail(manga.id);
                  } catch (e) {
                    toast(`Tracker search failed: ${e.message}`);
                  }
                },
              })
            ),
          ])
        : el("span", { className: "muted", style: "font-size:12px", text: "Connect AniList/MAL/MangaUpdates in Plugins tab to sync progress." });

    const trackerPanel = el("div", { className: "sub-panel" }, [
      el("div", { className: "form-row", style: "align-items:center;justify-content:space-between" }, [
        el("div", { className: "muted", style: "font-size:12px", text: "Progress Trackers:" }),
        tracks.length > 0
          ? el("button", {
              className: "btn secondary",
              type: "button",
              text: "↓ Pull Remote Progress",
              onClick: async () => {
                try {
                  const rep = await api(`/api/v1/mangas/${manga.id}/tracks/pull`, {
                    method: "POST",
                    json: { mark_chapters_read: true },
                  });
                  toast(
                    `Pulled ${rep.tracks_checked} tracker(s) (${rep.chapters_marked_read} ch marked read)`
                  );
                  openMangaDetail(manga.id);
                } catch (e) {
                  toast(`Tracker pull failed: ${e.message}`);
                }
              },
            })
          : null,
      ]),
      ...trackRows,
      bindRow,
    ]);

    const info = el("div", {}, [
      el("h2", { style: "margin:0 0 6px", text: manga.title }),
      el("div", {
        className: "muted",
        text: [manga.source_slug, manga.author, manga.status].filter(Boolean).join(" • "),
      }),
      el("p", { text: manga.description || "No description available." }),
      el("div", { className: "chip-bar" }, (manga.genres || []).map((g) => el("span", { className: "pill", text: g }))),
      el("div", { className: "detail-actions" }, [
        el("button", {
          className: `btn ${manga.in_library ? "secondary" : "primary"}`,
          type: "button",
          text: manga.in_library ? "Remove from Library" : "+ Add to Library",
          onClick: async () => {
            await api(`/api/v1/mangas/${manga.id}`, {
              method: "PATCH",
              json: { in_library: !manga.in_library },
            });
            openMangaDetail(manga.id);
          },
        }),
        el("button", {
          className: "btn secondary",
          type: "button",
          text: "Refresh Chapters",
          onClick: async () => {
            toast("Refreshing from source…");
            await api(`/api/v1/mangas/${manga.id}/refresh`, { method: "POST" });
            openMangaDetail(manga.id);
          },
        }),
        el("button", {
          className: "btn secondary",
          type: "button",
          text: "Download Unread",
          onClick: async () => {
            const unreadIds = chapters.filter((c) => !c.is_read && !c.is_downloaded).map((c) => c.id);
            if (unreadIds.length === 0) return toast("All unread chapters already downloaded");
            await api("/api/v1/downloads", { method: "POST", json: { chapter_ids: unreadIds } });
            toast(`Queued ${unreadIds.length} chapter(s)`);
            refreshHealth();
          },
        }),
        el("button", {
          className: "btn secondary",
          type: "button",
          text: "Mark All Read",
          onClick: async () => {
            await api("/api/v1/chapters/batch", {
              method: "POST",
              json: { chapter_ids: chapters.map((c) => c.id), is_read: true },
            });
            openMangaDetail(manga.id);
          },
        }),
        el("button", {
          className: "btn secondary",
          type: "button",
          text: "Upload Cover",
          onClick: () => coverInput.click(),
        }),
        manga.has_custom_cover
          ? el("button", {
              className: "btn danger",
              type: "button",
              text: "Reset Cover",
              onClick: async () => {
                await api(`/api/v1/mangas/${manga.id}/cover`, { method: "DELETE" });
                openMangaDetail(manga.id);
              },
            })
          : null,
        coverInput,
      ]),
      catPanel,
      trackerPanel,
    ]);
    hdr.append(coverImg, info);

    const list = $("detail-chapters");
    list.replaceChildren();
    for (const ch of chapters) {
      const metaParts = [];
      if (ch.scanlator) metaParts.push(ch.scanlator);
      if (ch.last_page_read > 0 && !ch.is_read) metaParts.push(`Page ${ch.last_page_read + 1}`);
      if (ch.is_downloaded) metaParts.push("CBZ Ready");

      list.appendChild(
        el("div", { className: `chapter-row ${ch.is_read ? "read" : ""}` }, [
          el("div", {}, [
            el("div", { className: "row-title", text: ch.title }),
            el("div", { className: "muted sub-note", text: metaParts.join(" • ") }),
          ]),
          el("div", { className: "row-actions" }, [
            el("button", {
              className: "btn primary",
              type: "button",
              text: "Read",
              onClick: () => openReader(ch),
            }),
            el("button", {
              className: "btn secondary",
              type: "button",
              text: "⇈ Prev Read",
              title: "Mark this and all earlier chapters read",
              onClick: async () => {
                await api(`/api/v1/mangas/${manga.id}/chapters/${ch.id}/read-previous`, {
                  method: "POST",
                  json: { is_read: true },
                });
                openMangaDetail(manga.id);
              },
            }),
            el("button", {
              className: "btn secondary",
              type: "button",
              text: ch.is_read ? "Unread" : "Read ✓",
              onClick: async () => {
                await api(`/api/v1/chapters/${ch.id}`, {
                  method: "PATCH",
                  json: { is_read: !ch.is_read },
                });
                openMangaDetail(manga.id);
              },
            }),
            el("a", {
              className: "btn secondary",
              href: `/api/v1/chapters/${ch.id}/cbz`,
              download: "",
              text: "Export CBZ",
            }),
            ch.is_downloaded
              ? el("button", {
                  className: "btn danger",
                  type: "button",
                  text: "Delete CBZ",
                  onClick: async () => {
                    await api(`/api/v1/chapters/${ch.id}/download`, { method: "DELETE" });
                    openMangaDetail(manga.id);
                  },
                })
              : el("button", {
                  className: "btn secondary",
                  type: "button",
                  text: "↓ Queue CBZ",
                  onClick: async () => {
                    await api("/api/v1/downloads", { method: "POST", json: { chapter_ids: [ch.id] } });
                    toast(`Queued ${ch.title}`);
                    refreshHealth();
                  },
                }),
          ]),
        ])
      );
    }
  }

  // ---------------- READER ----------------
  async function openReader(chapter) {
    try {
      const info = await api(`/api/v1/chapters/${chapter.id}/pages`);
      state.reader.chapter = chapter;
      state.reader.pages = info.pages;
      state.reader.pageIndex = Math.min(chapter.last_page_read || 0, Math.max(0, info.pages.length - 1));

      $("reader-mode").value = state.reader.mode;
      $("reader-fit").value = state.reader.fit;
      $("reader-title").textContent = `${state.currentManga ? state.currentManga.title + " — " : ""}${chapter.title}`;
      $("reader-overlay").classList.remove("hidden");
      renderReaderStage();
    } catch (e) {
      toast(`Failed loading pages: ${e.message}`);
    }
  }

  function closeReader() {
    if (state.reader.observer) {
      state.reader.observer.disconnect();
      state.reader.observer = null;
    }
    $("reader-overlay").classList.add("hidden");
    if (state.currentManga) openMangaDetail(state.currentManga.id);
  }

  async function saveReaderProgress(idx) {
    const ch = state.reader.chapter;
    if (!ch || state.reader.pages.length === 0) return;
    const isLast = idx + 1 >= state.reader.pages.length;
    $("reader-page-indicator").textContent = `${idx + 1} / ${state.reader.pages.length}`;
    await api(`/api/v1/chapters/${ch.id}`, {
      method: "PATCH",
      json: { last_page_read: idx, is_read: isLast ? true : undefined },
    }).catch(() => {});
  }

  function renderReaderStage() {
    if (state.reader.observer) {
      state.reader.observer.disconnect();
      state.reader.observer = null;
    }
    const stage = $("reader-stage");
    stage.replaceChildren();
    const { pages, mode, fit } = state.reader;
    stage.classList.toggle("paged", mode !== "webtoon");

    if (pages.length === 0) {
      stage.appendChild(el("p", { className: "muted", text: "Chapter contains 0 pages." }));
      return;
    }

    if (mode === "webtoon") {
      state.reader.observer = new IntersectionObserver(
        (entries) => {
          for (const ent of entries) {
            if (ent.isIntersecting) {
              const idx = Number(ent.target.dataset.index || 0);
              state.reader.pageIndex = idx;
              saveReaderProgress(idx);
            }
          }
        },
        { root: stage, threshold: 0.45 }
      );

      for (const p of pages) {
        const img = el("img", {
          className: `reader-img ${fit}`,
          src: p.url,
          loading: "lazy",
          "data-index": p.index,
        });
        stage.appendChild(img);
        state.reader.observer.observe(img);
      }
      const target = stage.children[state.reader.pageIndex];
      if (target) target.scrollIntoView();
    } else {
      const current = pages[state.reader.pageIndex];
      const img = el("img", {
        className: `reader-img ${fit}`,
        src: current.url,
        onClick: (ev) => {
          const rect = stage.getBoundingClientRect();
          const clickedRight = ev.clientX - rect.left >= rect.width / 2;
          const forward = mode === "rtl" ? !clickedRight : clickedRight;
          stepPage(forward ? 1 : -1);
        },
      });
      stage.appendChild(img);
      saveReaderProgress(state.reader.pageIndex);
    }
  }

  function stepPage(delta) {
    const next = state.reader.pageIndex + delta;
    if (next < 0 || next >= state.reader.pages.length) return;
    state.reader.pageIndex = next;
    renderReaderStage();
  }

  function stepChapter(delta) {
    if (!state.reader.chapter || state.currentChapters.length === 0) return;
    // currentChapters is descending (newest first), so "Next Chapter" is idx - 1
    const idx = state.currentChapters.findIndex((c) => c.id === state.reader.chapter.id);
    const target = state.currentChapters[idx - delta];
    if (target) openReader(target);
    else toast("No more chapters in that direction");
  }

  // ---------------- DOWNLOADS & LIVE SSE ----------------
  async function loadDownloads() {
    const res = await api("/api/v1/downloads");
    state.downloadsPaused = res.paused;
    $("dl-state-pill").textContent = res.paused ? "Paused" : "Active";
    $("btn-dl-toggle").textContent = res.paused ? "Resume Queue" : "Pause Queue";
    $("nav-dl-count").textContent = String(res.jobs.length);

    const list = $("downloads-list");
    list.replaceChildren();
    if (res.jobs.length === 0) {
      list.appendChild(el("p", { className: "muted", text: "Download queue is empty." }));
      return;
    }
    for (const j of res.jobs) {
      const pct = j.pages_total ? Math.round((j.pages_done / j.pages_total) * 100) : 0;
      list.appendChild(
        buildListRow(
          `${j.manga_title} — ${j.chapter_title}`,
          `${j.state} • ${j.pages_done}/${j.pages_total || "?"} pages${j.last_error ? " • " + j.last_error : ""}`,
          el("div", { className: "row-actions" }, [
            el("div", { className: "progress-track" }, [
              el("div", { className: "progress-fill", id: `dl-bar-${j.id}`, style: `width:${pct}%` }),
            ]),
            j.state === "failed"
              ? el("button", {
                  className: "btn secondary",
                  type: "button",
                  text: "Retry",
                  onClick: async () => {
                    await api(`/api/v1/downloads/${j.id}/retry`, { method: "POST" });
                    loadDownloads();
                  },
                })
              : null,
            el("button", {
              className: "btn danger",
              type: "button",
              text: "Cancel",
              onClick: async () => {
                await api(`/api/v1/downloads/${j.id}`, { method: "DELETE" });
                loadDownloads();
              },
            }),
          ]),
          { id: `dl-job-${j.id}` },
          { id: `dl-meta-${j.id}` }
        )
      );
    }
  }

  function startSseStream() {
    if (state.sseStarted || typeof EventSource === "undefined") return;
    state.sseStarted = true;
    const es = new EventSource("/api/v1/events");
    es.addEventListener("download.progress", (ev) => {
      const msg = JSON.parse(ev.data || "{}");
      const d = msg.data || {};
      const bar = $(`dl-bar-${d.job_id}`);
      const meta = $(`dl-meta-${d.job_id}`);
      if (bar && d.pages_total) bar.style.width = `${Math.round((d.pages_done / d.pages_total) * 100)}%`;
      if (meta) meta.textContent = `downloading • ${d.pages_done}/${d.pages_total} pages`;
    });
    for (const evName of ["download.queued", "download.completed", "download.failed", "download.queue_state"]) {
      es.addEventListener(evName, () => {
        refreshHealth();
        if (state.tab === "downloads") loadDownloads();
      });
    }
  }

  // ---------------- PLUGINS & OPDS ----------------
  async function loadPluginsTab() {
    $("opds-url-box").textContent = `${window.location.origin}/api/opds/v1.2`;
    const [sources, repos, trackers] = await Promise.all([
      api("/api/v1/sources"),
      api("/api/v1/plugins/repos"),
      api("/api/v1/trackers"),
    ]);

    const tList = $("trackers-list");
    tList.replaceChildren();
    for (const t of trackers) {
      tList.appendChild(
        buildListRow(
          t.name,
          t.connected ? "Connected" : "Not connected",
          t.connected
            ? el("button", {
                className: "btn danger",
                type: "button",
                text: "Disconnect",
                onClick: async () => {
                  await api(`/api/v1/trackers/${t.tracker_id}/account`, { method: "DELETE" });
                  loadPluginsTab();
                },
              })
            : el("span", { className: "pill", text: "Idle" })
        )
      );
    }

    const srcList = $("installed-sources-list");
    srcList.replaceChildren();
    for (const s of sources) {
      const removable = s.driver_kind !== "local" && s.driver_kind !== "native";
      srcList.appendChild(
        buildListRow(
          `${s.name} (${s.slug})`,
          `${s.driver_kind} • v${s.version} • ID ${s.numeric_id}`,
          removable
            ? el("button", {
                className: "btn danger",
                type: "button",
                text: "Uninstall",
                onClick: async () => {
                  await api(`/api/v1/plugins/${encodeURIComponent(s.slug)}`, { method: "DELETE" });
                  toast(`Uninstalled ${s.slug}`);
                  loadPluginsTab();
                  refreshHealth();
                },
              })
            : el("span", { className: "pill", text: "Built-in" })
        )
      );
    }

    const rList = $("repos-list");
    rList.replaceChildren();
    for (const r of repos) {
      rList.appendChild(
        buildListRow(
          r.name,
          r.url,
          el("button", {
            className: "btn danger",
            type: "button",
            text: "Remove",
            onClick: async () => {
              await api("/api/v1/plugins/repos", { method: "DELETE", json: { url: r.url } });
              loadPluginsTab();
            },
          })
        )
      );
    }
  }

  function arrayBufferToBase64(buf) {
    const bytes = new Uint8Array(buf);
    let binary = "";
    for (let i = 0; i < bytes.byteLength; i++) binary += String.fromCharCode(bytes[i]);
    return btoa(binary);
  }

  async function sha256Hex(buf) {
    if (!window.crypto || !window.crypto.subtle) return undefined;
    const hash = await window.crypto.subtle.digest("SHA-256", buf);
    return Array.from(new Uint8Array(hash))
      .map((b) => b.toString(16).padStart(2, "0"))
      .join("");
  }

  // ---------------- WIRE EVENTS ----------------
  async function loadHistory() {
    const entries = await api("/api/v1/history?limit=50");
    const box = $("history-list");
    box.replaceChildren();
    if (entries.length === 0) {
      box.appendChild(el("p", { className: "muted", text: "No reading history yet." }));
      return;
    }
    for (const h of entries) {
      box.appendChild(
        buildListRow(
          `${h.manga_title} — ${h.chapter_title}`,
          h.is_read ? "Completed" : `Page ${h.last_page_read + 1}`,
          el("div", { className: "row-actions" }, [
            el("button", {
              className: "btn secondary",
              type: "button",
              text: "Series",
              onClick: () => openMangaDetail(h.manga_id),
            }),
            el("button", {
              className: "btn primary",
              type: "button",
              text: "Continue",
              onClick: async () => {
                await openMangaDetail(h.manga_id);
                const ch = state.currentChapters.find((c) => c.id === h.chapter_id);
                if (ch) openReader(ch);
              },
            }),
          ])
        )
      );
    }
  }

  document.querySelectorAll(".nav-btn").forEach((b) => {
    b.addEventListener("click", () => switchTab(b.dataset.tab));
  });
  $("lib-search").addEventListener("input", () => {
    clearTimeout(state.searchTimer);
    state.searchTimer = setTimeout(() => loadLibrary(), 180);
  });
  $("lib-sort").addEventListener("change", () => loadLibrary());
  $("lib-status").addEventListener("change", () => loadLibrary());
  $("lib-unread").addEventListener("change", () => loadLibrary());
  $("lib-downloaded").addEventListener("change", () => loadLibrary());
  $("lib-tracked").addEventListener("change", () => loadLibrary());
  $("btn-new-cat").addEventListener("click", async () => {
    const name = window.prompt("New category name:");
    if (!name || !name.trim()) return;
    await api("/api/v1/categories", {
      method: "POST",
      json: { name: name.trim(), is_default: false, include_update: true, auto_download: false },
    });
    loadLibrary({ refreshCats: true });
  });

  $("browse-source").addEventListener("change", async () => {
    await loadSourceFilters();
    runBrowse(1);
  });
  $("btn-browse-go").addEventListener("click", () => runBrowse(1));
  $("btn-open-url").addEventListener("click", async () => {
    const u = $("deep-url-input").value.trim();
    if (!u) return toast("Paste a manga URL first");
    try {
      toast("Resolving URL…");
      const res = await api("/api/v1/sources/lookup-url", {
        method: "POST",
        json: { url: u, import: true },
      });
      $("deep-url-input").value = "";
      if (res.manga) openMangaDetail(res.manga.id);
      else toast(`Matched ${res.source_slug}: ${res.manga_key}`);
    } catch (e) {
      toast(`URL lookup failed: ${e.message}`);
    }
  });
  $("btn-page-prev").addEventListener("click", () => runBrowse(state.browsePage - 1));
  $("btn-page-next").addEventListener("click", () => runBrowse(state.browsePage + 1));
  $("btn-detail-back").addEventListener("click", () => switchTab(state.tab));

  $("btn-dl-toggle").addEventListener("click", async () => {
    await api(state.downloadsPaused ? "/api/v1/downloads/resume" : "/api/v1/downloads/pause", {
      method: "POST",
    });
    loadDownloads();
  });
  $("btn-dl-clear").addEventListener("click", async () => {
    await api("/api/v1/downloads", { method: "DELETE" });
    loadDownloads();
    refreshHealth();
  });

  $("btn-upload-plugin").addEventListener("click", async () => {
    const file = $("upload-file").files[0];
    if (!file) return toast("Choose a .aix, .wasm, or .toml file first");
    try {
      const buf = await file.arrayBuffer();
      const b64 = arrayBufferToBase64(buf);
      const sha = await sha256Hex(buf);
      const res = await api("/api/v1/plugins/install", {
        method: "POST",
        json: { driver_kind: $("upload-kind").value, package_base64: b64, sha256: sha },
      });
      toast(`Installed ${res.name} (${res.slug})`);
      loadPluginsTab();
      refreshHealth();
    } catch (e) {
      toast(`Install failed: ${e.message}`);
    }
  });

  $("btn-add-madara").addEventListener("click", async () => {
    try {
      const res = await api("/api/v1/plugins/declarative", {
        method: "POST",
        json: {
          madara: {
            slug: $("madara-slug").value.trim(),
            name: $("madara-name").value.trim(),
            base_url: $("madara-url").value.trim(),
            lang: "en",
          },
        },
      });
      toast(`Installed ${res.name}`);
      loadPluginsTab();
      refreshHealth();
    } catch (e) {
      toast(`Madara install failed: ${e.message}`);
    }
  });

  $("btn-add-repo").addEventListener("click", async () => {
    try {
      await api("/api/v1/plugins/repos", {
        method: "POST",
        json: { name: $("repo-name").value.trim(), url: $("repo-url").value.trim() },
      });
      $("repo-name").value = "";
      $("repo-url").value = "";
      loadPluginsTab();
    } catch (e) {
      toast(`Repo error: ${e.message}`);
    }
  });

  $("btn-sync-catalog").addEventListener("click", async () => {
    try {
      const entries = await api("/api/v1/plugins/catalog");
      const box = $("catalog-list");
      box.replaceChildren();
      for (const p of entries) {
        box.appendChild(
          buildListRow(
            `${p.name} [${p.lang}] v${p.version}`,
            `${p.slug} • ${p.driver_kind}`,
            el("button", {
              className: "btn primary",
              type: "button",
              text: p.installed_version ? `Update (v${p.installed_version})` : "Install",
              onClick: async () => {
                await api("/api/v1/plugins/install", {
                  method: "POST",
                  json: {
                    driver_kind: p.driver_kind,
                    download_url: p.download_url,
                    sha256: p.sha256,
                    repo_url: p.repo_url,
                  },
                });
                toast(`Installed ${p.name}`);
                loadPluginsTab();
                refreshHealth();
              },
            })
          )
        );
      }
    } catch (e) {
      toast(`Catalog sync failed: ${e.message}`);
    }
  });

  $("btn-run-updater").addEventListener("click", async () => {
    try {
      toast("Running library update…");
      const st = await api("/api/v1/updater/run", { method: "POST", json: {} });
      toast(`Updated ${st.completed} series (${st.new_chapters_found} new chapters)`);
    } catch (e) {
      toast(`Updater error: ${e.message}`);
    }
  });

  $("btn-restore-backup").addEventListener("click", async () => {
    const file = $("backup-file").files[0];
    if (!file) return toast("Select a .tachibk or .proto.gz file first");
    try {
      const rep = await api("/api/v1/backups/import", {
        method: "POST",
        headers: { "Content-Type": "application/gzip" },
        body: file,
      });
      toast(`Restored ${rep.mangas_restored} mangas & merged ${rep.chapters_merged} chapters`);
    } catch (e) {
      toast(`Restore failed: ${e.message}`);
    }
  });

  $("btn-connect-tracker").addEventListener("click", async () => {
    const id = $("tracker-id").value;
    const tok = $("tracker-token").value.trim();
    if (!tok) return toast("Paste an access token first");
    try {
      await api(`/api/v1/trackers/${id}/account`, {
        method: "PUT",
        json: { access_token: tok },
      });
      $("tracker-token").value = "";
      toast(`Connected ${id}`);
      loadPluginsTab();
    } catch (e) {
      toast(`Tracker error: ${e.message}`);
    }
  });

  $("btn-reader-close").addEventListener("click", closeReader);
  $("reader-mode").addEventListener("change", (ev) => {
    state.reader.mode = ev.target.value;
    localStorage.setItem("tr_reader_mode", state.reader.mode);
    renderReaderStage();
  });
  $("reader-fit").addEventListener("change", (ev) => {
    state.reader.fit = ev.target.value;
    localStorage.setItem("tr_reader_fit", state.reader.fit);
    renderReaderStage();
  });
  $("btn-ch-prev").addEventListener("click", () => stepChapter(-1));
  $("btn-ch-next").addEventListener("click", () => stepChapter(1));

  window.addEventListener("keydown", (ev) => {
    if ($("reader-overlay").classList.contains("hidden")) return;
    if (ev.key === "Escape") closeReader();
    else if (ev.key === "ArrowRight" && state.reader.mode !== "webtoon") {
      stepPage(state.reader.mode === "rtl" ? -1 : 1);
    } else if (ev.key === "ArrowLeft" && state.reader.mode !== "webtoon") {
      stepPage(state.reader.mode === "rtl" ? 1 : -1);
    }
  });

  $("btn-oauth-tracker").addEventListener("click", async () => {
    const id = $("tracker-id").value;
    const clientId = $("tracker-client-id").value.trim();
    if (!clientId) return toast("Enter your OAuth2 Client ID first");
    try {
      const res = await api(`/api/v1/trackers/${id}/oauth/authorize`, {
        method: "POST",
        json: {
          client_id: clientId,
          redirect_uri: `${window.location.origin}/api/v1/trackers/${id}/oauth/callback`,
        },
      });
      window.open(res.authorize_url, "_blank", "noopener");
      toast("Complete OAuth2 sign-in in the opened tab");
    } catch (e) {
      toast(`OAuth2 error: ${e.message}`);
    }
  });

  function setAuthButtonsVisible(visible) {
    $("btn-logout").classList.toggle("hidden", !visible);
    $("btn-logout-all").classList.toggle("hidden", !visible);
  }

  async function runMaintenanceVerify(repair) {
    try {
      const rep = await api("/api/v1/maintenance/verify", {
        method: "POST",
        json: { repair, deep_verify_archives: true },
      });
      const box = $("maintenance-report");
      box.textContent =
        `Valid CBZ: ${rep.valid_downloaded_chapters}/${rep.checked_downloaded_chapters} • ` +
        `Missing/Corrupt: ${rep.missing_or_corrupt_chapters.length} • ` +
        `Orphan files: ${rep.orphan_archive_files} • Drifted rollups: ${rep.drifted_manga_rollups}` +
        (rep.repaired ? " (repaired)" : "");
      box.classList.remove("hidden");
      toast(repair ? "Integrity check & repair complete" : "Integrity check complete");
    } catch (e) {
      toast(`Maintenance error: ${e.message}`);
    }
  }

  $("btn-maint-verify").addEventListener("click", () => runMaintenanceVerify(false));
  $("btn-maint-repair").addEventListener("click", () => runMaintenanceVerify(true));
  $("btn-maint-gc").addEventListener("click", async () => {
    try {
      const rep = await api("/api/v1/maintenance/gc", {
        method: "POST",
        json: { remove_orphan_archives: true, clear_page_cache: false, prune_expired_sessions: true },
      });
      const box = $("maintenance-report");
      box.textContent =
        `Pruned sessions: ${rep.expired_sessions_pruned} • ` +
        `Orphan CBZ removed: ${rep.orphan_archives_removed} • ` +
        `Cache evicted: ${rep.cache_files_removed} • Staging cleaned: ${rep.staging_files_removed}`;
      box.classList.remove("hidden");
      toast("Storage garbage collection complete");
    } catch (e) {
      toast(`GC error: ${e.message}`);
    }
  });

  $("login-form").addEventListener("submit", async (ev) => {
    ev.preventDefault();
    $("login-error").classList.add("hidden");
    try {
      await api("/api/v1/auth/login", {
        method: "POST",
        json: {
          username: $("login-user").value.trim(),
          password: $("login-pass").value,
        },
      });
      $("login-pass").value = "";
      $("login-modal").classList.add("hidden");
      setAuthButtonsVisible(true);
      bootAuthenticated();
    } catch (e) {
      $("login-error").textContent = e.message;
      $("login-error").classList.remove("hidden");
    }
  });

  $("btn-logout").addEventListener("click", async () => {
    try {
      await api("/api/v1/auth/logout", { method: "POST" });
    } catch (e) {
      toast(`Sign-out failed: ${e.message}`);
      return;
    }
    setAuthButtonsVisible(false);
    $("login-modal").classList.remove("hidden");
  });

  $("btn-logout-all").addEventListener("click", async () => {
    let res;
    try {
      res = await api("/api/v1/auth/logout-all", { method: "POST" });
    } catch (e) {
      toast(`Sign-out failed: ${e.message}`);
      return;
    }
    setAuthButtonsVisible(false);
    $("login-modal").classList.remove("hidden");
    toast(`Signed out all devices (${res.revoked_sessions} session(s) revoked)`);
  });

  function bootAuthenticated() {
    refreshHealth();
    loadLibrary({ refreshCats: true });
    startSseStream();
  }

  async function initBoot() {
    try {
      const st = await api("/api/v1/auth/status");
      state.authEnabled = Boolean(st.auth_enabled);
      if (state.authEnabled && !st.authenticated) {
        $("login-modal").classList.remove("hidden");
        return;
      }
      if (state.authEnabled) setAuthButtonsVisible(true);
      bootAuthenticated();
    } catch {
      bootAuthenticated();
    }
  }

  initBoot();
})();
