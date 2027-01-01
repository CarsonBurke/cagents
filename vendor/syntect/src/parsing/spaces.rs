//! How far a miss can rule out matches in a run of spaces and tabs.

use fancy_regex::{Expr, LookAround, RegexOptionsBuilder};

/// The more restrictive of two answers holds for both.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Spaces {
    FromStart,
    AfterFirst,
    Never,
}

impl Spaces {
    /// If a match started one space or tab later, an unbounded first repeat
    /// could have taken that character too, leaving the rest of the match in
    /// exactly the same place. So a miss rules out the rest of that run.
    /// The caller excludes references that could tell how much it took.
    pub(crate) fn of(expr: &Expr) -> Self {
        Self::leading(expr, true)
    }

    fn leading(expr: &Expr, whole: bool) -> Self {
        match expr {
            Expr::Group(child) => Self::leading(child, whole),
            Expr::Alt(branches) => branches
                .iter()
                .map(|branch| Self::leading(branch, whole))
                .max()
                .unwrap_or(Self::Never),
            Expr::Concat(parts) => Self::sequence(parts),
            // After a lookahead the match would resume at the original
            // place, so it must be the whole pattern or branch.
            Expr::LookAround(child, LookAround::LookAhead) if whole => Self::leading(child, true),
            // A greedy possessive repeat ends in the same place either
            // way. An atomic group in general can commit to an earlier end.
            Expr::AtomicGroup(child) if matches!(**child, Expr::Repeat { greedy: true, .. }) => {
                Self::leading(child, false)
            }
            Expr::Repeat {
                child,
                hi: usize::MAX,
                ..
            } if matches!(&**child, Expr::Delegate { inner, .. }
                    if matches!(inner.as_str(), r"\s" | r"[ \t]" | r"[\t ]" | "[ \t]" | "[\t ]")) =>
            {
                Self::FromStart
            }
            _ => Self::Never,
        }
    }

    fn sequence(parts: &[Expr]) -> Self {
        // TypeScript's arrow function has an optional "async" and
        // excludes a closing bracket just before the spaces. Inside
        // a run the word can't start and the bracket can't precede.
        // Check for a repeat before inspecting any character classes.
        let Some(first) = parts.iter().position(|part| {
            !matches!(
                part,
                Expr::Repeat { lo: 0, hi: 1, .. } | Expr::LookAround(_, LookAround::LookBehindNeg)
            )
        }) else {
            return Self::Never;
        };
        let mut from = Self::leading(&parts[first], false);
        if from == Self::Never {
            return from;
        }
        for part in &parts[..first] {
            match part {
                Expr::Repeat { child, .. } if starts_elsewhere(child) => {}
                Expr::LookAround(child, LookAround::LookBehindNeg) if excludes_spaces(child) => {
                    from = Self::AfterFirst;
                }
                _ => return Self::Never,
            }
        }
        from
    }

    /// The first place to try again after a miss at the given byte offset.
    pub(crate) fn missed_until(self, line: &str, at: usize) -> usize {
        let bytes = line.as_bytes();
        if self == Self::Never
            || self == Self::AfterFirst && (at == 0 || !matches!(bytes[at - 1], b' ' | b'\t'))
        {
            return at;
        }
        at + bytes[at..]
            .iter()
            .take_while(|&&byte| matches!(byte, b' ' | b'\t'))
            .count()
    }
}

/// The first character after any assertions must exclude spaces.
fn starts_elsewhere(expr: &Expr) -> bool {
    fn assertion(expr: &Expr) -> bool {
        match expr {
            Expr::Assertion(_) | Expr::LookAround(..) => true,
            Expr::Alt(branches) => branches.iter().all(assertion),
            _ => false,
        }
    }
    match expr {
        Expr::Literal { val, .. } => !val.is_empty() && !val.starts_with([' ', '\t']),
        Expr::Delegate { .. } => excludes_spaces(expr),
        Expr::Group(child) => starts_elsewhere(child),
        Expr::Concat(parts) => parts
            .iter()
            .find(|part| !assertion(part))
            .is_some_and(starts_elsewhere),
        _ => false,
    }
}

/// Only a single character class, and one that excludes both kinds of space.
fn excludes_spaces(expr: &Expr) -> bool {
    let Expr::Delegate {
        inner,
        casei: false,
    } = expr
    else {
        return false;
    };
    matches!(
        RegexOptionsBuilder::new().oniguruma_mode(true).start_bytes(inner),
        Ok(Some(bytes)) if !bytes.contains(b' ') && !bytes.contains(b'\t')
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use fancy_regex::internal::{FLAG_ONIGURUMA_MODE, FLAG_UNICODE};

    fn spaces(pattern: &str) -> Spaces {
        let tree =
            Expr::parse_tree_with_flags(pattern, FLAG_ONIGURUMA_MODE | FLAG_UNICODE).unwrap();
        Spaces::of(&tree.expr)
    }

    #[test]
    fn one_miss_rules_out_the_run() {
        for pattern in [
            r"\s*\b(alias)(?![-=\w])",
            r"\s*\b(function)\s+|(?=\s*[\w-]+\s*\(\s*\))",
            r"[ \t]*?x(?!y)",
            r"\s++x",
            r"([_$\p{L}][_$\p{L}\p{N}]*)?\s*(?=x)",
        ] {
            assert_eq!(spaces(pattern).missed_until("a \t  b", 1), 5, "{pattern}");
        }
    }

    #[test]
    fn the_first_space_can_have_a_different_lookbehind() {
        let arrow = spaces(
            r"(?x) (?:(?<![_$\p{L}\p{N}])(?:(?<=\.\.\.)|(?<!\.))(\basync))? ((?<![})!\]])\s* (?=x))",
        );
        assert_eq!(arrow.missed_until("} \t  x", 1), 1);
        assert_eq!(arrow.missed_until("} \t  x", 2), 5);
    }

    #[test]
    fn a_later_start_can_match_after_an_earlier_miss() {
        for pattern in [
            r"\s*x| y",
            r"(?=\s*x) x",
            r"(?!\s{2,}x) ",
            r"(?<![\t])\s*x",
            r"(?:\sY)?\s*x",
            r"(?:[ Y]Y)?\s*x",
            r"\s{1,2}x",
            r"(?>\s*?) x",
        ] {
            assert_eq!(spaces(pattern), Spaces::Never, "{pattern}");
        }
    }
}
