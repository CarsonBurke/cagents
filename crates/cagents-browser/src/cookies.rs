//! Cookies the person imports from another browser, as they travel from the
//! UI to the host's own profile with [`crate::protocol::Request::ImportCookies`].
//!
//! They are sign-ins, so their values never enter a message, a log or a
//! `Debug` rendering. They travel in a sealed memfd, in a length-prefixed
//! layout of their own rather than JSON, so that both sides can size each
//! buffer exactly: nothing is reallocated and left behind, and every buffer
//! that held a value is zeroed when it is dropped.
//!
//! The layout is a little-endian `u32` count, then per cookie the `u32`
//! byte lengths and UTF-8 bytes of its host, path, name and value, a flags
//! byte, and a little-endian `i64` expiry in Unix seconds that is read only
//! when the flags say the cookie has one.

use std::io;

use zeroize::Zeroizing;

/// The most cookies one import carries.
pub const MAX_COOKIES: usize = 80_000;

/// The most bytes of names, paths, hosts and values one import carries.
pub const MAX_COOKIE_BYTES: usize = 64 * 1024 * 1024;

/// The most bytes the attached memfd holds: the cookies' text and each
/// cookie's lengths, flags and expiry.
pub const MAX_ATTACHMENT: usize = 4 + MAX_COOKIE_BYTES + MAX_COOKIES * FIXED;

/// Each cookie's four lengths, flags and expiry.
const FIXED: usize = 4 * 4 + 1 + 8;

const DOMAIN: u8 = 1;
const SECURE: u8 = 1 << 1;
const HTTP_ONLY: u8 = 1 << 2;
const EXPIRES: u8 = 1 << 3;
const SAME_SITE_SHIFT: u8 = 4;
const SAME_SITE_MASK: u8 = 0b11 << SAME_SITE_SHIFT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SameSite {
    None,
    Lax,
    Strict,
}

/// One cookie. Its `Debug` leaves the value out.
#[derive(Clone, PartialEq, Eq)]
pub struct Cookie {
    /// The host it was set for, without a domain cookie's leading dot.
    pub host: String,
    /// Whether it is sent to `host`'s subdomains too.
    pub domain: bool,
    pub path: String,
    pub name: String,
    pub value: Zeroizing<String>,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: SameSite,
    /// When it expires, in Unix seconds; `None` ends with the session.
    pub expires: Option<i64>,
}

impl std::fmt::Debug for Cookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cookie")
            .field("host", &self.host)
            .field("domain", &self.domain)
            .field("path", &self.path)
            .field("name", &self.name)
            .field("value", &format_args!("<{} bytes>", self.value.len()))
            .field("secure", &self.secure)
            .field("http_only", &self.http_only)
            .field("same_site", &self.same_site)
            .field("expires", &self.expires)
            .finish()
    }
}

impl Cookie {
    fn text_len(&self) -> usize {
        self.host.len() + self.path.len() + self.name.len() + self.value.len()
    }

    fn flags(&self) -> u8 {
        let same_site = match self.same_site {
            SameSite::None => 0,
            SameSite::Lax => 1,
            SameSite::Strict => 2,
        };
        let flag = |set: bool, flag: u8| if set { flag } else { 0 };
        flag(self.domain, DOMAIN)
            | flag(self.secure, SECURE)
            | flag(self.http_only, HTTP_ONLY)
            | flag(self.expires.is_some(), EXPIRES)
            | (same_site << SAME_SITE_SHIFT)
    }
}

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// `cookies` in the layout above, refused when there are more than
/// [`MAX_COOKIES`] or their text is over [`MAX_COOKIE_BYTES`].
pub fn encode(cookies: &[Cookie]) -> io::Result<Zeroizing<Vec<u8>>> {
    let text = cookies
        .iter()
        .try_fold(0usize, |total, cookie| total.checked_add(cookie.text_len()));
    if cookies.len() > MAX_COOKIES || text.is_none_or(|text| text > MAX_COOKIE_BYTES) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the import is over its size limit",
        ));
    }
    let size = 4 + text.unwrap_or_default() + cookies.len() * FIXED;
    let mut bytes = Zeroizing::new(Vec::with_capacity(size));
    // Within MAX_COOKIES, as checked above.
    bytes.extend_from_slice(&(cookies.len() as u32).to_le_bytes());
    for cookie in cookies {
        for field in [
            cookie.host.as_str(),
            &cookie.path,
            &cookie.name,
            &cookie.value,
        ] {
            // Within MAX_COOKIE_BYTES, as checked above.
            bytes.extend_from_slice(&(field.len() as u32).to_le_bytes());
            bytes.extend_from_slice(field.as_bytes());
        }
        bytes.push(cookie.flags());
        bytes.extend_from_slice(&cookie.expires.unwrap_or_default().to_le_bytes());
    }
    debug_assert_eq!(bytes.len(), size);
    debug_assert_eq!(bytes.capacity(), size, "never reallocated");
    Ok(bytes)
}

/// The cookies in `bytes`, as [`encode`] laid them out.
pub fn decode(bytes: &[u8]) -> io::Result<Vec<Cookie>> {
    let mut rest = bytes;
    let mut take = |length: usize| -> io::Result<&[u8]> {
        if rest.len() < length {
            return Err(invalid("the cookies end early"));
        }
        let (taken, after) = rest.split_at(length);
        rest = after;
        Ok(taken)
    };
    let count = u32::from_le_bytes(take(4)?.try_into().unwrap_or_default()) as usize;
    if count > MAX_COOKIES {
        return Err(invalid("too many cookies"));
    }
    let mut cookies = Vec::with_capacity(count);
    for _ in 0..count {
        let mut text = || -> io::Result<&str> {
            let length = u32::from_le_bytes(take(4)?.try_into().unwrap_or_default()) as usize;
            std::str::from_utf8(take(length)?).map_err(|_| invalid("a cookie isn't UTF-8"))
        };
        let host = text()?.to_owned();
        let path = text()?.to_owned();
        let name = text()?.to_owned();
        // Sized exactly, so it is never copied and left behind.
        let value = Zeroizing::new(text()?.to_owned());
        let flags = take(1)?[0];
        let expires = i64::from_le_bytes(take(8)?.try_into().unwrap_or_default());
        let same_site = match (flags & SAME_SITE_MASK) >> SAME_SITE_SHIFT {
            0 => SameSite::None,
            1 => SameSite::Lax,
            2 => SameSite::Strict,
            _ => return Err(invalid("a cookie's SameSite is unknown")),
        };
        cookies.push(Cookie {
            host,
            domain: flags & DOMAIN != 0,
            path,
            name,
            value,
            secure: flags & SECURE != 0,
            http_only: flags & HTTP_ONLY != 0,
            same_site,
            expires: (flags & EXPIRES != 0).then_some(expires),
        });
    }
    if !rest.is_empty() {
        return Err(invalid("the cookies are followed by more"));
    }
    Ok(cookies)
}

/// The cookies in a sealed memfd, its bytes zeroed once they are read.
#[cfg(target_os = "linux")]
pub fn attached(fd: &std::os::fd::OwnedFd) -> io::Result<Vec<Cookie>> {
    decode(&crate::transport::attached_secret(fd, MAX_ATTACHMENT)?)
}

/// `cookies` in a sealed memfd to attach to a message; the buffer they were
/// laid out in is zeroed once written.
#[cfg(target_os = "linux")]
pub fn attachment(cookies: &[Cookie]) -> io::Result<std::os::fd::OwnedFd> {
    crate::transport::sealed_bytes("cagents-browser-cookies", &encode(cookies)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn cookie(name: &str, value: &str) -> Cookie {
        Cookie {
            host: "example.test".into(),
            domain: true,
            path: "/account".into(),
            name: name.into(),
            value: Zeroizing::new(value.into()),
            secure: true,
            http_only: true,
            same_site: SameSite::Strict,
            expires: Some(4_102_444_800),
        }
    }

    #[test]
    fn cookies_round_trip_with_every_attribute() {
        let cookies = vec![
            cookie("session", "secret-é\"\\"),
            Cookie {
                host: "127.0.0.1".into(),
                domain: false,
                path: "/".into(),
                secure: false,
                http_only: false,
                same_site: SameSite::Lax,
                expires: None,
                ..cookie("lax", "")
            },
            Cookie {
                same_site: SameSite::None,
                expires: Some(-1),
                ..cookie("none", "v")
            },
        ];
        let bytes = encode(&cookies).unwrap();
        assert_eq!(decode(&bytes).unwrap(), cookies);
        assert_eq!(decode(&encode(&[]).unwrap()).unwrap(), []);
    }

    #[test]
    fn a_damaged_or_oversized_import_is_refused() {
        let bytes = encode(&[cookie("session", "secret")]).unwrap();
        for cut in [0, 3, 10, bytes.len() - 1] {
            assert!(decode(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        let mut longer = bytes.to_vec();
        longer.push(0);
        assert!(decode(&longer).is_err());
        assert!(decode(&(MAX_COOKIES as u32 + 1).to_le_bytes()).is_err());
        let too_many = vec![cookie("a", ""); MAX_COOKIES + 1];
        assert_eq!(
            encode(&too_many).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn a_value_never_appears_in_debug_output() {
        let cookie = cookie("session", "hunter2-secret-value");
        let rendered = format!("{cookie:?} {cookie:#?} {:?}", vec![cookie.clone()]);
        assert!(!rendered.contains("hunter2"), "{rendered}");
        assert!(rendered.contains("session") && rendered.contains("<20 bytes>"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cookies_travel_in_a_sealed_memfd() {
        let cookies = vec![cookie("session", "secret")];
        let fd = attachment(&cookies).unwrap();
        assert!(rustix::io::pwrite(&fd, b"x", 0).is_err(), "it is sealed");
        assert_eq!(attached(&fd).unwrap(), cookies);
    }
}
