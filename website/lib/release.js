// Download links, decided when the site builds. Each platform links to the
// release that had its asset at build time, or to the guide for that platform.
const repository = "https://github.com/CarsonBurke/cagents";
// The installation guide is a page of the site's docs (lib/docs.js).
const guide = "/docs/installation/";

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
};

export const INSTALL_GUIDE = guide;

// The stable vMAJOR.MINOR.PATCH tags the release publisher uses.
export const STABLE_TAG = /^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/;

export function releaseTag(release) {
  const tag = release?.tag_name;
  return typeof tag === "string" && STABLE_TAG.test(tag) ? tag : null;
}

// Two stable tags, newest first: negative when `a` is the newer.
export function compareTags(a, b) {
  const [, ...left] = STABLE_TAG.exec(a).map(Number);
  const [, ...right] = STABLE_TAG.exec(b).map(Number);
  for (let index = 0; index < 3; index += 1) {
    if (left[index] !== right[index]) return right[index] - left[index];
  }
  return 0;
}

// The release's version without the leading "v", or null without a stable tag.
export function releaseVersion(release) {
  return releaseTag(release)?.slice(1) ?? null;
}

// The download URL of a named, fully uploaded asset of the release, or null.
export function releaseAssetUrl(release, name) {
  const tag = releaseTag(release);
  const uploaded = tag !== null && Array.isArray(release.assets) && release.assets.some(
    (asset) => asset?.name === name && (asset.state ?? "uploaded") === "uploaded",
  );
  return uploaded ? `${repository}/releases/download/${tag}/${name}` : null;
}

// The Android app's APK and its checksums in a release, as
// scripts/package-android names them, or null when the release has no APK.
// Releases made with --android-assets carry them; the others don't.
export function androidDownload(release) {
  const version = releaseVersion(release);
  const apk = version && releaseAssetUrl(release, `cagents-android-${version}.apk`);
  const checksums = apk && releaseAssetUrl(release, "SHA256SUMS-android");
  return checksums ? { version, apk, checksums } : null;
}

// { linux: { href, direct }, mac: … } for a release from the
// GitHub API, or for null when the release could not be read.
export function downloadLinks(release) {
  return Object.fromEntries(
    Object.entries(PLATFORMS).map(([platform, { asset, fallback }]) => {
      const url = releaseAssetUrl(release, asset);
      return [platform, { href: url ?? fallback, direct: url !== null }];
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
