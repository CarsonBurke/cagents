import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { test } from "node:test";
import { runInNewContext } from "node:vm";
import { build } from "../scripts/build.mjs";
import { chromiumId, replay } from "./chromium.mjs";

test("the worker scopes native calls to the same GitHub repo and top-level subject", async () => {
  const dist = await build("chromium");
  const manifest = JSON.parse(await readFile(join(dist, "manifest.json"), "utf8"));
  assert.deepEqual(manifest.permissions, ["nativeMessaging"]);
  assert.deepEqual(manifest.host_permissions, ["https://github.com/*"]);
  assert.deepEqual(manifest.content_scripts[0].matches, manifest.host_permissions);

  let receive;
  const frames = [];
  const runtime = {
    id: chromiumId,
    getManifest: () => manifest,
    onMessage: { addListener: (listener) => { receive = listener; } },
    sendNativeMessage: async (host, frame) => {
      assert.equal(host, "cagents_browser_host");
      frames.push(structuredClone(frame));
      if (frame.type === "hello") return replay.hello.reply;
      return { ...replay[frame.op].reply, id: frame.id };
    },
  };
  runInNewContext(await readFile(join(dist, "background.js"), "utf8"), {
    chrome: { runtime }, URL, TextEncoder, setTimeout, clearTimeout,
  });

  const params = replay.run_command.request.params;
  const sender = { id: chromiumId, frameId: 0, url: "https://github.com/cli/cli/pull/10020/files" };
  const message = {
    op: "run_command",
    subject: { ...params.subject, title: "Untrusted title" },
    commandId: params.command_id,
    revision: params.revision,
    key: params.idempotency_key,
    input: params.input,
    origin: "user",
  };
  const send = (message, from) => new Promise((resolve) => receive(message, from, resolve));

  for (const from of [
    { ...sender, id: "other-extension" },
    { ...sender, frameId: 1 },
    { ...sender, url: "https://github.com.evil.example/cli/cli/pull/10020" },
    { ...sender, url: "https://github.com/cli/cli/pull/10021" },
    { ...sender, url: "https://github.com/other/repo/pulls" },
  ]) assert.ok((await send(message, from)).error);
  assert.ok((await send({ ...message, input: "🙂".repeat(1025) }, sender)).error);
  assert.deepEqual(frames, []);

  const lists = await Promise.all([
    send({ op: "list_commands", subject: message.subject }, sender),
    send({ op: "list_commands", subject: message.subject }, { ...sender, url: "https://github.com/cli/cli/pulls" }),
  ]);
  assert.equal(frames.filter(({ type }) => type === "hello").length, 1);
  assert.ok(lists.every(({ commands }) => commands.length === 2));

  assert.match((await send(message, sender)).openUrl, /^cagents:\/\/conversation\//);
  const run = frames.at(-1);
  assert.equal(run.op, "run_command");
  assert.deepEqual(run.params, params);
});
