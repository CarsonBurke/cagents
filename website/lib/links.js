// Text links on the site are one pattern: bold, in the accent colour, with a
// trailing arrow that grows a shaft and nudges toward its target on hover.
// Pages write `<a class="arrow-link" href="…">Label</a>` and the build adds the
// arrow, so no page hand-writes its SVG or a text arrow.
import { escapeHtml } from "./html.js";

// A chevron, and a shaft that appears beside it on hover. The down arrow, for
// links within the page, is the same drawing turned a quarter.
export const ARROW = `<svg class="arrow" viewBox="0 0 12 12" aria-hidden="true"><path class="arrow-shaft" d="M1.5 6h7" /><path class="arrow-head" d="M4.5 2.25 8.25 6 4.5 9.75" /></svg>`;

const ANCHOR = /<a\b([^>]*\bclass="(?:[^"]*\s)?arrow-link(?:\s[^"]*)?"[^>]*)>([\s\S]*?)<\/a>/g;

// The label's last word and the arrow never part at a line break, so a
// wrapped link ends in its arrow rather than starting a line with it.
function withArrow(label) {
  const text = label.trim();
  if (text.includes("<")) throw new Error(`an arrow link's label must be text: ${text}`);
  const split = text.lastIndexOf(" ");
  const head = split < 0 ? "" : text.slice(0, split + 1);
  return `${head}<span class="arrow-tail">${text.slice(split + 1)}${ARROW}</span>`;
}

export function renderArrowLinks(html) {
  const rendered = html.replace(ANCHOR, (anchor, attributes, label) =>
    label.includes('class="arrow-tail"') ? anchor : `<a${attributes}>${withArrow(label)}</a>`,
  );
  // An arrow link the pattern above can't read would ship without its arrow.
  for (const [anchor] of rendered.matchAll(/<a\b[^>]*arrow-link[\s\S]*?<\/a>/g)) {
    if (!anchor.includes('class="arrow-tail"')) throw new Error(`can't draw the arrow of ${anchor}`);
  }
  return rendered;
}

export function arrowLink(href, label) {
  return renderArrowLinks(`<a class="arrow-link" href="${escapeHtml(href)}">${escapeHtml(label)}</a>`);
}
