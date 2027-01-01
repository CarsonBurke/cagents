// The documentation pages, rendered from the repository's own guides in
// docs/*.md. The Markdown stays the one source: a change to a guide reaches
// the site in the same pull request, and GitHub still shows the files.
//
// A page is a whole guide, or some of a guide's top-level (##) sections: the
// user guide is long, so the site splits it into pages a reader can find by
// name. Every heading keeps the id GitHub gives it, so `guide.md#anchor` links
// and old GitHub anchors lead to the same section wherever it now lives.
// A link the site can't resolve fails the build.
//
// The guides describe main and people run the latest release, so a build that
// can read that release's guides marks what is newer than it (see `markNewer`).
import { readFileSync, statSync } from "node:fs";
import GithubSlugger from "github-slugger";
import MarkdownIt from "markdown-it";
import { createHighlighterCoreSync } from "shiki/core";
import { createJavaScriptRegexEngine } from "shiki/engine/javascript";
import { createCssVariablesTheme } from "shiki/core";
import json from "shiki/langs/json.mjs";
import shellscript from "shiki/langs/shellscript.mjs";
import shellsession from "shiki/langs/shellsession.mjs";
import toml from "shiki/langs/toml.mjs";
import { SEARCH_WORDS, TASKS } from "./docs-tasks.js";
import { escapeHtml } from "./html.js";

export const DOCS_PATH = "docs/";
export const REPOSITORY = "https://github.com/CarsonBurke/cagents";
const SOURCE = `${REPOSITORY}/blob/main/`;

// The sidebar's groups, in order, and their pages. `file` is a guide in
// docs/; `sections` picks some of its ## sections, by heading, in the order
// the page shows them (without it the page is the whole guide); `intro` keeps
// the text before the guide's first section. `lead` makes the first section
// the page itself, as it is on a page of one section: its heading gives way to
// the page's title. `title` replaces the guide's own, and `summary` describes the page on the docs index. `search` is the
// page's title and description in search results and link previews, where it
// stands alone: they say what the page helps with, without the site around it.
export const DOC_GROUPS = [
  {
    name: "Get started",
    pages: {
      "getting-started": {
        title: "Getting started",
        file: "getting-started.md",
        summary: "From nothing to a first finished piece of work, on Linux or a Mac.",
        search: {
          title: "Get started: from install to a first finished task",
          description: "Install a coding agent and cagents on Linux or a Mac, open your project, ask the agent for a change, check it and commit it.",
        },
      },
      installation: {
        title: "Install, update and remove",
        file: "installation.md",
        summary: "Requirements, the verified installer, packages for Linux and macOS, updates and uninstalling.",
        search: {
          title: "Install, update or remove cagents on Linux and macOS",
          description: "Install cagents on x86_64 Linux or an Apple Silicon Mac with the verified installer, an AppImage or a Debian package, then update it or remove it.",
        },
      },
      workspace: {
        title: "Projects, panes and windows",
        file: "user-guide.md",
        lead: true,
        sections: ["Projects, channels and panes", "Windows"],
        summary: "Open projects, arrange terminals, chats and editors side by side, group them in channels, and open more windows.",
        search: {
          title: "Projects, panes, channels and windows",
          description: "Find your way around cagents: open a project folder, arrange panes, group chats in channels, and open more windows.",
        },
      },
      shortcuts: {
        title: "Keyboard shortcuts and moving around",
        file: "user-guide.md",
        sections: ["Navigation"],
        summary: "Every default shortcut on Linux and macOS, the command palette, pane widths and switching channels and worktrees.",
        search: {
          title: "Keyboard shortcuts on Linux and macOS",
          description: "The default keyboard shortcuts in cagents on Linux and macOS, and how to switch panes, channels and worktrees, set pane widths and use the command palette.",
        },
      },
    },
  },
  {
    name: "Agents",
    pages: {
      chat: {
        title: "Chat with an agent",
        file: "user-guide.md",
        lead: true,
        sections: [
          "Native agent chat",
          "Messages, branches, and child agents",
          "When a reply fails",
          "Work in a chat",
          "Image references and local image storage",
          "Dictation",
          "Switching between terminal and chat",
        ],
        summary: "Start a chat, send messages while the agent works, answer its permission requests, attach images and dictate.",
        search: {
          title: "Chat with Claude Code, Codex and other agents",
          description: "Use Claude Code, Codex and other agents in native chat: start a conversation, steer or queue messages, answer permission requests and attach images.",
        },
      },
      resume: {
        title: "Resume and back up chats",
        file: "user-guide.md",
        lead: true,
        sections: ["Resume a saved chat", "Keep and back up chat history"],
        summary: "Find an earlier chat and continue it, also after a restart, and keep a copy of your history.",
        search: {
          title: "Resume and back up agent chats",
          description: "Continue an earlier Claude Code, Codex, Antigravity, Muse, Oh My Pi or OpenCode chat in cagents, resume stopped ones after a restart, and back up your history.",
        },
      },
      terminals: {
        title: "Terminals and agent status",
        file: "user-guide.md",
        sections: ["Terminals and agent status"],
        summary: "Copy, paste, find and open links in a terminal, close it safely, and see which agents are waiting for you.",
        search: {
          title: "Terminals and agent status",
          description: "How cagents terminals find, copy, paste and open links, what happens when you close one, and how to tell which agents are waiting for you.",
        },
      },
      accounts: {
        title: "Accounts",
        file: "account-configuration.md",
        summary: "Several Claude Code, Codex and Antigravity logins: usage, defaults, resets and removing an account.",
        search: {
          title: "Use multiple Claude Code and Codex accounts",
          description: "Add several Claude Code, Codex and Antigravity logins, see the usage left on each, choose which one new chats use, and remove an account.",
        },
      },
      usage: {
        title: "What agents used",
        file: "user-guide.md",
        sections: ["What agents used"],
        summary: "Add up tokens and cost across every chat on a computer, by project or by model, with cagents usage.",
        search: {
          title: "See what your coding agents used",
          description: "Add up the tokens and cost of every Claude Code, Codex and Oh My Pi chat on your computer, by project or by model, with cagents usage.",
        },
      },
      "account-isolation": {
        title: "How sign-ins stay separate",
        file: "user-guide.md",
        sections: ["Account credential isolation"],
        summary: "Which login each agent uses, what cagents keeps away from it, and what the Accounts pane's warnings mean.",
        search: {
          title: "How cagents keeps agent sign-ins separate",
          description: "Which login each agent uses in cagents, which credentials it never sees, and what Login changed, Same login and Identity conflict mean.",
        },
      },
      "agent-updates": {
        title: "Update Claude Code and other agents",
        file: "user-guide.md",
        sections: ["Updating provider CLIs"],
        summary: "See which agents cagents finds and their versions, and let it keep Claude Code or Oh My Pi up to date.",
        search: {
          title: "Find and update Claude Code, Codex and other agents",
          description: "See which coding agents cagents finds and their versions, and let it keep Claude Code or Oh My Pi up to date.",
        },
      },
      automations: {
        title: "Automations and saved commands",
        file: "user-guide.md",
        sections: ["Scheduled automations", "Saved commands"],
        summary: "Prompts that run on a schedule with no window open, and commands you run again.",
        search: {
          title: "Schedule agent prompts and save commands",
          description: "Run agent prompts on a schedule with no window open, and save the commands you use often so you can run them again.",
        },
      },
      notifications: {
        title: "Notifications",
        file: "notifications.md",
        summary: "Desktop notices when an agent finishes or needs you, and alerts on your phone.",
        search: {
          title: "Get notified when an agent finishes or needs you",
          description: "Set up desktop notifications for when an agent finishes or is waiting for an answer, and send alerts to your phone.",
        },
      },
    },
  },
  {
    name: "Code",
    pages: {
      worktrees: {
        title: "Worktrees",
        file: "user-guide.md",
        lead: true,
        sections: ["Worktrees", "Removing a worktree", "Preparing a worktree (.cagents/worktree.toml)"],
        summary: "Give each task its own copy of the project, and remove it without losing anything.",
        search: {
          title: "Git worktrees for coding agents",
          description: "Give each agent task its own Git worktree in cagents, choose where worktrees go, and remove one without losing uncommitted changes.",
        },
      },
      "worktree-setup": {
        title: "Set up new worktrees",
        file: "worktree-setup.md",
        intro: true,
        sections: ["CLI commands", "What setup copies and runs"],
        summary: "Copy files such as .env into each new worktree and install its dependencies.",
        search: {
          title: "Set up new worktrees: copy .env, install packages",
          description: "Have cagents copy untracked files such as .env into each new Git worktree and run setup commands there, with your approval.",
        },
      },
      "work-board": {
        title: "Candidates",
        file: "user-guide.md",
        lead: true,
        sections: ["Candidates", "Work board", "A chat's work"],
        summary: "Your pull requests and branches in progress in one list, cagents work for the command line, and what each chat worked on.",
        search: {
          title: "Candidates: branches and pull requests in progress",
          description: "Follow every branch and pull request in progress across your projects in one list or with cagents work, and see what each chat worked on.",
        },
      },
      "source-control": {
        title: "Changes, commits and pushing",
        file: "user-guide.md",
        sections: ["Inspector and source control"],
        summary: "See what changed, stage it, commit it and push it, from the inspector beside your agent.",
        search: {
          title: "Stage, commit and push your agents' changes",
          description: "See what your agents changed, then stage, commit and push it from the inspector beside the chat in cagents.",
        },
      },
      review: {
        title: "Pull request review",
        file: "user-guide.md",
        sections: ["Pull request review"],
        summary: "Read a pull request's changes with synced viewed marks, comment, and approve it.",
        search: {
          title: "Review GitHub pull requests in cagents",
          description: "Find the GitHub pull requests waiting for you, read their changes with synced viewed marks, comment, and approve or request changes.",
        },
      },
      editor: {
        title: "Editor",
        file: "user-guide.md",
        lead: true,
        sections: ["Editor", "Standalone editor (ceditor)"],
        summary: "Edit files beside your agents, with language servers, or run Ceditor on its own.",
        search: {
          title: "The editor, language servers and Ceditor",
          description: "Edit files beside your agents, use language servers for completion and diagnostics, or run Ceditor as a standalone editor on Linux.",
        },
      },
      browser: {
        title: "Browser panes",
        file: "user-guide.md",
        sections: ["Browser panes"],
        summary: "Web pages beside your work, in the integrated browser or your system's.",
        search: {
          title: "Browser panes beside your agents",
          description: "Open web pages in a pane beside your agents and terminals, and use the address bar, keyboard shortcuts and search.",
        },
      },
      "browser-logins": {
        title: "Import browser logins",
        file: "browser-import.md",
        intro: true,
        sections: [],
        summary: "Bring sign-ins from an installed browser into the integrated browser.",
        search: {
          title: "Import browser logins",
          description: "Bring your sign-ins from a browser you already use into the cagents integrated browser, so the sites you open there know you.",
        },
      },
    },
  },
  {
    name: "Remote and command line",
    pages: {
      devices: {
        title: "Remote devices",
        file: "devices.md",
        summary: "How to run terminals and agents on another computer over SSH and keep them running when you disconnect.",
        search: {
          title: "Run agents on a remote machine over SSH",
          description: "Connect cagents to another computer over SSH, run terminals and coding agents there, and see how to keep them running after you disconnect.",
        },
      },
      cli: {
        title: "Command line",
        file: "agent-execution.md",
        summary: "Spawn agents from scripts, read their results, browse pages and message other sessions.",
        search: {
          title: "Command line: spawn and script agents",
          description: "Use the cagents command to spawn coding agents from scripts, wait for their results, browse web pages and message other sessions.",
        },
      },
      linear: {
        title: "Linear tickets",
        file: "user-guide.md",
        sections: ["Linear tickets from the CLI"],
        summary: "Read, create and update Linear tickets from the command line, and link one to a worktree.",
        search: {
          title: "Linear tickets from the command line",
          description: "Read, search, create and update Linear tickets with the cagents command, and link a ticket to the worktree you are in.",
        },
      },
    },
  },
  {
    name: "Reference",
    pages: {
      settings: {
        title: "Settings",
        file: "user-guide.md",
        sections: ["Settings"],
        summary: "Where settings are, which alerts you get, and what to do when the background service stops replying.",
        search: {
          title: "Settings",
          description: "Find the settings for appearance, terminals, alerts and accounts in cagents, and see what to do when the background service stops replying.",
        },
      },
      configuration: {
        title: "Configuration files",
        file: "configuration.md",
        summary: "Where cagents keeps its files, the settings file's keys, shortcuts, themes and language servers.",
        search: {
          title: "Configuration files, shortcuts and themes",
          description: "Where cagents keeps its files, the keys in its settings file, and how to set up shortcuts, themes and language servers.",
        },
      },
      daemon: {
        title: "Background service",
        file: "daemon.md",
        sections: [
          "How the daemon runs",
          "Control CLI",
          "Full daemon upgrades",
          "Recovering after a daemon change",
          "Debian packages",
        ],
        summary: "The background service that owns your chats and terminals: starting at boot, its control commands and upgrades.",
        search: {
          title: "The background service (cagentsd)",
          description: "How the cagents background service keeps your chats and terminals running: starting it at boot, its control commands, upgrades and recovery after a change.",
        },
      },
      diagnostics: {
        title: "Crash reports and logs",
        file: "diagnostics.md",
        intro: true,
        sections: [],
        summary: "What to run when cagents crashes or won't start, and what to send with a bug report.",
        search: {
          title: "Diagnostics: when cagents crashes or won't start",
          description: "Read what cagents recorded about its last crash or failed start with the cagents diagnostics command, and report it.",
        },
      },
    },
  },
];

// The guides in docs/ the site leaves on GitHub: they're for people working
// on cagents itself, or record designs and qualification rather than how to
// use it. A new guide must join a page above or this list (docs.test.js).
export const UNPUBLISHED_DOCS = [
  "browser-accessibility.md", "browser-wayland.md", "browser.md", "chat-composer-fixture.md",
  "codex-cost-estimates.md", "design.md", "development.md", "editable-accessibility.md",
  "experiments.md", "fixture-workspace.md", "fixtures.md", "mobile-api.md",
  "native-chat-capacity.md", "native-chat-parity.md", "performance.md", "persistence.md",
  "releasing.md", "terminal-accessibility.md", "words.md",
];

export const docPages = Object.fromEntries(DOC_GROUPS.flatMap(({ name: group, pages }) =>
  Object.entries(pages).map(([slug, page]) => [slug, { ...page, slug, group, path: `${DOCS_PATH}${slug}/` }])));
const order = Object.keys(docPages);

export const DOCS_INDEX = {
  path: DOCS_PATH,
  name: "Docs",
  title: "cagents documentation: guides and command reference",
  description: "Get started with cagents, then find how to use its chats, terminals, accounts, worktrees, review, editor, remote devices and command line.",
};

// Shell sessions, scripts, settings and JSON: the languages the guides use.
// The theme's colours are CSS variables, so the page's palette and its light
// and dark schemes colour the code (see Docs in styles.css).
const THEME = createCssVariablesTheme({ name: "site", variablePrefix: "--code-", fontStyle: false });
const highlighter = createHighlighterCoreSync({
  themes: [THEME],
  langs: [json, shellscript, shellsession, toml],
  engine: createJavaScriptRegexEngine(),
});
const LANGUAGES = { sh: "shellscript", bash: "shellscript", shell: "shellscript", console: "shellsession", json: "json", toml: "toml" };

function highlight(code, info) {
  const language = LANGUAGES[info.trim().split(/\s+/)[0]];
  if (!language) return escapeHtml(code);
  const { tokens } = highlighter.codeToTokens(code, { lang: language, theme: "site" });
  return tokens.map((line) => line.map(({ content, color }) => {
    // The theme names each token's colour var(--code-token-NAME); the page
    // colours it by class.
    const kind = /--code-token-([a-z-]+)/.exec(color ?? "")?.[1];
    return kind ? `<span class="t-${kind}">${escapeHtml(content)}</span>` : escapeHtml(content);
  }).join("")).join("\n");
}

const markdown = new MarkdownIt({ html: false, linkify: false, typographer: false });
const codeLabel = (info) => ({ sh: "command", bash: "command", console: "terminal session", json: "JSON", toml: "settings" })[info.trim().split(/\s+/)[0]] ?? "example";
markdown.renderer.rules.fence = (tokens, index) => {
  const { content, info } = tokens[index];
  const text = content.replace(/\n$/, "");
  return `<div class="code-block doc-code"><pre tabindex="0" role="region" aria-label="${escapeHtml(codeLabel(info))}"><code>${highlight(text, info)}</code></pre></div>\n`;
};
markdown.renderer.rules.table_open = (tokens, index, options, env) => {
  env.table = true;
  return `<div class="table-scroll" tabindex="0" role="region" aria-label="Table"><table>\n`;
};
markdown.renderer.rules.table_close = (tokens, index, options, env) => {
  env.table = false;
  return `</table></div>\n`;
};
// In a table, a setting's name may wrap after an underscore or a dot, and a long
// shortcut after a plus, so the column needn't be as wide as the longest. A
// short one stays whole, rather than leave its last key alone on a line.
const LONG_CHORD = "Ctrl+Shift+O".length;
const CHORD = /^(?:Ctrl|Cmd|Alt|Option|Shift|F\d+)(?:\+|$)/;
markdown.renderer.rules.code_inline = (tokens, index, options, env) => {
  const text = escapeHtml(tokens[index].content);
  if (env.table && CHORD.test(text)) return `<code class="chord">${text.length > LONG_CHORD ? text.replace(/\+(?=.)/g, "+<wbr>") : text}</code>`;
  return `<code>${env.table ? text.replace(/([_./])(?=\w)/g, "$1<wbr>") : text}</code>`;
};
markdown.renderer.rules.heading_open = (tokens, index) => {
  const { tag, attrs } = tokens[index];
  const id = attrs?.find(([name]) => name === "id")?.[1];
  return id ? `<${tag} id="${escapeHtml(id)}">` : `<${tag}>`;
};
markdown.renderer.rules.heading_close = (tokens, index) => {
  const { tag } = tokens[index];
  const open = tokens[index - 2];
  const id = open.attrs?.find(([name]) => name === "id")?.[1];
  // A permalink after the heading's text, for copying a link to the section.
  const link = id && tag !== "h1" ? ` <a class="heading-link" href="#${escapeHtml(id)}" aria-label="Link to this section"></a>` : "";
  return `${link}</${tag}>\n`;
};

// GitHub's alerts: a quote that starts [!NOTE], [!TIP], [!IMPORTANT],
// [!WARNING] or [!CAUTION].
const ALERTS = { NOTE: "Note", TIP: "Tip", IMPORTANT: "Important", WARNING: "Warning", CAUTION: "Caution" };
function alerts(tokens) {
  for (let index = 0; index < tokens.length; index++) {
    if (tokens[index].type !== "blockquote_open") continue;
    const inline = tokens[index + 2];
    const match = inline?.type === "inline" && /^\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]\s*/.exec(inline.content);
    if (!match) continue;
    const kind = match[1];
    tokens[index].type = "html_block";
    tokens[index].content = `<aside class="alert alert-${kind.toLowerCase()}"><p class="alert-title">${ALERTS[kind]}</p>\n`;
    inline.content = inline.content.slice(match[0].length);
    const first = inline.children[0];
    if (first?.type === "text") first.content = first.content.replace(/^\[![A-Z]+\]\s*/, "");
    // "[!NOTE]" alone on its line leaves an empty text and a line break.
    if (first?.type === "text" && !first.content) inline.children.splice(0, inline.children[1]?.type === "softbreak" ? 2 : 1);
    let depth = 0;
    for (let close = index + 1; close < tokens.length; close++) {
      if (tokens[close].type === "blockquote_open") depth++;
      if (tokens[close].type === "blockquote_close" && depth-- === 0) {
        tokens[close].type = "html_block";
        tokens[close].content = "</aside>\n";
        break;
      }
    }
  }
}

// A heading's text as GitHub reads it to make its id.
const headingText = (inline) => inline.children.map((child) => (child.type === "text" || child.type === "code_inline" ? child.content : "")).join("");

// One guide, parsed once: its tokens, its title, the text before its first
// section and its sections by heading, each heading with GitHub's id.
export function parseGuide(file, source) {
  const tokens = markdown.parse(source, {});
  const slugger = new GithubSlugger();
  for (let index = 0; index < tokens.length; index++) {
    if (tokens[index].type !== "heading_open") continue;
    tokens[index].attrSet("id", slugger.slug(headingText(tokens[index + 1])));
  }
  alerts(tokens);
  const heading = (index) => ({ level: Number(tokens[index].tag.slice(1)), id: tokens[index].attrGet("id"), text: headingText(tokens[index + 1]) });
  if (tokens[0]?.type !== "heading_open" || tokens[0].tag !== "h1") throw new Error(`docs/${file} must start with its # title`);
  const title = heading(0);
  const starts = tokens.flatMap((token, index) => (token.type === "heading_open" && token.tag === "h2" && token.level === 0 ? [index] : []));
  let intro = tokens.slice(3, starts[0] ?? tokens.length);
  // The guide's own contents list: the site draws one beside the page.
  if (intro[0]?.type === "bullet_list_open") {
    const end = intro.findIndex((token) => token.type === "bullet_list_close" && token.level === 0);
    const links = intro.slice(0, end + 1).flatMap((token) => token.children ?? [])
      .filter((token) => token.type === "link_open").map((token) => token.attrGet("href"));
    if (links.length && links.every((href) => href.startsWith("#"))) intro = intro.slice(end + 1);
  }
  const sections = starts.map((start, at) => {
    const body = tokens.slice(start, starts[at + 1] ?? tokens.length);
    return { ...heading(start), tokens: body };
  });
  return { file, title, intro, sections };
}

// Every guide a page shows, read from docs/ (or by `read`, in tests).
function loadGuides(root, read) {
  return Object.fromEntries(guideFiles.map((file) =>
    [file, parseGuide(file, read ? read(file) : readFileSync(new URL(`../docs/${file}`, root), "utf8"))]));
}

// A token the page may change (its tag, or its links) without changing the
// guide's.
const copyToken = (token) => Object.assign(Object.create(Object.getPrototypeOf(token)), token, {
  attrs: token.attrs?.map((attr) => [...attr]) ?? null,
  children: token.children?.map(copyToken) ?? null,
});

// The tokens a page shows, with the guide's headings in it. A page's lead
// section is the page itself: its heading is the page's title, so the
// section's own headings move up a level. A page of one section leads with it.
function pageTokens(page, guide) {
  const names = page.sections ?? guide.sections.map(({ text }) => text);
  const sections = names.map((name) => {
    const section = guide.sections.find(({ text }) => text === name);
    if (!section) throw new Error(`docs/${guide.file} has no section "${name}" for the ${page.slug} page`);
    return section;
  });
  const lead = page.lead || (page.sections?.length === 1 && !page.intro) ? sections[0] : null;
  const intro = page.intro || !page.sections ? guide.intro : [];
  const tokens = [intro, ...sections.map((section) => (section === lead ? section.tokens.slice(3) : section.tokens))]
    .map((part) => part.map(copyToken));
  if (lead) {
    for (const token of tokens[1]) {
      if ((token.type === "heading_open" || token.type === "heading_close") && token.level === 0) {
        token.tag = `h${Math.max(2, Number(token.tag.slice(1)) - 1)}`;
      }
    }
  }
  return { tokens: tokens.flat(), lead: lead?.id ?? null };
}

// Where every heading of every guide is shown: `file#id` → the page's path
// and the id on it ("" for the page's top). A section no page shows is left
// out, so links to it go to GitHub.
function anchorMap(guides) {
  const map = new Map();
  for (const page of Object.values(docPages)) {
    const guide = guides[page.file];
    const { tokens, lead } = pageTokens(page, guide);
    if (!map.has(`${page.file}#`)) map.set(`${page.file}#`, { path: page.path, id: "" });
    if (page.intro || !page.sections) map.set(`${page.file}#${guide.title.id}`, { path: page.path, id: "" });
    if (lead) map.set(`${page.file}#${lead}`, { path: page.path, id: "" });
    for (const token of tokens) {
      if (token.type === "heading_open") map.set(`${page.file}#${token.attrGet("id")}`, { path: page.path, id: token.attrGet("id") });
    }
  }
  return map;
}

// Every id a guide has, shown on the site or not.
const guideIds = (guide) => new Set([guide.title.id, ...[...guide.intro, ...guide.sections.flatMap(({ tokens }) => tokens)]
  .filter(({ type }) => type === "heading_open").map((token) => token.attrGet("id"))]);

// A link in a guide, as the site writes it: to a page of the docs, or to the
// file on GitHub. `problems` collects the links that lead nowhere.
function resolveLink(href, file, map, guides, problems, here) {
  if (/^[a-z][a-z0-9+.-]*:/i.test(href) || href.startsWith("//")) return href;
  const [path, hash = ""] = href.split("#");
  const target = path ? new URL(path, `file:///repo/docs/${file}`).pathname.slice("/repo/".length) : `docs/${file}`;
  const name = target.startsWith("docs/") && target.endsWith(".md") ? target.slice("docs/".length) : null;
  const shown = name && map.get(`${name}#${hash}`);
  if (shown && shown.path === here && shown.id) return `#${shown.id}`;
  if (shown) return `/${shown.path}${shown.id ? `#${shown.id}` : ""}`;
  if (name && guides[name]) {
    // A guide the site shows: the anchor must be one of its headings.
    if (hash && !guideIds(guides[name]).has(hash)) problems.push(`docs/${file}: ${href} names no heading of docs/${name}`);
  }
  return `${SOURCE}${target}${hash ? `#${hash}` : ""}`;
}

function rewriteLinks(tokens, file, map, guides, problems, here) {
  for (const token of tokens) {
    for (const child of token.children ?? []) {
      if (child.type === "link_open") child.attrSet("href", resolveLink(child.attrGet("href"), file, map, guides, problems, here));
    }
  }
}

// The page's contents: its ## and ### headings.
const contents = (tokens) => tokens.flatMap((token, index) =>
  token.type === "heading_open" && (token.tag === "h2" || token.tag === "h3")
    ? [{ level: Number(token.tag.slice(1)), id: token.attrGet("id"), text: headingText(tokens[index + 1]), html: markdown.renderer.renderInline(tokens[index + 1].children, markdown.options, {}) }]
    : []);

// A page in parts: the text before its first ## or ### heading, then each of
// those headings with the text under it. Search finds parts, and they say when
// they are newer than the release.
function pageParts(tokens) {
  const starts = tokens.flatMap((token, index) => (token.type === "heading_open" && token.level === 0 && (token.tag === "h2" || token.tag === "h3") ? [index] : []));
  return [0, ...starts].map((start, at) => {
    const heading = at > 0;
    return {
      at: heading ? start + 3 : 0,
      id: heading ? tokens[start].attrGet("id") : "",
      title: heading ? headingText(tokens[start + 1]) : null,
      tokens: tokens.slice(heading ? start + 3 : 0, starts[at] ?? tokens.length),
    };
  });
}

// What a part says, block by block: its paragraphs, list items, table cells
// and code, without its headings, or where its links lead.
const partBlocks = (tokens) => tokens.flatMap((token, index) => {
  if (token.type === "fence" || token.type === "code_block") return [token.content];
  return token.type === "inline" && token.content && tokens[index - 1]?.type !== "heading_open" ? [token.content.replace(/\]\([^)]*\)/g, "]")] : [];
}).map((text) => text.replace(/\s+/g, " ").trim());

const partText = (tokens) => tokens.flatMap((token) => {
  if (token.type === "fence" || token.type === "code_block") return [token.content];
  return token.type === "inline" ? [token.children.map((child) => (child.type === "softbreak" ? " " : child.content)).join("")] : [];
}).join(" ").replace(/\s+/g, " ").trim();

// Headings that were renamed, as each guide's old id → its new one. Links to the
// old ones still lead to the section, and it isn't taken for a new one.
const RENAMED = {
  "user-guide.md": {
    "group-conversations-in-channels": "group-chats-in-channels",
    "a-conversations-work": "a-chats-work",
    "keep-one-conversation-across-runs": "keep-one-chat-across-runs",
    "resume-a-saved-conversation": "resume-a-saved-chat",
    "keep-and-back-up-conversation-history": "keep-and-back-up-chat-history",
    "when-a-conversation-has-finished": "when-a-chat-has-finished",
  },
};

// What a block says, whichever word it uses for a chat: a guide that only
// changed the word says nothing newer.
const sameWords = (text) => text.replace(/\bconversation(s?)\b/gi, "chat$1").toLowerCase();

// Finds where a guide says what's under the heading `id`: that heading, or when
// it has no text of its own, the next one with the same words that does.
// Undefined when there is none.
function headingFinder({ title, intro, sections }) {
  const tokens = [...intro, ...sections.flatMap((section) => section.tokens)];
  const starts = tokens.flatMap((token, index) => (token.type === "heading_open" ? [index] : []));
  const says = (from, to) => partBlocks(tokens.slice(from, to)).length > 0;
  const headings = [
    { id: title.id, text: title.text, says: says(0, starts[0]) },
    ...starts.map((start, at) => ({ id: tokens[start].attrGet("id"), text: headingText(tokens[start + 1]), says: says(start + 3, starts[at + 1]) })),
  ];
  return (id) => {
    const from = headings.findIndex((heading) => heading.id === id);
    return from < 0 ? undefined : headings.slice(from).find(({ text, says: said }) => said && text === headings[from].text)?.id;
  };
}

// Marks the parts of a page whose text the latest release's guides don't have.
// `released` is { version, tag, guides }, its guides by file, null for a guide
// the release doesn't have. Text that only moved is not new. Returns what is
// newer: "parts" of the page, the whole "page" when its guide was written since
// (the line under the title says so, once), or null.
//
// New text is not always about a new feature, so the notes say when the text
// is from and what it means if something isn't there, not that the app changed.
function markNewer(page, tokens, opening, released) {
  const version = escapeHtml(released.version);
  const note = (html) => ({ type: "html_block", content: `<p class="docs-since">${html}</p>\n` });
  // Where the release's guides say each thing: the guide and its heading.
  const known = new Map();
  for (const { file, intro, sections } of Object.values(released.guides).filter(Boolean)) {
    for (const { id, tokens: part } of pageParts([...intro, ...sections.flatMap((section) => section.tokens)])) {
      for (const text of partBlocks(part).map(sameWords)) if (!known.has(text)) known.set(text, { file, id });
    }
  }
  const guide = released.guides[page.file];
  if (!guide) return "page";
  const headingThen = headingFinder(guide);
  const releasedIds = guideIds(guide);
  const idThen = (id) => Object.entries(RENAMED[page.file] ?? {}).find(([, now]) => now === id)?.[0];
  const newer = pageParts(tokens).filter((part) => partBlocks(part.tokens).some((text) => !known.has(sameWords(text))));
  for (const { at, id, tokens: part } of newer.reverse()) {
    // The same heading (for the page's opening, the one it's under in the
    // guide), or the one that had some of this text then, or the same heading
    // with nothing under it.
    const heading = id || opening;
    const same = headingThen(heading) ?? headingThen(idThen(heading));
    const then = same ? { file: page.file, id: same }
      : known.get(partBlocks(part).map(sameWords).find((text) => known.has(text))) ?? (releasedIds.has(heading) ? { file: page.file, id: heading } : null);
    tokens.splice(at, 0, note(then
      ? `Updated since ${version}. If your copy looks different, <a href="${escapeHtml(`${REPOSITORY}/blob/${released.tag}/docs/${then.file}${then.id ? `#${then.id}` : ""}`)}">read this part as of ${version}</a>.`
      : `Written since ${version}. If your copy doesn't have this, it comes with the next release.`));
  }
  return newer.length ? "parts" : null;
}

// Renders every docs page. Throws, listing each one, if any link in a guide
// leads to a heading or page that doesn't exist. `released` holds the latest
// release's guides as text (see lib/released-guides.js), or is null when they
// couldn't be read.
export function renderDocs(root, read, released = null) {
  const guides = loadGuides(root, read);
  const map = anchorMap(guides);
  const problems = [];
  const before = released && {
    ...released,
    guides: Object.fromEntries(Object.entries(released.guides).map(([file, text]) => [file, text === null ? null : parseGuide(file, text)])),
  };
  const pages = Object.fromEntries(Object.values(docPages).map((page) => {
    const guide = guides[page.file];
    const { tokens, lead } = pageTokens(page, guide);
    rewriteLinks(tokens, page.file, map, guides, problems, page.path);
    const parts = pageParts(tokens).map(({ id, title, tokens: part }) => ({ id, title, text: partText(part) }));
    const toc = contents(tokens);
    const newer = before ? markNewer(page, tokens, lead ?? guide.title.id, before) : null;
    const html = markdown.renderer.render(tokens, markdown.options, {});
    return [page.slug, { ...page, html, toc, parts, release: before && { version: before.version, newer } }];
  }));
  const where = (to, from) => {
    const shown = map.get(to.includes("#") ? to : `${to}#`);
    if (!shown) problems.push(`lib/docs-tasks.js: ${from} leads to ${to}, which no page shows`);
    return shown;
  };
  const tasks = TASKS.map(({ name, tasks: list }) => ({ name, tasks: list.map((task) => ({ ...task, ...where(task.to, task.title) })) }));
  const words = Object.entries(SEARCH_WORDS).map(([to, text]) => ({ words: text, ...where(to, "SEARCH_WORDS") }));
  if (problems.length) throw new Error(`broken links in the docs:\n  ${problems.join("\n  ")}`);
  return { pages, tasks, words, moved: movedAnchors(map) };
}

// Where each heading of a guide shown on several pages is now. A section that
// moves to another page keeps the links to its old one: the page asks for this
// list when its address names a heading it doesn't have (src/docs.js).
function movedAnchors(map) {
  const files = Object.values(docPages).map(({ file }) => file);
  const split = [...new Set(files.filter((file, at) => files.indexOf(file) !== at))];
  const address = ({ path, id }) => `/${path}${id ? `#${id}` : ""}`;
  return Object.fromEntries(split.map((file) => [file, Object.fromEntries([
    ...[...map].filter(([from]) => from.startsWith(`${file}#`) && from !== `${file}#`)
      .map(([from, place]) => [from.slice(file.length + 1), address(place)]),
    ...Object.entries(RENAMED[file] ?? {}).map(([then, now]) => [then, address(map.get(`${file}#${now}`))]),
  ])]));
}

export const guideFiles = [...new Set(Object.values(docPages).map(({ file }) => file))];

// The rendered pages, kept until a guide changes, so the dev server and the
// build parse the guides once rather than once per page.
let cached;
export function docsFor(root, released = null) {
  const key = guideFiles.map((file) => statSync(new URL(`../docs/${file}`, root)).mtimeMs).join();
  if (cached?.key !== key || cached.root !== String(root) || cached.released !== released) {
    cached = { key, root: String(root), released, docs: renderDocs(root, undefined, released) };
  }
  return cached.docs;
}

// The sidebar: every group and its pages, the current one marked.
export function renderDocsNav(current) {
  return DOC_GROUPS.map(({ name, pages }) => {
    const id = headingId("docs-group", name);
    const items = Object.keys(pages).map((slug) => {
      const page = docPages[slug];
      const here = slug === current ? ' aria-current="page"' : "";
      return `<li><a href="/${page.path}"${here}>${escapeHtml(page.title)}</a></li>`;
    });
    return `<div class="docs-nav-group"><p class="docs-nav-heading" id="${id}">${escapeHtml(name)}</p><ul aria-labelledby="${id}">${items.join("")}</ul></div>`;
  }).join("");
}

function renderToc(toc) {
  if (toc.length < 2) return "";
  const items = toc.map(({ level, id, html }) => `<li class="toc-${level}"><a href="#${escapeHtml(id)}">${html.replace(/<\/?a\b[^>]*>/g, "")}</a></li>`);
  return `<nav class="docs-toc" aria-labelledby="toc-title"><p class="docs-nav-heading" id="toc-title">On this page</p><ul>${items.join("")}</ul></nav>`;
}

function renderPager(slug) {
  const at = order.indexOf(slug);
  const link = (other, rel, label) => {
    if (!other) return "";
    const page = docPages[other];
    return `<a class="pager-${rel}" href="/${page.path}" rel="${rel}"><span class="pager-label">${label}</span><span class="pager-title">${escapeHtml(page.title)}</span></a>`;
  };
  return `<nav class="docs-pager" aria-label="Previous and next pages">${link(order[at - 1], "prev", "Previous")}${link(order[at + 1], "next", "Next")}</nav>`;
}

// The sidebar's search box. Search needs the script, which shows the box
// and loads the index the first time it's used (see src/docs.js).
const SEARCH = `<search class="docs-search" hidden>
            <label class="visually-hidden" for="docs-search-input">Search the docs</label>
            <input id="docs-search-input" type="search" placeholder="Search the docs" autocomplete="off" spellcheck="false" aria-controls="docs-search-results" aria-describedby="docs-search-status" />
            <kbd class="docs-search-key" aria-hidden="true">/</kbd>
            <p class="visually-hidden" id="docs-search-status" role="status"></p>
            <ul class="docs-search-results" id="docs-search-results" hidden></ul>
          </search>`;

export const renderDocsSearch = () => SEARCH;

export function renderDocsSidebar(current) {
  return `<aside class="docs-sidebar" aria-label="Documentation">
          ${SEARCH}
          <details class="docs-menu">
            <summary><span class="docs-menu-hint">Pages</span><span class="docs-menu-current">${current ? escapeHtml(docPages[current].title) : "All pages"}</span></summary>
            <nav class="docs-nav" aria-label="Documentation pages">${renderDocsNav(current)}</nav>
          </details>
        </aside>`;
}

// Which version a page is about. The guides follow main, so they can be ahead
// of what a reader has installed.
function renderVersion({ release }) {
  if (!release) return `<p class="docs-version">This page follows the newest code, which can be ahead of the latest release.</p>`;
  const version = escapeHtml(release.version);
  if (release.newer === "page") return `<p class="docs-version">Written since cagents ${version}, the latest release. If your copy doesn't have something here, it comes with the next one.</p>`;
  return `<p class="docs-version">For cagents ${version}, the latest release.${release.newer ? " Parts updated since are marked." : ""} <a href="/${docPages.installation.path}#updating">Update yours</a></p>`;
}

// One page: the sidebar, the article and its contents.
export function renderDocPage(page) {
  const breadcrumb = `<nav class="breadcrumb" aria-label="Breadcrumb"><ol><li><a href="/${DOCS_PATH}">Docs</a></li><li><span>${escapeHtml(page.group)}</span></li></ol></nav>`;
  return `<div class="docs-layout">
        ${renderDocsSidebar(page.slug)}
        <article class="docs-article" data-guide="${escapeHtml(page.file)}">
          ${breadcrumb}
          <h1 id="page-title">${escapeHtml(page.title)}</h1>
          ${renderVersion(page)}
          <div class="prose">
${page.html}
          </div>
          <footer class="docs-article-foot">
            <a class="docs-edit" href="${REPOSITORY}/edit/main/docs/${escapeHtml(page.file)}">Edit this page on GitHub</a>
            ${renderPager(page.slug)}
          </footer>
        </article>
        ${renderToc(page.toc)}
      </div>`;
}

const headingId = (prefix, name) => `${prefix}-${name.toLowerCase().replace(/[^a-z]+/g, "-")}`;

// The docs' front page: where to start, the things people ask how to do, then
// every page. It needs no script, so it also answers where search can't run.
export function renderDocsTasks(tasks) {
  const start = docPages["getting-started"];
  const groups = tasks.map(({ name, tasks: list }) => {
    const id = headingId("docs-tasks", name);
    const items = list.map(({ title, path, id: anchor }) => `<li><a href="/${path}${anchor ? `#${anchor}` : ""}">${escapeHtml(title)}</a></li>`);
    return `<div class="docs-task-group"><h3 id="${id}">${escapeHtml(name)}</h3><ul aria-labelledby="${id}">${items.join("")}</ul></div>`;
  });
  return `<a class="docs-start" href="/${start.path}"><span class="docs-start-title">New to cagents? Start here</span><span class="docs-start-summary">${escapeHtml(start.summary)}</span></a>
          <section class="docs-tasks" aria-labelledby="docs-tasks-title"><h2 id="docs-tasks-title">How do I…</h2><div class="docs-task-groups">${groups.join("")}</div></section>`;
}

export function renderDocsIndex() {
  const groups = DOC_GROUPS.map(({ name, pages }) => {
    const id = headingId("docs-index", name);
    const items = Object.keys(pages).map((slug) => {
      const page = docPages[slug];
      return `<li><a class="docs-card" href="/${page.path}"><span class="docs-card-title">${escapeHtml(page.title)}</span><span class="docs-card-summary">${escapeHtml(page.summary)}</span></a></li>`;
    });
    return `<section class="docs-index-group" aria-labelledby="${id}"><h3 id="${id}">${escapeHtml(name)}</h3><ul class="docs-cards">${items.join("")}</ul></section>`;
  });
  return `<h2 class="docs-all-title">All guides</h2>
          ${groups.join("\n          ")}`;
}
