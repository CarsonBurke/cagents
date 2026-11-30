// The Features menu: every feature page, grouped, with its icon and one line
// about it. The header shows it as a panel under "Features"; the small-screen
// menu lists the same pages.
import { escapeHtml } from "./html.js";
import { features, GROUPS } from "./features.js";
import { icon } from "./icons.js";

function item(key, page, home, current) {
  const here = key === current ? ` aria-current="page"` : "";
  return `<li><a class="menu-item" href="${home}${page.path}"${here}>${icon(page.icon, "menu-icon")}<span><span class="menu-name">${escapeHtml(page.name)}</span><span class="menu-summary">${escapeHtml(page.summary)}</span></span></a></li>`;
}

// `scope` keeps the group headings' ids unique where a page lists the menu
// more than once.
export function renderFeaturesMenu({ home = "", current, scope = "menu" } = {}) {
  const groups = GROUPS.map((group) => {
    const pages = Object.entries(features).filter(([, page]) => page.group === group);
    if (!pages.length) return "";
    const id = `${scope}-group-${group.toLowerCase()}`;
    return `<div class="menu-group"><p class="menu-heading" id="${id}">${escapeHtml(group)}</p><ul aria-labelledby="${id}">${pages.map(([key, page]) => item(key, page, home, current)).join("")}</ul></div>`;
  });
  return groups.join("");
}

export function renderFooterFeatures({ home = "" } = {}) {
  return Object.values(features).map((page) => `<li><a href="${home}${page.path}">${escapeHtml(page.name)}</a></li>`).join("");
}
