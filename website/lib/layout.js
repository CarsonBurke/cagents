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

// `feature` names the feature page being rendered, or is undefined for the
// home page.
export function renderLayout(html, root, { feature } = {}) {
  const home = feature ? "../" : "";
  return html.replace(/<!--site-(head|header|footer|viewer)-->/g, (_, name) =>
    readFileSync(new URL(`layout/${name}.html`, root), "utf8").trimEnd()
      .replaceAll("<!--home-link-->", feature ? "../" : "#top")
      .replaceAll("<!--home-path-->", home)
      .replace("<!--footer-features-->", () => renderFooterFeatures({ home }))
      .replace("<!--features-menu-->", () => renderFeaturesMenu({ home, current: feature }))
      .replace("<!--features-sheet-->", () => renderFeaturesMenu({ home, current: feature, scope: "sheet" }))
      .replaceAll(/<!--icon:([a-z]+)-->/g, (_, name) => icon(name))
      .replace("<!--header-download-->", () => download((platform) => `%%${platform}.nav%%`, (platform) => ` aria-label="%%${platform}.button%%"`))
      .replace("<!--sheet-download-->", () => download((platform) => `%%${platform}.button%%`)),
  );
}
