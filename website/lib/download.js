// The download page: each platform's file from the latest release, the
// install commands from the installation guide, every file's SHA-256 and the
// system requirements. Without a readable release, the page links to the
// guide and the releases page rather than to files it can't vouch for.
import { readFileSync } from "node:fs";
import { escapeHtml } from "./html.js";
import { logo } from "./icons.js";
import { INSTALL_GUIDE, releaseAssetUrl, releaseVersion } from "./release.js";

export const DOWNLOAD_PATH = "download/";
const releases = "https://github.com/CarsonBurke/cagents/releases";

// A release's files, by platform, as the publisher names them. The first is
// the one most people want; `sums` is the manifest that lists them.
const FILES = {
  linux: {
    sums: "SHA256SUMS",
    files: [
      { name: () => "cagents-x86_64.AppImage", label: "AppImage", action: "Download the AppImage", detail: "Open it and it installs cagents for your account. Updates arrive in the app." },
      { name: (v) => `cagents_${v}_amd64.deb`, label: "Debian package", detail: "For Debian and Ubuntu. Install it, and each later release, with apt; it doesn't update in the app." },
      { name: (v) => `cagents-browserless_${v}_amd64.deb`, label: "Debian package without the browser", detail: "The same app without the integrated browser; links open in your default browser." },
      { name: (v) => `cagents-${v}-x86_64-unknown-linux-gnu.tar.gz`, label: "Portable archive", detail: "Unpack it and run bin/cagents, or hand it to the verified installer." },
      { name: (v) => `ceditor-${v}-x86_64-unknown-linux-gnu.tar.gz`, label: "Ceditor on its own", detail: "The editor without cagents. cagents already includes it." },
    ],
  },
  mac: {
    sums: "SHA256SUMS-macos",
    files: [
      { name: () => "Cagents-arm64.dmg", label: "Disk image", action: "Download the disk image", detail: "Drag Cagents to Applications and open it. It installs the cagents command and its background service on first launch." },
      { name: (v) => `cagents-${v}-aarch64-apple-darwin.tar.gz`, label: "Archive for the Terminal installer", detail: "What the command below downloads and checks." },
    ],
  },
};

// The release's uploaded files, with their address, size and SHA-256.
export function releaseFiles(release) {
  const version = releaseVersion(release);
  if (!version) return null;
  const assets = new Map(release.assets.map((asset) => [asset.name, asset]));
  return Object.fromEntries(Object.entries(FILES).map(([platform, { sums, files }]) => [platform, {
    sums: releaseAssetUrl(release, sums),
    sumsName: sums,
    files: files.map((file) => {
      const name = file.name(version);
      const href = releaseAssetUrl(release, name);
      if (!href) return null;
      const { size, digest } = assets.get(name);
      const sha256 = /^sha256:([0-9a-f]{64})$/.exec(digest ?? "")?.[1] ?? null;
      return { ...file, name, href, size: Number.isFinite(size) ? size : null, sha256 };
    }).filter(Boolean),
  }]));
}

// Sizes as file managers show them: decimal megabytes.
export const formatSize = (bytes) => `${Math.round(bytes / 1e6)} MB`;

const longDate = new Intl.DateTimeFormat("en-US", { dateStyle: "long", timeZone: "UTC" });

// The files the guide's macOS command downloads from the release it names.
const MAC_COMMAND_FILES = [(v) => `cagents-${v}-aarch64-apple-darwin.tar.gz`, () => "install-macos.sh", () => "SHA256SUMS-macos"];

// The installation guide's own commands, so the page and the guide can't
// disagree. The macOS one names a release: the page names the latest when it
// has every file the command downloads, and otherwise keeps the guide's.
export const installCommands = (root, release) =>
  commandsFromGuide(readFileSync(new URL("../docs/installation.md", root), "utf8"), release);

export function commandsFromGuide(guide, release) {
  const block = (after) => {
    const start = guide.indexOf(after);
    const match = start < 0 ? null : /```sh\n([\s\S]*?)\n```/.exec(guide.slice(start));
    if (!match) throw new Error(`docs/installation.md has no sh block after "${after}"`);
    return match[1];
  };
  const linux = block("## Install with the verified installer");
  const mac = block("**Install from Terminal.**");
  const pinned = /^( *tag=')v\d+\.\d+\.\d+(')$/m;
  if (!pinned.test(mac)) throw new Error("the macOS install command in docs/installation.md no longer pins tag='vX.Y.Z'");
  const version = releaseVersion(release);
  const complete = version && MAC_COMMAND_FILES.every((name) => releaseAssetUrl(release, name(version)));
  return { linux, mac: complete ? mac.replace(pinned, `$1v${version}$2`) : mac };
}

// A command keeps its lines, so its box scrolls sideways; it takes keyboard
// focus so it can, and the page's script adds a copy button beside it.
const code = (text, label) =>
  `<div class="code-block"><pre tabindex="0" role="region" aria-label="${escapeHtml(label)}"><code>${escapeHtml(text)}</code></pre></div>`;

function fileRow(file) {
  const size = file.size === null ? "" : ` <span class="file-size">${formatSize(file.size)}</span>`;
  return `<li><a class="file-link" href="${escapeHtml(file.href)}">${escapeHtml(file.label)}</a>${size}<p>${escapeHtml(file.detail)}</p></li>`;
}

const PLATFORMS = {
  linux: {
    id: "linux",
    name: "Linux",
    summary: "For x86_64 computers with glibc 2.35 or newer and a Wayland session.",
    steps: [
      "Download the AppImage.",
      "In your file manager, allow it to run as a program, then open it.",
      "It installs cagents for your account and opens it. You can delete the download afterwards.",
    ],
    guide: `${INSTALL_GUIDE}#linux-appimage`,
    fallback: `${INSTALL_GUIDE}#install-with-the-verified-installer`,
  },
  mac: {
    id: "macos",
    name: "macOS",
    summary: "For Apple Silicon Macs with macOS 13 or newer. It has no built-in browser; links open in your default browser.",
    steps: [
      "Download the disk image, open it and drag Cagents to Applications.",
      "Open Cagents from Applications. If macOS blocks it, open System Settings, go to Privacy & Security and choose Open Anyway.",
      "The first launch installs the cagents command and starts its background service.",
    ],
    guide: `${INSTALL_GUIDE}#install-on-apple-silicon-macos`,
    fallback: `${INSTALL_GUIDE}#install-on-apple-silicon-macos`,
  },
};

function platformCard(key, files) {
  const platform = PLATFORMS[key];
  const [primary, ...others] = files?.[key].files ?? [];
  const button = primary
    ? `<a class="button primary" href="${escapeHtml(primary.href)}">${escapeHtml(primary.action)}${primary.size === null ? "" : `<span class="button-meta">${formatSize(primary.size)}</span>`}</a>`
    : `<a class="button primary" href="${escapeHtml(platform.fallback)}">Install steps</a>`;
  const steps = primary
    ? `<ol class="steps">${platform.steps.map((step) => `<li>${escapeHtml(step)}</li>`).join("")}</ol>`
    : "";
  const more = others.length
    ? `<h3 id="${platform.id}-formats">Other formats</h3>
            <ul class="file-list" aria-labelledby="${platform.id}-formats">${others.map(fileRow).join("")}</ul>`
    : "";
  return `<article class="platform-card" id="${platform.id}" data-download-item="${key}" aria-labelledby="${platform.id}-title">
            <h2 id="${platform.id}-title">${logo(key)}${platform.name}<span class="yours" data-for="${key}">Your system</span></h2>
            <p>${escapeHtml(platform.summary)}</p>
            <div class="platform-action">${button}</div>
            ${steps}
            ${more}
            ${primary ? `<a class="arrow-link" href="${escapeHtml(platform.guide)}">Read the ${platform.name} install guide</a>` : ""}
          </article>`;
}

function checksumTable(files) {
  if (!files) {
    return `<p>Each release lists its files' SHA-256 in <code>SHA256SUMS</code> for Linux and <code>SHA256SUMS-macos</code> for macOS.</p>
        <a class="arrow-link" href="${releases}/latest">See the latest release's files</a>`;
  }
  const rows = Object.entries(files).flatMap(([key, { files: list }]) => list.filter(({ sha256 }) => sha256).map((file) =>
    `<tr><th scope="row">${escapeHtml(file.name)}<span class="file-platform">${PLATFORMS[key].name}</span></th><td><code class="digest">${file.sha256}</code></td></tr>`));
  const manifests = Object.values(files).filter(({ sums }) => sums)
    .map(({ sums, sumsName }) => `<li><a class="arrow-link" href="${escapeHtml(sums)}">${escapeHtml(sumsName)}</a></li>`);
  return `${rows.length ? `<div class="support-table checksum-table">
          <table>
            <thead><tr><th scope="col">File</th><th scope="col">SHA-256</th></tr></thead>
            <tbody>${rows.join("")}</tbody>
          </table>
        </div>` : ""}
        <ul class="manifest-links" aria-label="Checksum manifests">${manifests.join("")}</ul>`;
}

// The commands that check a download against its manifest, from the folder
// it was saved to.
function verifyCommands(files) {
  const manifest = (platform, name) => files?.[platform].sums ?? `${releases}/latest/download/${name}`;
  return {
    linux: `cd ~/Downloads\ncurl -fsSLO ${manifest("linux", "SHA256SUMS")}\nsha256sum --check --ignore-missing SHA256SUMS`,
    mac: `cd ~/Downloads\ncurl -fsSLO ${manifest("mac", "SHA256SUMS-macos")}\nawk '$2 == "Cagents-arm64.dmg"' SHA256SUMS-macos | shasum -a 256 -c`,
  };
}

export function renderDownloadPage(html, { root, release }) {
  const files = releaseFiles(release);
  const version = releaseVersion(release);
  const published = typeof release?.published_at === "string" && !Number.isNaN(Date.parse(release.published_at))
    ? release.published_at : null;
  const about = version
    ? `Version ${version}${published ? `, released <time datetime="${published.slice(0, 10)}">${longDate.format(new Date(published))}</time>` : ""}. Free and MIT licensed, in beta on x86_64 Linux and Apple Silicon Macs.`
    : "The latest release, free and MIT licensed, in beta on x86_64 Linux and Apple Silicon Macs.";
  const notes = version
    ? `<a class="arrow-link" href="/releases/#v${version}">What's new in ${version}</a>`
    : `<a class="arrow-link" href="/releases/">Release notes</a>`;
  const commands = installCommands(root, release);
  const verify = verifyCommands(files);
  return html
    .replace("<!--download-about-->", () => about)
    .replace("<!--download-notes-->", () => notes)
    .replace("<!--download-platforms-->", () => `${platformCard("linux", files)}\n          ${platformCard("mac", files)}`)
    .replace("<!--install-linux-->", () => code(commands.linux, "Linux install command"))
    .replace("<!--install-mac-->", () => code(commands.mac, "macOS install command"))
    .replace("<!--verify-linux-->", () => code(verify.linux, "Linux check command"))
    .replace("<!--verify-mac-->", () => code(verify.mac, "macOS check command"))
    .replace("<!--download-checksums-->", () => checksumTable(files))
    .replace(/<!--(?:download|install|verify)-[a-z]+-->/, (left) => {
      throw new Error(`download/index.html has a placeholder the build doesn't know: ${left}`);
    });
}
