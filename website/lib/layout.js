import { readFileSync } from "node:fs";
import { icon } from "./icons.js";
import { renderFeaturesMenu, renderFooterFeatures } from "./nav.js";
import { INSTALL_GUIDE } from "./release.js";

// The visitor's own download, filled in by renderDownloads; elsewhere, the
// install guide. iPhones get none (see styles.css).
// The header's short label names the platform to assistive technology.
const download = (label, name = () => "") => `<a class="button primary compact" data-for="linux" href="%%linux.href%%"${name("linux")}>${label("linux")}</a>
          <a class="button primary compact" data-for="mac" href="%%mac.href%%"${name("mac")}>${label("mac")}</a>
          <a class="button primary compact" data-for="other android" href="${INSTALL_GUIDE}">Install</a>`;

// A page's install action for the visitor's system, as on the home page:
// their download, or the install guide. An iPhone gets a note instead.
export function installButtons() {
  return `<p class="actions-note" data-for="ios">cagents runs on your computer; open this page on Linux or a Mac.</p>
            <a class="button primary" data-for="other android" href="${INSTALL_GUIDE}">Install cagents</a>
            <a class="button primary" data-for="linux" href="%%linux.href%%">%%linux.button%%</a>
            <a class="button primary" data-for="mac" href="%%mac.href%%">%%mac.button%%</a>`;
}

// `feature` names the feature page being rendered, if it is one. Every link
// between pages is absolute, so a page reads the same at any depth, the
// not-found page included.
export function renderLayout(html, root, { feature, home = false } = {}) {
  return html.replace(/<!--site-(head|header|footer|viewer|closing)-->/g, (_, name) =>
    readFileSync(new URL(`layout/${name}.html`, root), "utf8").trimEnd()
      // The home page's logo scrolls back to the top rather than reloading.
      .replaceAll('<a class="brand" href="/">', home ? '<a class="brand" href="#top">' : '<a class="brand" href="/">')
      .replace("<!--footer-features-->", () => renderFooterFeatures())
      .replace("<!--features-menu-->", () => renderFeaturesMenu({ current: feature }))
      .replace("<!--features-sheet-->", () => renderFeaturesMenu({ current: feature, scope: "sheet" }))
      .replaceAll(/<!--icon:([a-z]+)-->/g, (_, name) => icon(name))
      .replace("<!--header-download-->", () => download((platform) => `%%${platform}.nav%%`, (platform) => ` aria-label="%%${platform}.button%%"`))
      .replace("<!--sheet-download-->", () => download((platform) => `%%${platform}.button%%`)),
  );
}
