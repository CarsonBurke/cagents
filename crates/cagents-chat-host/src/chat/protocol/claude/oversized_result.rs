//! Read the identity of a complete, oversized tool result without decoding its body.
use serde::Deserialize;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::io::{self, BufRead, Read};

/// The result's type and tool ID precede its output in Claude's JSONL.
/// Limit probe decoding even when an oversized user message is plain text.
pub(super) fn has_header(prefix: &[u8]) -> bool {
    let mut found = false;
    let prefix = &prefix[..prefix.len().min(64 * 1024)];
    let mut json = serde_json::Deserializer::from_slice(prefix);
    // A probe can stop at the recognized header or run out of prefix.
    let _ = Header(Part::Record, &mut found).deserialize(&mut json);
    found
}

#[derive(Clone, Copy)]
enum Part {
    Record,
    Message,
    Content,
    Block,
}

struct Header<'a>(Part, &'a mut bool);

impl<'de> DeserializeSeed<'de> for Header<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, json: D) -> Result<(), D::Error> {
        match self.0 {
            Part::Content => json.deserialize_seq(self),
            _ => json.deserialize_map(self),
        }
    }
}

impl<'de> Visitor<'de> for Header<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a saved tool result")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut blocks: A) -> Result<(), A::Error> {
        blocks.next_element_seed(Header(Part::Block, self.1))?;
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<(), A::Error> {
        let mut is_result = false;
        let mut has_id = false;
        while let Some(key) = fields.next_key::<String>()? {
            match (self.0, key.as_str()) {
                (Part::Record, "message") => {
                    return fields.next_value_seed(Header(Part::Message, self.1));
                }
                (Part::Message, "content") => {
                    return fields.next_value_seed(Header(Part::Content, self.1));
                }
                (Part::Block, "type") => {
                    is_result = fields.next_value::<String>()? == "tool_result"
                }
                (Part::Block, "tool_use_id") => has_id = !fields.next_value::<String>()?.is_empty(),
                _ => {
                    fields.next_value::<IgnoredAny>()?;
                }
            }
            if is_result && has_id {
                *self.1 = true;
                return Ok(());
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Record {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "sessionId")]
    session: Option<String>,
    #[serde(rename = "parentUuid")]
    parent: String,
    #[serde(rename = "isSidechain", default)]
    sidechain: bool,
    #[serde(rename = "teamName")]
    team: Option<String>,
    parent_tool_use_id: Option<String>,
    message: Message,
    uuid: String,
}

#[derive(Deserialize)]
struct Message {
    // Claude records each result in a message of its own, including results
    // from parallel calls. A mixed message still needs its gap.
    content: [Block; 1],
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: String,
    tool_use_id: String,
}

pub(super) struct ResultIdentity {
    pub carrier: String,
    pub parent: String,
    pub tool: String,
}

pub(super) fn read(
    prefix: &[u8],
    reader: &mut impl BufRead,
    session: &str,
) -> io::Result<(Option<ResultIdentity>, u64)> {
    let mut remainder = Remainder {
        reader,
        done: prefix.ends_with(b"\n"),
        consumed: 0,
    };
    // The deserializer skips unknown fields, including the result body.
    // Validating the whole record distinguishes a large result from a
    // crashed writer whose following record supplied the only newline.
    let parsed = serde_json::from_reader::<_, Record>(prefix.chain(&mut remainder));
    if let Err(error) = &parsed
        && let Some(kind) = error.io_error_kind()
    {
        return Err(io::Error::new(kind, error.to_string()));
    }
    io::copy(&mut remainder, &mut io::sink())?;
    let identity = parsed.ok().and_then(|record| {
        let [block] = record.message.content;
        (record.kind == "user"
            && record.session.as_deref().is_none_or(|id| id == session)
            && !record.sidechain
            && record.team.as_deref().is_none_or(str::is_empty)
            && record
                .parent_tool_use_id
                .as_deref()
                .is_none_or(str::is_empty)
            && block.kind == "tool_result"
            && !record.uuid.is_empty()
            && !record.parent.is_empty()
            && !block.tool_use_id.is_empty())
        .then_some(ResultIdentity {
            carrier: record.uuid,
            parent: record.parent,
            tool: block.tool_use_id,
        })
    });
    Ok((identity, remainder.consumed))
}

struct Remainder<'a, R> {
    reader: &'a mut R,
    done: bool,
    consumed: u64,
}

impl<R: BufRead> Read for Remainder<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        let buffer = self.reader.fill_buf()?;
        let bytes = &buffer[..buffer.len().min(output.len())];
        let mut count = bytes.len();
        if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
            count = newline + 1;
            self.done = true;
        }
        output[..count].copy_from_slice(&bytes[..count]);
        self.reader.consume(count);
        self.consumed += count as u64;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::has_header;

    #[test]
    fn tool_result_headers_require_a_block_in_the_message() {
        assert!(has_header(
            br#"{"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call","content":"some output"#
        ));
        assert!(!has_header(
            br#"{"message":{"role":"user","content":"tool_use_id and tool_result may occur in plain text"#
        ));
        assert!(!has_header(
            br#"{"message":{"content":[{"type":"text","tool_use_id":"call","text":"some text"#
        ));
    }
}
