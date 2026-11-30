import { escapeHtml } from "./html.js";
import { renderPage } from "./screens.js";
import { featureImage, featureMetadata } from "./seo.js";

// The feature pages. `name` and `summary` are how the Features menu lists a
// page, under its `group`, beside its `icon` (lib/icons.js). Each page shows
// its screenshots, named as in screens.json, in order, side by side where
// there is room. `captions` labels them when there are several.
export const GROUPS = ["Agents", "Code"];

export const features = {
  chat: {
    path: "chat/",
    label: "Native agent chat",
    name: "Native chat",
    summary: "Readable agent conversations that switch to a terminal and back",
    group: "Agents",
    icon: "chat",
    title: "Native coding-agent chat and terminals · cagents",
    description: "Use native chat for Claude Code, Codex, Antigravity, Muse and Oh My Pi beside real terminals, files and diffs.",
    screenshots: ["agents", "agents-terminal"],
    captions: {
      agents: "In chat, with the test command expanded",
      "agents-terminal": "The same conversation, resumed in a terminal",
    },
  },
  accounts: {
    path: "accounts/",
    label: "Agent accounts",
    name: "Accounts and usage",
    summary: "Work and personal Claude Code and Codex logins, side by side",
    group: "Agents",
    icon: "accounts",
    title: "Manage Claude Code and Codex accounts · cagents",
    description: "Use work and personal Claude Code or Codex accounts together. Check allowances, choose a login for each conversation, or let cagents select one.",
    screenshots: ["accounts"],
  },
  ceditor: {
    path: "ceditor/",
    label: "Ceditor",
    name: "Editor",
    summary: "Edit what your agent is changing, or run Ceditor on its own",
    group: "Code",
    icon: "editor",
    title: "Ceditor code editor for coding agents · cagents",
    description: "Edit files and review working-tree changes beside your agent in cagents. Ceditor also runs as a standalone code editor on Linux.",
    screenshots: ["editor"],
  },
};

// The preview shows the page's first screenshot, which its alt text describes.
function socialImage(name, screens) {
  const { screenshots: [first] } = features[name];
  return featureImage(name, `${features[name].name} in cagents: ${screens[first].alt}`);
}

export function renderFeature(html, name, screens) {
  const feature = features[name];
  const displayed = Object.fromEntries(feature.screenshots.map((key) => [key, screens[key]]));
  // A tall capture would fill the column at several times its size.
  const figures = feature.screenshots.map((key, index) => {
    if (!screens[key]) throw new Error(`the ${name} page lists screenshot ${key}, which screens.json does not list`);
    const portrait = screens[key].height > screens[key].width ? " portrait" : "";
    const shot = `<div class="shot pane${portrait}"><!--screenshot:${key}${index === 0 ? ":eager" : ""}--></div>`;
    const caption = feature.captions?.[key];
    return `<figure class="feature-shot">${shot}${caption ? `<figcaption>${escapeHtml(caption)}</figcaption>` : ""}</figure>`;
  });
  const related = Object.entries(features).filter(([key]) => key !== name).map(([, page]) =>
    `<li><a class="arrow-link" href="/${page.path}">${escapeHtml(page.label)}</a></li>`,
  );
  const shots = figures.length > 1 ? `<div class="feature-shots">${figures.join("")}</div>` : figures[0];
  return renderPage(html.replace("<!--feature-screenshots-->", () => shots), { screens: displayed })
    .replace("<!--page-metadata-->", () => featureMetadata({ ...feature, image: socialImage(name, screens) }))
    .replace("<!--related-features-->", () => related.join("\n          "));
}
