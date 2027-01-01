import { SITE } from "./downloads.js";
import { escapeHtml } from "./html.js";
import { DOCS_INDEX, docPages, REPOSITORY } from "./docs.js";
import { DOWNLOAD_PATH } from "./download.js";
import { HERO_ALT } from "./hero-render.js";
import { downloadLinks, releaseAssetUrl, releaseVersion } from "./release.js";

// The home page's headline, as index.html's hero says it; a test keeps the two
// the same, and its link preview (lib/og.js) shows it.
export const HOME_HEADLINE = "All your agents and accounts in one window";
export const HOME_SUMMARY = "Run Claude Code, Codex and other coding agents side by side on every account you have.";

const home = {
  path: "",
  // Search results show the title alone, so it says what cagents is; the link
  // preview, beside the headline's image, keeps the headline.
  title: "cagents · Desktop app for Claude Code, Codex and more",
  socialTitle: `cagents · ${HOME_HEADLINE}`,
  description: "Run Claude Code, Codex, Antigravity and other coding agents side by side on every account you have, with your terminals and pull requests. Free for Linux and macOS.",
};

// Link previews are 1200 by 630 pixels, made by scripts/og-images.mjs into
// public/og/: the home page's, which the pages without their own share, and
// each feature page's.
export const SOCIAL_IMAGE_SIZE = { width: 1200, height: 630 };
export const SHARED_IMAGE = {
  url: new URL("og/home.png", SITE).href,
  alt: `cagents: ${HOME_HEADLINE}. ${HERO_ALT}`,
};

// Every page names the same site and app, so search engines can join them.
const WEBSITE_ID = `${SITE}#website`;
const APP_ID = `${SITE}#app`;
// Search engines read each page alone, so a page that only mentions the app
// names it as well as pointing to it.
const aboutApp = { "@type": "SoftwareApplication", "@id": APP_ID, name: "cagents", url: SITE };

export function pageMetadata({ path, title, socialTitle = title, description, image = SHARED_IMAGE }) {
  const url = new URL(path, SITE).href;
  return `<title>${escapeHtml(title)}</title>
    <meta name="description" content="${escapeHtml(description)}" />
    <meta name="robots" content="max-image-preview:large" />
    <link rel="canonical" href="${escapeHtml(url)}" />
    ${socialMetadata({ url, title: socialTitle, description, image })}`;
}

function socialMetadata({ url, title, description, image }) {
  const { width, height } = SOCIAL_IMAGE_SIZE;
  return `<meta property="og:site_name" content="cagents" />
    <meta property="og:type" content="website" />
    <meta property="og:title" content="${escapeHtml(title)}" />
    <meta property="og:description" content="${escapeHtml(description)}" />
    <meta property="og:url" content="${escapeHtml(url)}" />
    <meta property="og:image" content="${escapeHtml(image.url)}" />
    <meta property="og:image:width" content="${width}" />
    <meta property="og:image:height" content="${height}" />
    <meta property="og:image:alt" content="${escapeHtml(image.alt)}" />
    <meta name="twitter:card" content="summary_large_image" />
    <meta name="twitter:title" content="${escapeHtml(title)}" />
    <meta name="twitter:description" content="${escapeHtml(description)}" />
    <meta name="twitter:image" content="${escapeHtml(image.url)}" />
    <meta name="twitter:image:alt" content="${escapeHtml(image.alt)}" />`;
}

// A feature page's preview image, from its name in lib/features.js.
export function featureImage(name, alt) {
  return { url: new URL(`og/${name}.png`, SITE).href, alt };
}

export function jsonLd(graph) {
  const json = JSON.stringify({ "@context": "https://schema.org", "@graph": graph }).replace(/</g, "\\u003c");
  return `<script type="application/ld+json">${json}</script>`;
}

export const website = {
  "@type": "WebSite",
  "@id": WEBSITE_ID,
  url: SITE,
  name: "cagents",
  inLanguage: "en",
};

export function webPage({ path, title, description, image }, extra) {
  const url = new URL(path, SITE).href;
  return {
    "@type": "WebPage",
    "@id": `${url}#webpage`,
    url,
    name: title,
    description,
    inLanguage: "en",
    isPartOf: { "@id": WEBSITE_ID },
    about: aboutApp,
    primaryImageOfPage: { "@type": "ImageObject", url: image.url },
    ...extra,
  };
}

export function breadcrumbs(url, trail) {
  return {
    "@type": "BreadcrumbList",
    "@id": `${url}#breadcrumb`,
    itemListElement: trail.map(([name, item], index) => ({ "@type": "ListItem", position: index + 1, name, item })),
  };
}

function faqPage(url, questions) {
  return {
    "@type": "FAQPage",
    "@id": `${url}#faq`,
    isPartOf: { "@id": `${url}#webpage` },
    mainEntity: questions.map(([question, answer]) => ({
      "@type": "Question",
      name: question,
      acceptedAnswer: { "@type": "Answer", text: answer },
    })),
  };
}

// A feature page: its metadata, and structured data naming it a page of the
// site about cagents, below the features page, with the questions it answers.
export function featureMetadata(page, hub) {
  const url = new URL(page.path, SITE).href;
  const trail = breadcrumbs(url, [["cagents", SITE], [hub.name, new URL(hub.path, SITE).href], [page.name, url]]);
  const graph = [website, webPage(page, { breadcrumb: { "@id": trail["@id"] } }), trail];
  if (page.questions?.length) graph.push(faqPage(url, page.questions));
  return `${pageMetadata(page)}
    ${jsonLd(graph)}`;
}

// The features page lists every feature page, by name and address.
export function hubMetadata(page, parts) {
  const url = new URL(page.path, SITE).href;
  const trail = breadcrumbs(url, [["cagents", SITE], [page.name, url]]);
  const hub = webPage({ ...page, image: SHARED_IMAGE }, {
    "@type": "CollectionPage",
    breadcrumb: { "@id": trail["@id"] },
    hasPart: parts.map(({ name, path }) => {
      const part = new URL(path, SITE).href;
      return { "@type": "WebPage", "@id": `${part}#webpage`, url: part, name };
    }),
  });
  return `${pageMetadata(page)}
    ${jsonLd([website, hub, trail])}`;
}

export function renderNotFoundSeo(html) {
  return html.replace("<!--page-metadata-->", () => `<title>Page not found · cagents</title>
    <meta name="robots" content="noindex" />`);
}

function softwareApplication(release, links, featureList) {
  const version = releaseVersion(release);
  // Releases before the AppImage offer the full portable archive.
  const download = links.linux.direct ? links.linux.href
    : version && releaseAssetUrl(release, `cagents-${version}-x86_64-unknown-linux-gnu.tar.gz`);
  return {
    "@type": "SoftwareApplication",
    "@id": APP_ID,
    name: "cagents",
    description: home.description,
    url: SITE,
    sameAs: REPOSITORY,
    license: `${REPOSITORY}/blob/main/LICENSE`,
    operatingSystem: ["Linux", "macOS"],
    applicationCategory: "DeveloperApplication",
    offers: { "@type": "Offer", price: 0, priceCurrency: "USD" },
    installUrl: new URL(DOWNLOAD_PATH, SITE).href,
    screenshot: { "@type": "ImageObject", url: SHARED_IMAGE.url, caption: SHARED_IMAGE.alt },
    featureList,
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
  const platforms = "cagents runs on x86_64 Linux and on Apple silicon Macs with macOS 13 or newer. It doesn't run on Windows."
    + (downloads.length ? ` Download ${downloads.join(" or ")} from this page.` : "");
  return [
    ["What is cagents?", "cagents is a desktop app for coding agents, terminals and Git worktrees. You can follow several conversations and review or edit their changes in the same window."],
    ["Which agents and accounts can I use?", "cagents supports Claude Code, Codex, Antigravity, Muse, Oh My Pi, OpenCode and Mistral Vibe. You can add several Claude Code, Codex and Antigravity accounts, see their reported usage limits and choose which account to use for a chat."],
    ["Is cagents free and open source?", "Yes. cagents is free software under the MIT License. You sign in to your agents with your existing provider accounts, which may have their own costs."],
    ["Can I use cagents on Linux, macOS or Windows?", platforms],
    ["How do updates work?", `cagents looks for new releases and tells you when one is out. ${links.linux.direct ? "Installations from the AppImage or the verified installer" : "Installations from the verified installer"} on Linux, and installations on a Mac, update in the app. cagents checks the release's signature and files, then shows what the update does to your running chats and terminals and asks before it installs. The Debian package doesn't update in the app: download each newer .deb and install it with apt.`],
    ["Do agents keep running when I close the window?", "Yes. A background process hosts your agents and terminals, so closing the cagents window leaves them running. Reopen cagents to return to them."],
    ["Can I run agents on another computer over SSH?", "Yes. Connect a cagents window to another computer over SSH to run agents and terminals and work with that computer's files. Both computers run the same cagents version, and cagents offers to install it on the other computer when you connect."],
    ["What is cagents built with?", "Rust. The interface uses the iced toolkit through System76's libcosmic and is drawn on the GPU with wgpu, not in a web view, and a Rust background process hosts your agents and terminals. Two parts aren't Rust: terminals use Ghostty's engine, written in Zig, and the optional browser pane on Linux is Chromium."],
  ];
}

// `featureList` names what cagents does: the feature pages, in menu order.
export function renderHomeSeo(html, release, featureList = []) {
  const links = downloadLinks(release);
  const faq = questions(links);
  const graph = [
    website,
    webPage({ ...home, image: SHARED_IMAGE }, { mainEntity: { "@id": APP_ID } }),
    softwareApplication(release, links, featureList),
    {
      "@type": "FAQPage",
      "@id": `${SITE}#faq`,
      isPartOf: { "@id": WEBSITE_ID },
      mainEntity: faq.map(([question, answer]) => ({
        "@type": "Question",
        name: question,
        acceptedAnswer: { "@type": "Answer", text: answer },
      })),
    },
  ];
  return html
    .replace("<!--page-metadata-->", () => `${pageMetadata(home)}\n    ${jsonLd(graph)}`)
    .replace("<!--faq-answers-->", () => faq.map(([question, answer]) =>
      `<details><summary>${escapeHtml(question)}</summary><p>${escapeHtml(answer)}</p></details>`,
    ).join("\n          "));
}

// The download page: a page of the site whose subject is the app, with the
// app's download, version, requirements and release notes.
export function renderDownloadSeo(html, release, featureList = []) {
  const version = releaseVersion(release);
  const page = {
    path: DOWNLOAD_PATH,
    title: "Download cagents for Linux and macOS",
    description: `Download ${version ? `cagents ${version}` : "cagents"} for x86_64 Linux or Apple Silicon Macs, with install commands, SHA-256 checksums and system requirements.`,
    image: featureImage("download", "Download cagents for x86_64 Linux and Apple Silicon Macs."),
  };
  const url = new URL(DOWNLOAD_PATH, SITE).href;
  const trail = breadcrumbs(url, [["cagents", SITE], ["Download", url]]);
  const links = downloadLinks(release);
  const app = {
    ...softwareApplication(release, links, featureList),
    softwareRequirements: "x86_64 Linux with glibc 2.35 or newer and Wayland, or an Apple Silicon Mac with macOS 13 or newer; Git 2.36 or newer",
    releaseNotes: version ? new URL(`releases/#v${version}`, SITE).href : new URL("releases/", SITE).href,
  };
  const downloads = [links.linux, links.mac].filter(({ direct }) => direct).map(({ href }) => href);
  if (downloads.length) app.downloadUrl = downloads.length === 1 ? downloads[0] : downloads;
  const graph = [website, webPage(page, { breadcrumb: { "@id": trail["@id"] }, mainEntity: { "@id": APP_ID } }), trail, app];
  return html.replace("<!--page-metadata-->", () => `${pageMetadata(page)}
    ${jsonLd(graph)}`);
}

// A docs page: an article of the documentation, below the docs' front page.
export function docMetadata(page) {
  const url = new URL(page.path, SITE).href;
  const docs = new URL(DOCS_INDEX.path, SITE).href;
  const trail = breadcrumbs(url, [["cagents", SITE], [DOCS_INDEX.name, docs], [page.title, url]]);
  const article = {
    "@type": "TechArticle",
    "@id": `${url}#article`,
    headline: page.title,
    description: page.search.description,
    url,
    inLanguage: "en",
    isPartOf: { "@id": WEBSITE_ID },
    about: aboutApp,
    articleSection: page.group,
    breadcrumb: { "@id": trail["@id"] },
  };
  return `${pageMetadata({ path: page.path, title: `${page.search.title} · cagents docs`, description: page.search.description })}
    ${jsonLd([website, article, trail])}`;
}

// The docs' front page lists every docs page.
export function docsIndexMetadata() {
  const url = new URL(DOCS_INDEX.path, SITE).href;
  const trail = breadcrumbs(url, [["cagents", SITE], [DOCS_INDEX.name, url]]);
  const index = webPage({ ...DOCS_INDEX, image: SHARED_IMAGE }, {
    "@type": "CollectionPage",
    breadcrumb: { "@id": trail["@id"] },
    hasPart: Object.values(docPages).map(({ title, path }) => {
      const part = new URL(path, SITE).href;
      return { "@type": "TechArticle", "@id": `${part}#article`, url: part, headline: title };
    }),
  });
  return `${pageMetadata(DOCS_INDEX)}
    ${jsonLd([website, index, trail])}`;
}
