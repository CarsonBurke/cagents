import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { commandsFromGuide, formatSize, installCommands, releaseFiles } from "../lib/download.js";
import { SITE } from "../lib/downloads.js";
import { renderSitePage } from "../lib/page.js";
import { renderSitemap } from "../lib/pages.js";
import { loadScreens } from "../lib/screens.js";

const root = new URL("../", import.meta.url);
const source = readFileSync(new URL("download/index.html", root), "utf8");
const guide = readFileSync(new URL("../docs/installation.md", root), "utf8");
const render = (release) => renderSitePage(source, { root, screens: loadScreens(root), release, page: "download" });
const digest = (seed) => seed.repeat(64).slice(0, 64);

// The latest release as GitHub's API describes it, trimmed to what the build reads.
const names = [
  "cagents-x86_64.AppImage", "cagents_0.2.6_amd64.deb", "cagents-browserless_0.2.6_amd64.deb",
  "cagents-0.2.6-x86_64-unknown-linux-gnu.tar.gz", "ceditor-0.2.6-x86_64-unknown-linux-gnu.tar.gz",
  "Cagents-arm64.dmg", "cagents-0.2.6-aarch64-apple-darwin.tar.gz", "SHA256SUMS", "SHA256SUMS-macos",
  "install.sh", "install-macos.sh",
];
const release = {
  tag_name: "v0.2.6",
  published_at: "2026-11-29T19:03:04Z",
  assets: names.map((name, index) => ({ name, state: "uploaded", size: 153725432 - index * 1e6, digest: `sha256:${digest(String(index))}` })),
};
const download = (name) => `https://github.com/CarsonBurke/cagents/releases/download/v0.2.6/${name}`;
const structured = (html) => JSON.parse(html.match(/<script type="application\/ld\+json">([^<]+)<\/script>/)[1])["@graph"];

test("each platform offers the release's own file, with its size, and the other formats", () => {
  const html = render(release);
  assert.ok(html.includes(`<a class="button primary" href="${download("cagents-x86_64.AppImage")}">Download the AppImage<span class="button-meta">154 MB</span></a>`));
  assert.ok(html.includes(`href="${download("Cagents-arm64.dmg")}">Download the disk image`));
  for (const name of names.slice(1, 5)) assert.ok(html.includes(`<a class="file-link" href="${download(name)}">`), name);
  assert.match(html, /Version 0\.2\.6, released <time datetime="2026-11-29">November 29, 2026<\/time>/);
  assert.ok(html.includes('href="/releases/#v0.2.6"'), "it links the release's notes");
  assert.doesNotMatch(html, /%%|<!--(?:download|install|verify)-/);
  assert.equal(formatSize(153725432), "154 MB");
  // A file GitHub reports no size for is still offered, without one.
  const unsized = { ...release, assets: release.assets.map((asset) => asset.name === "Cagents-arm64.dmg" ? { ...asset, size: undefined } : asset) };
  assert.ok(render(unsized).includes(`href="${download("Cagents-arm64.dmg")}">Download the disk image</a>`));
});

test("the checksum table lists every offered file with GitHub's SHA-256, and its manifests", () => {
  const html = render(release);
  const files = releaseFiles(release);
  const offered = [...files.linux.files, ...files.mac.files];
  assert.equal(offered.length, 7);
  const table = html.match(/<div class="support-table checksum-table">[\s\S]*?<\/table>/)[0];
  for (const file of offered) {
    assert.ok(table.includes(`<th scope="row">${file.name}<span`), file.name);
    assert.ok(table.includes(`<code class="digest">${file.sha256}</code>`), file.name);
  }
  assert.ok(html.includes(`href="${download("SHA256SUMS")}"`));
  assert.ok(html.includes(`curl -fsSLO ${download("SHA256SUMS-macos")}`));
  // A file GitHub reports no digest for has no row rather than an empty one.
  const partial = { ...release, assets: release.assets.map((asset) => asset.name === "Cagents-arm64.dmg" ? { ...asset, digest: null } : asset) };
  assert.doesNotMatch(render(partial).match(/<table>[\s\S]*?<\/table>/)[0], /<th scope="row">Cagents-arm64\.dmg/);
});

test("the install commands are the installation guide's, the macOS one naming the latest release", () => {
  const html = render(release);
  const commands = installCommands(root, release);
  assert.ok(guide.includes(commands.linux), "the Linux command is the guide's verbatim");
  assert.match(commands.mac, /^  tag='v0\.2\.6'$/m);
  assert.equal(commands.mac.replace("tag='v0.2.6'", ""), installCommands(root, null).mac.replace(/tag='v\d+\.\d+\.\d+'/, ""));
  assert.ok(html.includes("sha256sum --strict --check selected-checksums"));
  assert.ok(html.includes("shasum -a 256 -c selected-checksums"));
  assert.match(html, /tag='v0\.2\.6'/);
  // Each command is its own focusable box, named for screen readers.
  for (const label of ["Linux install", "macOS install", "Linux check", "macOS check"]) {
    assert.ok(html.includes(`<pre tabindex="0" role="region" aria-label="${label} command">`), label);
  }
});

test("a release still uploading its macOS files keeps the guide's macOS command", () => {
  const guideTag = /tag='(v\d+\.\d+\.\d+)'/.exec(guide)[1];
  const later = { ...release, tag_name: "v9.9.9", assets: release.assets.map((asset) => ({ ...asset, name: asset.name.replace("0.2.6", "9.9.9") })) };
  assert.match(commandsFromGuide(guide, later).mac, /tag='v9\.9\.9'/);
  const partial = { ...later, assets: later.assets.filter(({ name }) => name !== "install-macos.sh") };
  assert.ok(commandsFromGuide(guide, partial).mac.includes(`tag='${guideTag}'`));
});

test("a guide that loses a command fails the build rather than showing none", () => {
  assert.throws(() => commandsFromGuide(guide.replace("**Install from Terminal.**", "Install from Terminal."), release),
    /no sh block after "\*\*Install from Terminal\.\*\*"/);
  assert.throws(() => commandsFromGuide(guide.replace(/tag='v\d+\.\d+\.\d+'/, 'tag="$1"'), release), /no longer pins/);
});

test("without a readable release, the page links to the guides and names no version or file", () => {
  const html = render(null);
  assert.doesNotMatch(html.replace(/<pre[\s\S]*?<\/pre>/g, ""), /releases\/download\//);
  // The guide's macOS command names its own release; nothing else does.
  const text = html.replace(/<pre[\s\S]*?<\/pre>|<svg[\s\S]*?<\/svg>|<script[\s\S]*?<\/script>/g, "").replace(/<[^>]*>/g, " ");
  assert.doesNotMatch(text, /\bv?\d+\.\d+\.\d+\b/);
  assert.match(html, /<a class="button primary" href="[^"]+installation\.md#install-with-the-verified-installer">Install steps<\/a>/);
  assert.ok(html.includes("curl -fsSLO https://github.com/CarsonBurke/cagents/releases/latest/download/SHA256SUMS\n"));
  assert.match(html, /See the latest release(?:'|&#39;)s <span class="arrow-tail">files/);
  assert.doesNotMatch(html, /class="digest"/);
});

test("the page is indexed, with its own preview and structured data for the app", () => {
  const html = render(release);
  assert.ok(renderSitemap().includes(`<loc>${SITE}download/</loc>`));
  assert.ok(html.includes(`<link rel="canonical" href="${SITE}download/"`));
  assert.match(html, /<title>Download cagents for Linux and macOS<\/title>/);
  assert.match(html, /<meta name="description" content="Download cagents 0\.2\.6 for x86_64 Linux/);
  assert.ok(html.includes(`<meta property="og:image" content="${SITE}og/download.png"`));
  const graph = structured(html);
  const app = graph.find((node) => node["@type"] === "SoftwareApplication");
  assert.equal(app.softwareVersion, "0.2.6");
  assert.deepEqual(app.downloadUrl, [download("cagents-x86_64.AppImage"), download("Cagents-arm64.dmg")]);
  assert.equal(app.releaseNotes, `${SITE}releases/#v0.2.6`);
  assert.match(app.softwareRequirements, /glibc 2\.35/);
  assert.deepEqual(graph.find((node) => node["@type"] === "BreadcrumbList").itemListElement.map(({ name }) => name), ["cagents", "Download"]);
  assert.equal(structured(render(null)).find((node) => node["@type"] === "SoftwareApplication").downloadUrl, undefined);
  // It is the download page: no closing band offering the downloads again,
  // and the header's Download is marked current.
  assert.doesNotMatch(html, /class="closing"/);
  assert.ok(html.includes('<a class="button primary compact" href="/download/" aria-current="page">Download</a>'));
});
