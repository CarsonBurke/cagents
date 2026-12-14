// The home page's theme showcase: the same cagents window, drawn in HTML once
// per app theme, coloured the way the app colours itself.
//
// - Icons are the app's own, from crates/cagents-ui-kit/src/icons.
// - Palettes are read from src/terminal/theme.rs at build time, so the page
//   can't drift from the app. A named app theme (AppTheme::resolve in
//   src/settings.rs) takes its palette's background and text, surfaces mixed
//   toward the text, and its ANSI blue, green, yellow and red as accent,
//   success, warning and destructive; its terminals use the same palette.
// - Dark and Light are COSMIC's own surfaces, sampled from the app, with the
//   terminal's Dark and Light palettes.
import { readdirSync, readFileSync } from "node:fs";
import { escapeHtml } from "./html.js";

const REPOSITORY = new URL("../../", import.meta.url);
const ICON_DIR = new URL("crates/cagents-ui-kit/src/icons/", REPOSITORY);
// The window controls come from libcosmic's header bar, which loads them from
// the COSMIC icon theme rather than the app's own set.
const COSMIC_ICONS = new URL("vendor/libcosmic/cosmic-icons/", REPOSITORY);
const WINDOW_ICONS = {
  "window-minimize": new URL("extra/scalable/actions/window-minimize-symbolic.svg", COSMIC_ICONS),
  "window-maximize": new URL("extra/scalable/actions/window-maximize-symbolic.svg", COSMIC_ICONS),
  "window-close": new URL("freedesktop/scalable/actions/window-close-symbolic.svg", COSMIC_ICONS),
};

const hex = (value) => `#${value.replace(/^0x/, "").padStart(6, "0")}`;

// `Self::Name => (foreground, background, [16 ANSI colours], light)` arms of
// TerminalTheme::palette.
export function terminalPalettes(source = readFileSync(new URL("src/terminal/theme.rs", REPOSITORY), "utf8")) {
  const body = source.slice(source.indexOf("pub fn palette(self)"));
  const arm = /Self::(\w+) => \(\s*(0x[0-9a-fA-F]{6}),\s*(0x[0-9a-fA-F]{6}),\s*\[([^\]]+)\],\s*(true|false),?\s*\)/g;
  const palettes = {};
  for (const [, name, foreground, background, ansi, light] of body.matchAll(arm)) {
    const colours = ansi.split(",").map((value) => value.trim()).filter(Boolean).map(hex);
    if (colours.length !== 16) throw new Error(`theme.rs: ${name} has ${colours.length} ANSI colours`);
    palettes[name] = { fg: hex(foreground), bg: hex(background), ansi: colours, light: light === "true" };
  }
  return palettes;
}

// The named app themes in the settings' order (AppTheme::ALL), each with the
// TerminalTheme it resolves through.
export const NAMED_THEMES = [
  ["catppuccin_mocha", "Catppuccin Mocha", "CatppuccinMocha"],
  ["catppuccin_latte", "Catppuccin Latte", "CatppuccinLatte"],
  ["dracula", "Dracula", "Dracula"],
  ["nord", "Nord", "Nord"],
  ["tokyo_night", "Tokyo Night", "TokyoNight"],
  ["gruvbox_dark", "Gruvbox Dark", "GruvboxDark"],
  ["solarized_light", "Solarized Light", "SolarizedLight"],
];

// The terminal's colours, as a theme's custom properties.
const terminalColours = ({ fg, bg, ansi }) => ({
  "term-bg": bg, "term-fg": fg, "term-red": ansi[1], "term-green": ansi[2], "term-yellow": ansi[3],
  "term-blue": ansi[4], "term-magenta": ansi[5], "term-cyan": ansi[6],
});

export function themes(palettes = terminalPalettes()) {
  const palette = (name) => {
    if (!palettes[name]) throw new Error(`theme.rs has no ${name} palette`);
    return palettes[name];
  };
  return [
    {
      key: "dark", name: "Dark", light: false,
      colours: {
        bg: "#1b1b1b", fg: "#e2e2e2", surface: "#272727", selected: "#3d3d3d", code: "#131313",
        accent: "#63d0df", success: "#7ed383", warning: "#f7e062", danger: "#ff8686",
        // syntect's base16 Ocean, which Match app picks on a dark tone.
        "syn-plain": "#c0c5ce", "syn-keyword": "#b48ead", "syn-fn": "#8fa1b3", "syn-method": "#8fa1b3",
        "syn-type": "#c0c5ce", "syn-number": "#d08770", "syn-self": "#bf616a",
        ...terminalColours(palette("Dark")),
      },
    },
    {
      key: "light", name: "Light", light: true,
      colours: {
        bg: "#d7d7d7", fg: "#1b1b1b", surface: "#ebebeb", selected: "#d5d5d5", code: "#cbcbcb",
        accent: "#00525a", success: "#1f6b2b", warning: "#8e5f00", danger: "#a3192e",
        // syntect's InspiredGitHub, which Match app picks on a light tone.
        "syn-plain": "#323232", "syn-keyword": "#a71d5d", "syn-fn": "#795da3", "syn-method": "#63a35c",
        "syn-type": "#0086b3", "syn-number": "#0086b3", "syn-self": "#323232",
        ...terminalColours(palette("Light")),
      },
    },
    ...NAMED_THEMES.map(([key, name, variant]) => {
      const { fg, bg, ansi, light } = palette(variant);
      return {
        key, name, light,
        colours: {
          bg, fg, accent: ansi[4], success: ansi[2], warning: ansi[3], danger: ansi[1],
          // Match app's syntax theme from the same palette.
          "syn-plain": fg, "syn-keyword": ansi[5], "syn-fn": ansi[4], "syn-method": ansi[4],
          "syn-type": ansi[6], "syn-number": ansi[3], "syn-self": ansi[5],
          ...terminalColours(palette(variant)),
        },
      };
    }),
  ];
}

// The app's icons as <symbol>s, recoloured to follow the text where the app
// draws them in black (or, for COSMIC's symbolic icons, #232323), so one
// sprite serves every window.
export function iconSprite(names) {
  const available = new Set(readdirSync(ICON_DIR).map((file) => file.replace(/\.svg$/, "")));
  const symbols = names.map((name) => {
    const source = WINDOW_ICONS[name] ?? (available.has(name) && new URL(`${name}.svg`, ICON_DIR));
    if (!source) throw new Error(`the app has no ${name} icon`);
    const svg = readFileSync(source, "utf8").replace(/<!--[\s\S]*?-->/g, "");
    const viewBox = svg.match(/viewBox="([^"]+)"/)[1];
    const rootAttributes = svg.match(/<svg([^>]*)>/)[1].replace(/\s(xmlns|viewBox)="[^"]*"/g, "");
    const body = svg.replace(/^[\s\S]*?<svg[^>]*>/, "").replace(/<\/svg>\s*$/, "");
    const paint = (text) => text.replace(/"(black|#232323)"/g, '"currentColor"');
    return `<symbol id="app-icon-${name}" viewBox="${viewBox}"><g${paint(rootAttributes)}>${paint(body)}</g></symbol>`;
  });
  return `<svg class="app-icon-sprite" aria-hidden="true" focusable="false">${symbols.join("")}</svg>`;
}

const ICONS = [
  "claude", "codex", "antigravity", "muse", "omp", "settings", "alarm", "board", "sidebar", "inbox", "branch",
  "search", "plus", "check", "chevron-down", "chevron-right", "attention", "microphone",
  "terminal", "edit", "split-panel", "close", "diff", "plan", "window-minimize", "window-maximize", "window-close", "chat",
];

const i = (name, className = "") => `<svg class="i${className ? ` ${className}` : ""}"><use href="#app-icon-${name}" /></svg>`;
const row = (icon, title, extra = "", className = "") =>
  `<div class="a-row${className ? ` ${className}` : ""}">${icon}<span class="a-title">${escapeHtml(title)}</span>${extra}</div>`;
const badge = (count) => `<span class="a-badge">${count}</span>`;
const ring = (value, className = "") => `<span class="a-ring${className ? ` ${className}` : ""}" style="--v:${value}"></span>`;
const project = (name, colours) =>
  `<div class="a-project"><span class="a-avatar" style="--a:${colours[0]};--b:${colours[1]}"></span><b>${name}</b>${i("chevron-down", "a-dim")}</div>`;

// One window, the same in every theme; only the custom properties change.
function windowHtml() {
  const sidebar = `
    <aside class="a-sidebar">
      <div class="a-sidebar-head"><b>Projects</b><span class="a-tools">${i("attention")}${i("search")}${i("plus")}</span></div>
      ${project("acme-api", ["#e0457b", "#7a2a6b"])}
      ${row(i("claude"), "Fix the token refresh race", `<span class="a-spin"></span>`, "a-selected")}
      ${row(i("codex"), "Add a regression test for the race", badge(1))}
      ${row(i("antigravity"), "Migrate invoices to the new ledger", `<span class="a-ask">${i("attention")}</span>`)}
      ${project("web-dashboard", ["#2aa7e0", "#1c4f8a"])}
      ${row(i("claude"), "Review the pagination cursor", i("check", "a-ok"))}
      ${row(i("muse"), "Speed up the dashboard's first paint", `<span class="a-spin"></span>`)}
      ${row(i("chat"), "Add an audit export endpoint")}
      ${project("ml-pipeline", ["#3fb58a", "#1f5f4f"])}
      ${row(i("omp"), "Stop the cache stampede", badge(2))}
      ${row(i("claude"), "Add a held-out eval split")}
      ${row(i("terminal"), "uv run train.py --resume")}
    </aside>`;

  const chat = `
    <section class="a-pane a-chat">
      <div class="a-user">Fix the token refresh race in the auth middleware, then run the focused tests.</div>
      <div class="a-tool">${i("edit")}<span>Edited 2 files, ran 3 commands, read 4 files</span>${i("check", "a-ok a-push")}${i("chevron-right", "a-dim")}</div>
      <p>Found it. Two requests that arrive while a token is expiring both see the old token, and the second refresh revokes the one the first just stored. The fix keeps the token behind the refresh lock:</p>
      <pre class="a-code"><span class="k">pub async fn</span> <span class="f">current_token</span>(&amp;<span class="s">self</span>) -&gt; <span class="t">Result</span>&lt;<span class="t">Token</span>&gt; {
    <span class="k">let mut</span> slot = <span class="s">self</span>.slot.<span class="m">lock</span>().<span class="k">await</span>;
    <span class="k">if</span> slot.<span class="m">expires_within</span>(<span class="t">Duration</span>::<span class="m">from_secs</span>(<span class="n">30</span>)) {
        *slot = <span class="s">self</span>.client.<span class="m">refresh</span>(&amp;slot.refresh_token).<span class="k">await</span>?;
    }
    <span class="t">Ok</span>(slot.<span class="m">clone</span>())
}</pre>
      <div class="a-diff"><div class="a-diff-head">${i("diff")}<span>src/auth/refresh.rs</span><span class="a-plus">+18</span><span class="a-minus">−4</span></div><div class="a-del">-    let token = self.slot.read().await.clone();</div><div class="a-add">+    let mut slot = self.slot.lock().await;</div></div>
      <div class="a-plan"><div class="a-plan-head">${i("plan")}<b>Plan</b><span class="a-dim">2 of 3</span></div>
        <div class="a-step a-done">${i("check")}Reproduce with 50 concurrent requests</div>
        <div class="a-step a-done">${i("check")}Hold the token behind the refresh lock</div>
        <div class="a-step"><span class="a-spin"></span>Run the focused auth tests</div></div>
      <div class="a-composer"><div class="a-input">${i("plus", "a-dim")}<span>Message</span>${i("microphone", "a-dim")}</div>
        <div class="a-chips"><span>${i("branch")}fix/token-refresh</span><span>${ring(0.59)}Work</span><span class="a-right">${i("claude")}Opus 5.5 ${i("chevron-down", "a-dim")}</span><span>Ask before edits ${i("chevron-down", "a-dim")}</span></div></div>
    </section>`;

  const terminal = `
    <section class="a-pane a-term"><pre><span class="tb">~/acme-api</span> <span class="tm">fix/token-refresh</span> <span class="tg">❯</span> cargo test auth::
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

<span class="tb">~/acme-api</span> <span class="tm">fix/token-refresh</span> <span class="ty">±</span> <span class="tg">❯</span> git diff --stat
 src/auth/refresh.rs   | 22 <span class="tg">++++++++++</span><span class="tr">---</span>
 tests/refresh_race.rs | 41 <span class="tg">++++++++++++++</span>
 2 files changed, <span class="tg">63 insertions(+)</span>, <span class="tr">4 deletions(-)</span>

<span class="tb">~/acme-api</span> <span class="tm">fix/token-refresh</span> <span class="ty">±</span> <span class="tg">❯</span> <span class="a-cursor"></span></pre></section>`;

  return `
  <div class="a-window" aria-hidden="true">
    <header class="a-titlebar">
      <span class="a-tools">${i("settings")}${i("alarm")}${i("board")}</span>${i("sidebar", "a-dim")}
      <span class="a-tab a-tab-on">${i("claude")}Fix the token refresh race${i("close", "a-dim")}</span>
      <span class="a-tab">${i("terminal")}cargo test auth::</span>
      <span class="a-tab">${i("codex")}Add a regression test ${badge(1)}</span>
      ${i("plus", "a-dim")}
      <span class="a-tools a-end">${i("split-panel")}${i("branch")}${i("diff")}${i("inbox")}</span>
      <span class="a-tools a-controls">${i("window-minimize")}${i("window-maximize")}${i("window-close")}</span>
    </header>
    <div class="a-body">${sidebar}${chat}${terminal}</div>
    <footer class="a-status">
      <span>${i("claude")}${ring(0.59)}59% left · 2d 19h</span>
      <span>${i("codex")}${ring(0.65)}65% left · 3d 21h</span>
      <span>${i("antigravity")}${ring(0.86)}5-hour: 14% used</span>
      <span class="a-right">${ring(0.18, "a-quiet")}CPU 18%</span><span>${ring(0.42, "a-quiet")}RAM 42%</span><span>This device</span>
    </footer>
  </div>`;
}

const style = (colours) => Object.entries(colours).map(([name, value]) => `--t-${name}:${value}`).join(";");

// The stack of windows, its caption and its swatches. The page supplies the
// section heading, which sits inside the pinned area so it stays in view.
export function renderThemeShowcase(head, list = themes()) {
  const window = windowHtml();
  const cards = list.map((theme, index) => `
            <li class="theme-card${theme.light ? " is-light" : ""}" data-theme="${theme.key}"${index === 0 ? " data-active" : ""}>
              <div class="theme-frame" role="img" aria-label="cagents in the ${escapeHtml(theme.name)} theme" style="${style(theme.colours)}">${window}</div>
              <p class="theme-card-name">${escapeHtml(theme.name)}</p>
            </li>`).join("");
  const picks = list.map((theme, index) => `
                <button type="button" data-index="${index}" style="--swatch:${theme.colours.bg};--dot:${theme.colours.accent}" aria-label="${escapeHtml(theme.name)}" title="${escapeHtml(theme.name)}" aria-pressed="${index === 0}" tabindex="${index === 0 ? 0 : -1}"><span></span></button>`).join("");
  return `${iconSprite(ICONS)}
        <div class="theme-showcase" style="--count:${list.length}">
          <div class="theme-pin">
${head}
            <ol class="theme-track">${cards}
            </ol>
            <div class="theme-caption">
              <p class="theme-name" aria-hidden="true">${escapeHtml(list[0].name)}</p>
              <div class="theme-picks" role="group" aria-label="Themes">${picks}
              </div>
              <p class="visually-hidden" aria-live="polite"></p>
            </div>
          </div>
        </div>`;
}
