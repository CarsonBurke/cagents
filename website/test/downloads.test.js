import assert from "node:assert/strict";
import test from "node:test";
import { downloadLinks, fetchLatestRelease, PLATFORMS } from "../lib/release.js";
import { currentPlatform, detectPlatform } from "../src/platform.js";

const tag = "v0.2.5";
const download = `https://github.com/CarsonBurke/cagents/releases/download/${tag}/`;
// The shape of GitHub's latest-release response, trimmed to what the build reads.
const releaseWith = (...names) => ({
  tag_name: tag,
  assets: names.map((name) => ({ name, browser_download_url: `https://example.test/${name}` })),
});

test("a platform links to the exact release that has its asset", () => {
  const links = downloadLinks(releaseWith("cagents-x86_64.AppImage", "cagents-linux-x86_64.tar.gz"));
  assert.deepEqual(links.linux, { href: `${download}cagents-x86_64.AppImage`, direct: true });
  assert.deepEqual(links.mac, { href: PLATFORMS.mac.fallback, direct: false });
});

test("every platform falls back to its guide when the release can't be read", () => {
  for (const release of [null, undefined, {}, { assets: null }, releaseWith()]) {
    for (const [platform, link] of Object.entries(downloadLinks(release))) {
      assert.deepEqual(link, { href: PLATFORMS[platform].fallback, direct: false });
    }
  }
  assert.match(PLATFORMS.linux.fallback, /^\/docs\/installation\/#install-with-the-verified-installer$/);
  assert.match(PLATFORMS.mac.fallback, /^\/docs\/installation\/#install-on-apple-silicon-macos$/);
});

test("an uploaded asset needs a valid published release tag", () => {
  const release = releaseWith("cagents-x86_64.AppImage");
  for (const tag_name of [undefined, "", "../latest", "v0.2.5-rc.1"]) {
    assert.deepEqual(downloadLinks({ ...release, tag_name }).linux, {
      href: PLATFORMS.linux.fallback,
      direct: false,
    });
  }
});

test("an asset still uploading is not linked", () => {
  const release = { tag_name: tag, assets: [{ name: "cagents-x86_64.AppImage", state: "new" }] };
  assert.equal(downloadLinks(release).linux.direct, false);
});

test("the build sends a token only when it has one", async () => {
  const seen = [];
  const fetch = async (_, { headers }) => {
    seen.push(headers.Authorization);
    return { ok: true, status: 200, json: async () => releaseWith() };
  };
  await fetchLatestRelease({ fetch, token: "secret" });
  await fetchLatestRelease({ fetch, token: "" });
  assert.deepEqual(seen, ["Bearer secret", undefined]);
});

test("every platform's asset links directly once released", () => {
  const links = downloadLinks(releaseWith(...Object.values(PLATFORMS).map(({ asset }) => asset)));
  for (const [platform, { asset }] of Object.entries(PLATFORMS)) {
    assert.deepEqual(links[platform], { href: `${download}${asset}`, direct: true });
  }
});

test("reading the release never throws", async () => {
  const quiet = () => {};
  const answers = [
    async () => ({ ok: false, status: 403, json: async () => ({ message: "rate limited" }) }),
    async () => {
      throw new TypeError("fetch failed");
    },
    async () => ({ ok: true, status: 200, json: async () => ({ message: "Not Found" }) }),
    async () => ({ ok: true, status: 200, json: async () => ({ assets: [] }) }),
    async () => ({ ok: true, status: 200, json: async () => JSON.parse("not json") }),
  ];
  for (const fetch of answers) assert.equal(await fetchLatestRelease({ fetch, log: quiet }), null);

  const release = releaseWith("Cagents-arm64.dmg");
  const fetch = async () => ({ ok: true, status: 200, json: async () => release });
  assert.equal(await fetchLatestRelease({ fetch, log: quiet }), release);
});

test("a slow API gives up at the timeout", async () => {
  const fetch = (_, { signal }) =>
    new Promise((_, reject) => signal.addEventListener("abort", () => reject(signal.reason)));
  const started = Date.now();
  assert.equal(await fetchLatestRelease({ fetch, timeout: 50, log: () => {} }), null);
  assert.ok(Date.now() - started < 2000);
});

test("each system is offered the build it can run", () => {
  // Phones and tablets run no build of cagents: they're told to visit from a computer.
  const cases = [
    [{ uaPlatform: "Linux", platform: "Linux x86_64", architecture: "x86" }, "linux"],
    [{ uaPlatform: "Linux", platform: "Linux x86_64", architecture: "x86", bitness: "64" }, "linux"],
    [{ uaPlatform: "Linux", platform: "Linux x86_64", architecture: "x86", bitness: "32" }, "other"],
    [{ uaPlatform: "Linux", platform: "Linux x86_64", architecture: "x86", bitness: "32", maxTouchPoints: 5, coarsePointer: true }, "other"],
    [{ uaPlatform: "Linux", platform: "Linux x86_64", bitness: "32" }, "other"],
    [{ platform: "Linux x86_64", userAgent: "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0" }, "linux"],
    [{ platform: "Linux i686" }, "other"],
    [{ platform: "Linux i686", maxTouchPoints: 5, coarsePointer: true }, "other"],
    [{ uaPlatform: "Linux", userAgent: "Mozilla/5.0 (X11; Linux i686; rv:140.0) Gecko/20100101 Firefox/140.0" }, "other"],
    [{ platform: "Linux i686", architecture: "x86" }, "other"],
    [{ platform: "Linux aarch64" }, "other"],
    [{ uaPlatform: "Linux", architecture: "arm" }, "other"],
    [{ uaPlatform: "macOS", platform: "MacIntel", architecture: "arm" }, "mac"],
    [{ uaPlatform: "macOS", platform: "MacIntel", architecture: "x86" }, "other"],
    [{ platform: "MacIntel", userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Safari/605.1.15" }, "mac"],
    [{ platform: "MacIntel", maxTouchPoints: 5 }, "mobile"],
    [{ platform: "iPhone", userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)" }, "mobile"],
    [{ uaPlatform: "Android", platform: "Linux armv8l", userAgent: "Mozilla/5.0 (Linux; Android 15)" }, "mobile"],
    [{ platform: "Linux armv8l", userAgent: "Mozilla/5.0 (Linux; Android 14; Pixel 8)" }, "mobile"],
    [{ uaPlatform: "Windows", platform: "Win32", architecture: "x86" }, "other"],
    [{ uaPlatform: "Chrome OS", platform: "Linux x86_64", userAgent: "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0)" }, "other"],
    [{ uaPlatform: "Chrome OS", platform: "Linux x86_64", maxTouchPoints: 5, coarsePointer: true }, "other"],
    [{ platform: "Linux x86_64", userAgent: "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0)", maxTouchPoints: 5, coarsePointer: true }, "other"],
    [{ platform: "Linux armv8l", userAgent: "Mozilla/5.0 (X11; Linux x86_64)", maxTouchPoints: 5 }, "mobile"],
    [{ platform: "Linux x86_64", userAgent: "Mozilla/5.0 (X11; Linux x86_64)", maxTouchPoints: 5, coarsePointer: true }, "mobile"],
    [{ platform: "Linux x86_64", userAgent: "Mozilla/5.0 (X11; Linux x86_64)", maxTouchPoints: 10 }, "linux"],
    [{}, "other"],
  ];
  for (const [visitor, expected] of cases) assert.equal(detectPlatform(visitor), expected, JSON.stringify(visitor));
});

test("browser client hints refine the Linux download", async () => {
  for (const [bitness, expected] of [["32", "other"], ["64", "linux"], ["", "linux"]]) {
    let requested;
    const nav = {
      platform: "Linux x86_64",
      userAgentData: {
        platform: "Linux",
        getHighEntropyValues: async (keys) => {
          requested = keys;
          const hints = { architecture: "x86", bitness };
          return Object.fromEntries(keys.map((key) => [key, hints[key]]));
        },
      },
    };
    assert.equal(await currentPlatform(nav), expected);
    assert.deepEqual(requested, ["architecture", "bitness"]);
  }
});
