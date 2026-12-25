//! Places in a file as compilers and editors write them, such as `42:7`.

/// A line, and optionally a column on it, counted from one as editors show
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LineTarget {
    pub line: usize,
    pub column: Option<usize>,
}

/// Splits a trailing `:line` or `:line:column` from `raw`, with the colon a
/// compiler puts after it. The suffix may be partly typed, as `app.rs:` is on
/// the way to `app.rs:42`: that still names no line, but the colon is not part
/// of the path.
pub fn split_line(raw: &str) -> (&str, Option<LineTarget>) {
    for (index, _) in raw.match_indices(':') {
        let rest = &raw[index + 1..];
        let mut parts = rest.splitn(2, ':');
        let line = parts.next().unwrap_or_default();
        let column = parts
            .next()
            .map(|column| column.strip_suffix(':').unwrap_or(column));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_read_from_a_path_as_compilers_write_it() {
        let at = |line, column| Some(LineTarget { line, column });
        for (raw, path, target) in [
            ("src/app.rs:42", "src/app.rs", at(42, None)),
            ("src/app.rs:42:7", "src/app.rs", at(42, Some(7))),
            ("src/app.rs:42:7:", "src/app.rs", at(42, Some(7))),
            ("src/app.rs:42:", "src/app.rs", at(42, None)),
            (":42", "", at(42, None)),
            ("src/app.rs:", "src/app.rs", None),
            ("src/app.rs", "src/app.rs", None),
            ("app.rs:42: error", "app.rs:42: error", None),
        ] {
            assert_eq!(split_line(raw), (path, target), "{raw}");
        }
    }
}
