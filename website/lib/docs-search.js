// The docs' search index: one record for each part of a page (its opening
// text, then each ## and ### heading with what's under it), so a result leads
// to the answer rather than to the page that has it somewhere. Pagefind builds
// and searches the index; src/docs-search.js asks it.
import { createIndex } from "pagefind";
import { ELSEWHERE } from "./docs-tasks.js";
import { docPages } from "./docs.js";

const LANGUAGE = "en";

// Pagefind's own search boxes and highlighter, which the site doesn't use.
const UNUSED = /^pagefind-(?:ui|modular-ui|component-ui|highlight)\./;

// `docs` is what renderDocs returns.
export function searchRecords({ pages, tasks, words }) {
  const asked = new Map();
  const ask = ({ path, id }, text) => asked.set(`/${path}#${id}`, [asked.get(`/${path}#${id}`), text].filter(Boolean).join(" "));
  for (const { tasks: list } of tasks) for (const task of list) ask(task, `${task.title} ${task.words}`);
  for (const entry of words) ask(entry, entry.words);
  const guides = Object.keys(docPages).flatMap((slug) => {
    const { path, title, summary, parts } = pages[slug];
    return parts.map((part) => ({
      url: `/${path}${part.id ? `#${part.id}` : ""}`,
      language: LANGUAGE,
      // The page's opening has its summary, so a page that starts with a
      // heading is found, and has something to show for itself.
      content: part.id ? part.text || part.title : part.text || summary,
      meta: {
        title: part.title ?? title,
        ...(part.id ? { page: title } : {}),
        ask: asked.get(`/${path}#${part.id}`) ?? "",
      },
    }));
  });
  const others = ELSEWHERE.map(({ url, title, text, words: ask }) => ({ url, language: LANGUAGE, content: text, meta: { title, ask } }));
  return [...guides, ...others];
}

// The index's files, as { path, content } with paths under /pagefind/.
export async function buildSearchIndex(docs) {
  const { index, errors } = await createIndex({});
  if (errors.length) throw new Error(`Pagefind: ${errors.join("; ")}`);
  for (const record of searchRecords(docs)) {
    const added = await index.addCustomRecord(record);
    if (added.errors.length) throw new Error(`Pagefind: ${record.url}: ${added.errors.join("; ")}`);
  }
  const { files, errors: failed } = await index.getFiles();
  if (failed.length) throw new Error(`Pagefind: ${failed.join("; ")}`);
  return files.filter(({ path }) => !UNUSED.test(path));
}
