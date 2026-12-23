// The documentation pages, rendered from the repository's own guides in
// docs/*.md. The Markdown stays the one source: a change to a guide reaches
// the site in the same pull request, and GitHub still shows the files.
//
// A page is a whole guide, or some of a guide's top-level (##) sections: the
// user guide is long, so the site splits it into pages a reader can find by
// name. Every heading keeps the id GitHub gives it, so `guide.md#anchor` links
// and old GitHub anchors lead to the same section wherever it now lives.
// A link the site can't resolve fails the build.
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
import { escapeHtml } from "./html.js";

export const DOCS_PATH = "docs/";
export const REPOSITORY = "https://github.com/CarsonBurke/cagents";
const SOURCE = `${REPOSITORY}/blob/main/`;

// The sidebar's groups, in order, and their pages. `file` is a guide in
// docs/; `sections` picks some of its ## sections, by heading, in the order
// the page shows them (without it the page is the whole guide); `intro` keeps
// the text before the guide's first section. `title` replaces the guide's
// own, and `summary` describes the page on the docs index. `search` is the
// page's title and description in search results and link previews, where it
// stands alone: they say what the page helps with, without the site around it.
export const DOC_GROUPS = [
  {
    name: "Get started",
    pages: {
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
        title: "The workspace",
        file: "user-guide.md",
        intro: true,
        sections: ["Workspace", "Navigation", "Windows"],
        summary: "Projects, panes, tabs and windows, and moving between them by keyboard.",
        search: {
          title: "The workspace: projects, panes and shortcuts",
          description: "Find your way around cagents: add projects, arrange panes and tabs, open more windows, and move between them with keyboard shortcuts.",
        },
      },
    },
  },
  {
    name: "Agents",
    pages: {
      chat: {
        title: "Native chat",
        file: "user-guide.md",
        sections: ["Native agent chat"],
        summary: "Chat with Claude Code, Codex and other agents: resuming, history, images, branches and switching to a terminal.",
        search: {
          title: "Chat with Claude Code, Codex and other agents",
          description: "Use Claude Code, Codex and other agents in native chat: resume conversations, attach images, steer or queue messages, and switch to a terminal.",
        },
      },
      terminals: {
        title: "Terminals and agent status",
        file: "user-guide.md",
        sections: ["Terminals and agent status"],
        summary: "Terminals that keep running when you close the window, and which agents are working or waiting for you.",
        search: {
          title: "Terminals and agent status",
          description: "How cagents terminals keep running when you close the window, and how to tell which agents are working and which are waiting for you.",
        },
      },
      accounts: {
        title: "Accounts",
        file: "account-configuration.md",
        summary: "Several Claude Code, Codex and Antigravity logins: usage, defaults, resets and removing an account.",
        search: {
          title: "Use multiple Claude Code and Codex accounts",
          description: "Add several Claude Code, Codex and Antigravity logins, see the usage left on each, choose which one new conversations use, and remove an account.",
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
        title: "Worktrees and the Work board",
        file: "user-guide.md",
        sections: ["Worktrees", "A conversation's work", "Work board"],
        summary: "A Git worktree per task, the branches in progress, and removing a worktree safely.",
        search: {
          title: "Git worktrees and the Work board",
          description: "Give each agent task its own Git worktree, follow every branch in progress on the Work board, and remove a worktree without losing uncommitted changes.",
        },
      },
      review: {
        title: "Source control and review",
        file: "user-guide.md",
        sections: ["Inspector and source control", "Pull request review"],
        summary: "Stage and commit changes, and review GitHub pull requests with viewed marks and comments.",
        search: {
          title: "Commit changes and review GitHub pull requests",
          description: "Stage and commit your agents' changes, and review GitHub pull requests with synced viewed marks and draft comments, all inside cagents.",
        },
      },
      editor: {
        title: "Editor",
        file: "user-guide.md",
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
        summary: "Run terminals and agents on another computer over SSH, and keep them running when you disconnect.",
        search: {
          title: "Run agents on a remote machine over SSH",
          description: "Connect cagents to another computer over SSH, run terminals and coding agents there, and keep them running after you disconnect.",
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
    },
  },
  {
    name: "Reference",
    pages: {
      settings: {
        title: "Settings",
        file: "user-guide.md",
        sections: ["Settings"],
        summary: "Themes and scaling, terminal fonts and scrollback, account homes and notifications, and how changes save.",
        search: {
          title: "Settings",
          description: "Change the theme and scaling, terminal font and scrollback, account homes and notifications in cagents, and see how your changes save.",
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
          "How the daemon runs", "Control CLI", "Full daemon upgrades",
          "Recovering after a daemon change", "Debian packages",
        ],
        summary: "The daemon that owns your sessions: starting at boot, its control commands and upgrades.",
        search: {
          title: "The background service (cagentsd)",
          description: "How the cagents daemon keeps your sessions running: starting it at boot, its control commands, upgrades and recovery after a change.",
        },
      },
      diagnostics: {
        title: "Diagnostics",
        file: "diagnostics.md",
        summary: "Read the failure records cagents keeps on your machine with the cagents diagnostics command.",
        search: {
          title: "Diagnostics",
          description: "Read the failure records cagents keeps on your own machine with the cagents diagnostics command when something goes wrong.",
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
  "codex-cost-estimates.md", "computer-links.md", "development.md", "editable-accessibility.md",
  "experiments.md",
  "fixture-workspace.md", "fixtures.md", "mobile-api.md", "native-chat-capacity.md",
  "native-chat-parity.md", "performance.md", "persistence.md", "releasing.md",
  "terminal-accessibility.md", "worktree-setup.md",
];

export const docPages = Object.fromEntries(DOC_GROUPS.flatMap(({ name: group, pages }) =>
  Object.entries(pages).map(([slug, page]) => [slug, { ...page, slug, group, path: `${DOCS_PATH}${slug}/` }])));
const order = Object.keys(docPages);

export const DOCS_INDEX = {
  path: DOCS_PATH,
  name: "Docs",
  title: "cagents documentation: guides and command reference",
  description: "Install cagents, then learn its chats, terminals, accounts, worktrees, review, editor, remote devices and command line.",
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
// In a table, a setting's name may wrap after an underscore or a dot, so
// its column needn't be as wide as the longest name.
markdown.renderer.rules.code_inline = (tokens, index, options, env) => {
  const text = escapeHtml(tokens[index].content);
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
function parseGuide(file, source) {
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
  const files = [...new Set(Object.values(docPages).map(({ file }) => file))];
  return Object.fromEntries(files.map((file) =>
    [file, parseGuide(file, read ? read(file) : readFileSync(new URL(`../docs/${file}`, root), "utf8"))]));
}

// A token the page may change (its tag, or its links) without changing the
// guide's.
const copyToken = (token) => Object.assign(Object.create(Object.getPrototypeOf(token)), token, {
  attrs: token.attrs?.map((attr) => [...attr]) ?? null,
  children: token.children?.map(copyToken) ?? null,
});

// The tokens a page shows, with the guide's headings in it. A page of one
// section is that section: its heading is the page's title, so the
// section's own headings move up a level.
function pageTokens(page, guide) {
  const names = page.sections ?? guide.sections.map(({ text }) => text);
  const sections = names.map((name) => {
    const section = guide.sections.find(({ text }) => text === name);
    if (!section) throw new Error(`docs/${guide.file} has no section "${name}" for the ${page.slug} page`);
    return section;
  });
  const promote = sections.length === 1 && !page.intro && page.sections;
  const tokens = [...(page.intro || !page.sections ? guide.intro : []), ...sections.flatMap((section) => (promote ? section.tokens.slice(3) : section.tokens))]
    .map(copyToken);
  if (promote) {
    for (const token of tokens) {
      if ((token.type === "heading_open" || token.type === "heading_close") && token.level === 0) {
        token.tag = `h${Math.max(2, Number(token.tag.slice(1)) - 1)}`;
      }
    }
  }
  return { tokens, sections, promoted: promote ? sections[0].id : null };
}

// Where every heading of every guide is shown: `file#id` → the page's path
// and the id on it ("" for the page's top). A section no page shows is left
// out, so links to it go to GitHub.
function anchorMap(guides) {
  const map = new Map();
  for (const page of Object.values(docPages)) {
    const guide = guides[page.file];
    const { tokens, promoted } = pageTokens(page, guide);
    if (!map.has(`${page.file}#`)) map.set(`${page.file}#`, { path: page.path, id: "" });
    if (page.intro || !page.sections) map.set(`${page.file}#${guide.title.id}`, { path: page.path, id: "" });
    if (promoted) map.set(`${page.file}#${promoted}`, { path: page.path, id: "" });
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

// Renders every docs page. Throws, listing each one, if any link in a guide
// leads to a heading or page that doesn't exist.
export function renderDocs(root, read) {
  const guides = loadGuides(root, read);
  const map = anchorMap(guides);
  const problems = [];
  const rendered = Object.fromEntries(Object.values(docPages).map((page) => {
    const guide = guides[page.file];
    const { tokens } = pageTokens(page, guide);
    rewriteLinks(tokens, page.file, map, guides, problems, page.path);
    const html = markdown.renderer.render(tokens, markdown.options, {});
    return [page.slug, { ...page, html, toc: contents(tokens) }];
  }));
  if (problems.length) throw new Error(`broken links in the docs:\n  ${problems.join("\n  ")}`);
  return rendered;
}

// The rendered pages, kept until a guide changes, so the dev server and the
// build parse the guides once rather than once per page.
let cached;
export function docsFor(root) {
  const files = [...new Set(Object.values(docPages).map(({ file }) => file))];
  const key = files.map((file) => statSync(new URL(`../docs/${file}`, root)).mtimeMs).join();
  if (cached?.key !== key || cached.root !== String(root)) cached = { key, root: String(root), pages: renderDocs(root) };
  return cached.pages;
}

// The sidebar: every group and its pages, the current one marked.
export function renderDocsNav(current) {
  return DOC_GROUPS.map(({ name, pages }) => {
    const id = `docs-group-${name.toLowerCase().replace(/[^a-z]+/g, "-")}`;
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

// One page: the sidebar, the article and its contents.
export function renderDocPage(page) {
  const breadcrumb = `<nav class="breadcrumb" aria-label="Breadcrumb" data-pagefind-ignore><ol><li><a href="/${DOCS_PATH}">Docs</a></li><li><span>${escapeHtml(page.group)}</span></li></ol></nav>`;
  return `<div class="docs-layout">
        ${renderDocsSidebar(page.slug)}
        <article class="docs-article" data-pagefind-body>
          ${breadcrumb}
          <h1 id="page-title">${escapeHtml(page.title)}</h1>
          <div class="prose">
${page.html}
          </div>
          <footer class="docs-article-foot" data-pagefind-ignore>
            <a class="docs-edit" href="${REPOSITORY}/edit/main/docs/${escapeHtml(page.file)}">Edit this page on GitHub</a>
            ${renderPager(page.slug)}
          </footer>
        </article>
        ${renderToc(page.toc)}
      </div>`;
}

// The docs' front page: every group's pages, with what each covers.
export function renderDocsIndex() {
  const groups = DOC_GROUPS.map(({ name, pages }) => {
    const id = `docs-index-${name.toLowerCase().replace(/[^a-z]+/g, "-")}`;
    const items = Object.keys(pages).map((slug) => {
      const page = docPages[slug];
      return `<li><a class="docs-card" href="/${page.path}"><span class="docs-card-title">${escapeHtml(page.title)}</span><span class="docs-card-summary">${escapeHtml(page.summary)}</span></a></li>`;
    });
    return `<section class="docs-index-group" aria-labelledby="${id}"><h2 id="${id}">${escapeHtml(name)}</h2><ul class="docs-cards">${items.join("")}</ul></section>`;
  });
  return groups.join("\n          ");
}
