import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test, { after } from "node:test";
import { pathToFileURL } from "node:url";
import { close } from "pagefind";
import { renderDocs } from "../lib/docs.js";
import { buildSearchIndex } from "../lib/docs-search.js";
import { TASKS } from "../lib/docs-tasks.js";
import { OPTIONS, searchDocs, searchTerms } from "../src/docs-search.js";

// What people type, and where the answer is. It must be the first result.
const QUESTIONS = {
  "how do I add a project": "/docs/workspace/#open-a-project-or-folder",
  "open a folder": "/docs/workspace/#open-a-project-or-folder",
  "start a new chat": "/docs/chat/",
  "sign in to claude": "/docs/accounts/",
  "add another account": "/docs/accounts/",
  "resume a conversation": "/docs/resume/",
  "where are my old conversations": "/docs/resume/",
  "how do i create a worktree": "/docs/worktrees/",
  "delete a worktree": "/docs/worktrees/#removing-a-worktree",
  "commit and push": "/docs/source-control/#stage-commit-and-push",
  "review a pull request": "/docs/review/",
  "stop an agent": "/docs/chat/#send-messages-while-an-agent-works",
  "approve permission": "/docs/chat/#permissions-and-approvals-in-a-chat",
  "attach an image": "/docs/chat/#copy-find-and-attach-in-a-chat",
  "agent not starting": "/docs/getting-started/#if-something-goes-wrong",
  "app won't open": "/docs/getting-started/#if-something-goes-wrong",
  "daemon not running": "/docs/settings/#if-the-daemon-stops-replying",
  "connect to a server with ssh": "/docs/devices/",
  "phone notifications": "/docs/notifications/",
  "schedule a prompt": "/docs/automations/#scheduled-automations",
  "keyboard shortcuts": "/docs/shortcuts/#default-keyboard-shortcuts",
  "split pane": "/docs/shortcuts/#change-how-wide-panes-are",
  "update cagents": "/docs/installation/#updating",
  "uninstall": "/docs/installation/#uninstall-or-purge",
  "macos install blocked": "/docs/installation/#install-on-apple-silicon-macos",
  "dictation": "/docs/chat/#dictation",
  "copy .env to worktree": "/docs/worktree-setup/",
};

const docs = renderDocs(new URL("../", import.meta.url));
const directory = mkdtempSync(join(tmpdir(), "cagents-docs-search-"));
after(async () => {
  rmSync(directory, { recursive: true });
  await close();
});

// Pagefind's script reads its index with fetch; here it reads the files.
async function loadPagefind() {
  for (const { path, content } of await buildSearchIndex(docs)) {
    const file = join(directory, path);
    mkdirSync(join(file, ".."), { recursive: true });
    writeFileSync(file, content);
  }
  const base = `${pathToFileURL(directory).href}/`;
  globalThis.fetch = async (url) => new Response(readFileSync(new URL(url)));
  globalThis.document = { querySelector: () => ({ getAttribute: () => "en" }) };
  globalThis.window = globalThis;
  globalThis.location = new URL(base);
  const pagefind = await import(new URL("pagefind.js", base));
  await pagefind.options({ basePath: base, baseUrl: "/", ...OPTIONS });
  return pagefind;
}

test("a question finds its answer first", async (t) => {
  const pagefind = await loadPagefind();
  const ask = async (question) => {
    const found = await searchDocs(pagefind, question);
    return Promise.all(found.slice(0, 3).map((hit) => hit.data()));
  };
  for (const [question, url] of Object.entries(QUESTIONS)) {
    await t.test(question, async () => assert.equal((await ask(question))[0]?.url, url));
  }
  for (const { title, path, id } of docs.tasks.flatMap(({ tasks }) => tasks)) {
    await t.test(`task: ${title}`, async () => {
      const found = (await ask(title)).map(({ url }) => url);
      assert.ok(found.includes(`/${path}${id ? `#${id}` : ""}`), found.join(", "));
    });
  }
  await t.test("a result names its section and page, and shows the words it matched", async () => {
    const [{ meta, excerpt }] = await ask("dictation");
    assert.equal(meta.title, "Dictation");
    assert.equal(meta.page, "Chat with an agent");
    assert.match(excerpt, /<mark>/);
  });
  await t.test("a question no part answers in full still finds the nearest", async () => {
    assert.ok((await ask("uninstall it completely")).some(({ url }) => url === "/docs/installation/#uninstall-or-purge"));
    assert.deepEqual(await ask("zzxqv"), []);
  });
});

test("the words around a question are left out of the search", () => {
  assert.deepEqual(searchTerms("How do I add a project?"), ["add", "project"]);
  assert.deepEqual(searchTerms("app won’t open"), ["app", "won't", "open"]);
  assert.deepEqual(searchTerms("how to"), ["how", "to"], "with nothing else left, they are the question");
  assert.ok(TASKS.every(({ tasks }) => tasks.every(({ title }) => searchTerms(title).length)));
});
