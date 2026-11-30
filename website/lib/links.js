// Text links on the site are one pattern: bold, in the accent colour, with a
// trailing arrow that grows a shaft and nudges toward its target on hover.
// Pages write `<a class="arrow-link" href="…">Label</a>` and the build adds the
// arrow, so no page hand-writes its SVG or a text arrow.
import { escapeHtml } from "./html.js";

// A chevron, and a shaft that appears beside it on hover. The down arrow, for
// links within the page, is the same drawing turned a quarter.
const ARROW = `<svg class="arrow" viewBox="0 0 12 12" aria-hidden="true"><path class="arrow-shaft" d="M1.5 6h7" /><path class="arrow-head" d="M4.5 2.25 8.25 6 4.5 9.75" /></svg>`;

const ANCHOR = /<a\b([^>]*\bclass="(?:[^"]*\s)?arrow-link(?:\s[^"]*)?")([^>]*)>([\s\S]*?)<\/a>/g;

export function renderArrowLinks(html) {
  return html.replace(ANCHOR, (anchor, before, after, label) =>
    label.includes('class="arrow"') ? anchor : `<a${before}${after}><span>${label.trim()}</span>${ARROW}</a>`,
  );
}

export function arrowLink(href, label) {
  return renderArrowLinks(`<a class="arrow-link" href="${escapeHtml(href)}">${escapeHtml(label)}</a>`);
}
