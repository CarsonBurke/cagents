// The performance page: what cagents is built with, and what it measures.
// Its numbers come from docs/performance.md and the fixtures it cites; each
// says what was measured, on what, and in which build.
import { SITE } from "./downloads.js";
import { breadcrumbs, featureImage, jsonLd, pageMetadata, webPage, website } from "./seo.js";

export const PERFORMANCE_PATH = "performance/";

export const PERFORMANCE = {
  path: PERFORMANCE_PATH,
  name: "Performance",
  title: "Performance: native Rust, drawn on the GPU · cagents",
  description: "cagents is written in Rust, with an iced interface drawn on the GPU instead of in a web view. Keypress latency, terminal search time and idle cost, and how each was measured.",
  summary: "What cagents is built with, and its measured latency and idle cost.",
};

export function renderPerformancePage(html) {
  const url = new URL(PERFORMANCE_PATH, SITE).href;
  const trail = breadcrumbs(url, [["cagents", SITE], [PERFORMANCE.name, url]]);
  const page = { ...PERFORMANCE, image: featureImage("performance", "cagents is written in Rust and drawn on the GPU with iced.") };
  const graph = [website, webPage(page, { breadcrumb: { "@id": trail["@id"] } }), trail];
  return html.replace("<!--page-metadata-->", () => `${pageMetadata(page)}
    ${jsonLd(graph)}`);
}
