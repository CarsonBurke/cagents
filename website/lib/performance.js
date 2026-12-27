// The performance page: what someone running many agents notices. Its tiles'
// numbers come from docs/performance.md; the memory chart, which the home page
// shows too, is drawn from the recorded runs.
import { readFileSync } from "node:fs";
import { SITE } from "./downloads.js";
import { icon } from "./icons.js";
import { breadcrumbs, featureImage, jsonLd, pageMetadata, webPage, website } from "./seo.js";

export const PERFORMANCE_PATH = "performance/";

export const PERFORMANCE = {
  path: PERFORMANCE_PATH,
  name: "Performance",
  title: "Performance and memory use · cagents",
  description: "How much memory cagents uses beside T3 Code, Orca and VS Code, how fast its terminals are, and what a waiting agent costs.",
  summary: "Memory use beside other apps, terminal speed and what a waiting agent costs.",
};

const APPS = { cagents: "cagents", t3: "T3 Code", orca: "Orca", vscode: "VS Code" };

// Each app's median memory with ten terminals open, in MiB, least first, and
// what its graphics hold besides.
export function memoryUse(root) {
  const { runs } = JSON.parse(readFileSync(new URL("../fixtures/app-memory-reference.json", root), "utf8"));
  return Object.entries(APPS).map(([app, name]) => {
    const measured = runs.filter((run) => run.app === app && run.step === "terminals");
    const median = (value) => measured.map(value).sort((a, b) => a - b)[(measured.length - 1) / 2];
    return { app, name, mib: median((run) => run.pss_mib + run.swap_mib), graphics: median((run) => run.graphics_mib) };
  }).sort((a, b) => a.mib - b.mib);
}

export function memoryChart(root) {
  const apps = memoryUse(root);
  const most = apps.at(-1).mib;
  const ours = apps.find(({ app }) => app === "cagents");
  const others = apps.filter((app) => app !== ours).map(({ graphics }) => graphics);
  const row = ({ app, name, mib }) => `
              <tr${app === "cagents" ? ' class="ours"' : ""} style="--share: ${(mib / most).toFixed(3)}"><th scope="row">${app === "cagents" ? '<img src="/icon.svg" width="20" height="20" alt="" />' : ""}${name}</th><td>${mib.toLocaleString("en-US")}&nbsp;MiB</td></tr>`;
  return `<figure class="memory-chart">
          <table>
            <caption>Memory with ten terminals open</caption>
            <thead><tr><th scope="col">App</th><th scope="col">Memory</th></tr></thead>
            <tbody>${apps.map(row).join("")}
            </tbody>
          </table>
          <figcaption>No agents running. Graphics memory is extra: ${ours.graphics}&nbsp;MiB for cagents, ${Math.min(...others)}–${Math.max(...others)} for the others.</figcaption>
        </figure>`;
}

export function renderPerformancePage(html, root) {
  const url = new URL(PERFORMANCE_PATH, SITE).href;
  const trail = breadcrumbs(url, [["cagents", SITE], [PERFORMANCE.name, url]]);
  const page = { ...PERFORMANCE, image: featureImage("performance", "The cagents window, with a chat beside the project sidebar.") };
  const graph = [website, webPage(page, { breadcrumb: { "@id": trail["@id"] } }), trail];
  return html
    .replace("<!--memory-chart-->", () => memoryChart(root))
    .replace(/<!--fact-icon:([a-z]+)-->/g, (_, name) => icon(name, "fact-icon"))
    .replace("<!--page-metadata-->", () => `${pageMetadata(page)}
    ${jsonLd(graph)}`);
}
