import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { test } from "node:test";
import { runInNewContext } from "node:vm";
import { build } from "../scripts/build.mjs";
import { chromiumId, replay } from "./chromium.mjs";

async function startWorker(runReply = replay.run_command.reply) {
  const dist = await build("chromium");
  const manifest = JSON.parse(await readFile(join(dist, "manifest.json"), "utf8"));
  let receive;
  const connections = [];
  const runtime = {
    id: chromiumId,
    getManifest: () => manifest,
    onMessage: { addListener: (listener) => { receive = listener; } },
    connectNative: (host) => {
      assert.equal(host, "cagents_browser_host");
      const connection = { frames: [], closed: false };
      connections.push(connection);
      const onMessage = new Set();
      return {
        onMessage: {
          addListener: (listener) => onMessage.add(listener),
          removeListener: (listener) => onMessage.delete(listener),
        },
        onDisconnect: { addListener() {}, removeListener() {} },
        postMessage(frame) {
          assert.equal(connection.closed, false);
          connection.frames.push(structuredClone(frame));
          let reply;
          if (connection.frames.length === 1) {
            assert.equal(frame.type, "hello");
            reply = replay.hello.reply;
          } else {
            assert.equal(connection.frames.length, 2);
            assert.equal(frame.type, "request");
            reply = { ...(frame.op === "run_command" ? runReply : replay[frame.op].reply), id: frame.id };
          }
          queueMicrotask(() => onMessage.forEach((listener) => listener(reply)));
        },
        disconnect() { connection.closed = true; },
      };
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
  return { manifest, connections, params, sender, message, send };
}

test("the worker scopes calls and negotiates on each native connection", async () => {
  const { manifest, connections, params, sender, message, send } = await startWorker();
  assert.deepEqual(manifest.permissions, ["nativeMessaging"]);
  assert.deepEqual(manifest.host_permissions, ["https://github.com/*"]);
  assert.deepEqual(manifest.content_scripts[0].matches, manifest.host_permissions);
  assert.equal(manifest.minimum_chrome_version, "114");

  for (const from of [
    { ...sender, id: "other-extension" },
    { ...sender, frameId: 1 },
    { ...sender, url: "https://github.com.evil.example/cli/cli/pull/10020" },
    { ...sender, url: "https://github.com/cli/cli/pull/10021" },
    { ...sender, url: "https://github.com/other/repo/pulls" },
  ]) assert.ok((await send(message, from)).error);
  assert.ok((await send({ ...message, input: "🙂".repeat(1025) }, sender)).error);
  assert.deepEqual(connections, []);

  const lists = await Promise.all([
    send({ op: "list_commands", subject: message.subject }, sender),
    send({ op: "list_commands", subject: message.subject }, { ...sender, url: "https://github.com/cli/cli/pulls" }),
  ]);
  assert.ok(lists.every(({ commands }) => commands.length === 2));

  assert.match((await send(message, sender)).openUrl, /^cagents:\/\/conversation\//);
  assert.deepEqual(connections.map(({ frames }) => frames.map(({ type, op }) => op ?? type)), [
    ["hello", "list_commands"], ["hello", "list_commands"], ["hello", "run_command"],
  ]);
  assert.ok(connections.every(({ closed }) => closed));
  assert.deepEqual(connections.at(-1).frames[1].params, params);
});

test("an already running reply only links to UUID conversation paths", async () => {
  for (const openUrl of ["javascript:void(0)", "cagents://conversation/not-a-uuid"]) {
    const reply = replay.errors.already_running;
    const { message, sender, send } = await startWorker({
      ...reply, error: { ...reply.error, open_url: openUrl },
    });
    const { error } = await send(message, sender);
    assert.equal(error.action.label, "Open cagents");
    assert.equal(error.action.url, "cagents://open");
  }
});
