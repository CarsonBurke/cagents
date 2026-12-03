# SameSite cookie enforcement

The six vendored crates come from Servo's network, script, constellation and embedder layers at the application's [pinned revision](https://github.com/servo/servo/tree/5c14ac9428d8d95c2f6c2f0300fe248d3929f282). Each includes the upstream MPL-2.0 license. The standalone manifests keep Servo's dependency graph at that revision. Their library roots or build scripts carry the shared-checkout anchor.

The pinned Servo, like upstream `main` at the time of writing (servo/servo#25600), parses and stores a cookie's `SameSite` attribute but never applies it, so every cookie behaves as `SameSite=None`. This patch enforces `Lax` and `Strict` as RFC 6265bis describes:

- **Site for cookies.** Each request carries `site_for_cookies` (net-traits `Request` and `RequestBuilder`).
  - A document's is the top-level document's origin when the document and all its ancestors are same-site, and opaque otherwise (`Document::site_for_cookies`). A sandboxed document counts as the site of its URL. Servo runs each site in its own event loop, so an ancestor that is missing from the document's event loop counts as cross-site.
  - A dedicated worker keeps its owner's site for cookies when it is same-site with the worker's origin. Other workers, worklets and anything else that doesn't set a site get an opaque origin.
  - Script sets the value where requests leave it: `GlobalScope::fetch_with_network_listener`, `Document::fetch` and `fetch_background`, the module loader, `load_whole_resource`, `with_global_scope` (WebSockets) and the prefetcher.
  - A navigation records its initiating document's site for cookies in `LoadData` before it leaves the document. A nested navigation also checks the destination frame's parent ancestry. A browser-initiated top-level navigation uses the initial URL.
  - A request that sets nothing (font loads in the `fonts` crate, for example) is treated as cross-site, so a missed path withholds restricted cookies rather than leaking them.
- **Sending** (`SameSiteContext::permits_retrieval`). A request is same-site when every URL in its URL list is same-site, schemefully, with its site for cookies. A host with a trailing dot (`example.com.`) is its own site, as the URL Standard's public suffix algorithm says; upstream counted every such host under one public suffix as a single site, and accepted `Domain=com.`. A redirect through another site therefore makes it cross-site. WebSocket URLs are compared as their HTTP equivalents. `Strict` cookies go only on same-site requests. `Lax` cookies also go on top-level navigations with a safe method, but not on a cross-site form `POST`.
- **Storing** (`permits_storage`). A `Lax` or `Strict` cookie in the response to a cross-site request is ignored unless the request is a top-level navigation. `SameSite=None` without `Secure` is rejected (step 19).
- **`document.cookie`** sends the document's site for cookies with `GetCookieStringForUrl` and `SetCookiesForUrl`. A document whose site for cookies is cross-site, such as a frame under another site, neither sees nor sets `Lax` and `Strict` cookies, as in Chromium.
- **HTTP cache.** A cached response may only serve another request with the same outgoing Cookie header. This applies to normal reads, range reads and 304 revalidation even when the server omits `Vary: Cookie`.
- **Reload and file previews.** A toolbar reload keeps its active document's original same-site and cross-site Lax allowances. A file preview can reuse restricted cookies only on the file's origin and within the allowance of its original top-level GET. Servo reports that allowance and the document identity when it replaces a response with a stand-in. Cookie values stay in the existing cookie lookup path.
- **Unchanged.** Cookies without a `SameSite` attribute stay unrestricted (Servo isn't lax-by-default). The embedder's cookie APIs see every cookie. So does the Cookie Store API, which Servo disables by default (`dom_cookiestore_enabled`).

Known gaps where the patch is stricter than other browsers:

- Requests that set no site for cookies are cross-site. Font loads from the `fonts` crate, service workers and worklets therefore don't carry `Lax` or `Strict` cookies.
- A sandboxed iframe runs in its own event loop, so its parent counts as missing and the frame as cross-site.
- A browser-initiated navigation that redirects to another site loses its `Strict` cookies there; `Lax` cookies are still sent.

The regressions run as a standalone package:

```sh
scripts/cargo-gate test --manifest-path vendor/servo-net/Cargo.toml --features test-util --test main same_site
scripts/cargo-gate test --manifest-path vendor/servo-net-traits/Cargo.toml --test pub_domains
```

The standalone manifest patches `servo-net-traits` to `../servo-net-traits`, so the tests build against the patched request type.

Remove this patch when the pinned Servo enforces SameSite.
