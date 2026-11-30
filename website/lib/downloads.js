// Fills the page's download placeholders from the latest release: each
// platform's link and wording, the QR code for the Android section, and the
// inline script that tells the page which platform the visitor is on.
import { detectPlatform } from "../src/platform.js";
import { escapeHtml } from "./html.js";
import { arrowLink } from "./links.js";
import { qrSvg } from "./qr.js";
import { downloadLinks } from "./release.js";

export const SITE = "https://cagents.carsonburke.com/";

// The platforms main.js and the head script can name; "other" is everything
// cagents has no build for.
export const VISITOR_PLATFORMS = ["linux", "mac", "android", "ios", "other"];

const macGuide = "https://github.com/CarsonBurke/cagents/blob/main/docs/installation.md#install-on-apple-silicon-macos";

// The words for each platform, depending on whether its file is released yet.
// `note` is trusted HTML shown under the hero button; empty hides it.
const WORDING = {
  linux: {
    direct: {
      button: "Download for Linux",
      nav: "Download",
      action: "Download the AppImage",
      detail: "One AppImage for x86_64. It installs cagents the first time it runs.",
      note: "",
    },
    guide: {
      button: "Install on Linux",
      nav: "Install",
      action: "Install steps",
      detail: "For x86_64, with a verified installer and Debian packages.",
      note: "",
    },
  },
  mac: {
    direct: {
      button: "Download for macOS",
      nav: "Download",
      action: "Download the disk image",
      detail: "For Apple Silicon Macs with macOS 11 or newer and Git 2.36 or newer. On first launch, choose Open Anyway in Privacy & Security.",
      note: `On first launch, choose Open Anyway in Privacy &amp; Security. ${arrowLink(macGuide, "Install steps")}`,
    },
    guide: {
      button: "Install on macOS",
      nav: "Install",
      action: "Install steps",
      detail: "For Apple Silicon Macs with macOS 11 or newer and Git 2.36 or newer.",
      note: "Installed from Terminal.",
    },
  },
  android: {
    direct: {
      button: "Get the Android app",
      heroHref: null,
      section: "Download for Android",
      action: "Download the APK",
      detail: "Follow your computer's agents and answer them from your phone.",
      note: "Android asks you to allow installs from your browser the first time.",
    },
    // No release carries the APK yet: say so, and offer the source build.
    guide: {
      button: "About the Android app",
      heroHref: "#android",
      section: "Build it from source",
      action: "Build from source",
      detail: "Not released yet. Build the APK from source to follow your computer's agents from your phone.",
      note: "The Android app isn't released yet. You can build it from source.",
    },
  },
};

export function downloadOffers(release) {
  const links = downloadLinks(release);
  return Object.fromEntries(
    Object.entries(links).map(([platform, link]) => {
      const wording = WORDING[platform][link.direct ? "direct" : "guide"];
      return [platform, { ...link, ...wording, heroHref: wording.heroHref ?? link.href }];
    }),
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

// The download list's phone entry: a QR code that opens the Android section
// on the phone. Shown only once there is an APK to download there.
function androidQrItem() {
  const qr = qrSvg(`${SITE}#android`, { label: "QR code for cagents.carsonburke.com/#android, the Android app's section" });
  return `<li class="download download-qr">
              ${qr}
              <div>
                <h3>On your phone</h3>
                <p>Follow your agents from Android</p>
              </div>
            </li>`;
}

const FIELDS = /%%(linux|mac|android)\.(href|heroHref|button|nav|section|action|detail|note)%%/g;

// Replaces `%%PLATFORM.FIELD%%`, `<!--platform-script-->` and
// `<!--qr:android-->` in the page.
export function renderDownloads(html, { release }) {
  const offers = downloadOffers(release);
  return html
    .replace(FIELDS, (_, platform, field) => {
      const value = offers[platform][field];
      return field === "note" ? value : escapeHtml(value);
    })
    .replace("<!--platform-script-->", platformScript())
    .replace("<!--qr:android-->", offers.android.direct ? androidQrItem() : "")
    .replace(/%%[^%\s]*%%|<!--(?:platform-script|qr:[a-z]+)-->/, (left) => {
      throw new Error(`index.html has a download placeholder the build doesn't know: ${left}`);
    });
}
