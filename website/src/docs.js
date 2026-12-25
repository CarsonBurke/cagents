// The docs pages' behaviour: the sidebar beside the article, the section in
// view, sections that moved to another page, and search. Every page reads
// without it.
import { OPTIONS, searchDocs } from "./docs-search.js";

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

// A link to a section that has since moved to another page of its guide: the
// address names a heading this page doesn't have, so go where it is now.
const guide = document.querySelector("[data-guide]")?.dataset.guide;
const follow = async () => {
  let id = location.hash.slice(1);
  try { id = decodeURIComponent(id); } catch { /* the address as written */ }
  if (!id || document.getElementById(id)) return;
  const moved = await fetch("/docs/anchors.json").then((response) => (response.ok ? response.json() : {})).catch(() => ({}));
  const places = moved[guide] ?? {};
  const to = Object.hasOwn(places, id) && new URL(places[id], location.href);
  // On this page only under a new name.
  if (to && (to.pathname !== location.pathname || to.hash)) location.replace(to);
};
if (guide) {
  follow();
  addEventListener("hashchange", follow);
}

// Search, from the index the build writes (lib/docs-search.js). It loads the
// first time the box is used, so pages that never search pay nothing for it.
const SHOWN = 8;
const search = document.querySelector(".docs-search");
if (search) {
  const input = search.querySelector("input");
  const list = search.querySelector(".docs-search-results");
  const status = search.querySelector("[role=status]");
  search.hidden = false;
  let pagefind;
  const load = () => (pagefind ??= import(/* @vite-ignore */ new URL("/pagefind/pagefind.js", location.href).href)
    .then(async (module) => { await module.options(OPTIONS); return module; })
    .catch(() => null));

  const escape = (text) => text.replace(/[&<>"]/g, (character) => `&${{ "&": "amp", "<": "lt", ">": "gt", '"': "quot" }[character]};`);
  // Pagefind marks the matched words with <mark> in excerpts it escaped itself.
  const result = ({ url, meta, excerpt }) =>
    `<li><a href="${escape(url)}">${meta.page ? `<span class="result-page">${escape(meta.page)}</span>` : ""}<span class="result-title">${escape(meta.title)}</span><span class="result-excerpt">${excerpt.replace(/^(?:[,;:!?)\]…–—→]|\.(?=\s)|\s)+/u, "")}</span></a></li>`;

  const show = (html, message) => {
    list.innerHTML = html;
    list.hidden = !html;
    status.textContent = message;
  };

  let query = 0;
  let waiting;
  const run = async () => {
    const term = input.value.trim();
    const asked = ++query;
    if (!term) return show("", "");
    const module = await load();
    if (asked !== query) return;
    if (!module) return show(`<li class="result-empty">Search isn't available here. Use the page list instead.</li>`, "Search isn't available");
    const found = await searchDocs(module, term);
    const items = await Promise.all(found.slice(0, SHOWN).map((hit) => hit.data()));
    if (asked !== query) return;
    show(items.length ? items.map(result).join("") : `<li class="result-empty">Nothing matches “${escape(term)}”.</li>`,
      items.length ? `${items.length} ${items.length === 1 ? "result" : "results"}` : "No results");
  };

  input.addEventListener("focus", load, { once: true });
  input.addEventListener("input", () => {
    clearTimeout(waiting);
    waiting = setTimeout(run, input.value.trim() ? 120 : 0);
  });
  input.addEventListener("keydown", (event) => {
    if (event.key === "ArrowDown") {
      list.querySelector("a")?.focus();
      event.preventDefault();
    } else if (event.key === "Enter" && !event.isComposing) {
      // The best result, once it answers what's typed now.
      event.preventDefault();
      clearTimeout(waiting);
      run().then(() => list.querySelector("a")?.click());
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
  // A result on this page scrolls to its section, out from under the list.
  list.addEventListener("click", (event) => {
    if (!event.target.closest("a")) return;
    list.hidden = true;
    input.blur();
  });
  // Safari doesn't focus a link that's clicked, so pressing one would close the
  // results before the click arrives; the box keeps the focus instead.
  list.addEventListener("mousedown", (event) => event.preventDefault());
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
