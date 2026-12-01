// Which download fits the visitor: "linux", "mac", "mobile" for a phone or
// tablet (Android, iPhone or iPad), which can't run cagents, or "other" for
// any other system cagents has no build for (Windows, Intel Macs, Linux on
// Arm, ChromeOS, or a system the browser doesn't name).
//
// `architecture` is the client hint ("x86" or "arm") when the browser offers
// one. Safari and Firefox don't, and report every Mac as "MacIntel", so a Mac
// of unknown architecture is offered the Apple Silicon build: Apple has sold
// no Intel Mac since 2023, and the page says the build is for Apple Silicon.
//
// The page also runs this function inline in <head>, before first paint, so
// it must stay self-contained.
export function detectPlatform({
  uaPlatform = "",
  platform = "",
  userAgent = "",
  architecture = "",
  bitness = "",
  maxTouchPoints = 0,
  coarsePointer = false,
} = {}) {
  const name = (uaPlatform || platform).toLowerCase();
  // ChromeOS can report a Linux platform and a touchscreen.
  if (name === "chrome os" || name === "chromeos" || /\bcros\b/i.test(userAgent)) return "other";
  if (name === "android" || name === "ios" || /^(iphone|ipad|ipod)/.test(name)
    || /\b(android|iphone|ipad|ipod)\b/i.test(userAgent)) return "mobile";
  // iPadOS asks for desktop sites as a touch-screen "MacIntel".
  if (name.startsWith("mac") && maxTouchPoints > 1) return "mobile";
  if (name.startsWith("mac")) return architecture === "x86" ? "other" : "mac";
  if (name.startsWith("linux")) {
    // The x86 hint spans both bitnesses. Older browsers can report i686 instead.
    if (bitness === "32" || (!bitness && /\bi[3-6]86\b/i.test(`${platform} ${userAgent}`))) return "other";
    // Android's "desktop site" mode reports an X11 Linux browser on a touch
    // screen with a coarse pointer or an Arm processor.
    if (maxTouchPoints > 0 && (coarsePointer || /arm|aarch64/i.test(platform))) return "mobile";
    if (architecture) return architecture === "x86" ? "linux" : "other";
    // navigator.platform names the machine, as in "Linux x86_64" or "Linux aarch64".
    return /arm|aarch64/i.test(platform) ? "other" : "linux";
  }
  return "other";
}

// The same answer from the running browser, using processor hints when available.
export async function currentPlatform(nav = navigator) {
  let hints;
  try {
    hints = await nav.userAgentData?.getHighEntropyValues?.(["architecture", "bitness"]);
  } catch {
    // Without hints, use the browser's platform and user agent strings.
  }
  return detectPlatform({
    uaPlatform: nav.userAgentData?.platform ?? "",
    platform: nav.platform ?? "",
    userAgent: nav.userAgent ?? "",
    architecture: hints?.architecture,
    bitness: hints?.bitness,
    maxTouchPoints: nav.maxTouchPoints ?? 0,
    coarsePointer: globalThis.matchMedia?.("(pointer: coarse)").matches ?? false,
  });
}
