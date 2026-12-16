// The docs pages' behaviour: the sidebar beside the article, the section in
// view, and search. Every page reads without it.

// Beside the article the page list is always open; on small screens it
// folds, closed, under the current page's name.
const menu = document.querySelector(".docs-menu");
if (menu) {
  const wide = matchMedia("(min-width: 56rem)");
  const fit = () => { menu.open = wide.matches; };
  fit();
  wide.addEventListener("change", fit);
}

// On this page: mark the last section whose heading has passed the top.
const toc = document.querySelector(".docs-toc");
if (toc) {
  const links = new Map([...toc.querySelectorAll("a")].map((link) => [decodeURIComponent(link.hash.slice(1)), link]));
  const headings = [...links.keys()].map((id) => document.getElementById(id)).filter(Boolean);
  let current;
  const mark = () => {
    const top = parseFloat(getComputedStyle(document.querySelector(".docs-page")).getPropertyValue("--docs-top")) * 16 + 8 || 84;
    let here = headings[0];
    for (const heading of headings) {
      if (heading.getBoundingClientRect().top - top > 0) break;
      here = heading;
    }
    const link = links.get(here?.id);
    if (link === current) return;
    current?.removeAttribute("aria-current");
    link?.setAttribute("aria-current", "location");
    current = link;
  };
  let queued = false;
  addEventListener("scroll", () => {
    if (queued) return;
    queued = true;
    requestAnimationFrame(() => { queued = false; mark(); });
  }, { passive: true });
  mark();
}

// Search, from the index Pagefind writes into the built site. The index
// loads the first time the box is used, so pages that never search pay
// nothing for it.
const search = document.querySelector(".docs-search");
if (search) {
  const input = search.querySelector("input");
  const list = search.querySelector(".docs-search-results");
  const status = search.querySelector("[role=status]");
  search.hidden = false;
  let pagefind;
  const load = () => (pagefind ??= import(/* @vite-ignore */ new URL("/pagefind/pagefind.js", location.href).href)
    .then(async (module) => { await module.options({ excerptLength: 22 }); return module; })
    .catch(() => null));

  const escape = (text) => text.replace(/[&<>"]/g, (character) => `&${{ "&": "amp", "<": "lt", ">": "gt", '"': "quot" }[character]};`);
  // Pagefind marks the matched words with <mark> in excerpts it escaped itself.
  const result = ({ url, title, page, excerpt }) =>
    `<li><a href="${escape(url)}">${page ? `<span class="result-page">${escape(page)}</span>` : ""}<span class="result-title">${escape(title)}</span><span class="result-excerpt">${excerpt}</span></a></li>`;

  const show = (html, message) => {
    list.innerHTML = html;
    list.hidden = !html;
    status.textContent = message;
  };

  let query = 0;
  const run = async () => {
    const term = input.value.trim();
    const asked = ++query;
    if (!term) return show("", "");
    const module = await load();
    if (asked !== query) return;
    if (!module) return show(`<li class="result-empty">Search isn't available here. Use the page list instead.</li>`, "Search isn't available");
    const found = await module.debouncedSearch(term, {}, 120);
    if (found === null || asked !== query) return;
    const pages = await Promise.all(found.results.slice(0, 6).map((hit) => hit.data()));
    if (asked !== query) return;
    // A page's best sections, each its own result under the page's name; the
    // text before its first heading is the page itself.
    const score = (sub) => (sub.weighted_locations ?? []).reduce((sum, { balanced_score }) => sum + balanced_score, 0);
    const items = pages.flatMap((page) => {
      const title = page.meta.title;
      const sections = [...(page.sub_results ?? [])].sort((a, b) => score(b) - score(a)).slice(0, 2);
      if (!sections.length) return [{ url: page.url, title, excerpt: page.excerpt }];
      // The page's own heading (#page-title) is the page, not a section of it.
      return sections.map((sub) => (sub.url === page.url || !sub.url.includes("#") || sub.url.endsWith("#page-title")
        ? { url: page.url, title, excerpt: sub.excerpt }
        : { url: sub.url, title: sub.title, page: title, excerpt: sub.excerpt }));
    }).filter((item, at, all) => all.findIndex((other) => other.url === item.url) === at).slice(0, 8);
    show(items.length ? items.map(result).join("") : `<li class="result-empty">Nothing matches “${escape(term)}”.</li>`,
      items.length ? `${items.length} ${items.length === 1 ? "result" : "results"}` : "No results");
  };

  input.addEventListener("focus", load, { once: true });
  input.addEventListener("input", run);
  input.addEventListener("keydown", (event) => {
    if (event.key === "ArrowDown") {
      list.querySelector("a")?.focus();
      event.preventDefault();
    } else if (event.key === "Escape") {
      input.value = "";
      run();
    }
  });
  list.addEventListener("keydown", (event) => {
    const links = [...list.querySelectorAll("a")];
    const at = links.indexOf(document.activeElement);
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      const next = at + (event.key === "ArrowDown" ? 1 : -1);
      (next < 0 ? input : links[Math.min(next, links.length - 1)]).focus();
      event.preventDefault();
    } else if (event.key === "Escape") {
      input.focus();
      show("", "");
    }
  });
  // Results close when focus or a click leaves the search.
  search.addEventListener("focusout", (event) => {
    if (!search.contains(event.relatedTarget)) list.hidden = true;
  });
  input.addEventListener("focus", () => { if (list.innerHTML) list.hidden = false; });
  // "/" goes to search from anywhere that isn't taking typing.
  addEventListener("keydown", (event) => {
    if (event.key !== "/" || event.ctrlKey || event.metaKey || event.altKey) return;
    if (event.target.closest?.("input, textarea, select, [contenteditable]")) return;
    event.preventDefault();
    input.focus();
  });
}
