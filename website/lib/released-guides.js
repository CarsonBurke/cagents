// The latest release's guides, read from its tag when the site builds. The
// site shows main's guides; these say which of their parts are newer than what
// people have installed.
import { guideFiles, parseGuide } from "./docs.js";
import { releaseTag, releaseVersion } from "./release.js";

const RAW = "https://raw.githubusercontent.com/CarsonBurke/cagents";

// { version, tag, guides } with each guide's text by file, null for a guide
// the release doesn't have; or null when there is no release, or GitHub
// doesn't answer in time. A failure never fails the build.
export async function fetchReleasedGuides(release, {
  fetch = globalThis.fetch,
  timeout = 8000,
  log = (message) => console.warn(process.env.GITHUB_ACTIONS ? `::warning::${message}` : message),
} = {}) {
  const tag = releaseTag(release);
  if (!tag) return null;
  try {
    const signal = AbortSignal.timeout(timeout);
    const guides = await Promise.all(guideFiles.map(async (file) => {
      const response = await fetch(`${RAW}/${tag}/docs/${file}`, { headers: { "User-Agent": "cagents-website-build" }, signal });
      if (response.status === 404) return [file, null];
      if (!response.ok) throw new Error(`GitHub answered ${response.status} for docs/${file}`);
      const text = await response.text();
      parseGuide(file, text); // Throws here, not in the build, if it isn't a guide.
      return [file, text];
    }));
    // Every release has the user guide, so GitHub isn't serving this tag right.
    if (guides.some(([file, text]) => file === "user-guide.md" && text === null)) throw new Error("GitHub doesn't have its user guide");
    return { version: releaseVersion(release), tag, guides: Object.fromEntries(guides) };
  } catch (error) {
    log(`cagents website: not marking what is newer than ${tag} in the docs (${error.message})`);
    return null;
  }
}
