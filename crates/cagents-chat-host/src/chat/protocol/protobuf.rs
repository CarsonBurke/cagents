//! Small, bounded readers for provider protobuf metadata.

/// The payload of the one length-delimited field `number` in `message`.
///
/// `None` when the field is absent, repeated, not length-delimited, or when
/// anything in the message fails to parse.
pub(super) fn field(message: &[u8], number: u64) -> Option<&[u8]> {
    let mut found = None;
    fields(message, number, |payload| {
        found.replace(payload).is_none().then_some(())
    })?;
    found
}

/// Visits each length-delimited field with this number. A malformed field
/// anywhere in the message, or a rejected value, invalidates the result.
pub(super) fn fields<'a>(
    mut rest: &'a [u8],
    number: u64,
    mut visit: impl FnMut(&'a [u8]) -> Option<()>,
) -> Option<()> {
    while !rest.is_empty() {
        let tag = varint(&mut rest)?;
        if tag >> 3 == 0 {
            return None;
        }
        let payload = match tag & 7 {
            0 => {
                varint(&mut rest)?;
                None
            }
            1 => {
                take(&mut rest, 8)?;
                None
            }
            2 => {
                let len = usize::try_from(varint(&mut rest)?).ok()?;
                Some(take(&mut rest, len)?)
            }
            5 => {
                take(&mut rest, 4)?;
                None
            }
            // Groups (3 and 4) are long deprecated, and 6 and 7 don't exist.
            _ => return None,
        };
        if tag >> 3 == number {
            visit(payload?)?;
        }
    }
    Some(())
}

/// The value of the one varint field `number` in `message`, with the same
/// bounds as [`field`].
pub(super) fn number(mut message: &[u8], number: u64) -> Option<u64> {
    let mut found = None;
    while !message.is_empty() {
        let tag = varint(&mut message)?;
        let value = match tag & 7 {
            0 => Some(varint(&mut message)?),
            1 => take(&mut message, 8).map(|_| None)?,
            2 => {
                let len = usize::try_from(varint(&mut message)?).ok()?;
                take(&mut message, len).map(|_| None)?
            }
            5 => take(&mut message, 4).map(|_| None)?,
            _ => return None,
        };
        if tag >> 3 == number && found.replace(value?).is_some() {
            return None;
        }
    }
    found
}

fn take<'a>(rest: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    if rest.len() < len {
        return None;
    }
    let (taken, after) = rest.split_at(len);
    *rest = after;
    Some(taken)
}

/// A base-128 varint of at most ten bytes that fits in 64 bits.
fn varint(rest: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for (index, &byte) in rest.iter().enumerate().take(10) {
        let bits = u64::from(byte & 0x7f);
        if index == 9 && bits > 1 {
            return None;
        }
        value |= bits << (7 * index);
        if byte & 0x80 == 0 {
            *rest = &rest[index + 1..];
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::field;

    #[test]
    fn fixed_width_fields_can_be_skipped_but_have_no_length_delimited_payload() {
        let message = [
            0x09, 0, 1, 2, 3, 4, 5, 6, 7, // fixed64 field 1
            0x15, 0, 1, 2, 3, // fixed32 field 2
            0x1a, 1, b'a', // length-delimited field 3
        ];
        assert_eq!(field(&message, 1), None);
        assert_eq!(field(&message, 2), None);
        assert_eq!(field(&message, 3), Some(b"a".as_slice()));
    }
}
