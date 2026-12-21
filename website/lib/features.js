import { escapeHtml, plainText } from "./html.js";
import { icon } from "./icons.js";
import { installButtons } from "./layout.js";
import { ARROW } from "./links.js";
import { androidAction, phoneAlt, renderAndroidInstall, renderPhoneFigure } from "./phone.js";
import { renderPage } from "./screens.js";
import { featureImage, featureMetadata, hubMetadata } from "./seo.js";

// The feature pages, in menu order. `name` and `summary` are how the Features
// menu, the footer and the features page list a page, under its `group`,
// beside its `icon` (lib/icons.js). `highlights` are the three things the
// features page says about it. `screenshot` (named as in screens.json) leads
// the page and its link preview, unless `phone` puts the Android app's screen
// there instead. `docs` is where to read more. `action({ release, android })`
// replaces the install buttons with a link of the page's own.
//
// The page's own source (NAME/index.html) holds its copy; the build adds the
// breadcrumb, install actions, related pages and structured data.
export const GROUPS = ["Agents", "Code", "Works with"];

// A group's name as part of an element's id.
export const groupId = (group) => group.toLowerCase().replaceAll(" ", "-");

const DOCS = "/docs/";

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
    docs: { href: `${DOCS}chat/`, label: "Read the chat guide" },
  },
  terminals: {
    path: "terminals/",
    name: "Terminals",
    summary: "Agent CLIs and your shell in real terminals that outlive the window",
    group: "Agents",
    icon: "terminal",
    title: "Terminals for Claude Code, Codex and your shell · cagents",
    description: "Run Claude Code, Codex and any shell in real terminals. See which agents are working or waiting, and keep them running after the window closes.",
    screenshot: "terminals",
    highlights: [
      "Working and waiting status for each agent",
      "Switch a session to native chat and back",
      "Sessions keep running when the window closes",
    ],
    docs: { href: `${DOCS}terminals/`, label: "Read the terminal guide" },
  },
  accounts: {
    path: "accounts/",
    name: "Accounts and usage",
    summary: "Work and personal Claude Code and Codex logins, side by side",
    group: "Agents",
    icon: "accounts",
    title: "Use several Claude Code and Codex accounts together · cagents",
    description: "Sign in to as many Claude Code and Codex accounts as you have, see what's left of each one's session and week, and let cagents move to another when one runs out.",
    screenshot: "accounts",
    highlights: [
      "Session and week left on every login, and a warning before one runs out",
      "Automatic moves to another account when one runs out",
      "Pin an account to a conversation or a project",
    ],
    docs: { href: `${DOCS}accounts/`, label: "Set up your accounts" },
  },
  devices: {
    path: "devices/",
    name: "Remote devices",
    summary: "Run terminals and agents on another machine over SSH",
    group: "Agents",
    icon: "devices",
    title: "Run coding agents on a remote machine over SSH · cagents",
    description: "Connect cagents to a Linux server or a Mac over SSH. Terminals and agents run there and keep going when you disconnect, with no open ports.",
    screenshot: "devices",
    highlights: [
      "Ordinary SSH, with no open ports",
      "Agents keep running when you disconnect",
      "The device's CPU, memory and disk in the status bar",
    ],
    docs: { href: `${DOCS}devices/`, label: "Set up a device" },
  },
  mobile: {
    path: "mobile/",
    name: "Android app",
    summary: "Follow, answer and steer your agents from your phone",
    group: "Agents",
    icon: "phone",
    title: "Answer your coding agents from your phone · cagents for Android",
    description: "The cagents Android app connects to your computer over SSH: follow your agents, approve commands, answer questions and steer their work.",
    // The page leads with the app's own screen (lib/phone.js) rather than a
    // capture of the desktop app, and its action is the app, not cagents.
    phone: true,
    action: androidAction,
    highlights: [
      "Approve, answer and steer agents away from your desk",
      "A direct SSH connection to your computer, with no relay",
      "Alerts that wake the phone without carrying your work",
    ],
    docs: { href: `${DOCS}notifications/#phone-alerts-through-the-cagents-app`, label: "How phone alerts work" },
  },
  cli: {
    path: "cli/",
    name: "Command line and automations",
    summary: "Spawn, script and schedule agents without opening a window",
    group: "Agents",
    icon: "cli",
    title: "Run coding agents from the command line · cagents",
    description: "Spawn Claude Code, Codex and other agents from scripts, let agents delegate within their own permissions, and schedule prompts as automations.",
    screenshot: "cli",
    highlights: [
      "Spawn, wait, send and answer from scripts",
      "Agents delegate without gaining permissions",
      "Scheduled automations that run with no window open",
    ],
    docs: { href: `${DOCS}cli/`, label: "Read the CLI guide" },
  },
  worktrees: {
    path: "worktrees/",
    name: "Worktrees and Work board",
    summary: "A Git worktree per task, and a board of every branch in progress",
    group: "Code",
    icon: "worktrees",
    title: "Git worktrees for parallel coding agents · cagents",
    description: "Give each coding agent its own Git worktree, from a branch or a Linear issue. A board tracks them all, and removal stops before it would lose uncommitted work.",
    screenshot: "worktrees",
    highlights: [
      "Create one from a branch name or a Linear issue",
      "Branches in progress on one board, from first commit to merged",
      "Removal stops before it would lose uncommitted work",
    ],
    docs: { href: `${DOCS}worktrees/#work-board`, label: "Read the worktrees guide" },
  },
  review: {
    path: "review/",
    name: "Code review",
    summary: "Review pull requests and stage your own changes by the hunk",
    group: "Code",
    icon: "review",
    title: "Review GitHub pull requests beside your coding agents · cagents",
    description: "Review GitHub pull requests in cagents, with viewed marks that sync and comments in your draft review, and stage your own changes by file or hunk.",
    screenshot: "pr-review",
    highlights: [
      "Viewed marks that sync with GitHub, comments in your draft review",
      "See which pull requests need your review",
      "Stage a file or a single change, and commit",
    ],
    docs: { href: `${DOCS}review/#pull-request-review`, label: "Read the review guide" },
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
    docs: { href: `${DOCS}editor/`, label: "Read the editor guide" },
  },
  // What cagents does with one agent, and what it doesn't: for people who
  // already use that agent and are looking for an app for it.
  "claude-code": {
    path: "claude-code/",
    name: "Claude Code",
    summary: "Your Claude Code CLI in chat or a terminal, on every account",
    group: "Works with",
    icon: "claude",
    title: "A desktop app for Claude Code on Linux and macOS · cagents",
    description: "Use the Claude Code you already have in a free desktop app: chat or terminal, several accounts, plan mode, and a Git worktree per task. For Linux and macOS.",
    screenshot: "review",
    highlights: [
      "Approve plans, permissions and questions in chat",
      "Move the same session to its terminal and back",
      "Switch accounts when one runs out",
    ],
    docs: { href: `${DOCS}chat/`, label: "Read the chat guide" },
  },
  codex: {
    path: "codex/",
    name: "Codex",
    summary: "Codex threads in chat and a terminal at once, on every account",
    group: "Works with",
    icon: "codex",
    title: "A desktop app for the Codex CLI on Linux and macOS · cagents",
    description: "Run the Codex CLI in a free desktop app for Linux and macOS: one live thread in chat and a terminal, conversation branches, several accounts and Git worktrees.",
    screenshot: "codex-terminal",
    highlights: [
      "One live thread in chat and in a terminal",
      "Branch a conversation from any finished turn",
      "Subagents in tabs of their own, nested ones too",
    ],
    docs: { href: `${DOCS}chat/`, label: "Read the chat guide" },
  },
};

// The features page, which every feature page's breadcrumb leads back to.
export const HUB = {
  path: "features/",
  name: "Features",
  title: "Features · cagents, the desktop app for coding agents",
  description: "What cagents does: native chat and terminals for Claude Code, Codex and more, several accounts, Git worktrees, code review, an editor and remote machines.",
};

// Related pages: three others, from the page's own group first, in menu order.
const RELATED = 3;

function related(name) {
  const others = Object.entries(features).filter(([key]) => key !== name);
  const group = features[name].group;
  return [...others.filter(([, page]) => page.group === group), ...others.filter(([, page]) => page.group !== group)].slice(0, RELATED);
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

// `release` is the latest release and `android` the newest one carrying the
// Android app (releases.js's androidRelease); either is null when unknown.
export function renderFeature(html, name, { screens, release, android }) {
  const page = features[name];
  // The lead picture is the page's first and its only eager one.
  const markers = [...html.matchAll(/<!--screenshot:([a-z0-9-]+?(?::eager)?)-->/g)].map(([, marker]) => marker);
  const eager = markers.filter((marker) => marker.endsWith(":eager")).length;
  if (page.phone) {
    if (!html.includes("<!--phone-figure-->") || eager) {
      throw new Error(`the ${name} page must lead with <!--phone-figure--> and load no capture eagerly`);
    }
  } else {
    if (!screens[page.screenshot]) throw new Error(`the ${name} page leads with screenshot ${page.screenshot}, which screens.json does not list`);
    if (markers[0] !== `${page.screenshot}:eager` || eager !== 1) {
      throw new Error(`the ${name} page must lead with <!--screenshot:${page.screenshot}:eager--> and load no other capture eagerly`);
    }
  }
  // The trail ends at the page itself, marked by its feature's icon.
  const hero = `<nav class="breadcrumb" aria-label="Breadcrumb"><ol><li><a href="/">cagents</a></li><li><a href="/${HUB.path}">${HUB.name}</a></li><li class="breadcrumb-here" aria-current="page">${icon(page.icon, "breadcrumb-icon")}${escapeHtml(page.name)}</li></ol></nav>`;
  const action = page.action?.({ release, android });
  const primary = action ? `<a class="button primary" href="${escapeHtml(action.href)}">${escapeHtml(action.label)}</a>` : installButtons();
  const actions = `<div class="actions">${primary}
            <a class="arrow-link" href="${escapeHtml(page.docs.href)}">${escapeHtml(page.docs.label)}</a>
          </div>`;
  const more = `<section class="section related" aria-labelledby="related-title">
        <header class="section-head"><h2 id="related-title">Other features</h2></header>
        <ul class="feature-cards">${related(name).map(([, other]) => featureCard(other)).join("")}</ul>
      </section>`;
  const rendered = renderPage(html, { screens })
    .replace("<!--phone-figure-->", () => renderPhoneFigure())
    .replace("<!--android-install-->", () => renderAndroidInstall(android, release))
    .replace("<!--feature-hero-->", () => hero)
    .replace("<!--feature-actions-->", () => actions)
    .replace("<!--related-features-->", () => more);
  const image = featureImage(name, page.phone ? phoneAlt() : `${page.name} in cagents: ${screens[page.screenshot].alt}`);
  return rendered.replace("<!--page-metadata-->", () => featureMetadata({ ...page, image, questions: questions(rendered) }, HUB));
}

// The features page: every feature, by group.
export function renderHub(html) {
  const groups = GROUPS.map((group) => {
    const pages = Object.values(features).filter((page) => page.group === group);
    const id = `group-${groupId(group)}`;
    const cards = pages.map((page) => featureCard(page, { highlights: true }));
    return `<section class="section hub-group" aria-labelledby="${id}">
        <header class="section-head"><h2 id="${id}">${escapeHtml(group)}</h2></header>
        <ul class="feature-cards large">${cards.join("")}</ul>
      </section>`;
  });
  return html.replace("<!--features-hub-->", () => groups.join("\n      "))
    .replace("<!--page-metadata-->", () => hubMetadata(HUB, Object.values(features)));
}
