// The home page's theme showcase: one cagents window, drawn in HTML and
// coloured the way the app colours itself.
//
// - Icons are the app's own, from crates/cagents-ui-kit/src/icons.
// - Palettes are read from crates/cagents-settings/src/theme.rs at build time, so the page
//   can't drift from the app. A named app theme (AppTheme::resolve in
//   crates/cagents-settings/src/lib.rs) takes its palette's background and text, surfaces mixed
//   toward the text, and its ANSI blue, green, yellow and red as accent,
//   success, warning and destructive; its terminals use the same palette.
// - Dark and Light are COSMIC's own surfaces, sampled from the app, in the
//   app's default accent, read from crates/cagents-settings/src/lib.rs. Their terminals draw
//   the Dark and Light palettes on the pane, as onPane does.
import { readdirSync, readFileSync } from "node:fs";
import { escapeHtml } from "./html.js";
import { ICONS, windowHtml } from "./app-window.js";
import { HERO, SHOWCASE } from "./app-scenes.js";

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
export function terminalPalettes(source = readFileSync(new URL("crates/cagents-settings/src/theme.rs", REPOSITORY), "utf8")) {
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

// The accent the app's Dark and Light themes take where nobody chose one:
// DEFAULT_ACCENT_ON_DARK and DEFAULT_ACCENT_ON_LIGHT in crates/cagents-settings/src/lib.rs.
export function defaultAccents(source = readFileSync(new URL("crates/cagents-settings/src/lib.rs", REPOSITORY), "utf8")) {
  const read = (name) => {
    const found = source.match(new RegExp(`const ${name}: \\(u8, u8, u8\\) = \\((0x[0-9a-fA-F]{2}), (0x[0-9a-fA-F]{2}), (0x[0-9a-fA-F]{2})\\);`));
    if (!found) throw new Error(`cagents-settings has no ${name}`);
    return `#${found.slice(1).map((channel) => channel.slice(2).toLowerCase()).join("")}`;
  };
  return { dark: read("DEFAULT_ACCENT_ON_DARK"), light: read("DEFAULT_ACCENT_ON_LIGHT") };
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

// TerminalPalette::on_pane in crates/cagents-settings/src/theme.rs, for the terminals of
// an app theme whose colours COSMIC supplies: the palette takes the pane's
// background and text, and each ANSI colour that reads worse on the pane
// than on its own background moves, keeping its hue, until it reads as well
// again, up to 7:1 or the pane's own text.
const READABLE_CONTRAST = 7;
const channels = (colour) => [1, 3, 5].map((at) => parseInt(colour.slice(at, at + 2), 16));
const linear = (colour) => channels(colour).map((channel) => {
  const c = channel / 255;
  return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
});
// Rounds each channel the way that keeps the contrast it was moved to.
const fromLinear = (values, roundUp) => `#${values.map((value) => {
  const c = Math.min(Math.max(value, 0), 1);
  const encoded = (c <= 0.0031308 ? c * 12.92 : 1.055 * c ** (1 / 2.4) - 0.055) * 255;
  return Math.min(Math.max(roundUp ? Math.ceil(encoded) : Math.floor(encoded), 0), 255).toString(16).padStart(2, "0");
}).join("")}`;
const luminance = (colour) => {
  const [r, g, b] = linear(colour);
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
};
const contrastOf = (a, b) => (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
export const contrast = (a, b) => contrastOf(luminance(a), luminance(b));

// The colour moved away from `ground` just far enough to read at `ratio`,
// on its own side of the ground where that side can reach it.
export function keepingContrast(colour, ground, ratio) {
  const own = luminance(colour);
  const base = luminance(ground);
  if (contrastOf(own, base) >= ratio) return colour;
  const darker = (base + 0.05) / ratio - 0.05;
  const lighter = ratio * (base + 0.05) - 0.05;
  const reachesDarker = darker >= 0;
  const reachesLighter = lighter <= 1;
  const darken = reachesDarker && reachesLighter ? own < base
    : reachesDarker !== reachesLighter ? reachesDarker
    : contrastOf(0, base) >= contrastOf(1, base);
  const values = linear(colour);
  if (darken) {
    const target = Math.max(darker, 0);
    return own <= target ? colour : fromLinear(values.map((c) => (c * target) / own), false);
  }
  // Scale the light up until a channel is full, then mix in white.
  const target = Math.min(lighter, 1);
  const scale = own > 0 ? Math.min(target / own, 1 / Math.max(...values)) : 1;
  const reached = own * scale;
  const share = reached < target ? (target - reached) / (1 - reached) : 0;
  return fromLinear(values.map((c) => c * scale + (1 - c * scale) * share), true);
}

export function onPane(palette, pane) {
  const ceiling = Math.min(contrast(pane.fg, pane.bg), READABLE_CONTRAST);
  return {
    ...palette, fg: pane.fg, bg: pane.bg,
    ansi: palette.ansi.map((colour) => keepingContrast(colour, pane.bg, Math.min(contrast(colour, palette.bg), ceiling))),
  };
}

// The terminal's colours, as a theme's custom properties.
const terminalColours = ({ fg, bg, ansi }) => ({
  "term-bg": bg, "term-fg": fg, "term-red": ansi[1], "term-green": ansi[2], "term-yellow": ansi[3],
  "term-blue": ansi[4], "term-magenta": ansi[5], "term-cyan": ansi[6],
});

// --- Edit cards' colours ---------------------------------------------------
//
// How the app colours an edit card's lines (diff_view.rs's DiffPalette and
// styled_line_spans): an added or removed row is the surface mixed 22% of
// the way toward the success or destructive colour, a replaced line's
// changed words lie on that tint mixed a further 24% (18% on a light theme)
// toward it, and each token's syntax colour, or the theme's text where its
// syntax gives none, moves toward black or white only as far as it takes to
// read at 4.5:1 on whichever ground it is drawn on.

const TEXT_CONTRAST = 4.5;
const rgb = (colour) => channels(colour).map((channel) => channel / 255);
const hexOf = (values) => `#${values.map((value) => Math.round(Math.min(Math.max(value, 0), 1) * 255).toString(16).padStart(2, "0")).join("")}`;
// `over` mixed into `under` by `amount`, in sRGB, as design::mix does.
const mixed = (under, over, amount) => under.map((channel, index) => channel * (1 - amount) + over[index] * amount);

// syntax_theme::readable: `foreground` moved toward black or white,
// whichever the first ground contrasts with more, only as far as it takes
// to read on every ground; found by halving the share twelve times. In
// single precision, as the app works it out, so each colour lands on the
// same byte.
const f32 = Math.fround;
const linear32 = (u) => (u < 0.04045 ? f32(u / 12.92) : f32(f32(f32(u + 0.055) / 1.055) ** 2.4));
const luminance32 = (values) => {
  const [r, g, b] = values.map(linear32);
  return f32(f32(f32(f32(0.2126) * r) + f32(f32(0.7152) * g)) + f32(f32(0.0722) * b));
};
const contrast32 = (a, b) => {
  const [x, y] = [luminance32(a), luminance32(b)];
  return f32(f32(Math.max(x, y) + 0.05) / f32(Math.min(x, y) + 0.05));
};
const toward32 = (from, to, amount) => from.map((channel, index) => f32(channel + f32(f32(to[index] - channel) * amount)));
function readable(foreground, grounds) {
  [foreground, ...grounds] = [foreground, ...grounds].map((colour) => colour.map(f32));
  const legible = (colour) => grounds.every((ground) => contrast32(colour, ground) >= TEXT_CONTRAST);
  if (legible(foreground)) return foreground;
  const target = contrast32([0, 0, 0], grounds[0]) >= contrast32([1, 1, 1], grounds[0]) ? [0, 0, 0] : [1, 1, 1];
  let [short, enough] = [0, 1];
  for (let step = 0; step < 12; step += 1) {
    const share = f32(f32(short + enough) * 0.5);
    if (legible(toward32(foreground, target, share))) enough = share;
    else short = share;
  }
  return toward32(foreground, target, enough);
}

// Each scope lib/edit-card.js names, as [colour, bold, italic]; a missing
// colour draws in the theme's text. syntect's base16-ocean.dark and
// InspiredGitHub, which Match app picks for Dark and Light, colour them so.
const OCEAN = {
  storage: ["#b48ead"], keyword: ["#b48ead"], operator: ["#c0c5ce"], self: ["#bf616a"], method: ["#96b5b4"],
  definition: ["#8fa1b3"], number: ["#d08770"], comment: ["#65737e"], quote: ["#c0c5ce"], string: ["#a3be8c"],
  parameter: ["#bf616a"], attribute: ["#bf616a"], builtin: [],
};
const INSPIRED_GITHUB = {
  storage: ["#a71d5d", true], keyword: ["#a71d5d", true], operator: ["#a71d5d", true], self: ["#323232"], method: ["#62a35c"],
  definition: ["#795da3", true], number: ["#0086b3"], comment: ["#969896", false, true], quote: ["#183691"], string: ["#183691"],
  parameter: ["#323232"], attribute: ["#323232"], builtin: ["#0086b3"],
};

// The palette Match app generates from a named theme's terminal palette
// (syntax_theme.rs's from_palette): each role takes an ANSI colour, moved
// just far enough to read on the pane and on code's raised surfaces, each
// channel rounded the way it moved.
export function generatedSyntax({ fg, bg, ansi }) {
  const [foreground, background] = [rgb(fg), rgb(bg)];
  // Mixed to whole bytes, as syntax_theme.rs mixes.
  const grounds = [background, rgb(hexOf(mixed(background, foreground, 0.1)))];
  const role = (wanted) => {
    const read = readable(wanted, grounds);
    if (read.every((value, index) => value === f32(wanted[index]))) return hexOf(wanted);
    return `#${read.map((value, index) => Math.min(Math.max(value > wanted[index] ? Math.ceil(value * 255) : Math.floor(value * 255), 0), 255).toString(16).padStart(2, "0")).join("")}`;
  };
  const [keyword, fn, type, constant, string] = [5, 4, 6, 3, 2].map((index) => role(rgb(ansi[index])));
  const plain = role(foreground);
  return {
    storage: [keyword], keyword: [keyword], self: [keyword], operator: [plain], method: [fn], definition: [fn],
    number: [constant], comment: [role(rgb(hexOf(mixed(foreground, background, 0.45)))), false, true], quote: [string], string: [string],
    parameter: [], attribute: [], builtin: [type],
  };
}

export const EDIT_SCOPES = ["plain", ...Object.keys(OCEAN)];
// The grounds a card's code is drawn on: added and removed rows, the words a
// replaced line changed on each, and a new file's plain rows.
export const EDIT_GROUNDS = ["add", "del", "add-em", "del-em", "code"];

// A theme's colours with its edit cards' added: their surfaces, row tints,
// and each scope's colour, with its correction on each ground where it
// needs one.
function editCardColours({ light, colours, syntax }) {
  const [bg, fg, success, danger] = [colours.bg, colours.fg, colours.success, colours.danger].map(rgb);
  const row = (hue) => mixed(bg, hue, 0.22);
  const emphasis = (hue) => mixed(row(hue), hue, light ? 0.18 : 0.24);
  const grounds = { add: row(success), del: row(danger), "add-em": emphasis(success), "del-em": emphasis(danger), code: bg };
  const added = {
    raised: hexOf(mixed(bg, fg, 0.045)),
    hairline: hexOf(mixed(bg, fg, 0.12 * 0.8)),
    "diff-add": hexOf(grounds.add), "diff-del": hexOf(grounds.del),
    "diff-add-em": hexOf(grounds["add-em"]), "diff-del-em": hexOf(grounds["del-em"]),
  };
  // Every theme sets every one of these, since a window that changes theme
  // keeps whatever the theme before it set and this one left alone.
  for (const scope of EDIT_SCOPES) {
    const [colour, bold, italic] = syntax[scope] ?? [];
    const base = colour ?? colours.fg;
    added[`b-${scope}`] = bold ? "700" : "400";
    added[`i-${scope}`] = italic ? "italic" : "normal";
    for (const [name, ground] of Object.entries(grounds)) added[`${name}-${scope}`] = hexOf(readable(rgb(base), [ground]));
  }
  return added;
}

const withEditCards = (list) => list.map((theme) => ({ ...theme, colours: { ...theme.colours, ...editCardColours(theme) } }));

// The rules that draw each scope in its theme's colour on each ground,
// which every window carries.
export const editCardRules = () => EDIT_SCOPES.map((scope) => [
  `.a-diff .s-${scope}{font-weight:var(--t-b-${scope});font-style:var(--t-i-${scope})}`,
  ...EDIT_GROUNDS.map((ground) => {
    const [row, em] = ground.split("-");
    const selector = ground === "code" ? `.a-plain .s-${scope}` : em ? `.a-${row} .a-em.s-${scope}` : `.a-${row} .s-${scope}:not(.a-em)`;
    return `${selector}{color:var(--t-${ground}-${scope})}`;
  }),
]).flat().join("");

export function themes(palettes = terminalPalettes(), accents = defaultAccents()) {
  const palette = (name) => {
    if (!palettes[name]) throw new Error(`theme.rs has no ${name} palette`);
    return palettes[name];
  };
  return withEditCards([
    {
      key: "dark", name: "Dark", light: false,
      colours: {
        bg: "#1b1b1b", fg: "#e2e2e2", surface: "#272727", selected: "#3d3d3d", code: "#131313",
        // COSMIC's bright green and red (cosmic-theme's dark.ron).
        accent: accents.dark, success: "#5edb8c", warning: "#f7e062", danger: "#ffa09a",
        // syntect's base16 Ocean, which Match app picks on a dark tone.
        "syn-plain": "#c0c5ce", "syn-keyword": "#b48ead", "syn-fn": "#8fa1b3", "syn-method": "#8fa1b3",
        "syn-type": "#c0c5ce", "syn-number": "#d08770", "syn-self": "#bf616a",
        ...terminalColours(onPane(palette("Dark"), { bg: "#1b1b1b", fg: "#e2e2e2" })),
      },
      syntax: OCEAN,
    },
    {
      key: "light", name: "Light", light: true,
      colours: {
        bg: "#d7d7d7", fg: "#1b1b1b", surface: "#ebebeb", selected: "#d5d5d5", code: "#cbcbcb",
        // COSMIC's bright green and red (cosmic-theme's light.ron).
        accent: accents.light, success: "#00572c", warning: "#8e5f00", danger: "#890418",
        // syntect's InspiredGitHub, which Match app picks on a light tone.
        "syn-plain": "#323232", "syn-keyword": "#a71d5d", "syn-fn": "#795da3", "syn-method": "#63a35c",
        "syn-type": "#0086b3", "syn-number": "#0086b3", "syn-self": "#323232",
        ...terminalColours(onPane(palette("Light"), { bg: "#d7d7d7", fg: "#1b1b1b" })),
      },
      syntax: INSPIRED_GITHUB,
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
        syntax: generatedSyntax(palette(variant)),
      };
    }),
  ]);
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

const style = (colours) => Object.entries(colours).map(([name, value]) => `--t-${name}:${value}`).join(";");

// Render the scene once. A palette colours both its swatch and, when
// selected, the window. Native radios handle the arrow keys without scripts.
export function renderThemeShowcase(head, list = themes()) {
  const initial = list.find(({ key }) => key === "catppuccin_mocha") ?? list[0];
  const choices = list.map(({ key, name }) => `
            <label>
              <input class="visually-hidden" type="radio" name="preview-theme" value="${key}"${key === initial.key ? " checked" : ""} />
              <span class="theme-option"><span class="theme-palette"></span>${escapeHtml(name)}</span>
            </label>`).join("");
  const rules = list.map(({ key, colours, light }) => {
    const selected = `input[value="${key}"]`;
    const code = light && !colours.code ? ";--t-code:color-mix(in srgb, var(--t-fg) 7%, var(--t-bg))" : "";
    return `.theme-showcase ${selected} + .theme-option,
            .theme-showcase:has(${selected}:checked) .theme-frame {${style(colours)}${code}}`;
  }).join("\n");
  return `
        <div class="theme-showcase">
${head}
          <style>
            ${editCardRules()}
            .theme-showcase .theme-frame {${style(initial.colours)}}
            ${rules}
          </style>
          <fieldset class="theme-picker">
            <legend class="visually-hidden">Preview an app theme</legend>${choices}
          </fieldset>
          <div class="theme-frame" role="img" aria-label="cagents workspace in the selected theme">${windowHtml(SHOWCASE)}</div>
        </div>`;
}

// The hero: the app in Dark or Light, following the page, and live. The
// icon sprite it carries serves the showcase further down too.
export function renderHeroWindow(list = themes()) {
  const [dark, light] = ["dark", "light"].map((key) => list.find((theme) => theme.key === key));
  return `${iconSprite(ICONS)}
          <style>${editCardRules()}.theme-frame.hero-frame{${style(dark.colours)}}@media (prefers-color-scheme: light){.theme-frame.hero-frame{${style(light.colours)}}}</style>
          <div class="theme-frame hero-frame" role="group" aria-label="A preview of cagents you can click through: a channel where Claude Code builds a change while Codex reviews it" aria-describedby="hero-window-keys">${windowHtml(HERO, { interactive: true })}</div>
          <p id="hero-window-keys" class="visually-hidden">The window is one stop for the Tab key; arrow keys move between its controls.</p>`;
}
