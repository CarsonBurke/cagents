import { SITE } from "./downloads.js";
import { escapeHtml } from "./html.js";
import { downloadLinks, INSTALL_GUIDE, releaseAssetUrl, releaseVersion } from "./release.js";

const home = {
  path: "",
  title: "cagents · Desktop workspace for coding agents",
  description: "Run Claude Code, Codex and other coding agents alongside terminals, Git worktrees and an editor. Manage multiple Claude Code and Codex accounts in one app.",
};

const socialImage = {
  url: new URL("og-image.png", SITE).href,
  alt: "The cagents project sidebar beside a Claude Code chat that fixed a token refresh race.",
  width: 1200,
  height: 630,
};

export function pageMetadata({ path, title, description }) {
  const url = new URL(path, SITE).href;
  return `<title>${escapeHtml(title)}</title>
    <meta name="description" content="${escapeHtml(description)}" />
    <link rel="canonical" href="${escapeHtml(url)}" />
    <meta property="og:type" content="website" />
    <meta property="og:title" content="${escapeHtml(title)}" />
    <meta property="og:description" content="${escapeHtml(description)}" />
    <meta property="og:url" content="${escapeHtml(url)}" />
    <meta property="og:image" content="${socialImage.url}" />
    <meta property="og:image:width" content="${socialImage.width}" />
    <meta property="og:image:height" content="${socialImage.height}" />
    <meta property="og:image:alt" content="${escapeHtml(socialImage.alt)}" />
    <meta name="twitter:card" content="summary_large_image" />
    <meta name="twitter:title" content="${escapeHtml(title)}" />
    <meta name="twitter:description" content="${escapeHtml(description)}" />
    <meta name="twitter:image" content="${socialImage.url}" />
    <meta name="twitter:image:alt" content="${escapeHtml(socialImage.alt)}" />`;
}

function softwareApplication(release, links) {
  const version = releaseVersion(release);
  // Releases before the AppImage offer the full portable archive.
  const download = links.linux.direct ? links.linux.href
    : version && releaseAssetUrl(release, `cagents-${version}-x86_64-unknown-linux-gnu.tar.gz`);
  return {
    "@type": "SoftwareApplication",
    name: "cagents",
    url: SITE,
    operatingSystem: ["Linux", "macOS"],
    applicationCategory: "DeveloperApplication",
    offers: { "@type": "Offer", price: 0, priceCurrency: "USD" },
    installUrl: INSTALL_GUIDE,
    // JSON leaves out the undefined fields of an unread release.
    downloadUrl: download || undefined,
    softwareVersion: version ?? undefined,
  };
}

function questions(links) {
  const downloads = [
    links.linux.direct && "the AppImage for Linux",
    links.mac.direct && "the disk image for macOS",
  ].filter(Boolean);
  const platforms = "cagents runs on x86_64 Linux in a Wayland session. A preview is available for Apple Silicon Macs with macOS 11 or newer. It doesn't run on Windows."
    + (downloads.length ? ` Download ${downloads.join(" or ")} from this page.` : "");
  const android = links.android.direct
    ? "Download the APK from the Android section on this page."
    : "It isn't released yet. You can build it from source.";
  return [
    ["What is cagents?", "cagents is a desktop app for coding agents, terminals and Git worktrees. You can follow several conversations and review or edit their changes in the same window."],
    ["Which agents and accounts can I use?", "cagents supports Claude Code, Codex, Antigravity, Muse and Oh My Pi. You can add several Claude Code and Codex accounts, see their reported allowances and choose which account to use for a conversation."],
    ["Is cagents free and open source?", "Yes. cagents is free software under the MIT License. You sign in to your agents with your existing provider accounts, which may have their own costs."],
    ["Can I use cagents on Linux, macOS or Windows?", platforms],
    ["How do updates work?", `On Linux, ${links.linux.direct ? "installations from the AppImage or the verified installer" : "installations from the verified installer"} check for signed updates in the app. cagents verifies the release signature and the downloaded files before asking you to approve the update. To update a Debian package, install the newer .deb with apt. On a Mac, cagents tells you when a release is out and gives you the installer command to run in Terminal.`],
    ["Do agents keep running when I close the window?", "Yes. A background process hosts your agents and terminals, so closing the cagents window leaves them running. Reopen cagents to return to them."],
    ["Can I run agents on another computer over SSH?", "Yes. Connect a cagents window to another computer over SSH to run agents and terminals and work with that computer's files. Both computers run the same cagents version, and cagents offers to install it on the other computer when you connect."],
    ["Can I use cagents from my Android phone?", `The Android app connects to your computer over SSH so you can follow your agents and respond from your phone. ${android}`],
  ];
}

export function renderHomeSeo(html, release) {
  const links = downloadLinks(release);
  const faq = questions(links);
  const schema = {
    "@context": "https://schema.org",
    "@graph": [
      softwareApplication(release, links),
      {
        "@type": "FAQPage",
        mainEntity: faq.map(([question, answer]) => ({
          "@type": "Question",
          name: question,
          acceptedAnswer: { "@type": "Answer", text: answer },
        })),
      },
    ],
  };
  const json = JSON.stringify(schema).replace(/</g, "\\u003c");
  return html
    .replace("<!--page-metadata-->", () => `${pageMetadata(home)}\n    <script type="application/ld+json">${json}</script>`)
    .replace("<!--faq-answers-->", () => faq.map(([question, answer]) =>
      `<div><h3>${escapeHtml(question)}</h3><p>${escapeHtml(answer)}</p></div>`,
    ).join("\n          "));
}
