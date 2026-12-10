//! What a page snapshot may do, apart from CEF: where its page is served,
//! the policy it is served with, and how the host reads DevTools' answers.
//!
//! A snapshot draws a page an agent showed (#7398) once, offscreen. The page
//! is the agent's, so it is untrusted, and the host holds it in on every side
//! it can:
//!
//! - It is served from [`SCHEME`], at a host of its own per snapshot, and
//!   only there: the scheme's handler lives in the snapshot's own in-memory
//!   request context, so no pane can load it.
//! - Its response carries [`POLICY`]: nothing loads from anywhere, script and
//!   style run only inline, images, fonts and media come only from `data:`
//!   and `blob:` addresses, and the CSP sandbox gives the document an opaque
//!   origin and takes away navigation, forms, popups, modal dialogs and
//!   downloads.
//! - The host also refuses, in the browser process, each navigation but the
//!   page's own ([`navigation_allowed`]) and each request for anything but
//!   the page ([`request_allowed`]), so a renderer that ignored the policy
//!   still reaches nothing.

use serde_json::Value;

/// The scheme a snapshot's page is served from.
pub const SCHEME: &str = "cagents-page";

/// The `Content-Security-Policy` a snapshot's page is served with.
pub const POLICY: &str = "default-src 'none'; script-src 'unsafe-inline'; \
    style-src 'unsafe-inline'; img-src data: blob:; font-src data:; \
    media-src data: blob:; base-uri 'none'; form-action 'none'; \
    sandbox allow-scripts";

/// How long the host waits after the page loads before it draws, so that a
/// chart's opening animation, which commonly lasts a second, has ended.
pub const SETTLE_MS: i64 = 1500;

/// How long a snapshot may take in all, from the browser's creation, before
/// the host gives up on it.
pub const DEADLINE_MS: i64 = 10_000;

/// The charset a page is served with: UTF-8, as an agent writes it, unless
/// the page names its own where a browser looks for one, in a `<meta>` tag
/// in its first 1024 bytes, or with a byte order mark. A served charset
/// would override the page's own.
pub fn charset(page: &[u8]) -> Option<&'static str> {
    let head = page[..page.len().min(1024)].to_ascii_lowercase();
    let names_one = head
        .windows(b"<meta".len())
        .enumerate()
        .filter(|(_, window)| window == b"<meta")
        .any(|(at, _)| {
            let tag = &head[at..];
            let tag = &tag[..tag
                .iter()
                .position(|&byte| byte == b'>')
                .unwrap_or(tag.len())];
            tag.windows(b"charset".len())
                .any(|window| window == b"charset")
        });
    let marked = head.starts_with(b"\xef\xbb\xbf")
        || head.starts_with(b"\xfe\xff")
        || head.starts_with(b"\xff\xfe");
    (!names_one && !marked).then_some("utf-8")
}

/// The address snapshot `serial`'s page is served at.
pub fn page_url(serial: u64) -> String {
    format!("{SCHEME}://page-{serial}/")
}

/// Whether a snapshot whose page is at `page` may navigate a frame to `url`:
/// its main frame only to the page, and a subframe only to a document of its
/// own, which loads nothing.
pub fn navigation_allowed(url: &str, main: bool, page: &str) -> bool {
    if main {
        url == page
    } else {
        matches!(url, "about:blank" | "about:srcdoc")
    }
}

/// Whether a snapshot whose page is at `page` may request `url`. Addresses
/// the renderer resolves itself, `data:` and `blob:`, never reach the
/// browser process.
pub fn request_allowed(url: &str, page: &str) -> bool {
    url == page
}

/// What measures a page's height for its snapshot, in CSS pixels: its root
/// element's box, or its body's content where that overflows it. A page's
/// layout viewport is at least the view's height, so the document is
/// measured rather than the viewport. The page's own script could make this
/// say otherwise, which changes only how much of its own image is kept.
pub const MEASURE: &str = "(() => { \
    const root = document.documentElement, body = document.body; \
    let height = root ? root.getBoundingClientRect().height : 0; \
    if (body) height = Math.max(height, body.getBoundingClientRect().top + body.scrollHeight); \
    return height; })()";

/// The parameters of the `Runtime.evaluate` call that runs [`MEASURE`].
pub fn measure_parameters() -> Value {
    serde_json::json!({ "expression": MEASURE, "returnByValue": true, "silent": true })
}

/// The height to draw of a page whose [`MEASURE`] evaluated to `result`, in
/// whole CSS pixels, at most `max`. A page that doesn't say is drawn `max`
/// high.
pub fn drawn_height(result: &[u8], max: u32) -> u32 {
    let height = serde_json::from_slice::<Value>(result)
        .ok()
        .and_then(|value| value.pointer("/result/value").and_then(Value::as_f64))
        .filter(|height| height.is_finite() && *height >= 1.0);
    match height {
        // A page's height in pixels is far below u32::MAX; `as` saturates.
        Some(height) => (height.ceil() as u32).min(max),
        None => max,
    }
}

/// The parameters of a `Page.captureScreenshot` of the top `height` CSS
/// pixels of a page `width` wide.
pub fn capture_parameters(width: u32, height: u32) -> Value {
    serde_json::json!({
        "format": "png",
        "fromSurface": true,
        "captureBeyondViewport": false,
        "clip": { "x": 0, "y": 0, "width": width, "height": height, "scale": 1 },
    })
}

/// The `data` of a `Page.captureScreenshot` result, still base64.
pub fn captured_data(result: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(result).ok()?;
    value
        .get("data")?
        .as_str()
        .filter(|data| !data.is_empty())
        .map(str::to_owned)
}

/// The width and height a PNG image's header gives, if `bytes` is one.
pub fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || !bytes.starts_with(SIGNATURE) || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let field =
        |at: usize| u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let (width, height) = (field(16), field(20));
    (width > 0 && height > 0).then_some((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_is_its_snapshot_s_only_destination() {
        let page = page_url(7);
        assert_eq!(page, "cagents-page://page-7/");
        assert!(navigation_allowed(&page, true, &page));
        for elsewhere in [
            "https://example.com/",
            "cagents-page://page-8/",
            "cagents-page://page-7/other",
            "file:///etc/passwd",
            "about:blank",
            "javascript:alert(1)",
        ] {
            assert!(!navigation_allowed(elsewhere, true, &page), "{elsewhere}");
            assert!(!request_allowed(elsewhere, &page), "{elsewhere}");
        }
        // A frame of the page's own, as `srcdoc` makes, loads nothing.
        assert!(navigation_allowed("about:srcdoc", false, &page));
        assert!(!navigation_allowed("https://example.com/", false, &page));
        assert!(!navigation_allowed(&page, false, &page));
        assert!(request_allowed(&page, &page));
    }

    #[test]
    fn a_page_is_utf_8_unless_it_says_otherwise() {
        assert_eq!(charset("<p>→ ✓</p>".as_bytes()), Some("utf-8"));
        assert_eq!(charset(b"<meta charset=\"windows-1252\"><p>x"), None);
        assert_eq!(
            charset(b"<META HTTP-EQUIV=content-type CONTENT=\"text/html; CHARSET=koi8-r\">"),
            None
        );
        assert_eq!(charset(b"\xef\xbb\xbf<p>x"), None);
        // Prose about charsets names none.
        assert_eq!(
            charset(b"<p>Set the charset to UTF-8 \xe2\x9c\x93</p>"),
            Some("utf-8")
        );
        let late = format!("{}<meta charset=latin1>", " ".repeat(2000));
        assert_eq!(charset(late.as_bytes()), Some("utf-8"));
    }

    #[test]
    fn the_policy_loads_nothing_and_sandboxes_the_page() {
        let directives: Vec<&str> = POLICY.split(';').map(str::trim).collect();
        assert!(directives.contains(&"default-src 'none'"));
        assert!(directives.contains(&"sandbox allow-scripts"));
        // The sandbox without allow-same-origin is what makes the origin
        // opaque; nothing else may be allowed alongside it.
        assert!(!POLICY.contains("allow-same-origin"));
        assert!(!POLICY.contains("allow-popups"));
        assert!(!POLICY.contains("allow-top-navigation"));
        assert!(!POLICY.contains("http"));
    }

    #[test]
    fn a_page_is_drawn_as_high_as_its_content_up_to_the_most() {
        let measured = br#"{"result":{"type":"number","value":312.4}}"#;
        assert_eq!(drawn_height(measured, 540), 313);
        let tall = br#"{"result":{"type":"number","value":9000}}"#;
        assert_eq!(drawn_height(tall, 540), 540);
        assert_eq!(drawn_height(b"not json", 540), 540);
        let lying = br#"{"result":{"type":"string","value":"tall"}}"#;
        assert_eq!(drawn_height(lying, 540), 540);
        assert_eq!(drawn_height(br#"{"result":{"value":0}}"#, 540), 540);
        assert_eq!(measure_parameters()["returnByValue"], true);
    }

    #[test]
    fn a_capture_is_read_from_its_result_and_its_image_s_header() {
        assert_eq!(
            captured_data(br#"{"data":"iVBORw0KGgo="}"#).as_deref(),
            Some("iVBORw0KGgo=")
        );
        assert_eq!(captured_data(br#"{"data":""}"#), None);
        assert_eq!(captured_data(b"{}"), None);

        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&1440u32.to_be_bytes());
        png.extend_from_slice(&626u32.to_be_bytes());
        assert_eq!(png_size(&png), Some((1440, 626)));
        assert_eq!(png_size(b"GIF89a"), None);

        let clip = capture_parameters(720, 313);
        assert_eq!(clip["clip"]["height"], 313);
        assert_eq!(clip["format"], "png");
    }
}
