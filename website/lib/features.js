import { escapeHtml } from "./html.js";
import { renderPage } from "./screens.js";
import { pageMetadata } from "./seo.js";

export const features = {
  accounts: {
    path: "accounts/",
    label: "Agent accounts",
    title: "Manage Claude Code and Codex accounts · cagents",
    description: "Use work and personal Claude Code or Codex accounts together. Check allowances, choose a login for each conversation, or let cagents select one.",
    screenshots: ["accounts"],
  },
  ceditor: {
    path: "ceditor/",
    label: "Ceditor",
    title: "Ceditor · Code editor for cagents and standalone use",
    description: "Edit files and review working-tree changes beside your agent in cagents. Ceditor also runs as a standalone code editor on Linux.",
    screenshots: ["editor"],
  },
  chat: {
    path: "chat/",
    label: "Native agent chat",
    title: "Native coding-agent chat and terminals · cagents",
    description: "Use native chat for Claude Code, Codex, Antigravity, Muse and Oh My Pi beside real terminals, files and diffs.",
    screenshots: ["agents"],
  },
};

export function renderFeature(html, name, screens) {
  const feature = features[name];
  const displayed = Object.fromEntries(feature.screenshots.map((key) => [key, screens[key]]));
  const related = Object.entries(features).filter(([key]) => key !== name).map(([, page]) =>
    `<li><a href="../${page.path}">${escapeHtml(page.label)}</a></li>`,
  );
  return renderPage(html, { screens: displayed })
    .replace("<!--page-metadata-->", () => pageMetadata(feature))
    .replace("<!--related-features-->", () => related.join("\n          "));
}
