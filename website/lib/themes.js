// The home page's theme showcase: one cagents window, drawn in HTML and
// coloured the way the app colours itself.
//
// - Icons are the app's own, from crates/cagents-ui-kit/src/icons.
// - Palettes are read from src/terminal/theme.rs at build time, so the page
//   can't drift from the app. A named app theme (AppTheme::resolve in
//   src/settings.rs) takes its palette's background and text, surfaces mixed
//   toward the text, and its ANSI blue, green, yellow and red as accent,
//   success, warning and destructive; its terminals use the same palette.
// - Dark and Light are COSMIC's own surfaces, sampled from the app, in the
//   app's default accent, read from src/settings.rs. Their terminals draw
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

// The accent the app's Dark and Light themes take where nobody chose one:
// DEFAULT_ACCENT_ON_DARK and DEFAULT_ACCENT_ON_LIGHT in src/settings.rs.
export function defaultAccents(source = readFileSync(new URL("src/settings.rs", REPOSITORY), "utf8")) {
  const read = (name) => {
    const found = source.match(new RegExp(`const ${name}: \\(u8, u8, u8\\) = \\((0x[0-9a-fA-F]{2}), (0x[0-9a-fA-F]{2}), (0x[0-9a-fA-F]{2})\\);`));
    if (!found) throw new Error(`settings.rs has no ${name}`);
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

// TerminalPalette::on_pane in src/terminal/theme.rs, for the terminals of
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

export function themes(palettes = terminalPalettes(), accents = defaultAccents()) {
  const palette = (name) => {
    if (!palettes[name]) throw new Error(`theme.rs has no ${name} palette`);
    return palettes[name];
  };
  return [
    {
      key: "dark", name: "Dark", light: false,
      colours: {
        bg: "#1b1b1b", fg: "#e2e2e2", surface: "#272727", selected: "#3d3d3d", code: "#131313",
        accent: accents.dark, success: "#7ed383", warning: "#f7e062", danger: "#ff8686",
        // syntect's base16 Ocean, which Match app picks on a dark tone.
        "syn-plain": "#c0c5ce", "syn-keyword": "#b48ead", "syn-fn": "#8fa1b3", "syn-method": "#8fa1b3",
        "syn-type": "#c0c5ce", "syn-number": "#d08770", "syn-self": "#bf616a",
        ...terminalColours(onPane(palette("Dark"), { bg: "#1b1b1b", fg: "#e2e2e2" })),
      },
    },
    {
      key: "light", name: "Light", light: true,
      colours: {
        bg: "#d7d7d7", fg: "#1b1b1b", surface: "#ebebeb", selected: "#d5d5d5", code: "#cbcbcb",
        accent: accents.light, success: "#1f6b2b", warning: "#8e5f00", danger: "#a3192e",
        // syntect's InspiredGitHub, which Match app picks on a light tone.
        "syn-plain": "#323232", "syn-keyword": "#a71d5d", "syn-fn": "#795da3", "syn-method": "#63a35c",
        "syn-type": "#0086b3", "syn-number": "#0086b3", "syn-self": "#323232",
        ...terminalColours(onPane(palette("Light"), { bg: "#d7d7d7", fg: "#1b1b1b" })),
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
          <style>.theme-frame.hero-frame{${style(dark.colours)}}@media (prefers-color-scheme: light){.theme-frame.hero-frame{${style(light.colours)}}}</style>
          <div class="theme-frame hero-frame" role="group" aria-label="A preview of cagents you can click through: a channel where Claude Code builds a change while Codex reviews it" aria-describedby="hero-window-keys">${windowHtml(HERO, { interactive: true })}</div>
          <p id="hero-window-keys" class="visually-hidden">The window is one stop for the Tab key; arrow keys move between its controls.</p>`;
}
