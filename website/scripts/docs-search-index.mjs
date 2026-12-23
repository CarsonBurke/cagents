// Writes the docs' search index into the built site (npm run build).
import { mkdirSync, writeFileSync } from "node:fs";
import { renderDocs } from "../lib/docs.js";
import { buildSearchIndex } from "../lib/docs-search.js";
import { close } from "pagefind";

const root = new URL("../", import.meta.url);
const out = new URL("dist/pagefind/", root);
const files = await buildSearchIndex(renderDocs(root));
for (const { path, content } of files) {
  const file = new URL(path, out);
  mkdirSync(new URL("./", file), { recursive: true });
  writeFileSync(file, content);
}
await close();
console.log(`docs search: ${files.length} files in dist/pagefind`);
