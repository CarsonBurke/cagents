import { escapeHtml, plainText } from "./html.js";
import { icon } from "./icons.js";
import { installButtons } from "./layout.js";
import { ARROW } from "./links.js";
import { renderPage } from "./screens.js";
import { featureImage, featureMetadata, hubMetadata } from "./seo.js";

// The feature pages, in menu order. `name` and `summary` are how the Features
// menu, the footer and the features page list a page, under its `group`,
// beside its `icon` (lib/icons.js). `highlights` are the three things the
// features page says about it. `screenshot` (named as in screens.json) leads
// the page and its link preview. `docs` is where to read more.
//
// The page's own source (NAME/index.html) holds its copy; the build adds the
// breadcrumb, install actions, related pages and structured data.
export const GROUPS = ["Agents", "Code"];

const DOCS = "https://github.com/CarsonBurke/cagents/blob/main/docs/";

export const features = {
  chat: {
    path: "chat/",
    name: "Native chat",
    summary: "Readable agent conversations that switch to a terminal and back",
    group: "Agents",
    icon: "chat",
    title: "Native chat for Claude Code, Codex and more · cagents",
    description: "Claude Code, Codex and more as native chats: one line per tool call, steer or queue messages, resume old sessions, and switch to a terminal and back.",
    screenshot: "agents",
    highlights: [
      "Each command, edit and search is one line until you open it",
      "Steer a running turn, or queue the next message",
      "Switch the same session between chat and terminal",
    ],
    docs: { href: `${DOCS}user-guide.md#native-agent-chat`, label: "Read the chat guide" },
  },
  accounts: {
    path: "accounts/",
    name: "Accounts and usage",
    summary: "Work and personal Claude Code and Codex logins, side by side",
    group: "Agents",
    icon: "accounts",
    title: "Use several Claude Code and Codex accounts together · cagents",
    description: "Sign in to as many Claude Code and Codex accounts as you have, see each one's session and weekly allowance, and let cagents move to another when one runs out.",
    screenshot: "accounts",
    highlights: [
      "Session and weekly allowance for every login",
      "Automatic moves to another account when one runs out",
      "Pin an account to a conversation or a project",
    ],
    docs: { href: `${DOCS}account-configuration.md`, label: "Set up your accounts" },
  },
  ceditor: {
    path: "ceditor/",
    name: "Editor",
    summary: "Edit what your agent is changing, or run Ceditor on its own",
    group: "Code",
    icon: "editor",
    title: "Ceditor: a code editor beside your coding agents · cagents",
    description: "Edit the files your agent is changing, with language servers, find and replace and editable diffs, or run Ceditor as a standalone editor on Linux.",
    screenshot: "editor",
    highlights: [
      "Autosaves, and never overwrites a file changed on disk",
      "Language servers for diagnostics, completion and definitions",
      "Runs standalone on Linux, without agents or terminals",
    ],
    docs: { href: `${DOCS}user-guide.md#editor`, label: "Read the editor guide" },
  },
};

// The features page, which every feature page's breadcrumb leads back to.
export const HUB = {
  path: "features/",
  name: "Features",
  title: "Features · cagents, the desktop app for coding agents",
  description: "What cagents does: native chat for Claude Code, Codex and other agents, several accounts side by side, and an editor, in one desktop app.",
};

// Related pages: the others in the page's group first, then the rest.
function related(name) {
  const others = Object.entries(features).filter(([key]) => key !== name);
  const group = features[name].group;
  return [...others.filter(([, page]) => page.group === group), ...others.filter(([, page]) => page.group !== group)];
}

// A card for a page. Its heading's link covers the card, so the card is one
// target whose name is the page's.
export function featureCard(page, { highlights = false } = {}) {
  const list = highlights ? `<ul class="highlights">${page.highlights.map((line) => `<li>${escapeHtml(line)}</li>`).join("")}</ul>` : "";
  return `<li class="feature-card">${icon(page.icon, "menu-icon")}<h3><a class="card-link" href="/${page.path}">${escapeHtml(page.name)}</a></h3><p>${escapeHtml(page.summary)}</p>${list}<span class="card-more" aria-hidden="true">Learn more${ARROW}</span></li>`;
}

// The page's answers, as plain text for structured data.
function questions(html) {
  const faq = html.match(/<section\b[^>]*\bid="faq"[\s\S]*?<\/section>/)?.[0] ?? "";
  return [...faq.matchAll(/<details>\s*<summary>([\s\S]*?)<\/summary>([\s\S]*?)<\/details>/g)]
    .map(([, question, answer]) => [plainText(question), plainText(answer)]);
}

export function renderFeature(html, name, screens) {
  const page = features[name];
  if (!screens[page.screenshot]) throw new Error(`the ${name} page leads with screenshot ${page.screenshot}, which screens.json does not list`);
  // The lead capture is the page's first and its only eager one.
  const markers = [...html.matchAll(/<!--screenshot:([a-z0-9-]+?(?::eager)?)-->/g)].map(([, marker]) => marker);
  if (markers[0] !== `${page.screenshot}:eager` || markers.filter((marker) => marker.endsWith(":eager")).length !== 1) {
    throw new Error(`the ${name} page must lead with <!--screenshot:${page.screenshot}:eager--> and load no other capture eagerly`);
  }
  const hero = `<nav class="breadcrumb" aria-label="Breadcrumb"><ol><li><a href="/">cagents</a></li><li><a href="/${HUB.path}">${HUB.name}</a></li></ol></nav>
          <p class="eyebrow">${icon(page.icon, "eyebrow-icon")}${escapeHtml(page.name)}</p>`;
  const actions = `<div class="actions">${installButtons()}
            <a class="arrow-link" href="${escapeHtml(page.docs.href)}">${escapeHtml(page.docs.label)}</a>
          </div>`;
  const more = `<section class="section related" aria-labelledby="related-title">
        <header class="section-head"><h2 id="related-title">Other features</h2></header>
        <ul class="feature-cards">${related(name).map(([, other]) => featureCard(other)).join("")}</ul>
      </section>`;
  const rendered = renderPage(html, { screens })
    .replace("<!--feature-hero-->", () => hero)
    .replace("<!--feature-actions-->", () => actions)
    .replace("<!--related-features-->", () => more);
  const image = featureImage(name, `${page.name} in cagents: ${screens[page.screenshot].alt}`);
  return rendered.replace("<!--page-metadata-->", () => featureMetadata({ ...page, image, questions: questions(rendered) }, HUB));
}

// The features page: every feature, by group.
export function renderHub(html) {
  const groups = GROUPS.map((group) => {
    const pages = Object.values(features).filter((page) => page.group === group);
    const id = `group-${group.toLowerCase()}`;
    const cards = pages.map((page) => featureCard(page, { highlights: true }));
    return `<section class="section hub-group" aria-labelledby="${id}">
        <header class="section-head"><h2 id="${id}">${escapeHtml(group)}</h2></header>
        <ul class="feature-cards large">${cards.join("")}</ul>
      </section>`;
  });
  return html.replace("<!--features-hub-->", () => groups.join("\n      "))
    .replace("<!--page-metadata-->", () => hubMetadata(HUB, Object.values(features)));
}
