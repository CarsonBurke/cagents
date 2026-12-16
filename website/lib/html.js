export const escapeHtml = (text) =>
  String(text).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

const ENTITIES = { amp: "&", lt: "<", gt: ">", quot: '"', apos: "'", nbsp: "\u00a0" };

function decodeReference(reference, name) {
  if (name.startsWith("#")) {
    const hex = /^#x/i.test(name);
    return String.fromCodePoint(Number.parseInt(name.slice(hex ? 2 : 1), hex ? 16 : 10));
  }
  if (!(name in ENTITIES)) throw new Error(`plainText can't decode ${reference}; write the character itself`);
  return ENTITIES[name];
}

// The text of a fragment of HTML, with its whitespace collapsed. A named
// character reference it doesn't know fails rather than leaking into text.
export const plainText = (html) =>
  String(html).replace(/<[^>]*>/g, "").replace(/&(#x[\da-f]+|#\d+|\w+);/gi, decodeReference).replace(/\s+/g, " ").trim();

// Browsers may break a line after any hyphen, which splits a command's flag
// as `--` and `model`. Inline code keeps each hyphenated word whole, and still
// wraps between words, so a long command fits a phone. A word too long for a
// phone's line on its own, such as a full path, is marked `long` so it can
// wrap inside itself there, after a slash where it has one (see styles.css).
// A code block keeps its own lines, so it is left alone.
export const LONG_WORD = 30;
export const keepFlagsWhole = (html) =>
  String(html).replace(/(<pre(?:\s[^>]*)?>)?<code(\s[^>]*)?>([^<]*)<\/code>/g, (code, block, attributes = "", text) =>
    !block && text.includes("-")
      ? `<code${attributes}>${text.replace(/\S*-\S*/g, (word) => word.length > LONG_WORD
        // A path breaks after its slashes before anywhere else.
        ? `<span class="nowrap long">${word.replaceAll("/", "/<wbr>")}</span>`
        : `<span class="nowrap">${word}</span>`)}</code>`
      : code,
  );
