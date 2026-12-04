const runtime = (globalThis.browser ?? chrome).runtime;
// The browser registration uses underscores. The cagents browser-host CLI is its executable.
const nativeHost = "cagents_browser_host";
const apiVersion = 1;
const responseTimeoutMs = 10_000;
const runTimeoutMs = 30_000;
const openApp = "cagents://open";
const conversationLink = /^cagents:\/\/conversation\/([0-9a-f-]+)$/i;

let nextRequest = 0;
let welcome;

class HostError extends Error {
  constructor(code, openUrl) {
    super(code);
    this.code = code;
    this.openUrl = openUrl;
  }
}

async function sendNative(message) {
  let reply;
  let timer;
  const startingRun = message.op === "run_command";
  try {
    const deadline = new Promise((_, reject) => {
      timer = setTimeout(
        () => reject(new HostError(startingRun ? "run_timeout" : "host_timeout")),
        startingRun ? runTimeoutMs : responseTimeoutMs,
      );
    });
    reply = await Promise.race([runtime.sendNativeMessage(nativeHost, message), deadline]);
  } catch (error) {
    welcome = undefined;
    if (error instanceof HostError) throw error;
    const missing = /native messaging host (?:not found|was not found)|no such native application/i.test(error.message);
    throw new HostError(missing ? "host_missing" : "host_connection_failed");
  } finally {
    clearTimeout(timer);
  }
  if (reply?.type === "error" && (reply.id === undefined || reply.id === message.id)) {
    const { code, open_url: openUrl } = reply.error ?? {};
    const conversation = typeof openUrl === "string" && openUrl.match(conversationLink);
    throw new HostError(code, conversation && uuid.test(conversation[1]) ? openUrl : undefined);
  }
  return reply;
}

function negotiate() {
  welcome ??= sendNative({
    type: "hello",
    api_min: apiVersion,
    api_max: apiVersion,
    client: { name: "cagents-browser", version: runtime.getManifest().version },
  }).then((reply) => {
    if (reply?.type !== "welcome" || reply.api !== apiVersion) throw new HostError("unsupported_api");
  }).catch((error) => {
    welcome = undefined;
    throw error;
  });
  return welcome;
}

async function request(op, params) {
  await negotiate();
  const id = ++nextRequest;
  const reply = await sendNative({ type: "request", id, op, params });
  if (reply?.type !== "ok" || reply.id !== id) throw new HostError("invalid_reply");
  return reply;
}

function listFor(commands, kind) {
  if (!Array.isArray(commands)) throw new HostError("invalid_reply");
  return commands.flatMap((command) => {
    if (command?.accepts !== kind) return [];
    const { id, revision, name, description, input } = command;
    if (typeof id !== "string" || !uuid.test(id) || !Number.isSafeInteger(revision) ||
        revision < 1 || typeof name !== "string" || !name.trim()) return [];
    return [{
      id, revision, name,
      description: typeof description === "string" ? description : "",
      input: typeof input === "string" && input.trim() ? input : null,
    }];
  });
}

function senderSubject(sender, candidate) {
  if (sender.id !== runtime.id || sender.frameId !== 0 ||
      typeof sender.url !== "string" || !sender.url.startsWith(`${githubOrigin}/`)) return null;
  // Chromium's sender URL can stay at the document's original URL after
  // pushState. The top-level tab URL uses the current GitHub route.
  const page = githubPage(sender.tab?.url ?? sender.url);
  if (!page || candidate?.host !== "github.com" ||
      typeof candidate.owner !== "string" || typeof candidate.repo !== "string" ||
      !Number.isSafeInteger(candidate.number) || candidate.number < 1) return null;
  const section = { pull_request: "pull", issue: "issues" }[candidate.kind];
  if (section !== "pull" && section !== "issues") return null;
  // Rebuild the subject so only the five contract fields can leave the browser.
  const subject = githubPage(`/${candidate.owner}/${candidate.repo}/${section}/${candidate.number}`);
  if (!subject || subject.owner !== candidate.owner || subject.repo !== candidate.repo ||
      !sameRepo(subject, page) || (page.kind && !sameSubject(subject, page))) return null;
  return subject;
}

async function handle(message, subject) {
  if (message.op === "list_commands") {
    const { commands } = await request("list_commands", {});
    return { commands: listFor(commands, subject.kind) };
  }
  const { commandId, revision, key, input } = message;
  if (typeof commandId !== "string" || !uuid.test(commandId) ||
      !Number.isSafeInteger(revision) || revision < 1 ||
      typeof key !== "string" || !uuid.test(key) ||
      (input !== undefined && (typeof input !== "string" || byteLength(input) > maxInputBytes))) {
    throw new HostError("bad_request");
  }
  const { session } = await request("run_command", {
    command_id: commandId,
    revision,
    subject,
    idempotency_key: key,
    ...(input !== undefined ? { input } : {}),
  });
  if (typeof session !== "string" || !uuid.test(session)) throw new HostError("invalid_reply");
  return { openUrl: `cagents://conversation/${session}` };
}

function describeError(error) {
  switch (error.code) {
    case "host_missing":
      return { message: "The cagents browser host is not installed.", install: true };
    case "unsupported_api":
    case "unknown_op":
      welcome = undefined;
      return { message: "The browser extension and cagents use different protocol versions. Update both and try again." };
    case "daemon_unavailable":
      return { message: "The cagents daemon is unavailable.", action: { label: "Open cagents", url: openApp } };
    case "unknown_repository":
      return { message: "This repository is not registered as a cagents project." };
    case "already_running":
      return { message: "This command is already running.", action: {
        label: error.openUrl ? "Open" : "Open cagents", url: error.openUrl ?? openApp,
      } };
    case "confirmation_required":
      return { message: "This command needs your approval in cagents.", action: { label: "Open cagents", url: openApp } };
    case "peer_scope_refused":
      return { message: "Start your browser from the desktop to use cagents commands." };
    case "command_changed":
      return { message: "This command changed. Open the menu again to reload it." };
    case "host_connection_failed":
      return { message: "The browser could not connect to the cagents host." };
    case "host_timeout":
      return { message: "cagents did not respond. Check cagents before trying again." };
    case "run_timeout":
      return {
        message: "cagents did not confirm the start. Check cagents before running it again.",
        action: { label: "Open cagents", url: openApp },
      };
    default:
      return { message: "The browser could not complete the cagents request. Try again." };
  }
}

runtime.onMessage.addListener((message, sender, respond) => {
  if (message?.op !== "list_commands" && message?.op !== "run_command") return false;
  const subject = senderSubject(sender, message.subject);
  if (!subject) {
    respond({ error: { message: "This GitHub page changed. Open the command menu again." } });
    return false;
  }
  handle(message, subject).then(respond, (error) => respond({ error: describeError(error) }));
  return true;
});
