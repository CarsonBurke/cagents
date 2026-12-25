// Fills the page's download placeholders from the latest release: each
// platform's link and wording, and the inline script that tells the page
// which platform the visitor is on.
import { detectPlatform } from "../src/platform.js";
import { escapeHtml } from "./html.js";
import { arrowLink } from "./links.js";
import { downloadLinks } from "./release.js";

export const SITE = "https://cagents.carsonburke.com/";

// The platforms main.js and the head script can name; "other" is everything
// cagents has no build for.
export const VISITOR_PLATFORMS = ["linux", "mac", "mobile", "other"];

const linuxSteps = "/download/#linux";
const macSteps = "/download/#macos";

// The words for each platform, depending on whether its file is released yet.
// `note` is trusted HTML shown under the hero button; empty hides it.
const WORDING = {
  linux: {
    direct: {
      button: "Download for Linux",
      action: "Download the AppImage",
      detail: "One AppImage for x86_64. Allow it to run as a program, then open it to install cagents.",
      note: `Before you open the file, allow it to run as a program in its properties. ${arrowLink(linuxSteps, "Install steps")}`,
    },
    guide: {
      button: "Install on Linux",
      action: "Install steps",
      detail: "For x86_64, with a verified installer and Debian packages.",
      note: "",
    },
  },
  mac: {
    direct: {
      button: "Download for macOS",
      action: "Download the disk image",
      detail: "For Apple Silicon Macs with macOS 13 or newer and Git 2.36 or newer. On first launch, choose Open Anyway in Privacy & Security.",
      note: `For Apple Silicon (M1 or newer). On first launch, choose Open Anyway in Privacy &amp; Security. ${arrowLink(macSteps, "Install steps")}`,
    },
    guide: {
      button: "Install on macOS",
      action: "Install steps",
      detail: "For Apple Silicon Macs with macOS 13 or newer and Git 2.36 or newer.",
      note: "For Apple Silicon (M1 or newer). Installed from Terminal.",
    },
  },
};

export function downloadOffers(release) {
  const links = downloadLinks(release);
  return Object.fromEntries(
    Object.entries(links).map(([platform, link]) => [platform, { ...link, ...WORDING[platform][link.direct ? "direct" : "guide"] }]),
  );
}

// Runs before first paint, so the page shows the visitor's own download
// without swapping labels after load. main.js refines it with the processor
// architecture where the browser reports one.
export function platformScript() {
  return `<script>(() => {
  const detectPlatform = ${detectPlatform.toString()};
  try {
    const nav = navigator;
    document.documentElement.dataset.platform = detectPlatform({
      uaPlatform: nav.userAgentData?.platform ?? "",
      platform: nav.platform ?? "",
      userAgent: nav.userAgent ?? "",
      maxTouchPoints: nav.maxTouchPoints ?? 0,
      coarsePointer: matchMedia("(pointer: coarse)").matches,
    });
  } catch {}
})();</script>`;
}

const FIELDS = /%%(linux|mac)\.(href|button|action|detail|note)%%/g;

// Replaces `%%PLATFORM.FIELD%%` and `<!--platform-script-->` in the page.
export function renderDownloads(html, { release }) {
  const offers = downloadOffers(release);
  return html
    .replace(FIELDS, (_, platform, field) => {
      const value = offers[platform][field];
      return field === "note" ? value : escapeHtml(value);
    })
    .replace("<!--platform-script-->", platformScript())
    .replace(/%%[^%\s]*%%|<!--platform-script-->/, (left) => {
      throw new Error(`index.html has a download placeholder the build doesn't know: ${left}`);
    });
}
