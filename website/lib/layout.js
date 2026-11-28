import { readFileSync } from "node:fs";
import { INSTALL_GUIDE } from "./release.js";

const install = `<li><a class="button primary compact" href="${INSTALL_GUIDE}">Install</a></li>`;

export function renderLayout(html, root, { feature = false } = {}) {
  return html.replace(/<!--site-(head|header|footer|viewer)-->/g, (_, name) =>
    readFileSync(new URL(`layout/${name}.html`, root), "utf8").trimEnd()
      .replaceAll("<!--home-path-->", feature ? "../" : "")
      .replace("<!--header-install-->", feature ? "" : install),
  );
}
