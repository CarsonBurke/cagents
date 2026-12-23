// How the docs' search asks Pagefind: what it takes from the words typed, and
// how much each part of a record counts. The search box (docs.js) and the
// tests (test/docs-search.test.js) share it, so the tests ask what readers do.

// A match in a heading, or in the words people use for it (lib/docs-tasks.js),
// counts for more than one in the text.
export const OPTIONS = {
  excerptLength: 22,
  ranking: { metaWeights: { title: 6, ask: 6, page: 1.5 }, termFrequency: 0.6, pageLength: 0.4 },
};

// Words a question has and an answer doesn't. Pagefind looks for every word it
// is given, so "how do I add a project" would find what says "how" and "do".
const FILLER = new Set(("a an the to in on of for with from my your our i me we you it its is are am be been do does did doing how what where when why which who "
  + "can could should would will may there this that these those and or if so get some any please cagents").split(" "));

// "won't open" and "don't" as they're typed on a phone or without the mark.
const words = (text) => text.toLowerCase().replace(/[’]/g, "'").split(/[^\p{L}\p{N}'+#.\-_/]+/u).filter(Boolean);

// The words worth looking for; all of them when nothing else is left.
export function searchTerms(text) {
  const all = words(text);
  const kept = all.filter((word) => !FILLER.has(word));
  return kept.length ? kept : all;
}

// Fewer answers than this and the search looks wider.
const ENOUGH = 3;

// The records that answer `text`, best first: `{ id, score, data() }` as
// Pagefind gives them. It wants every word in a record, so when few records
// have them all, those that have most of them follow.
export async function searchDocs(pagefind, text) {
  const terms = searchTerms(text);
  const { results } = await pagefind.search(terms.join(" "));
  if (results.length >= ENOUGH || terms.length < 2) return results;
  const found = new Map();
  for (const term of terms) {
    for (const result of (await pagefind.search(term)).results) {
      const entry = found.get(result.id) ?? { ...result, matched: 0, score: 0 };
      found.set(result.id, { ...entry, matched: entry.matched + 1, score: entry.score + result.score });
    }
  }
  for (const { id } of results) found.delete(id);
  return [...results, ...[...found.values()].sort((a, b) => b.matched - a.matched || b.score - a.score)];
}
