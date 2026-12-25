//! Typing into a terminal so that every input arrives once, although the
//! connection it is sent over, or the daemon behind it, may be replaced at any
//! moment.
//!
//! Whoever types is a *writer* with a name of its own. It numbers its inputs
//! from 1, keeps each one until the daemon says that it is settled, and sends
//! what it still keeps again on every new connection. The daemon takes each
//! number once.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    KeyInput, MouseInput, PasteOrigin,
    ipc::{capabilities::Capability, named::Operation},
};
use crate::model::TerminalId;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TypedInput {
    Bytes(Vec<u8>),
    Paste {
        text: String,
        origin: PasteOrigin,
    },
    Key(KeyInput),
    Mouse(MouseInput),
    /// The release of a key whose press an earlier daemon took. Only the
    /// writer knows that the program still holds it down.
    HeldKey(KeyInput),
    /// The same for a mouse button.
    HeldButton(MouseInput),
}

impl TypedInput {
    /// Whether it interrupts the program, for which it overtakes what waits.
    pub fn is_interrupt(&self) -> bool {
        match self {
            Self::Bytes(bytes) => *bytes == [3],
            Self::Key(key) => key.is_interrupt(),
            _ => false,
        }
    }
}

/// What a daemon knows of a writer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Known {
    /// An input of the writer is on record here. If the writer sent some and
    /// this is false, the record was lost, and they may have arrived.
    pub before: bool,
    /// Every input up to this number is settled: written to the program, or
    /// dropped for good, as Ctrl+C drops what waits before it.
    pub through: u64,
    /// The highest number that may have arrived or not, 0 for none. It is
    /// never written again.
    pub uncertain: u64,
}

/// Sends an input, or meets the daemon before sending any over a connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Typing {
    pub terminal: TerminalId,
    pub writer: Uuid,
    /// The lowest number the writer still keeps, or the next one it will use.
    /// It never sends a lower one again.
    pub first: u64,
    pub input: Option<NumberedInput>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NumberedInput {
    pub number: u64,
    /// The one typed before it that the writer still keeps, 0 for none. A
    /// daemon that lacks that one doesn't take this one either, which would
    /// overtake it.
    pub after: u64,
    /// What the terminal ran when this was typed, for which alone it is
    /// meant. None is whatever the terminal runs now.
    pub execution: Option<Uuid>,
    pub input: TypedInput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypingReply {
    /// Names what the terminal runs, alike for every daemon that takes it up.
    pub execution: Uuid,
    /// Whether the daemon has the input now. If it hasn't, it lacks the one
    /// typed before, or knows nothing of the writer, which then has to meet
    /// it again. Always true for a meeting.
    pub taken: bool,
    pub known: Known,
}

impl Operation for Typing {
    const CAPABILITY: Capability = Capability::TerminalTyping;
    type Reply = TypingReply;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        digest::hex,
        model::HostSessionProof,
        terminal::{
            KeyAction, KeyModifiers, MouseAction, MouseButton, TerminalKey,
            ipc::{named::NamedEnvelope, write_frame},
        },
    };

    /// `payload` in the frame that carries it.
    fn framed<T>(payload: &T) -> String
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let frame = NamedEnvelope::new(331, 46, proof, Typing::CAPABILITY, payload).unwrap();
        assert_eq!(&frame.decode_payload::<T>().unwrap(), payload);
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame.wire()).unwrap();
        hex(&bytes)
    }

    /// A daemon and a client of different versions both speak the operation
    /// under this name, so a change to any of these bytes needs a new name.
    #[test]
    fn typing_frames_match_the_recording() {
        let recording: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/wire-formats/capabilities/terminal.typing.v1.json"
        ))
        .unwrap();
        assert_eq!(recording["feature"], Typing::CAPABILITY.name());
        let modifiers = KeyModifiers {
            control: true,
            ..KeyModifiers::default()
        };
        let key = KeyInput {
            action: KeyAction::Press,
            key: TerminalKey::Character('é'),
            modifiers,
            text: Some("é".into()),
            unshifted_codepoint: Some('e'),
        };
        let mouse = MouseInput {
            action: MouseAction::Release,
            button: Some(MouseButton::Left),
            modifiers,
            x: 1.5,
            y: 2.0,
            screen_width: 800,
            screen_height: 600,
            cell_width: 9,
            cell_height: 18,
            any_button_pressed: false,
        };
        let execution = Uuid::from_u128(2);
        let requests: Vec<_> = [
            None,
            Some(TypedInput::Bytes(vec![3])),
            Some(TypedInput::Paste {
                text: "a\n".into(),
                origin: PasteOrigin::Drop,
            }),
            Some(TypedInput::Key(key.clone())),
            Some(TypedInput::Mouse(mouse)),
            Some(TypedInput::HeldKey(key)),
            Some(TypedInput::HeldButton(mouse)),
        ]
        .into_iter()
        .map(|input| {
            framed(&Typing {
                terminal: TerminalId::from_uuid(Uuid::from_u128(1)),
                writer: Uuid::from_u128(3),
                first: 299,
                input: input.map(|input| NumberedInput {
                    number: 300,
                    after: 299,
                    execution: Some(execution),
                    input,
                }),
            })
        })
        .collect();
        assert_eq!(recording["requests"], serde_json::json!(requests));
        let reply = TypingReply {
            execution,
            taken: true,
            known: Known {
                before: true,
                through: 299,
                uncertain: 7,
            },
        };
        assert_eq!(recording["response"], framed(&reply));
    }
}
