// What the home page's app windows show (lib/app-window.js draws them).
// The showcase repeats one still scene in every theme; the hero is a scene
// the reader clicks through, one canned transcript per pane.
import { part } from "./app-window.js";

const { user, tool, p, list, code, diff, planReview, approval, finished } = part;

const PROJECTS = {
  acme: { name: "acme-api", colours: ["#e0457b", "#7a2a6b"] },
  web: { name: "web-dashboard", colours: ["#2aa7e0", "#1c4f8a"] },
  ml: { name: "ml-pipeline", colours: ["#3fb58a", "#1f5f4f"] },
};

// A terminal prompt, as the app's shell integration draws it.
const prompt = (directory, branch, dirty = false) =>
  `<span class="tb">~/${directory}</span> <span class="tm">${branch}</span> ${dirty ? `<span class="ty">±</span> ` : ""}<span class="tg">❯</span>`;

// `context` is the share of the context window left; `plan` the steps a
// chat pins above its transcript; `outcomes` what follows each answer to the
// request it ends on.
const chat = (provider, tab, { model, mode, account, branch, state, working = false, context = 0.9, plan, outcomes }, body) =>
  ({ kind: "chat", provider, tab, model, mode, account, branch, state, working, context, plan, outcomes, body: body.join("\n") });
const terminal = (tab, body, state) => ({ kind: "terminal", tab, body, state });

const quiet = (tab) => chat("claude", tab, { model: "Sonnet 5.5", mode: "Ask before edits", account: "personal", branch: "main" }, [user(tab)]);

export const SHOWCASE = {
  selected: "refresh",
  status: ["work", "chatgpt", "google"],
  projects: [
    { ...PROJECTS.acme, channels: ["refresh", "regression", "invoices"] },
    { ...PROJECTS.web, channels: ["cursor", "paint", "audit"] },
    { ...PROJECTS.ml, channels: ["stampede", "split", "train"] },
  ],
  channels: {
    refresh: {
      title: "Fix the token refresh race",
      state: { working: true },
      panes: [
        chat("claude", "Fix the token refresh race", { model: "Opus 5.5", mode: "Ask before edits", account: "work", branch: "fix/token-refresh", state: { working: true }, working: true, context: 0.71, plan: [["done", "Reproduce with 50 concurrent requests"], ["done", "Hold the token behind the refresh lock"], ["now", "Run the focused auth tests"]] }, [
          user("Fix the token refresh race in the auth middleware, then run the focused tests."),
          tool("utilities", "Edited 2 files, ran 3 commands, read 4 files"),
          p("Found it. Two requests that arrive while a token is expiring both see the old token, and the second refresh revokes the one the first just stored. The fix keeps the token behind the refresh lock:"),
          code(`<span class="k">pub async fn</span> <span class="f">current_token</span>(&amp;<span class="s">self</span>) -&gt; <span class="t">Result</span>&lt;<span class="t">Token</span>&gt; {
    <span class="k">let mut</span> slot = <span class="s">self</span>.slot.<span class="m">lock</span>().<span class="k">await</span>;
    <span class="k">if</span> slot.<span class="m">expires_within</span>(<span class="t">Duration</span>::<span class="m">from_secs</span>(<span class="n">30</span>)) {
        *slot = <span class="s">self</span>.client.<span class="m">refresh</span>(&amp;slot.refresh_token).<span class="k">await</span>?;
    }
    <span class="t">Ok</span>(slot.<span class="m">clone</span>())
}`),
          diff("src/auth/refresh.rs", 18, 4, [["-", "    let token = self.slot.read().await.clone();"], ["+", "    let mut slot = self.slot.lock().await;"]]),
        ]),
        terminal("cargo test auth::", `${prompt("acme-api", "fix/token-refresh")} cargo test auth::
<span class="tg tbold">   Compiling</span> acme-api (lib test)
<span class="tg tbold">    Finished</span> test profile in 6.1s
<span class="tg tbold">     Running</span> unittests src/lib.rs

running 14 tests
test auth::refresh::shares_one_refresh ... <span class="tg">ok</span>
test auth::refresh::expired_token_renews ... <span class="tg">ok</span>
test auth::refresh::revoked_token_retries ... <span class="tg">ok</span>
test auth::middleware::rejects_bad_issuer ... <span class="tg">ok</span>
test auth::middleware::fifty_requests ... <span class="tg">ok</span>

test result: <span class="tg">ok</span>. 14 passed; 0 failed; <span class="ty">0.42s</span>

${prompt("acme-api", "fix/token-refresh", true)} git diff --stat
 src/auth/refresh.rs   | 22 <span class="tg">++++++++++</span><span class="tr">---</span>
 tests/refresh_race.rs | 41 <span class="tg">++++++++++++++</span>
 2 files changed, <span class="tg">63 insertions(+)</span>, <span class="tr">4 deletions(-)</span>

${prompt("acme-api", "fix/token-refresh", true)} <span class="a-cursor"></span>`),
        chat("codex", "Add a regression test", { model: "GPT-6.1 Sol", mode: "Workspace write", account: "chatgpt", branch: "fix/token-refresh", state: { unread: 1 } }, []),
      ],
    },
    regression: { title: "Add a regression test for the race", state: { unread: 1 }, panes: [chat("codex", "Add a regression test", { model: "GPT-6.1 Sol", mode: "Workspace write", account: "chatgpt", branch: "fix/token-refresh" }, [])] },
    invoices: { title: "Migrate invoices to the new ledger", state: { waiting: "permission" }, panes: [chat("antigravity", "Migrate invoices", { account: "google", branch: "main" }, [])] },
    cursor: { title: "Review the pagination cursor", state: { unread: 1 }, panes: [quiet("Review the pagination cursor")] },
    paint: { title: "Speed up the dashboard's first paint", state: { working: true }, panes: [chat("muse", "Speed up the first paint", { account: "muse", branch: "main" }, [])] },
    audit: { title: "Add an audit export endpoint", icon: "chat", panes: [quiet("Add an audit export endpoint")] },
    stampede: { title: "Stop the cache stampede", state: { unread: 2 }, panes: [chat("omp", "Stop the cache stampede", { account: "omp", branch: "main" }, [])] },
    split: { title: "Add a held-out eval split", panes: [quiet("Add a held-out eval split")] },
    train: { title: "uv run train.py --resume", icon: "terminal", panes: [terminal("uv run train.py --resume", "")] },
  },
};

// What the staging chat says once it may restart the ingress.
const RESTARTED = [
  tool("terminal", "Ran kubectl -n staging rollout restart deployment/ingress", { time: "11s" }),
  p("The ingress restarted and serves <code>tls-staging-2027</code>, valid until March 2027. All 200 requests I sent to staging during and after the restart succeeded."),
  finished("Finished just now"),
];

// The chart plan, once Claude works to it.
const CHART_STEPS = ["Read chart colours from the theme's CSS variables", "Redraw open charts when the theme changes", "Check contrast of every series on both themes", "Update the chart snapshots"];
const chartWork = (mode) => ({
  working: true,
  mode,
  plan: CHART_STEPS.map((step, index) => [index === 0 ? "now" : "todo", step]),
  body: [tool("changes", "Editing src/charts/palette.ts", { running: true })],
});

// The hero: a channel where Claude Code builds a change while Codex reviews
// it, with its tests in a terminal, and around it other agents working,
// waiting and finished.
const WEBHOOKS = { branch: "feat/webhook-retries" };

export const HERO = {
  selected: "webhooks",
  status: ["work", "chatgpt", "google", "muse"],
  projects: [
    { ...PROJECTS.acme, channels: ["webhooks", "orders", "certs"] },
    { ...PROJECTS.web, channels: ["charts", "paint"] },
    { ...PROJECTS.ml, channels: ["split", "train"] },
  ],
  channels: {
    webhooks: {
      title: "Retry failed webhook deliveries",
      state: { working: true },
      panes: [
        chat("claude", "Retry failed webhook deliveries", { model: "Opus 5.5", mode: "Auto-accept edits", account: "work", ...WEBHOOKS, state: { working: true }, working: true, context: 0.64, plan: [["done", "Queue deliveries instead of sending inline"], ["done", "Back off with jitter, six attempts at most"], ["done", "Send one idempotency key per event"], ["now", "Run the webhook suite"]] }, [
          user("Retry failed webhook deliveries with backoff, without sending any event twice."),
          tool("utilities", "Edited 3 files, ran 2 commands, read 5 files", { time: "3m 08s" }),
          p("Deliveries now go through a queue that retries a 5xx or timeout up to six times, doubling the wait each time with jitter. Each attempt sends the same <code>Idempotency-Key</code>, so a receiver that already took an event ignores the retry:"),
          code(`<span class="k">fn</span> <span class="f">next_attempt</span>(attempt: <span class="t">u32</span>) -&gt; <span class="t">Option</span>&lt;<span class="t">Duration</span>&gt; {
    (attempt &lt; <span class="n">6</span>).<span class="m">then</span>(|| {
        <span class="k">let</span> base = <span class="t">Duration</span>::<span class="m">from_secs</span>(<span class="n">2</span>u64.<span class="m">pow</span>(attempt));
        base + <span class="m">jitter</span>(base / <span class="n">4</span>)
    })
}`),
          diff("src/webhooks/deliver.rs", 42, 9, [["-", "    client.post(&endpoint.url).json(&event).send().await?;"], ["+", "    queue.enqueue(Delivery::new(endpoint, event)).await?;"]]),
        ]),
        chat("codex", "Review the retry backoff", { model: "GPT-6.1 Sol", mode: "Read only", account: "chatgpt", ...WEBHOOKS, state: { unread: 1 }, context: 0.83 }, [
          user("Review the retry change on this branch before it merges."),
          tool("search", "Read 4 files, searched for Idempotency-Key", { time: "12s" }),
          p("The backoff and the idempotency key look right. Two things before this merges:"),
          list([
            "<b>Dead letters.</b> After the sixth failure the delivery is dropped silently. Store it in <code>webhook_dead_letters</code> so support can replay it.",
            "<b>Clock skew.</b> <code>next_attempt</code> schedules from the queue's clock; use the attempt's own <code>failed_at</code> so a slow worker doesn't shorten the wait.",
          ]),
          diff("src/webhooks/queue.rs", 6, 1, [["-", "        Err(_) if attempt >= 6 => return Ok(()),"], ["+", "        Err(error) if attempt >= 6 => dead_letters.store(delivery, error).await?,"]]),
          p("I can push these as a follow-up commit on this branch."),
        ]),
        terminal("cargo test webhooks", `${prompt("acme-api", "feat/webhook-retries", true)} cargo test webhooks
<span class="tg tbold">   Compiling</span> acme-api (lib test)
<span class="tg tbold">    Finished</span> test profile in 7.4s
<span class="tg tbold">     Running</span> unittests src/lib.rs

running 9 tests
test webhooks::deliver::queues_instead_of_sending ... <span class="tg">ok</span>
test webhooks::deliver::retries_a_timeout ... <span class="tg">ok</span>
test webhooks::deliver::retries_a_503_with_backoff ... <span class="tg">ok</span>
test webhooks::deliver::keeps_one_idempotency_key ... <span class="tg">ok</span>
test webhooks::deliver::gives_up_after_six ... <span class="tg">ok</span>
test webhooks::queue::orders_by_due_time ... <span class="tg">ok</span>
test webhooks::queue::survives_a_restart ... <span class="tg">ok</span>
test webhooks::signing::signs_the_body ... <span class="tg">ok</span>
test webhooks::signing::rejects_a_stale_timestamp ... <span class="tg">ok</span>

test result: <span class="tg">ok</span>. 9 passed; 0 failed; <span class="ty">1.86s</span>

${prompt("acme-api", "feat/webhook-retries", true)} <span class="a-cursor"></span>`),
      ],
    },
    orders: {
      title: "Paginate /v2/orders",
      state: { unread: 1 },
      panes: [
        chat("antigravity", "Paginate /v2/orders", { model: "Claude Sonnet 5.5", mode: "Auto-accept edits", account: "google", branch: "feat/orders-cursor", context: 0.58 }, [
          user("Add cursor pagination to /v2/orders. Keep the old offset parameter working for a release."),
          tool("utilities", "Edited 4 files, ran 3 commands", { time: "2m 41s" }),
          p("<code>GET /v2/orders</code> now takes <code>cursor</code> and <code>limit</code> and returns <code>next_cursor</code>. The cursor encodes <code>(created_at, id)</code>, so orders created during paging are neither skipped nor repeated."),
          p("<code>offset</code> still works and logs a deprecation warning. The 23 order tests pass, including two new ones for paging across a page boundary."),
          finished("Finished 4 min ago"),
        ]),
      ],
    },
    certs: {
      title: "Rotate the staging certificates",
      state: { waiting: "permission" },
      panes: [
        chat("codex", "Rotate the staging certificates", { model: "GPT-6.1 Sol", mode: "Workspace write", account: "chatgpt", branch: "ops/staging-certs", state: { waiting: "permission" }, context: 0.88, outcomes: {
          "Deny": { body: [
            p("I won't restart it. The new certificates are stored as <code>tls-staging-2027</code>, and the ingress picks them up the next time it restarts, which needs to happen before Friday."),
            finished("Finished just now"),
          ] },
          "Allow once": { body: RESTARTED },
          "Allow for session": { body: RESTARTED },
        } }, [
          user("Rotate the TLS certificates on staging; they expire Friday."),
          tool("terminal", "Ran 2 commands", { time: "18s" }),
          p("The new certificates are issued and stored as <code>tls-staging-2027</code>. Restarting the ingress picks them up, with a few seconds of dropped connections on staging."),
          approval("Command approval", { reason: "Restart the staging ingress so it serves the new certificates", command: "kubectl -n staging rollout restart deployment/ingress", cwd: "/home/dev/acme-api" }, ["Deny", "Allow once", "Allow for session"]),
        ]),
      ],
    },
    charts: {
      title: "Dark mode for charts",
      state: { waiting: "plan" },
      panes: [
        chat("claude", "Dark mode for charts", { model: "Sonnet 5.5", mode: "Plan", account: "personal", branch: "feat/chart-themes", state: { waiting: "plan" }, context: 0.77, outcomes: {
          "Approve and auto-accept edits": chartWork("Auto-accept edits"),
          "Approve and review edits": chartWork("Ask before edits"),
          "Keep planning": { working: true, body: [tool("search", "Reading src/charts/legend.tsx", { running: true })] },
        } }, [
          user("Make the charts follow the dashboard's dark mode."),
          tool("search", "Read 7 files, searched for chartColors", { time: "34s" }),
          p("The charts take their colours from a fixed palette in <code>charts/palette.ts</code>, so they ignore the theme. Here's how I'd change that:"),
          planReview(CHART_STEPS),
        ]),
      ],
    },
    paint: {
      title: "Speed up the first paint",
      state: { working: true },
      panes: [
        chat("muse", "Speed up the first paint", { model: "Default model", mode: "Ask on request", account: "muse", branch: "perf/first-paint", state: { working: true }, working: true, context: 0.52 }, [
          user("The dashboard takes 3 seconds to show anything. Find out why."),
          tool("terminal", "Ran a Lighthouse trace", { time: "48s" }),
          p("Most of it is the 1.2 MB charts bundle, which loads before the first render even though the charts are below the fold. I'm moving it behind a dynamic import and measuring again."),
          tool("changes", "Editing src/routes/dashboard.tsx", { running: true }),
        ]),
      ],
    },
    split: {
      title: "Add a held-out eval split",
      state: { unread: 2 },
      panes: [
        chat("omp", "Add a held-out eval split", { model: "Default model", mode: "Ask before edits", account: "omp", branch: "data/eval-split", context: 0.69 }, [
          user("Hold out 5% of the data for evaluation, stratified by label."),
          tool("utilities", "Edited 2 files, ran a command", { time: "1m 12s" }),
          p("<code>make_splits</code> now writes <code>eval.parquet</code> with 5% of rows, stratified by label and fixed by <code>seed=17</code>. No example appears in both training and evaluation; a test checks that."),
          finished("Finished 12 min ago"),
        ]),
      ],
    },
    train: {
      title: "uv run train.py --resume",
      icon: "terminal",
      state: { working: true },
      panes: [
        terminal("uv run train.py --resume", `${prompt("ml-pipeline", "main")} uv run train.py --resume
Resuming from checkpoints/step-41000.pt
epoch 7  step 41200  loss 0.8421  lr 2.4e-4  <span class="ty">312 samples/s</span>
epoch 7  step 41400  loss 0.8397  lr 2.4e-4  <span class="ty">309 samples/s</span>
epoch 7  step 41600  loss 0.8350  lr 2.3e-4  <span class="ty">314 samples/s</span>
<span class="tg">eval</span>   step 41600  accuracy 0.9112  <span class="tg">best so far</span>
epoch 7  step 41800  loss 0.8329  lr 2.3e-4  <span class="ty">311 samples/s</span>
<span class="a-cursor"></span>`, { working: true }),
      ],
    },
  },
};
