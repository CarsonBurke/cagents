// Turns one page's source into the HTML the site serves. The build and the
// tests both render pages through this, so they check what visitors get.
import { renderDownloadPage } from "./download.js";
import { renderDownloads } from "./downloads.js";
import { featureCard, features, renderFeature, renderHub } from "./features.js";
import { keepFlagsWhole } from "./html.js";
import { renderLayout } from "./layout.js";
import { renderArrowLinks } from "./links.js";
import { memoryChart, renderPerformancePage } from "./performance.js";
import { renderReleasesPage } from "./releases.js";
import { renderPage } from "./screens.js";
import { docsFor, renderDocPage, renderDocsIndex, renderDocsSearch, renderDocsTasks } from "./docs.js";
import { pages } from "./pages.js";
import { docMetadata, docsIndexMetadata, renderDownloadSeo, renderHomeSeo, renderNotFoundSeo } from "./seo.js";
import { renderLogos } from "./icons.js";
import { renderHeroPhone } from "./phone.js";
import { renderHeroWindow, renderThemeShowcase } from "./themes.js";

const renderers = {
  home: (html, { root, screens, release }) =>
    renderHomeSeo(renderPage(html, { screens }).replace("<!--memory-chart-->", () => memoryChart(root)).replace("<!--hero-window-->", () => renderHeroWindow()).replace("<!--hero-phone-->", () => renderHeroPhone(`/${features.mobile.path}`)).replace(/<!--theme-showcase-->([\s\S]*?)<!--\/theme-showcase-->/, (_, head) => renderThemeShowcase(head)), release, Object.values(features).map(({ summary }) => summary)),
  download: (html, { root, release }) =>
    renderDownloadSeo(renderDownloadPage(html, { root, release }), release, Object.values(features).map(({ summary }) => summary)),
  features: (html) => renderHub(html),
  releases: (html, { releases }) => renderReleasesPage(html, releases),
  performance: (html, { root }) => renderPerformancePage(html, root),
  docs: (html, { root, releasedGuides }) => html
    .replace("<!--docs-search-->", () => renderDocsSearch())
    .replace("<!--docs-tasks-->", () => renderDocsTasks(docsFor(root, releasedGuides).tasks))
    .replace("<!--docs-index-->", () => renderDocsIndex())
    .replace("<!--page-metadata-->", () => docsIndexMetadata()),
  "not-found": (html) => renderNotFoundSeo(html)
    .replace("<!--feature-cards-->", () => Object.values(features).map((page) => featureCard(page)).join("")),
};

// `page` names the page as lib/pages.js does; `releases` lists the release
// notes page's entries and `android` is the release carrying the Android app
// (see releases.js). `releasedGuides` holds that release's docs, for marking
// what the docs pages say that is newer (see released-guides.js).
export function renderSitePage(html, { root, screens, release, releases, android = null, releasedGuides = null, page = "home" }) {
  const feature = features[page] ? page : undefined;
  const layout = renderLayout(html, root, { feature, page, home: page === "home" });
  const doc = pages[page]?.doc;
  const rendered = feature ? renderFeature(layout, feature, { screens, release, android })
    : doc ? renderDoc(layout, docsFor(root, releasedGuides).pages[doc])
    : renderers[page](layout, { root, screens, release, releases, releasedGuides });
  return keepFlagsWhole(renderArrowLinks(renderLogos(renderDownloads(rendered, { release }))));
}

function renderDoc(html, page) {
  return html.replace("<!--doc-page-->", () => renderDocPage(page)).replace("<!--page-metadata-->", () => docMetadata(page));
}
