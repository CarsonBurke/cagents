//! Places in a file as compilers and editors write them, such as `42:7`.

/// A line, and optionally a column on it, counted from one as editors show
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LineTarget {
    pub line: usize,
    pub column: Option<usize>,
}

/// Splits a trailing `:line` or `:line:column` from `raw`. The suffix may be
/// partly typed, as `app.rs:` is on the way to `app.rs:42`: that still
/// names no line, but the colon is not part of the path.
pub fn split_line(raw: &str) -> (&str, Option<LineTarget>) {
    for (index, _) in raw.match_indices(':') {
        let rest = &raw[index + 1..];
        let mut parts = rest.splitn(2, ':');
        let line = parts.next().unwrap_or_default();
        let column = parts.next();
        let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
        if !digits(line) || column.is_some_and(|column| !digits(column)) {
            continue;
        }
        let number = |part: &str| part.parse::<usize>().ok().filter(|&value| value > 0);
        let target = number(line).map(|line| LineTarget {
            line,
            column: column.and_then(number),
        });
        return (&raw[..index], target);
    }
    (raw, None)
}
