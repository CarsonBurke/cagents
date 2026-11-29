// Download links, decided when the site builds. Each platform links to the
// release that had its asset at build time, or to the guide for that platform.
const repository = "https://github.com/CarsonBurke/cagents";
const guide = `${repository}/blob/main/docs/installation.md`;

export const RELEASE_API = "https://api.github.com/repos/CarsonBurke/cagents/releases/latest";

export const PLATFORMS = {
  linux: {
    asset: "cagents-x86_64.AppImage",
    fallback: `${guide}#install-with-the-verified-installer`,
  },
  mac: {
    asset: "Cagents-arm64.dmg",
    fallback: `${guide}#install-on-apple-silicon-macos`,
  },
  android: {
    asset: "cagents-android.apk",
    fallback: `${repository}/blob/main/mobile/README.md#build`,
  },
};

export const INSTALL_GUIDE = guide;

function releaseTag(release) {
  const tag = release?.tag_name;
  // The release publisher uses stable vMAJOR.MINOR.PATCH tags.
  return typeof tag === "string" && /^v(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}$/.test(tag)
    ? tag
    : null;
}

// { linux: { href, direct }, mac: …, android: … } for a release from the
// GitHub API, or for null when the release could not be read.
export function downloadLinks(release) {
  const tag = releaseTag(release);
  const names = new Set(
    (Array.isArray(release?.assets) ? release.assets : [])
      .filter((asset) => (asset?.state ?? "uploaded") === "uploaded")
      .map((asset) => asset?.name),
  );
  return Object.fromEntries(
    Object.entries(PLATFORMS).map(([platform, { asset, fallback }]) => {
      const direct = tag !== null && names.has(asset);
      const href = direct ? `${repository}/releases/download/${tag}/${asset}` : fallback;
      return [platform, { href, direct }];
    }),
  );
}

// The latest release, or null if GitHub doesn't answer in time. One request;
// a failure never fails the build. CI passes its token, because hosted runners
// share the unauthenticated rate limit; elsewhere the request is anonymous.
export async function fetchLatestRelease({
  fetch = globalThis.fetch,
  timeout = 8000,
  token = process.env.GITHUB_TOKEN,
  log = (message) => console.warn(process.env.GITHUB_ACTIONS ? `::warning::${message}` : message),
} = {}) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(new Error(`no answer within ${timeout} ms`)), timeout);
  try {
    const response = await fetch(RELEASE_API, {
      headers: {
        Accept: "application/vnd.github+json",
        "User-Agent": "cagents-website-build",
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
      },
      signal: controller.signal,
    });
    if (!response.ok) throw new Error(`GitHub answered ${response.status}`);
    const release = await response.json();
    if (!Array.isArray(release?.assets)) throw new Error("the release lists no assets");
    if (releaseTag(release) === null) throw new Error("the release has no stable version tag");
    return release;
  } catch (error) {
    log(`cagents website: linking downloads to the install guide (${error.message})`);
    return null;
  } finally {
    clearTimeout(timer);
  }
}
