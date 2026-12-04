const githubOrigin = "https://github.com";
const maxInputBytes = 4 * 1024;
const uuid = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;

function byteLength(text) {
  return new TextEncoder().encode(text).length;
}

function githubPage(value) {
  let url;
  try {
    url = new URL(value, githubOrigin);
  } catch {
    return null;
  }
  if (url.origin !== githubOrigin || url.username || url.password) return null;

  const match = url.pathname.match(/^\/([\w-]{1,39})\/([\w.-]{1,100})\/(pulls|issues|pull)(?:\/([1-9]\d*)(\/[^/].*)?)?\/?$/);
  if (!match) return null;
  const [, owner, repo, section, digits, subpage] = match;
  if (!digits) return section === "pull" ? null : { owner, repo };
  const number = Number(digits);
  if (section === "pulls" || !Number.isSafeInteger(number)) return null;
  if (subpage && (section !== "pull" || !/^\/(?:checks|commits|files|changes)(?:\/|$)/.test(subpage))) return null;
  return { host: "github.com", owner, repo, kind: section === "pull" ? "pull_request" : "issue", number };
}

function sameRepo(a, b) {
  return a.owner.toLowerCase() === b.owner.toLowerCase() && a.repo.toLowerCase() === b.repo.toLowerCase();
}

function sameSubject(a, b) {
  return sameRepo(a, b) && a.kind === b.kind && a.number === b.number;
}
