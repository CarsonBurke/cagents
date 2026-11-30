import { escapeHtml } from "./html.js";
import { renderPage } from "./screens.js";
import { pageMetadata } from "./seo.js";

// Each page shows its screenshots, named as in screens.json, in order, side by
// side where there is room. `captions` labels them when there are several.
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
    title: "Ceditor code editor for coding agents · cagents",
    description: "Edit files and review working-tree changes beside your agent in cagents. Ceditor also runs as a standalone code editor on Linux.",
    screenshots: ["editor"],
  },
  chat: {
    path: "chat/",
    label: "Native agent chat",
    title: "Native coding-agent chat and terminals · cagents",
    description: "Use native chat for Claude Code, Codex, Antigravity, Muse and Oh My Pi beside real terminals, files and diffs.",
    screenshots: ["agents", "agents-terminal"],
    captions: {
      agents: "In chat, with the test command expanded",
      "agents-terminal": "The same conversation, resumed in a terminal",
    },
  },
};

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
    `<li><a class="arrow-link" href="../${page.path}">${escapeHtml(page.label)}</a></li>`,
  );
  const shots = figures.length > 1 ? `<div class="feature-shots">${figures.join("")}</div>` : figures[0];
  return renderPage(html.replace("<!--feature-screenshots-->", () => shots), { screens: displayed })
    .replace("<!--page-metadata-->", () => pageMetadata(feature))
    .replace("<!--related-features-->", () => related.join("\n          "));
}
