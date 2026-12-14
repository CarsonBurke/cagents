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
//   terminal's Dark and Light palettes on the app's own background.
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
        "term-bg": "#1b1b1b",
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
        "term-bg": "#d7d7d7",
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

// The stack of windows, its caption and its swatches. The page supplies the
// section heading, which sits inside the pinned area so it stays in view.
export function renderThemeShowcase(head, list = themes()) {
  const window = windowHtml(SHOWCASE);
  const cards = list.map((theme, index) => `
            <li class="theme-card${theme.light ? " is-light" : ""}" data-theme="${theme.key}"${index === 0 ? " data-active" : ""}>
              <div class="theme-frame" role="img" aria-label="cagents in the ${escapeHtml(theme.name)} theme" style="${style(theme.colours)}">${window}</div>
              <p class="theme-card-name">${escapeHtml(theme.name)}</p>
            </li>`).join("");
  const picks = list.map((theme, index) => `
                <button type="button" data-index="${index}" style="--swatch:${theme.colours.bg};--dot:${theme.colours.accent}" aria-label="${escapeHtml(theme.name)}" title="${escapeHtml(theme.name)}" aria-pressed="${index === 0}" tabindex="${index === 0 ? 0 : -1}"><span></span></button>`).join("");
  return `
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

// The hero: the app in Dark or Light, following the page, and live. The
// icon sprite it carries serves the showcase further down too.
export function renderHeroWindow(list = themes()) {
  const [dark, light] = ["dark", "light"].map((key) => list.find((theme) => theme.key === key));
  return `${iconSprite(ICONS)}
          <style>.theme-frame.hero-frame{${style(dark.colours)}}@media (prefers-color-scheme: light){.theme-frame.hero-frame{${style(light.colours)}}}</style>
          <div class="theme-frame hero-frame" role="group" aria-label="A preview of cagents you can click through: a channel where Claude Code builds a change while Codex reviews it">${windowHtml(HERO, { interactive: true })}</div>`;
}
