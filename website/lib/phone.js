// The cagents Android app's Projects screen, drawn in HTML from the app's own
// source so the picture can't drift from the app:
//
// - Colours are read from mobile/androidApp/.../ui/Theme.kt at build time:
//   the app's own scheme for phones without dynamic colour, and its status
//   colours. The roles Theme.kt leaves to Material 3 take Material's
//   baseline values (BASELINE below).
// - Marks are the app's vector drawables (res/drawable), converted to SVG.
//   Material's own icons, which the app takes from material-icons-extended,
//   are copied below by name.
// - The navigation bar's places are read from Navigation.kt.
// - Sizes and type follow ProjectsScreen.kt, TopLevel.kt, DesktopMarks.kt,
//   Common.kt and Material 3's components, in dp and sp, on a 360 by 736 dp
//   phone; styles.css draws them (.ph-*).
//
// The screen shows the computer the home page's hero window shows
// (app-scenes.js's HERO): its projects and channels, in its sidebar's order,
// with what the phone marks of each.
import { readFileSync } from "node:fs";
import { HERO } from "./app-scenes.js";
import { code } from "./download.js";
import { escapeHtml } from "./html.js";
import { androidDownload, releaseVersion } from "./release.js";

const APP = new URL("../../mobile/androidApp/src/main/", import.meta.url);
const UI = new URL("kotlin/dev/cagents/mobile/android/ui/", APP);
const DRAWABLES = new URL("res/drawable/", APP);

// The phone, in dp: the screen and the bezel drawn around it.
export const PHONE = { width: 360, height: 736, bezel: 8 };

// Material 3's baseline scheme (androidx.compose.material3's
// ColorLightTokens and ColorDarkTokens) for the roles Theme.kt doesn't set.
const BASELINE = {
  light: {
    surface: "#fef7ff",
    onSurface: "#1d1b20",
    onSurfaceVariant: "#49454f",
    surfaceContainer: "#f3edf7",
    surfaceContainerHighest: "#e6e0e9",
    outlineVariant: "#cac4d0",
    secondary: "#625b71",
    secondaryContainer: "#e8def8",
    onSecondaryContainer: "#4a4458",
    tertiary: "#7d5260",
    error: "#b3261e",
    onError: "#ffffff",
  },
  dark: {
    surface: "#141218",
    onSurface: "#e6e0e9",
    onSurfaceVariant: "#cac4d0",
    surfaceContainer: "#211f26",
    surfaceContainerHighest: "#36343b",
    outlineVariant: "#49454f",
    secondary: "#ccc2dc",
    secondaryContainer: "#4a4458",
    onSecondaryContainer: "#e8def8",
    tertiary: "#efb8c8",
    error: "#f2b8b5",
    onError: "#601410",
  },
};

// `Color(0xAARRGGBB)`, `Color.White` or a constant Theme.kt names.
function colour(expression, named = {}) {
  const hex = expression.match(/^Color\(0x([0-9a-fA-F]{8})\)$/);
  if (hex) return `#${hex[1].slice(2).toLowerCase()}`;
  if (expression === "Color.White") return "#ffffff";
  if (expression === "Color.Black") return "#000000";
  if (named[expression]) return named[expression];
  throw new Error(`Theme.kt: can't read the colour ${expression}`);
}

// The app's colours for phones without dynamic colour, by Material role,
// with its status colours as attention, onAttention, working and success.
export function phoneSchemes(source = readFileSync(new URL("Theme.kt", UI), "utf8")) {
  const named = Object.fromEntries([...source.matchAll(/private val (\w+) = (Color\(0x[0-9a-fA-F]{8}\))/g)]
    .map(([, name, value]) => [name, colour(value)]));
  const scheme = (name) => {
    const body = source.match(new RegExp(`private val ${name} = \\w+ColorScheme\\(([\\s\\S]*?)\\n\\)`))?.[1];
    if (!body) throw new Error(`Theme.kt has no ${name}`);
    return Object.fromEntries(body.split("\n").map((line) => line.trim()).filter(Boolean).map((line) => {
      const [, role, value] = line.match(/^(\w+) = (.+?),?$/) ?? [];
      if (!role) throw new Error(`Theme.kt: can't read the ${name} line ${line}`);
      return [role, colour(value, named)];
    }));
  };
  // `val status = if (dark) { StatusColors(…) } else { StatusColors(…) }`
  const status = source.match(/val status = if \(dark\) \{\s*StatusColors\(([^)]*(?:\)[^)]*)*?)\)\s*\} else \{\s*StatusColors\(([\s\S]*?)\)\s*\}/);
  if (!status) throw new Error("Theme.kt has no status colours for dark and light");
  const statusColours = (args, roles) => {
    const values = args.split(/,(?![^(]*\))/).map((value) => value.trim());
    if (values.length !== 4) throw new Error(`Theme.kt: StatusColors takes 4 colours, not ${values.length}`);
    const [attention, onAttention, working, success] = values.map((value) => {
      const role = value.match(/^scheme\.(\w+)$/)?.[1];
      if (role && !roles[role]) throw new Error(`Theme.kt: no colour for scheme.${role}`);
      return role ? roles[role] : colour(value, named);
    });
    return { attention, onAttention, working, success };
  };
  const light = { ...BASELINE.light, ...scheme("LightFallback") };
  const dark = { ...BASELINE.dark, ...scheme("DarkFallback") };
  return {
    light: { ...light, ...statusColours(status[2], light) },
    dark: { ...dark, ...statusColours(status[1], dark) },
  };
}

// The navigation bar's places, in its order: Navigation.kt's Destination.
export function destinations(source = readFileSync(new URL("Navigation.kt", UI), "utf8")) {
  const body = source.match(/enum class Destination\([^)]*\) \{([\s\S]*?)\}/)?.[1];
  if (!body) throw new Error("Navigation.kt has no Destination");
  return [...body.matchAll(/(\w+)\("([^"]+)", \w+\)/g)].map(([, key, label]) => ({ key, label }));
}

// A vector drawable as SVG. An Icon tints every colour it draws with the
// tint (currentColor here); an Image keeps the drawable's own.
const argb = (value) => {
  const [, alpha, rgb] = value.match(/^#([0-9a-fA-F]{2})([0-9a-fA-F]{6})$/) ?? [];
  if (!rgb) throw new Error(`a drawable colour ${value} isn't #AARRGGBB`);
  return { colour: `#${rgb.toLowerCase()}`, opacity: parseInt(alpha, 16) / 255 };
};

export function drawableSvg(name, { tinted, source = readFileSync(new URL(`${name}.xml`, DRAWABLES), "utf8") }) {
  const attribute = (text, key) => text.match(new RegExp(`android:${key}="([^"]*)"`))?.[1];
  const unsupported = source.match(/<(?:group|clip-path)\b|android:(?:fillAlpha|strokeAlpha|trimPath\w*|alpha|tint)=/)?.[0];
  if (unsupported) throw new Error(`${name}.xml uses ${unsupported}, which drawableSvg doesn't draw`);
  const viewBox = `0 0 ${attribute(source, "viewportWidth")} ${attribute(source, "viewportHeight")}`;
  const gradients = [];
  const paths = [...source.matchAll(/<path\b([^>]*?)(?:\/>|>([\s\S]*?)<\/path>)/g)].map(([, attributes, inner = ""], index) => {
    const out = [`d="${attribute(attributes, "pathData")}"`];
    const paint = (key, svgKey) => {
      const value = attribute(attributes, key);
      if (!value) return false;
      const { colour, opacity } = argb(value);
      out.push(`${svgKey}="${tinted ? "currentColor" : colour}"`);
      if (opacity < 1) out.push(`${svgKey}-opacity="${+opacity.toFixed(3)}"`);
      return true;
    };
    let filled = paint("fillColor", "fill");
    const gradient = inner.match(/<gradient\b([^>]*)>([\s\S]*?)<\/gradient>/);
    if (gradient) {
      if (attribute(gradient[1], "type") !== "linear") throw new Error(`${name}: only linear gradients are drawn`);
      const id = `ph-${name}-${index}`;
      const stops = [...gradient[2].matchAll(/<item\b([^>]*)\/>/g)].map(([, item]) =>
        `<stop offset="${attribute(item, "offset")}" stop-color="${argb(attribute(item, "color")).colour}"/>`);
      const [x1, y1, x2, y2] = ["startX", "startY", "endX", "endY"].map((key) => attribute(gradient[1], key));
      gradients.push(`<linearGradient id="${id}" gradientUnits="userSpaceOnUse" x1="${x1}" y1="${y1}" x2="${x2}" y2="${y2}">${stops.join("")}</linearGradient>`);
      out.push(tinted ? `fill="currentColor"` : `fill="url(#${id})"`);
      filled = true;
    }
    if (!filled) out.push(`fill="none"`);
    if (paint("strokeColor", "stroke")) {
      out.push(`stroke-width="${attribute(attributes, "strokeWidth") ?? 0}"`);
      const cap = attribute(attributes, "strokeLineCap");
      const join = attribute(attributes, "strokeLineJoin");
      if (cap) out.push(`stroke-linecap="${cap}"`);
      if (join) out.push(`stroke-linejoin="${join}"`);
    }
    if (attribute(attributes, "fillType") === "evenOdd") out.push(`fill-rule="evenodd"`);
    return `<path ${out.join(" ")}/>`;
  });
  if (!paths.length) throw new Error(`${name}.xml draws nothing`);
  const defs = gradients.length ? `<defs>${gradients.join("")}</defs>` : "";
  return `<svg viewBox="${viewBox}" aria-hidden="true">${defs}${paths.join("")}</svg>`;
}

// Material's icons the screen uses, as androidx.compose.material.icons
// draws them on a 24-unit grid.
const MATERIAL = {
  "Filled.Folder": "M10 4H4c-1.1 0-1.99.9-1.99 2L2 18c0 1.1.9 2 2 2h16c1.1 0 2-.9 2-2V8c0-1.1-.9-2-2-2h-8l-2-2z",
  "Outlined.Inbox": "M19 3H4.99c-1.11 0-1.98.89-1.98 2L3 19c0 1.1.88 2 1.99 2H19c1.1 0 2-.9 2-2V5c0-1.11-.9-2-2-2zm0 16H5v-3h3.56c.69 1.19 1.97 2 3.45 2s2.75-.81 3.45-2H19v3zm0-5h-4.99c0 1.1-.9 2-2 2s-2-.9-2-2H5V5h14v9z",
  // material-icons-extended's outlined Work is drawn solid, as the app's
  // own screenshots show it.
  "Outlined.Work": "M20 6h-4V4c0-1.11-.89-2-2-2h-4c-1.11 0-2 .89-2 2v2H4c-1.11 0-1.99.89-1.99 2L2 19c0 1.11.89 2 2 2h16c1.11 0 2-.89 2-2V8c0-1.11-.89-2-2-2zm-6 0h-4V4h4v2z",
  "Outlined.Settings": "M19.43 12.98c.04-.32.07-.64.07-.98 0-.34-.03-.66-.07-.98l2.11-1.65c.19-.15.24-.42.12-.64l-2-3.46c-.09-.16-.26-.25-.44-.25-.06 0-.12.01-.17.03l-2.49 1c-.52-.4-1.08-.73-1.69-.98l-.38-2.65C14.46 2.18 14.25 2 14 2h-4c-.25 0-.46.18-.49.42l-.38 2.65c-.61.25-1.17.59-1.69.98l-2.49-1c-.06-.02-.12-.03-.18-.03-.17 0-.34.09-.43.25l-2 3.46c-.13.22-.07.49.12.64l2.11 1.65c-.04.32-.07.65-.07.98 0 .33.03.66.07.98l-2.11 1.65c-.19.15-.24.42-.12.64l2 3.46c.09.16.26.25.44.25.06 0 .12-.01.17-.03l2.49-1c.52.4 1.08.73 1.69.98l.38 2.65c.03.24.24.42.49.42h4c.25 0 .46-.18.49-.42l.38-2.65c.61-.25 1.17-.59 1.69-.98l2.49 1c.06.02.12.03.18.03.17 0 .34-.09.43-.25l2-3.46c.12-.22.07-.49-.12-.64l-2.11-1.65zm-1.98-1.71c.04.31.05.52.05.73 0 .21-.02.43-.05.73l-.14 1.13.89.7 1.08.84-.7 1.21-1.27-.51-1.04-.42-.9.68c-.43.32-.84.56-1.25.73l-1.06.43-.16 1.13-.2 1.35h-1.4l-.19-1.35-.16-1.13-1.06-.43c-.43-.18-.83-.41-1.23-.71l-.91-.7-1.06.43-1.27.51-.7-1.21 1.08-.84.89-.7-.14-1.13c-.03-.31-.05-.54-.05-.74s.02-.43.05-.73l.14-1.13-.89-.7-1.08-.84.7-1.21 1.27.51 1.04.42.9-.68c.43-.32.84-.56 1.25-.73l1.06-.43.16-1.13.2-1.35h1.39l.19 1.35.16 1.13 1.06.43c.43.18.83.41 1.23.71l.91.7 1.06-.43 1.27-.51.7 1.21-1.07.85-.89.7.14 1.13zM12 8c-2.21 0-4 1.79-4 4s1.79 4 4 4 4-1.79 4-4-1.79-4-4-4zm0 6c-1.1 0-2-.9-2-2s.9-2 2-2 2 .9 2 2-.9 2-2 2z",
  "Outlined.ExpandLess": "M12 8l-6 6 1.41 1.41L12 10.83l4.59 4.58L18 14z",
};

const material = (name, className) =>
  `<span class="${className}"><svg viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="${MATERIAL[name]}"/></svg></span>`;

// The navigation bar's icon for each place (Navigation.kt's
// destinationIcon): filled while it shows, else outlined. The screen shows
// Projects.
const DESTINATION_ICONS = {
  Projects: "Filled.Folder",
  Attention: "Outlined.Inbox",
  Work: "Outlined.Work",
  Settings: "Outlined.Settings",
};

// Provider marks drawn in the text's colour rather than their own
// (DesktopMarks.kt's providerArt).
const SYMBOLIC = new Set(["codex"]);

const mark = (name, className) => `<span class="${className}">${drawableSvg(name, { tinted: true })}</span>`;
const providerMark = (provider) =>
  `<span class="ph-provider${SYMBOLIC.has(provider) ? " ph-symbolic" : ""}">${drawableSvg(`ic_provider_${provider}`, { tinted: SYMBOLIC.has(provider) })}</span>`;

// Material's indeterminate CircularProgressIndicator, as ActivityMark draws
// work: 16dp, a 2dp stroke in the working colour.
const spinner = `<span class="ph-spinner"><svg viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="7" /></svg></span>`;

// A row's state mark (DesktopMarks.kt's RowStateMark).
const STATE_MARKS = {
  approval: "ic_mark_permission",
  plan: "ic_mark_plan",
  question: "ic_mark_question",
  waiting: "ic_mark_waiting",
};
const stateMark = (state) => state === "working" ? `<span class="ph-state">${spinner}</span>` : mark(STATE_MARKS[state], "ph-state");

// What the phone marks of a hero channel, as RowMark ranks its sessions: a
// request first, then work. The hero's unread marks have no counterpart on
// the phone.
const ROW_STATES = { permission: "approval", plan: "plan", question: "question" };
function rowState({ state = {} }) {
  if (state.waiting) return ROW_STATES[state.waiting] ?? "waiting";
  return state.working ? "working" : null;
}

// What a waiting row says beneath its title: the request's summary, as the
// computer sends it (src/chat/request_summary.rs), prefixed "Approve" for an
// approval (ProjectsScreen.kt's askText). A Codex command approval reads
// "Run: COMMAND"; a plan, its first line.
export const PHONE_ASKS = {
  certs: "Approve Run: kubectl -n staging rollout restart deployment/ingress",
  charts: "Read chart colours from the theme's CSS variables",
};

// The channel's row: its lead's mark with how many sessions are live, its
// title, and its state; beneath, what it asks when it waits on you.
function channelRow(key, channel) {
  const lead = channel.panes.find((pane) => pane.provider) ?? channel.panes[0];
  const leading = lead?.provider ? providerMark(lead.provider) : mark(lead ? "ic_mark_terminal" : "ic_mark_channel", "ph-glyph");
  const live = channel.panes.length > 1 ? `<span class="ph-live">${channel.panes.length > 9 ? "9+" : channel.panes.length}</span>` : "";
  const state = rowState(channel);
  const ask = state && state !== "working" ? PHONE_ASKS[key] : null;
  if (state && state !== "working" && !ask) throw new Error(`the phone has no summary of what ${key} asks`);
  return `<li class="ph-row${ask ? " ph-asks" : ""}"><span class="ph-lead">${leading}${live}</span><span class="ph-text"><span class="ph-title">${escapeHtml(channel.title)}</span>${ask ? `<span class="ph-ask">${escapeHtml(ask)}</span>` : ""}</span>${state ? stateMark(state) : ""}</li>`;
}

// A project's header, expanded, with its New channel plus: the phone was
// paired with leave to start work.
const projectHeader = (name) =>
  `<li class="ph-project">${mark("ic_mark_folder", "ph-folder")}<span class="ph-name">${escapeHtml(name)}</span>${mark("ic_mark_plus", "ph-plus")}${material("Outlined.ExpandLess", "ph-expand")}</li>`;

// The status bar's own glyphs: Wi-Fi and a full battery.
const STATUS = `<svg viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M12 21 23.6 7A17.6 17.6 0 0 0 12 3 17.6 17.6 0 0 0 .4 7z"/></svg><svg viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M15.67 4H14V2h-4v2H8.33C7.6 4 7 4.6 7 5.33v15.33C7 21.4 7.6 22 8.33 22h7.33c.74 0 1.34-.6 1.34-1.33V5.33C17 4.6 16.4 4 15.67 4z"/></svg>`;

export function phoneStyle(colours) {
  return Object.entries(colours).map(([role, value]) => `--ph-${role.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)}:${value}`).join(";");
}

// The palettes as a style element: dark as the page's default, light where
// the page is light. `schemes` limits it to one, as for a link preview.
export function phonePalette(schemes = ["dark", "light"]) {
  const palettes = phoneSchemes();
  return `<style>${schemes.map((scheme, index) => {
    const rule = `.ph{${phoneStyle(palettes[scheme])}}`;
    return index === 0 ? rule : `@media (prefers-color-scheme: ${scheme}){${rule}}`;
  }).join("")}</style>`;
}

// The Projects screen of a phone paired with the hero's computer.
// `computer` is the name the bar says it shows.
export function phoneScreen({ computer = "workstation", scene = HERO } = {}) {
  const asks = scene.projects.flatMap(({ channels }) => channels).filter((key) => {
    const state = rowState(scene.channels[key]);
    return state && state !== "working";
  });
  const items = scene.projects.flatMap(({ name, channels }) => [projectHeader(name), ...channels.map((key) => channelRow(key, scene.channels[key]))]);
  const nav = destinations().map(({ label }, index) => {
    const icon = material(DESTINATION_ICONS[label] ?? "Outlined.Work", "ph-nav-icon");
    // The Attention badge counts what waits on you (AttentionInbox.count).
    const badge = label === "Attention" && asks.length ? `<span class="ph-badge">${asks.length > 99 ? "99+" : asks.length}</span>` : "";
    return `<li${index === 0 ? ' class="ph-here"' : ""}><span class="ph-indicator">${icon}${badge}</span><span class="ph-label">${escapeHtml(label)}</span></li>`;
  });
  return `<div class="ph" aria-hidden="true">
            <div class="ph-screen">
              <div class="ph-status"><span>9:30</span><span class="ph-camera"></span><span class="ph-status-icons">${STATUS}</span></div>
              <div class="ph-bar"><span class="ph-heading">Projects</span><span class="ph-computer">On ${escapeHtml(computer)}</span></div>
              <ul class="ph-list">${items.join("")}</ul>
              <ul class="ph-nav">${nav.join("")}</ul>
              <span class="ph-handle"></span>
            </div>
          </div>`;
}

// What the picture shows, for the reader who can't see it: the scene's
// projects, and what in them waits on you.
const PROVIDERS = { claude: "Claude Code", codex: "Codex", antigravity: "Antigravity", muse: "Muse", omp: "Oh My Pi" };
const ASKS = { approval: "asks you to approve a command", plan: "waits for you to review its plan", question: "asks you a question", waiting: "waits for you" };
export function phoneAlt(scene = HERO) {
  const asks = scene.projects.flatMap(({ channels }) => channels).flatMap((key) => {
    const channel = scene.channels[key];
    const state = rowState(channel);
    if (!state || state === "working") return [];
    const provider = channel.panes.find((pane) => pane.provider)?.provider;
    if (!PROVIDERS[provider]) throw new Error(`phoneAlt has no name for the provider of ${key}`);
    return [`${PROVIDERS[provider]} ${ASKS[state]} in “${channel.title}”`];
  });
  const list = (items) => items.length > 1 ? `${items.slice(0, -1).join(", ")} and ${items.at(-1)}` : items[0];
  return `The cagents Android app's Projects screen, listing the computer's ${list(scene.projects.map(({ name }) => name))} projects and their channels${asks.length ? `: ${list(asks)}` : ""}.`;
}

// The home page's hero phone: the app beside the window, leading to the
// Android app's page, which its name says; the picture is its description.
export function renderHeroPhone(href) {
  return `${phonePalette()}
          <a class="hero-phone" href="${href}" aria-describedby="hero-phone-picture">${phoneScreen()}<span class="visually-hidden">About the Android app</span></a>
          <p id="hero-phone-picture" class="visually-hidden">${escapeHtml(phoneAlt())}</p>`;
}

// The phone on its own page, as a picture.
export function renderPhoneFigure() {
  return `${phonePalette()}
          <div class="phone-frame" role="img" aria-label="${escapeHtml(phoneAlt())}">${phoneScreen()}</div>`;
}

// How to get the app: the APK from the latest release when it carries one
// (scripts/package-android), else the preview build from the repository,
// which is how it ships until a release does.
export function renderAndroidInstall(release) {
  const download = androidDownload(release);
  if (download) {
    const apk = `cagents-android-${download.version}.apk`;
    return `<header class="section-head">
          <h2 id="install-title">Get the app</h2>
          <p class="section-lede">
            Version ${escapeHtml(download.version)} of the app is in the
            latest cagents release, as an APK for Android 10 or newer. It
            isn't in an app store. To update, install a newer APK over it:
            Android keeps your pairings.
          </p>
        </header>
        <div class="commands">
          <div class="command">
            <h3>On your phone</h3>
            <p>Download the APK and open it. If Android asks, allow your browser to install apps, then tap Install.</p>
            <p><a class="button primary" href="${escapeHtml(download.apk)}">Download the APK</a></p>
          </div>
          <div class="command">
            <h3>From your computer</h3>
            <p>Check the APK against the release's checksums, then install it on a phone connected with USB debugging on.</p>
            ${code(`curl -fsSLO ${download.apk}\ncurl -fsSLO ${download.checksums}\nsha256sum --check --ignore-missing SHA256SUMS-android\nadb install -r ${apk}`, "Android install command")}
          </div>
        </div>`;
  }
  const latest = releaseVersion(release);
  const status = latest
    ? `The latest cagents release, ${escapeHtml(latest)}, doesn't include the app yet, and it isn't in an app store.`
    : `The app isn't in an app store. When a cagents release includes it, this page will link its APK.`;
  return `<header class="section-head">
          <h2 id="install-title">Build the app</h2>
          <p class="section-lede">
            ${status} Until then, build the preview from the repository: the
            app's release code, signed with your own debug key.
          </p>
        </header>
        <div class="commands">
          <div class="command">
            <h3>Build and install</h3>
            <p>
              You need JDK 21, the Android SDK at <code>ANDROID_HOME</code>,
              and a phone connected with USB debugging on. The build takes a
              few gigabytes of memory and several minutes.
            </p>
            ${code(`git clone --depth 1 https://github.com/CarsonBurke/cagents\ncd cagents/mobile\nCAGENTS_GRADLE_LOCAL=1 ./gradlew :androidApp:assemblePreview\nadb install -r androidApp/build/outputs/apk/preview/*.apk`, "Android build command")}
            <p>
              The preview installs as <code>dev.cagents.mobile.debug</code>, so
              a release build installs beside it rather than over it. Moving to
              the release build later means pairing each computer again.
            </p>
          </div>
        </div>`;
}

// The page's primary action: the APK when a release has one, the build
// otherwise. Both lead to the install section.
export const androidAction = (release) => ({ href: "#install", label: androidDownload(release) ? "Get the app" : "Build the app" });
