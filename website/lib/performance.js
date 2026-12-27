// The performance page: what someone running many agents notices. Its numbers
// come from docs/performance.md and the fixtures it cites.
import { SITE } from "./downloads.js";
import { breadcrumbs, featureImage, jsonLd, pageMetadata, webPage, website } from "./seo.js";

export const PERFORMANCE_PATH = "performance/";

export const PERFORMANCE = {
  path: PERFORMANCE_PATH,
  name: "Performance",
  title: "Performance with many agents open · cagents",
  description: "How cagents handles long chats, busy terminals and dozens of idle agents: a native app written in Rust, not a web page in Electron.",
  summary: "Long chats, busy terminals and dozens of idle agents, in a native app.",
};

export function renderPerformancePage(html) {
  const url = new URL(PERFORMANCE_PATH, SITE).href;
  const trail = breadcrumbs(url, [["cagents", SITE], [PERFORMANCE.name, url]]);
  const page = { ...PERFORMANCE, image: featureImage("performance", "The cagents window, with a chat beside the project sidebar.") };
  const graph = [website, webPage(page, { breadcrumb: { "@id": trail["@id"] } }), trail];
  return html.replace("<!--page-metadata-->", () => `${pageMetadata(page)}
    ${jsonLd(graph)}`);
}
