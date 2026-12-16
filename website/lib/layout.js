import { readFileSync } from "node:fs";
import { icon } from "./icons.js";
import { renderFeaturesMenu, renderFooterFeatures } from "./nav.js";
import { DOWNLOAD_PATH } from "./download.js";

// The navigation's download action leads to the download page, which shows
// every platform's file, its checksum and the requirements. Phones and
// tablets get none (see styles.css).
const download = (label, page) =>
  `<a class="button primary compact" href="/${DOWNLOAD_PATH}"${page === "download" ? ' aria-current="page"' : ""}>${label}</a>`;

// A page's install action for the visitor's system: their download, named by
// its platform, or the download page. Phones and tablets get none.
export function installButtons() {
  return `<a class="button primary" data-for="other" href="/${DOWNLOAD_PATH}">${icon("download")}Download cagents</a>
            <a class="button primary" data-for="linux" href="%%linux.href%%" aria-label="%%linux.button%%">${icon("download")}Linux</a>
            <a class="button primary" data-for="mac" href="%%mac.href%%" aria-label="%%mac.button%%">${icon("download")}macOS</a>`;
}

// `feature` names the feature page being rendered, if it is one. Every link
// between pages is absolute, so a page reads the same at any depth, the
// not-found page included.
export function renderLayout(html, root, { feature, page, home = false } = {}) {
  return html.replace(/<!--site-(head|header|footer|viewer|closing)-->/g, (_, name) =>
    readFileSync(new URL(`layout/${name}.html`, root), "utf8").trimEnd()
      // The home page's logo scrolls back to the top rather than reloading.
      .replaceAll('<a class="brand" href="/">', home ? '<a class="brand" href="#top">' : '<a class="brand" href="/">')
      .replace("<!--footer-features-->", () => renderFooterFeatures())
      .replace("<!--features-menu-->", () => renderFeaturesMenu({ current: feature }))
      .replace("<!--features-sheet-->", () => renderFeaturesMenu({ current: feature, scope: "sheet" }))
      .replaceAll(/<!--icon:([a-z]+)-->/g, (_, name) => icon(name))
      // Every docs page is under Docs.
      .replaceAll('<a href="/docs/">Docs</a>', page === "docs" || page?.startsWith("doc-") ? `<a href="/docs/" aria-current="${page === "docs" ? "page" : "true"}">Docs</a>` : '<a href="/docs/">Docs</a>')
      .replace("<!--header-download-->", () => download("Download", page))
      .replace("<!--sheet-download-->", () => download("Download cagents", page)),
  ).replaceAll("<!--install-buttons-->", installButtons);
}
