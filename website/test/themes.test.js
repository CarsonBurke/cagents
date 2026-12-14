import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { HERO } from "../lib/app-scenes.js";
import { NAMED_THEMES, renderHeroWindow, renderThemeShowcase, terminalPalettes, themes } from "../lib/themes.js";

const settings = readFileSync(new URL("../../src/settings.rs", import.meta.url), "utf8");

test("the showcase reads every palette it draws from the app's terminal themes", () => {
  const palettes = terminalPalettes();
  for (const name of ["Dark", "Light", ...NAMED_THEMES.map(([, , variant]) => variant)]) {
    assert.ok(palettes[name], `theme.rs lost the ${name} palette`);
    assert.match(palettes[name].bg, /^#[0-9a-f]{6}$/i);
  }
  assert.equal(palettes.Dracula.bg, "#282a36");
  assert.equal(palettes.Dracula.ansi[4], "#bd93f9");
});

test("the showcase offers exactly the app's themes, in the settings' order", () => {
  // AppTheme's variants after System, with the TerminalTheme each resolves through.
  const variants = [...settings.matchAll(/Self::(\w+) => Some\(TerminalTheme::(\w+)\),/g)].map(([, app, terminal]) => [app, terminal]);
  assert.deepEqual(variants, NAMED_THEMES.map(([, , variant]) => [variant, variant]));
  for (const [key] of NAMED_THEMES) assert.match(settings, new RegExp(`=> "${key}"`), `settings.rs has no ${key} theme`);
  assert.deepEqual(themes().map(({ key }) => key).slice(0, 2), ["dark", "light"]);
});

test("each window is described once and its swatch names the same theme", () => {
  const html = renderThemeShowcase("<header></header>");
  const described = [...html.matchAll(/role="img" aria-label="cagents in the ([^"]+) theme"/g)].map(([, name]) => name);
  const swatches = [...html.matchAll(/<button type="button"[^>]*aria-label="([^"]+)"/g)].map(([, name]) => name);
  assert.equal(described.length, 9);
  assert.deepEqual(swatches, described);
  assert.equal([...html.matchAll(/tabindex="0"/g)].length, 1, "the swatches are one tab stop");
  // The hero carries the sprite both windows draw from.
  const sprite = renderHeroWindow();
  for (const [, icon] of `${html}${sprite}`.matchAll(/<use href="#app-icon-([\w-]+)"/g)) assert.match(sprite, new RegExp(`<symbol id="app-icon-${icon}"`));
});

test("every channel in the hero opens its own panes and tabs", () => {
  const html = renderHeroWindow();
  const channels = Object.keys(HERO.channels);
  const rows = [...html.matchAll(/<button type="button" class="a-row[^"]*" data-channel="([\w-]+)"/g)].map(([, key]) => key);
  assert.deepEqual(rows.toSorted(), channels.toSorted(), "one sidebar row per channel");
  for (const key of channels) {
    const sets = [...html.matchAll(new RegExp(`data-set="${key}"`, "g"))];
    assert.equal(sets.length, 2, `${key} has a strip and a row of tabs`);
  }
  assert.equal([...html.matchAll(/aria-current="true"/g)].length, 1 + channels.length, "one current row, and one current tab per channel");
  assert.doesNotMatch(html, /class="a-window" aria-hidden/, "the hero is reachable");
});

test("each of the hero's pickers checks exactly the current choice", () => {
  const html = renderHeroWindow();
  const menus = [...html.matchAll(/<div class="a-menu" role="menu"[\s\S]*?<\/div>/g)].map(([menu]) => menu);
  assert.ok(menus.length >= 3 * 6);
  for (const menu of menus) assert.equal([...menu.matchAll(/aria-checked="true"/g)].length, 1, menu);
});
