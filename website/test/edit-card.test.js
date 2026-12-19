import assert from "node:assert/strict";
import { test } from "node:test";
import { editCard, replacementChanges, rustTokens } from "../lib/edit-card.js";
import { contrast, editCardRules, themes } from "../lib/themes.js";

const icon = (name) => `<i data-icon="${name}"></i>`;
// Character ranges as Rust's byte ranges print them, for these ASCII lines.
const ranges = (sides) => sides.map((lines) => lines.map((line) => line.map(([start, end]) => `${start}..${end}`)));

test("replaced lines pair and pick out their changed words as the app's diff does", () => {
  // What diff_view::replacement_changes returns for the same lines.
  assert.deepEqual(ranges(replacementChanges(
    ["    let token = self.slot.read().await.clone();", "    if token.expires_within(Duration::from_secs(30)) {"],
    ["    let mut slot = self.slot.lock().await;", "    if slot.expires_within(Duration::from_secs(30)) {"],
  )), [[["0..47"], ["7..12"]], [["0..42"], ["7..11"]]]);
  assert.deepEqual(ranges(replacementChanges(
    ["pub async fn deliver(client: &Client, event: Event) -> Result<()> {", "    client.post(&event.url).json(&event).send().await?;"],
    ["pub async fn deliver(queue: &Queue, event: Event) -> Result<()> {", "    queue.enqueue(Delivery::new(event)).await?;"],
  )), [[["21..27", "30..36"], ["0..55"]], [["21..26", "29..34"], ["0..47"]]]);
  assert.deepEqual(ranges(replacementChanges(["        Err(_) if attempt >= 6 => return Ok(()),"], ["        Err(error) if attempt >= 6 => dead_letters.store(delivery, error).await?,"])), [[["0..48"]], [["0..81"]]]);
});

test("Rust tokens take the scopes syntect's grammar gives them", () => {
  const scopes = (line) => rustTokens(line).filter(([text]) => text.trim()).map(([text, scope]) => `${text}:${scope ?? ""}`);
  assert.deepEqual(scopes("pub async fn deliver(queue: &Queue) -> Result<()> {"), [
    "pub:storage", "async:", "fn:storage", "deliver:definition", "(:", "queue:parameter", "::", "&:operator", "Queue:", "):", "->:", "Result:builtin", "<:", "(:", "):", ">:", "{:",
  ]);
  assert.deepEqual(scopes('    let r = Refresher::new("expiring", 0.5).lock().await?; // why'), [
    "let:storage", "r:", "=:operator", "Refresher:", ":::", "new:", "(:", '":quote', "expiring:string", '":quote', ",:", "0.5:number", "):", ".:", "lock:method", "(:", "):", ".:", "await:", "?:operator", ";:", "// why:comment",
  ]);
});

test("a named theme's code takes the palette the app generates from its terminal colours", () => {
  // The colours the app's highlighter gave these scopes in each theme.
  const expected = {"catppuccin_mocha":{"storage":"#f5c2e7","operator":"#cdd6f4","method":"#89b4fa","number":"#f9e2af","comment":"#9498ac","string":"#a6e3a1","builtin":"#94e2d5"},
  "catppuccin_latte":{"storage":"#934a80","operator":"#4c4f69","method":"#1a5bda","number":"#8c5912","comment":"#61636e","string":"#2d721e","builtin":"#116f74"},
  "dracula":{"storage":"#ff7ec8","operator":"#f8f8f2","method":"#c098fa","number":"#f1fa8c","comment":"#aaaaac","string":"#50fa7b","builtin":"#8be9fd"},
  "nord":{"storage":"#c6a9c1","operator":"#d8dee9","method":"#9bb5ce","number":"#ebcb8b","comment":"#aeb2ba","string":"#a3be8c","builtin":"#88c0d0"},
  "tokyo_night":{"storage":"#bb9af7","operator":"#c0caf5","method":"#7aa2f7","number":"#e0af68","comment":"#8f94ab","string":"#9ece6a","builtin":"#7dcfff"},
  "gruvbox_dark":{"storage":"#ca94ad","operator":"#ebdbb2","method":"#7fabae","number":"#d79921","comment":"#aaa392","string":"#a9a83f","builtin":"#83ae84"},
  "solarized_light":{"storage":"#bd3074","operator":"#596c74","method":"#1e6ea6","number":"#856500","comment":"#656b68","string":"#617000","builtin":"#1e756f"}};
  const byKey = Object.fromEntries(themes().map((theme) => [theme.key, theme]));
  for (const [key, scopes] of Object.entries(expected)) {
    for (const [scope, colour] of Object.entries(scopes)) assert.equal(byKey[key].syntax[scope][0], colour, `${key}'s ${scope}`);
  }
});

test("every theme tints its edit cards and keeps their code legible on every ground", () => {
  const [dark, light] = themes();
  // Sampled from the app's own edit cards (#8212's screenshots).
  assert.equal(dark.colours["diff-add"], "#2a4534");
  assert.equal(dark.colours["diff-del"], "#4d3837");
  assert.equal(light.colours["diff-add-em"], "#8aa999");
  for (const { key, colours } of themes()) {
    for (const ground of ["add", "del", "add-em", "del-em"]) {
      for (const [name, value] of Object.entries(colours)) {
        if (name.startsWith(`${ground}-`) && !name.slice(ground.length + 1).includes("-")) {
          assert.ok(contrast(value, colours[`diff-${ground}`]) >= 4.45, `${key}'s ${name} on its row`);
        }
      }
    }
  }
  const rules = editCardRules();
  for (const [name] of rules.matchAll(/--t-[\w-]+/g)) assert.ok(themes().every(({ colours }) => colours[name.slice(4)]), `every theme sets ${name}`);
});

test("a card shows what happened to its file as the app's transcript does", () => {
  const edited = editCard("src/a.rs", { added: 3, removed: 1, lines: [["-", "    let a = 1;"], ["+", "    let a = 2;"]], icon });
  assert.match(edited, /data-icon="diff"/);
  assert.match(edited, /<span class="a-plus">\+3<\/span><span class="a-minus">−1<\/span>/);
  assert.match(edited, /class="a-line a-del"><span class="a-sign">−<\/span><span class="a-text"><span class="s-storage">let<\/span>/, "the shared indentation is left off");
  assert.match(edited, /<span class="s-number a-em">2<\/span>/, "only the changed word is picked out");
  assert.match(edited, /2 more lines/);
  const added = editCard("src/b.rs", { change: "added", added: 2, lines: [["+", "use a;"], ["+", "use b;"]], icon });
  assert.match(added, /New file/);
  assert.doesNotMatch(added, /a-add|a-sign">\+|more line/, "a new file's lines are plain code");
  const deleted = editCard("src/c.rs", { change: "deleted", removed: 480, icon });
  assert.equal(deleted, `<div class="a-diff"><div class="a-diff-head">${icon("delete")}<span class="a-path">src/c.rs</span><small>Deleted</small><span class="a-minus">−480</span></div></div>`);
});

test("every card in the scenes shows at most the app's four lines", async () => {
  const { HERO, SHOWCASE } = await import("../lib/app-scenes.js");
  const panes = [HERO, SHOWCASE].flatMap((scene) => Object.values(scene.channels).flatMap(({ panes }) => panes));
  const cards = panes.flatMap((pane) => (pane.body ?? "").split('<div class="a-diff">').slice(1));
  assert.ok(cards.length >= 5);
  for (const card of cards) assert.ok((card.match(/class="a-line /g) ?? []).length <= 4, card);
});
