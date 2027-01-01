//! The one order lists of accounts are in: by the names they show.

/// Where an account called `name` goes among others: alphabetically, whatever
/// its case, with a number in it read as one, so `plan2` comes before
/// `plan10`.
///
/// Only for showing them. The registry's own order says which account comes
/// first where that decides something, such as where work goes.
pub fn name_order(name: &str) -> NameOrder {
    let name = name.to_lowercase();
    let mut parts = Vec::new();
    let mut rest = name.as_str();
    while let Some(first) = rest.chars().next() {
        let number = first.is_ascii_digit();
        let end = rest
            .find(|character: char| character.is_ascii_digit() != number)
            .unwrap_or(rest.len());
        let (part, after) = rest.split_at(end);
        parts.push(if number {
            let digits = part.trim_start_matches('0');
            Part::Number(digits.len(), digits.to_owned())
        } else {
            Part::Words(part.to_owned())
        });
        rest = after;
    }
    NameOrder(parts)
}

/// See [`name_order`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NameOrder(Vec<Part>);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    /// How many digits it has without leading zeros, then those digits, which
    /// compare as the number does however long it is.
    Number(usize, String),
    Words(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_go_alphabetically_with_their_numbers_by_value() {
        let mut names = [
            "plan10@example.com",
            "Work",
            "plan2@example.com",
            "alex@example.com",
            "plan1@example.com",
            "Alex 2",
            "99999999999999999999999999",
            "",
        ];
        names.sort_by_key(|name| name_order(name));
        assert_eq!(
            names,
            [
                "",
                "99999999999999999999999999",
                "Alex 2",
                "alex@example.com",
                "plan1@example.com",
                "plan2@example.com",
                "plan10@example.com",
                "Work",
            ]
        );
    }
}
