// Turns one page's source into the HTML the site serves. The build and the
// tests both render pages through this, so they check what visitors get.
import { renderDownloads } from "./downloads.js";
import { features, renderFeature } from "./features.js";
import { renderLayout } from "./layout.js";
import { renderFeaturesMenu } from "./nav.js";
import { renderArrowLinks } from "./links.js";
import { renderReleasesPage } from "./releases.js";
import { renderPage } from "./screens.js";
import { renderHomeSeo, renderNotFoundSeo } from "./seo.js";

const renderers = {
  home: (html, { screens, release }) =>
    renderHomeSeo(renderPage(html, { screens }), release, Object.values(features).map(({ summary }) => summary)),
  releases: (html, { releases }) => renderReleasesPage(html, releases),
  "not-found": (html) => renderNotFoundSeo(html).replace("<!--feature-cards-->", () => renderFeaturesMenu({ scope: "page" })),
};

// `page` names the page as lib/pages.js does; `releases` lists the release
// notes page's entries (see releases.js).
export function renderSitePage(html, { root, screens, release, releases, page = "home" }) {
  const feature = features[page] ? page : undefined;
  const layout = renderLayout(html, root, { feature, home: page === "home" });
  const rendered = feature ? renderFeature(layout, feature, screens) : renderers[page](layout, { screens, release, releases });
  return renderArrowLinks(renderDownloads(rendered, { release }));
}
