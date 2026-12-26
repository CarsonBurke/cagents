//! Bounded PTY frames retain pair ownership after command encoding.
use super::{
    KeyAction, KeyInput, MouseAction, MouseButton, MouseInput, PTY_WRITE_CAPACITY, admission,
    typed::Owed,
};
use std::{collections::VecDeque, sync::Arc};

const HELD_LIMIT: usize = 512;
const FRAME_LIMIT: usize = 4096;
const RELEASE_BYTES: usize = 128;
const PASTE_CLOSING: usize = b"\x1b[201~".len();

use super::{admission::Identity, typed::Typed};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    User,
    Text,
    Reply,
    Packet,
    Paste,
    Finish,
    Press(u64),
    Repeat(u64),
    Release(u64),
}
#[derive(Debug)]
#[cfg_attr(test, derive(Clone))]
struct Frame {
    bytes: Vec<u8>,
    offset: usize,
    /// Encoded bytes of the same input before `bytes`.
    before: u64,
    kind: Kind,
    paired: bool,
    // The command's aggregate credit survives transfer into its encoded bytes.
    permit: Option<Arc<admission::Permit>>,
}

impl Frame {
    /// Leaves only `bytes` of what isn't written yet.
    fn finish_with(&mut self, bytes: Vec<u8>) {
        self.before += self.offset as u64;
        self.offset = 0;
        self.bytes = bytes;
        self.kind = Kind::Finish;
    }

    fn typed(&self) -> Option<&Arc<Typed>> {
        self.permit.as_ref()?.typed()
    }

    fn end(&self) -> u64 {
        self.before + self.bytes.len() as u64
    }

    fn written(&self) -> u64 {
        self.before + self.offset as u64
    }
}
/// The release a held press is owed, as its view would have sent it.
#[derive(Clone, Debug)]
pub(super) enum Release {
    Key(KeyInput),
    Mouse(MouseInput),
}
impl Release {
    fn key(press: &KeyInput) -> Self {
        Self::Key(KeyInput {
            action: KeyAction::Release,
            key: press.key,
            modifiers: press.modifiers,
            text: None,
            unshifted_codepoint: press.unshifted_codepoint,
        })
    }
    fn mouse(press: &MouseInput) -> Self {
        Self::Mouse(MouseInput {
            action: MouseAction::Release,
            any_button_pressed: false,
            ..*press
        })
    }
}
#[derive(Debug)]
#[cfg_attr(test, derive(Clone))]
struct Owner {
    token: u64,
    identity: Identity,
    escaped: bool,
    paired: bool,
    releasing: bool,
    claim: Option<Arc<admission::Cleanup>>,
    release: Release,
}

#[derive(Debug, Default)]
#[cfg_attr(test, derive(Clone))]
pub(super) struct PendingInput {
    frames: VecDeque<Frame>,
    owners: Vec<Owner>,
    bytes: usize,
    next: u64,
    // No child-consumption acknowledgement exists. Never infer that a sent
    // paired frame is safe to flush from an empty userspace or kernel queue.
    kernel_protected: bool,
    /// Crash-adopted terminals may inherit keys or buttons pressed before the
    /// crash. Allow at most one unmatched release per identity before any
    /// local press or release for that identity.
    allow_unmatched_adopted_release: bool,
    adopted_release_identities: Vec<Identity>,
}

fn utf8_safe_cut(bytes: &[u8], limit: usize) -> usize {
    let mut cut = limit.min(bytes.len());
    if cut < bytes.len() {
        while cut > 0 && bytes[cut] & 0xc0 == 0x80 {
            cut -= 1;
        }
    }
    cut
}

impl PendingInput {
    pub(super) fn len(&self) -> usize {
        self.bytes
    }
    pub(super) fn is_empty(&self) -> bool {
        self.bytes == 0
    }
    pub(super) fn has_held_input(&self) -> bool {
        !self.owners.is_empty()
    }
    /// Whether the child holds a press it is owed a release for. A hold its
    /// view never released, but which the child never saw or could not be
    /// told the end of, leaves it as idle as no hold at all.
    pub(super) fn owes_release(&self) -> bool {
        self.owners
            .iter()
            .any(|owner| owner.releasing || owner.escaped && owner.paired)
    }
    pub(super) fn has_key_owner(&self, key: &KeyInput) -> bool {
        self.owners
            .iter()
            .any(|owner| owner.identity == Identity::key(key) && !owner.releasing)
    }
    pub(super) fn can_flush_kernel(&self) -> bool {
        !self.kernel_protected && !self.owners.iter().any(|owner| owner.escaped)
    }
    pub(super) fn allow_adopted_releases(&mut self) {
        self.allow_unmatched_adopted_release = true;
    }
    #[cfg(test)]
    pub(super) fn front(&self) -> &[u8] {
        self.frames
            .front()
            .map_or(&[], |frame| &frame.bytes[frame.offset..])
    }
    /// Next slice to write to the PTY within `budget`. When `made_progress` is
    /// true, avoids slicing protocol frames, bracketed paste delimiters, or
    /// UTF-8 scalar code points at the loop budget boundary; when false, falls
    /// back to `budget` so a frame larger than the budget still makes progress.
    pub(super) fn front_chunk(&self, budget: usize, made_progress: bool) -> &[u8] {
        let Some(frame) = self.frames.front() else {
            return &[];
        };
        let remaining = &frame.bytes[frame.offset..];
        if budget == 0 || remaining.is_empty() {
            return &[];
        }
        if remaining.len() <= budget {
            return remaining;
        }
        match frame.kind {
            Kind::Packet | Kind::Press(_) | Kind::Repeat(_) | Kind::Release(_) | Kind::Finish => {
                if made_progress {
                    &[]
                } else {
                    &remaining[..budget]
                }
            }
            Kind::Text => {
                let cut = utf8_safe_cut(remaining, budget);
                if cut > 0 {
                    &remaining[..cut]
                } else if made_progress {
                    &[]
                } else {
                    &remaining[..budget]
                }
            }
            Kind::Paste => {
                let closing = frame.bytes.len().saturating_sub(6);
                let mut end = (frame.offset + budget).min(frame.bytes.len());
                // Do not slice inside `\x1b[201~`.
                if closing < end && end < frame.bytes.len() {
                    end = closing;
                }
                // Do not slice a UTF-8 scalar in the paste body.
                if 6 < end && end < closing {
                    while end > 6 && frame.bytes[end] & 0xc0 == 0x80 {
                        end -= 1;
                    }
                }
                // Do not slice inside `\x1b[200~`.
                if 0 < end && end < 6 {
                    end = 0;
                }
                if end > frame.offset {
                    &frame.bytes[frame.offset..end]
                } else if made_progress {
                    &[]
                } else {
                    &remaining[..budget]
                }
            }
            Kind::User | Kind::Reply => &remaining[..budget],
        }
    }
    fn reservations(&self) -> usize {
        self.owners.iter().filter(|owner| !owner.releasing).count()
    }
    fn fits(&self, bytes: usize, frames: usize, reservations: usize) -> bool {
        self.bytes
            .saturating_add(bytes)
            .saturating_add(reservations.saturating_mul(RELEASE_BYTES))
            <= PTY_WRITE_CAPACITY
            && self
                .frames
                .len()
                .saturating_add(frames)
                .saturating_add(reservations)
                <= FRAME_LIMIT
    }
    fn append(
        &mut self,
        bytes: &[u8],
        kind: Kind,
        paired: bool,
        permit: Option<Arc<admission::Permit>>,
    ) {
        if bytes.is_empty() {
            return;
        }
        let mut frame = Frame {
            bytes: bytes.to_vec(),
            offset: 0,
            before: 0,
            kind,
            paired: paired
                || kind == Kind::Reply
                || (bytes.len() > 1
                    && matches!(kind, Kind::Press(_) | Kind::Repeat(_) | Kind::Release(_))),
            permit,
        };
        self.leave_out_written(&mut frame);
        if frame.offset == frame.bytes.len() {
            self.retire_closed_owners();
            return;
        }
        self.bytes += frame.bytes.len() - frame.offset;
        self.frames.push_back(frame);
    }
    /// An earlier daemon may have written the frame's beginning, or all of it.
    fn leave_out_written(&mut self, frame: &mut Frame) {
        let Some(typed) = frame.typed() else {
            return;
        };
        let length = frame.bytes.len();
        let before = typed.encoded(length);
        let owed = typed.owed(before, before + length as u64);
        frame.before = before;
        match owed {
            Owed::From(0) => return,
            Owed::From(written) => frame.offset = written,
            Owed::End(length) => {
                frame.offset = frame.bytes.len();
                if frame.kind == Kind::Paste {
                    let closing = length.min(PASTE_CLOSING);
                    frame.offset -= closing;
                    let bytes = frame.bytes.split_off(frame.offset);
                    frame.finish_with(bytes);
                }
            }
        }
        self.kernel_protected = true;
        if let Kind::Press(token) | Kind::Repeat(token) = frame.kind
            && let Some(owner) = self.owners.iter_mut().find(|owner| owner.token == token)
        {
            owner.escaped = true;
        }
    }
    pub(super) fn admit_bytes(
        &mut self,
        bytes: &[u8],
        user: bool,
        permit: Option<Arc<admission::Permit>>,
    ) -> bool {
        if bytes.is_empty() {
            return true;
        }
        // Input also carries IME commits and unbracketed paste. Validate text
        // here without treating arbitrary binary API input as UTF-8 framing.
        let kind = if !user {
            Kind::Reply
        } else if std::str::from_utf8(bytes).is_ok() {
            Kind::Text
        } else {
            Kind::User
        };
        let merge = self.frames.back().is_some_and(|frame| {
            frame.kind == kind
                // Keep a consumed text prefix until its scalar has finished;
                // compacting it could hide an escaped UTF-8 leading byte.
                && (kind != Kind::Text || frame.offset == 0)
                && match (&frame.permit, &permit) {
                    (None, None) => true,
                    // Numbered bytes stay in the frame they were counted in.
                    (Some(left), Some(right)) => {
                        Arc::ptr_eq(left, right) && left.typed().is_none()
                    }
                    _ => false,
                }
        });
        if !self.fits(bytes.len(), usize::from(!merge), self.reservations()) {
            return false;
        }
        if merge {
            let frame = self.frames.back_mut().unwrap();
            if frame.offset != 0 {
                frame.bytes.drain(..frame.offset);
                frame.offset = 0;
            }
            frame.bytes.extend_from_slice(bytes);
            self.bytes += bytes.len();
        } else {
            self.append(bytes, kind, false, permit);
        }
        true
    }
    pub(super) fn admit_paste(
        &mut self,
        bytes: &[u8],
        bracketed: bool,
        permit: Option<Arc<admission::Permit>>,
    ) -> bool {
        if !bracketed {
            return self.admit_bytes(bytes, true, permit);
        }
        debug_assert!(bytes.starts_with(b"\x1b[200~") && bytes.ends_with(b"\x1b[201~"));
        if !self.fits(bytes.len(), 1, self.reservations()) {
            return false;
        }
        self.append(bytes, Kind::Paste, true, permit);
        true
    }
    pub(super) fn admit_packet(
        &mut self,
        bytes: &[u8],
        permit: Option<Arc<admission::Permit>>,
    ) -> bool {
        self.admit_whole(bytes, Kind::Packet, permit)
    }
    /// A release whose press has no owner here. An interrupt doesn't cancel
    /// it, or the program would hold that key or button down for good.
    pub(super) fn admit_owed_release(
        &mut self,
        bytes: &[u8],
        permit: Option<Arc<admission::Permit>>,
    ) -> bool {
        self.admit_whole(bytes, Kind::Finish, permit)
    }
    fn admit_whole(
        &mut self,
        bytes: &[u8],
        kind: Kind,
        permit: Option<Arc<admission::Permit>>,
    ) -> bool {
        if !self.fits(
            bytes.len(),
            usize::from(!bytes.is_empty()),
            self.reservations(),
        ) {
            return false;
        }
        self.append(bytes, kind, true, permit);
        true
    }
    pub(super) fn admit_key(
        &mut self,
        input: &KeyInput,
        bytes: &[u8],
        paired: bool,
        permit: Option<Arc<admission::Permit>>,
        claim: Option<Arc<admission::Cleanup>>,
    ) -> bool {
        self.admit_pair(
            Identity::key(input),
            input.action,
            bytes,
            paired,
            permit,
            claim,
            || Release::key(input),
        )
    }
    pub(super) fn admit_mouse(
        &mut self,
        input: &MouseInput,
        bytes: &[u8],
        permit: Option<Arc<admission::Permit>>,
        claim: Option<Arc<admission::Cleanup>>,
    ) -> bool {
        let Some(button) = input.button else {
            return if input.action == MouseAction::Release {
                true
            } else {
                self.admit_packet(bytes, permit)
            };
        };
        // Wheel and motion events do not create a held button pair.
        if input.action == MouseAction::Motion
            || matches!(button, MouseButton::WheelUp | MouseButton::WheelDown)
        {
            return self.admit_packet(bytes, permit);
        }
        self.admit_pair(
            Identity::Mouse(button),
            if input.action == MouseAction::Release {
                KeyAction::Release
            } else {
                KeyAction::Press
            },
            bytes,
            true,
            permit,
            claim,
            || Release::mouse(input),
        )
    }
    fn admit_pair(
        &mut self,
        identity: Identity,
        action: KeyAction,
        bytes: &[u8],
        paired: bool,
        permit: Option<Arc<admission::Permit>>,
        claim: Option<Arc<admission::Cleanup>>,
        release: impl FnOnce() -> Release,
    ) -> bool {
        let found = self.owners.iter().position(|owner| {
            owner.identity == identity
                && !owner.releasing
                && (match (&claim, &owner.claim) {
                    (Some(expected), Some(actual)) => Arc::ptr_eq(expected, actual),
                    (Some(_), None) => false,
                    (None, _) => true,
                })
        });
        if action == KeyAction::Release {
            let Some(index) = found else {
                if self.allow_unmatched_adopted_release
                    && claim.is_none()
                    && !bytes.is_empty()
                    && !self.adopted_release_identities.contains(&identity)
                {
                    if bytes.len() > RELEASE_BYTES
                        || self.adopted_release_identities.len() >= HELD_LIMIT
                        || !self.fits(bytes.len(), 1, self.reservations())
                    {
                        return false;
                    }
                    self.adopted_release_identities.push(identity);
                    self.append(bytes, Kind::Packet, true, permit);
                }
                return true;
            };
            if self.owners[index].releasing {
                return true;
            }
            // The child's current protocol has no release, so none is owed: it
            // may have asked for them when the press was sent, and stopped since.
            if bytes.is_empty() {
                let token = self.owners[index].token;
                self.owners[index].releasing = true;
                if !self.frames.iter().any(
                    |frame| matches!(frame.kind, Kind::Press(id) | Kind::Repeat(id) if id == token),
                ) {
                    let owner = self.owners.remove(index);
                    if let Some(claim) = owner.claim {
                        claim.released();
                    }
                }
                return true;
            }
            if bytes.len() > RELEASE_BYTES {
                return false;
            }
            let token = self.owners[index].token;
            // A zero-byte press never escaped and has no pending frame. It
            // cannot authorize a new protocol's nonempty release after a mode change.
            if !self.owners[index].escaped
                && !self
                    .frames
                    .iter()
                    .any(|frame| frame.kind == Kind::Press(token))
            {
                let owner = self.owners.remove(index);
                if let Some(claim) = owner.claim {
                    claim.canceled();
                }
                return true;
            }
            let reservations = self.reservations().saturating_sub(1);
            if !self.fits(bytes.len(), 1, reservations) {
                return false;
            }
            self.owners[index].releasing = true;
            self.append(bytes, Kind::Release(token), true, permit);
            return true;
        }
        if action == KeyAction::Repeat && found.is_none() {
            return false;
        }
        if let Some(index) = found {
            if self.owners[index].releasing {
                return false;
            }
            if !self.fits(
                bytes.len(),
                usize::from(!bytes.is_empty()),
                self.reservations(),
            ) {
                return false;
            }
            self.owners[index].paired |= paired && !bytes.is_empty();
            self.append(
                bytes,
                Kind::Repeat(self.owners[index].token),
                paired,
                permit,
            );
            if let Some(claim) = claim {
                claim.encoded();
            }
            return true;
        }
        if self.owners.len() >= HELD_LIMIT
            || !self.fits(
                bytes.len(),
                usize::from(!bytes.is_empty()),
                self.reservations() + 1,
            )
        {
            return false;
        }
        self.next = self
            .next
            .checked_add(1)
            .expect("terminal input ownership exhausted");
        let token = self.next;
        if let Some(claim) = &claim {
            claim.encoded();
        }
        if self.allow_unmatched_adopted_release
            && !self.adopted_release_identities.contains(&identity)
            && self.adopted_release_identities.len() < HELD_LIMIT
        {
            self.adopted_release_identities.push(identity);
        }
        self.owners.push(Owner {
            token,
            identity,
            escaped: false,
            paired,
            releasing: false,
            claim,
            release: release(),
        });
        self.append(bytes, Kind::Press(token), paired, permit);
        true
    }
    /// Says that the front frame is about to be written, and must be followed
    /// by [`Self::consume`] or [`Self::wrote_nothing`].
    pub(super) fn writing(&self) {
        if let Some(frame) = self.frames.front()
            && let Some(typed) = frame.typed()
        {
            typed.writing(frame.written(), frame.end());
        }
    }
    pub(super) fn wrote_nothing(&self) {
        if let Some(frame) = self.frames.front()
            && let Some(typed) = frame.typed()
        {
            typed.wrote(frame.written(), frame.end());
        }
    }
    pub(super) fn consume(&mut self, count: usize) {
        let frame = self.frames.front_mut().expect("written PTY frame exists");
        assert!(count <= frame.bytes.len() - frame.offset);
        if count == 0 {
            return;
        }
        let partial = count < frame.bytes.len() - frame.offset;
        let written_start = frame.offset;
        frame.offset += count;
        if let Some(typed) = frame.typed() {
            typed.wrote(frame.written(), frame.end());
        }
        self.bytes -= count;
        if let Kind::Press(token) | Kind::Repeat(token) = frame.kind
            && let Some(owner) = self.owners.iter_mut().find(|owner| owner.token == token)
        {
            owner.escaped = true;
        }
        if frame.paired
            // Even one complete master write does not prove the reader has
            // consumed a whole scalar. A kernel flush could split its bytes.
            || frame.kind == Kind::Text
                && frame.bytes[written_start..frame.offset].iter().any(|byte| !byte.is_ascii())
            || partial
                && matches!(
                    frame.kind,
                    Kind::Press(_) | Kind::Repeat(_) | Kind::Release(_)
                )
        {
            self.kernel_protected = true;
        }
        if frame.offset == frame.bytes.len() {
            if let Kind::Release(token) = frame.kind {
                self.owners.retain(|owner| {
                    if owner.token == token {
                        if let Some(claim) = &owner.claim {
                            claim.released();
                        }
                        false
                    } else {
                        true
                    }
                });
            }
            self.frames.pop_front();
            self.retire_closed_owners();
        }
    }
    fn retire_closed_owners(&mut self) {
        self.owners.retain(|owner| {
            let keep = !owner.releasing || self.frames.iter().any(|frame| matches!(frame.kind, Kind::Press(id) | Kind::Repeat(id) | Kind::Release(id) if id == owner.token));
            if !keep && let Some(claim) = &owner.claim { claim.released(); }
            keep
        });
    }
    /// Settles every hold before another owner takes the terminal. A view
    /// releases what it pressed only while it keeps focus: a shortcut that
    /// moves focus, a workspace switch or a closed window leaves its press
    /// held for good, and no later owner could release it. A press the child
    /// never saw, or one sent in a protocol without releases, owes nothing
    /// and is forgotten. A release the child is owed is queued, as `encode`
    /// writes it in the child's current protocol, or forgotten when that
    /// protocol has none. A hold whose press is still queued, or whose
    /// release cannot be encoded or queued, stays.
    pub(super) fn settle_holds(&mut self, mut encode: impl FnMut(&Release) -> Option<Vec<u8>>) {
        let mut index = 0;
        while index < self.owners.len() {
            let owner = &self.owners[index];
            let token = owner.token;
            let queued = self.frames.iter().any(
                |frame| matches!(frame.kind, Kind::Press(id) | Kind::Repeat(id) if id == token),
            );
            if owner.releasing || queued {
                index += 1;
                continue;
            }
            if owner.escaped && owner.paired {
                let Some(bytes) = encode(&owner.release) else {
                    index += 1;
                    continue;
                };
                if !bytes.is_empty() {
                    // Its own reservation is what makes room for it.
                    let reservations = self.reservations().saturating_sub(1);
                    if bytes.len() <= RELEASE_BYTES && self.fits(bytes.len(), 1, reservations) {
                        self.owners[index].releasing = true;
                        self.append(&bytes, Kind::Release(token), true, None);
                    }
                    index += 1;
                    continue;
                }
            }
            let owner = self.owners.remove(index);
            if let Some(claim) = owner.claim {
                if owner.escaped {
                    claim.released();
                } else {
                    claim.canceled();
                }
            }
        }
    }
    pub(super) fn cancel(&mut self) {
        // Keep only owners whose press may have reached the original child.
        // Unsent press+release pairs disappear together, never as phantom ups.
        self.owners.retain(|owner| {
            if !owner.escaped
                && let Some(claim) = &owner.claim
            {
                claim.canceled();
            }
            owner.escaped
        });
        self.frames.retain_mut(|frame| match frame.kind {
            Kind::Reply | Kind::Finish => true,
            Kind::User => false,
            Kind::Text => {
                if frame.offset == 0 {
                    return false;
                }
                let mut end = frame.offset;
                while end < frame.bytes.len() && frame.bytes[end] & 0xc0 == 0x80 {
                    end += 1;
                }
                if end == frame.offset {
                    return false;
                }
                // Complete only a scalar whose prefix escaped. Later text is
                // still cancelable, and another interrupt cannot drop Finish.
                let scalar = frame.bytes[frame.offset..end].to_vec();
                frame.finish_with(scalar);
                true
            }
            Kind::Packet => frame.offset > 0,
            Kind::Paste => {
                if frame.offset == 0 {
                    return false;
                }
                let closing = frame.bytes.len() - PASTE_CLOSING;
                let mut remaining = Vec::with_capacity(12);
                if frame.offset < 6 {
                    remaining.extend_from_slice(&frame.bytes[frame.offset..6]);
                }
                // If a UTF-8 scalar's prefix has escaped, finish only that
                // scalar before the closing marker; cancel the unsent body.
                let mut suffix = frame.offset.max(6);
                while suffix < closing && frame.bytes[suffix] & 0xc0 == 0x80 {
                    remaining.push(frame.bytes[suffix]);
                    suffix += 1;
                }
                remaining.extend_from_slice(&frame.bytes[frame.offset.max(closing)..]);
                frame.finish_with(remaining);
                true
            }
            Kind::Release(token) => self.owners.iter().any(|owner| owner.token == token),
            Kind::Press(token) | Kind::Repeat(token) => {
                frame.offset > 0 && self.owners.iter().any(|owner| owner.token == token)
            }
        });
        self.bytes = self
            .frames
            .iter()
            .map(|frame| frame.bytes.len() - frame.offset)
            .sum();
        self.retire_closed_owners();
    }
}

// Existing low-level fixtures append raw pending bytes without a command.
#[cfg(test)]
impl<'a> Extend<&'a u8> for PendingInput {
    fn extend<T: IntoIterator<Item = &'a u8>>(&mut self, bytes: T) {
        let bytes = bytes.into_iter().copied().collect::<Vec<_>>();
        assert!(self.admit_bytes(&bytes, true, None));
    }
}
#[cfg(test)]
impl PartialEq for PendingInput {
    fn eq(&self, other: &Self) -> bool {
        self.frames
            .iter()
            .flat_map(|frame| frame.bytes[frame.offset..].iter())
            .eq(other
                .frames
                .iter()
                .flat_map(|frame| frame.bytes[frame.offset..].iter()))
            && self
                .owners
                .iter()
                .map(|owner| {
                    (
                        owner.token,
                        owner.identity,
                        owner.escaped,
                        owner.paired,
                        owner.releasing,
                    )
                })
                .eq(other.owners.iter().map(|owner| {
                    (
                        owner.token,
                        owner.identity,
                        owner.escaped,
                        owner.paired,
                        owner.releasing,
                    )
                }))
            && self.kernel_protected == other.kernel_protected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{KeyModifiers, TerminalKey};

    fn key(action: KeyAction) -> KeyInput {
        KeyInput {
            action,
            key: TerminalKey::Character('a'),
            text: None,
            unshifted_codepoint: Some('a'),
            modifiers: KeyModifiers::default(),
        }
    }
    fn drain(queue: &mut PendingInput) -> Vec<u8> {
        let mut bytes = Vec::new();
        while !queue.is_empty() {
            let next = queue.front().to_vec();
            queue.consume(next.len());
            bytes.extend(next);
        }
        bytes
    }
    #[test]
    fn text_cancellation_finishes_only_started_scalars_and_keeps_kernel_proof_unknown() {
        let text = "a€é🦀tail".as_bytes();
        for written in 0..=text.len() {
            let mut queue = PendingInput::default();
            assert!(queue.admit_bytes(text, true, None));
            if written != 0 {
                queue.consume(written);
            }
            let protected = text[..written].iter().any(|byte| !byte.is_ascii());
            assert_eq!(!queue.can_flush_kernel(), protected);
            queue.cancel();
            queue.cancel();
            assert!(queue.admit_bytes(b"INT", true, None));
            let mut end = written;
            while end < text.len() && text[end] & 0xc0 == 0x80 {
                end += 1;
            }
            let mut expected = text[written..end].to_vec();
            expected.extend_from_slice(b"INT");
            assert_eq!(drain(&mut queue), expected, "split {written}");
        }
        let mut queue = PendingInput::default();
        assert!(queue.admit_bytes("€old".as_bytes(), true, None));
        queue.consume(1);
        assert!(queue.admit_bytes("énew".as_bytes(), true, None));
        queue.cancel();
        assert_eq!(
            drain(&mut queue),
            [0x82, 0xac],
            "later text must not hide the started scalar"
        );
        let mut binary = PendingInput::default();
        assert!(binary.admit_bytes(&[0xff, 0x80, b'x'], true, None));
        binary.consume(1);
        binary.cancel();
        assert!(binary.is_empty());
        assert!(
            binary.can_flush_kernel(),
            "arbitrary binary input has no invented UTF-8 framing"
        );
    }

    #[test]
    fn a_release_the_current_protocol_cannot_write_ends_the_hold() {
        let mut queue = PendingInput::default();
        assert!(queue.admit_key(&key(KeyAction::Press), b"DOWN", true, None, None));
        // Still queued: the press goes out, and nothing is owed after it.
        let mut unsent = queue.clone();
        assert!(unsent.admit_key(&key(KeyAction::Release), b"", false, None, None));
        assert_eq!(drain(&mut unsent), b"DOWN");
        assert!(!unsent.has_held_input());

        assert_eq!(drain(&mut queue), b"DOWN");
        assert!(queue.owes_release());
        assert!(queue.admit_key(&key(KeyAction::Release), b"", false, None, None));
        assert!(!queue.has_held_input());
        // The child may not have read the press yet.
        assert!(!queue.can_flush_kernel());
    }
    #[test]
    fn merging_a_partly_consumed_reply_compacts_backing_storage() {
        let mut queue = PendingInput::default();
        assert!(queue.admit_bytes(&[b'r'; 1024], false, None));
        for _ in 0..10000 {
            queue.consume(512);
            assert!(queue.admit_bytes(&[b'r'; 512], false, None));
            let frame = queue.frames.front().unwrap();
            assert_eq!(queue.len(), 1024);
            assert_eq!(frame.offset, 0);
            assert_eq!(frame.bytes.len(), 1024);
            assert!(frame.bytes.capacity() <= 2048);
        }
    }
    #[test]
    fn started_bracketed_paste_finishes_markers_and_only_the_split_scalar() {
        let encoded = b"\x1b[200~a\xc3\xa9body\x1b[201~";
        for written in 0..encoded.len() {
            let mut queue = PendingInput::default();
            assert!(queue.admit_paste(encoded, true, None));
            if written != 0 {
                queue.consume(written);
            }
            queue.cancel();
            queue.cancel();
            assert!(queue.admit_bytes(b"INT", true, None));
            let rest = drain(&mut queue);
            let mut expected = Vec::new();
            if written != 0 {
                if written < 6 {
                    expected.extend_from_slice(&encoded[written..6]);
                }
                if written == 8 {
                    expected.push(0xa9);
                }
                expected.extend_from_slice(&encoded[written.max(encoded.len() - 6)..]);
                assert!(!queue.can_flush_kernel());
            }
            expected.extend_from_slice(b"INT");
            assert_eq!(rest, expected, "split {written}");
        }
    }
    #[test]
    fn partial_unpaired_mouse_packet_keeps_its_suffix_before_interrupt() {
        for written in 0..8 {
            let mut queue = PendingInput::default();
            assert!(queue.admit_packet(b"\x1b[<64;1M", None));
            if written != 0 {
                queue.consume(written);
            }
            queue.cancel();
            assert!(queue.admit_bytes(b"INT", true, None));
            let mut expected = if written == 0 {
                Vec::new()
            } else {
                b"\x1b[<64;1M"[written..].to_vec()
            };
            expected.extend_from_slice(b"INT");
            assert_eq!(drain(&mut queue), expected);
        }
    }
    #[test]
    fn canceled_old_cleanup_cannot_retire_a_new_same_key_owner() {
        let (wake, _rx) = crossbeam_channel::bounded(1);
        let pool = admission::CleanupPool::new(wake);
        let (old, ticket) = pool.press(Identity::key(&key(KeyAction::Press))).unwrap();
        let mut queue = PendingInput::default();
        assert!(queue.admit_key(
            &key(KeyAction::Press),
            b"OLD",
            true,
            None,
            Some(old.clone())
        ));
        drop(ticket);
        queue.cancel();
        let (new, ticket) = pool.press(Identity::key(&key(KeyAction::Press))).unwrap();
        assert!(!Arc::ptr_eq(&old, &new));
        assert!(queue.admit_key(
            &key(KeyAction::Press),
            b"NEW",
            true,
            None,
            Some(new.clone())
        ));
        drop(ticket);
        assert_eq!(drain(&mut queue), b"NEW");
        assert!(queue.admit_key(&key(KeyAction::Release), b"STALE", true, None, Some(old)));
        assert!(queue.is_empty());
        assert!(queue.has_held_input());
        assert!(queue.admit_key(&key(KeyAction::Release), b"UP", true, None, Some(new)));
        assert_eq!(drain(&mut queue), b"UP");
        assert!(!queue.has_held_input());
    }
    #[test]
    fn cancellation_keeps_unsent_release_of_an_escaped_press_and_never_replays_a_sent_up() {
        let mut queue = PendingInput::default();
        assert!(queue.admit_key(&key(KeyAction::Press), b"DOWN", true, None, None));
        assert_eq!(drain(&mut queue), b"DOWN");
        assert!(queue.admit_bytes(b"bulk", true, None));
        assert!(queue.admit_key(&key(KeyAction::Release), b"UP", true, None, None));
        queue.cancel();
        assert_eq!(drain(&mut queue), b"UP");
        assert!(!queue.can_flush_kernel());
        assert!(queue.admit_key(&key(KeyAction::Release), b"UP", true, None, None));
        queue.cancel();
        assert!(drain(&mut queue).is_empty());
        assert!(!queue.has_held_input());
    }
    #[test]
    fn canceled_wholly_unsent_press_and_release_never_create_a_phantom_up() {
        let mut queue = PendingInput::default();
        assert!(queue.admit_key(&key(KeyAction::Press), b"DOWN", true, None, None));
        assert!(queue.admit_key(&key(KeyAction::Release), b"UP", true, None, None));
        queue.cancel();
        assert!(queue.is_empty());
        assert!(!queue.has_held_input());
        assert!(queue.can_flush_kernel());
        assert!(queue.admit_key(&key(KeyAction::Release), b"UP", true, None, None));
        assert!(queue.is_empty());
    }
    #[test]
    fn a_release_with_no_owning_press_is_dropped() {
        let mut queue = PendingInput::default();
        assert!(queue.admit_key(&key(KeyAction::Release), b"UP", true, None, None));
        assert!(queue.is_empty());
        assert!(!queue.has_held_input());
        assert!(queue.can_flush_kernel());
        // A later press still starts its own pair.
        assert!(queue.admit_key(&key(KeyAction::Press), b"DOWN", true, None, None));
        assert!(queue.admit_key(&key(KeyAction::Release), b"UP", true, None, None));
        assert_eq!(drain(&mut queue), b"DOWNUP");
        assert!(!queue.has_held_input());
    }
    #[test]
    fn cancellation_finishes_a_partial_protocol_frame_before_release_and_interrupt() {
        let mut queue = PendingInput::default();
        assert!(queue.admit_key(&key(KeyAction::Press), b"\x1b[97;1:1u", true, None, None));
        queue.consume(1);
        assert!(queue.admit_key(&key(KeyAction::Release), b"\x1b[97;1:3u", true, None, None));
        queue.cancel();
        assert!(queue.admit_bytes(b"INT", true, None));
        assert_eq!(drain(&mut queue), b"[97;1:1u\x1b[97;1:3uINT");
        assert!(!queue.can_flush_kernel());
    }
    #[test]
    fn bulk_backpressure_cannot_consume_a_held_keys_reserved_release_capacity() {
        let mut queue = PendingInput::default();
        assert!(queue.admit_key(&key(KeyAction::Press), b"DOWN", true, None, None));
        assert_eq!(drain(&mut queue), b"DOWN");
        assert!(queue.admit_bytes(&vec![b'x'; PTY_WRITE_CAPACITY - RELEASE_BYTES], true, None));
        assert!(!queue.admit_bytes(b"x", true, None));
        assert!(queue.admit_key(
            &key(KeyAction::Release),
            &[b'U'; RELEASE_BYTES],
            true,
            None,
            None
        ));
        assert_eq!(queue.len(), PTY_WRITE_CAPACITY);
        queue.cancel();
        assert_eq!(drain(&mut queue), vec![b'U'; RELEASE_BYTES]);
    }
    #[test]
    fn bytes_retain_their_original_command_credit_until_written_or_canceled() {
        let budget = admission::Budget::new(1);
        let permit = budget.try_acquire().unwrap();
        let mut queue = PendingInput::default();
        assert!(queue.admit_bytes(b"pending", true, Some(permit.clone())));
        drop(permit);
        assert!(budget.try_acquire().is_none());
        queue.cancel();
        assert!(budget.try_acquire().is_some());
    }
    #[test]
    fn modifier_changes_do_not_change_pair_identity_and_repeats_share_one_owner() {
        let mut queue = PendingInput::default();
        assert!(queue.admit_key(&key(KeyAction::Press), b"D", true, None, None));
        assert_eq!(drain(&mut queue), b"D");
        let mut repeat = key(KeyAction::Repeat);
        repeat.modifiers.control = true;
        assert!(queue.admit_key(&repeat, b"R", true, None, None));
        assert_eq!(queue.owners.len(), 1);
        let mut release = key(KeyAction::Release);
        release.modifiers.shift = true;
        assert!(queue.admit_key(&release, b"U", true, None, None));
        assert_eq!(drain(&mut queue), b"RU");
        assert!(!queue.has_held_input());
    }
    #[test]
    fn pending_legacy_key_prefix_survives_its_zero_byte_release_and_cancellation() {
        let mut queue = PendingInput::default();
        assert!(queue.admit_key(&key(KeyAction::Press), b"\x1bX", false, None, None));
        queue.consume(1);
        assert!(queue.admit_key(&key(KeyAction::Release), b"", false, None, None));
        queue.cancel();
        assert_eq!(drain(&mut queue), b"X");
        assert!(!queue.has_held_input());
        assert!(!queue.can_flush_kernel());
    }

    /// A hold with its cleanup claim, as the handle admits a view's press.
    fn claimed_press(
        queue: &mut PendingInput,
        pool: &admission::CleanupPool,
        bytes: &[u8],
        paired: bool,
    ) -> Arc<admission::Cleanup> {
        claimed_press_of(queue, pool, key(KeyAction::Press), bytes, paired)
    }
    fn claimed_press_of(
        queue: &mut PendingInput,
        pool: &admission::CleanupPool,
        input: KeyInput,
        bytes: &[u8],
        paired: bool,
    ) -> Arc<admission::Cleanup> {
        let (claim, ticket) = pool.press(Identity::key(&input)).unwrap();
        assert!(queue.admit_key(&input, bytes, paired, None, Some(claim.clone())));
        drop(ticket);
        claim
    }
    #[test]
    fn settling_forgets_a_hold_the_child_never_saw_and_cancels_its_claim() {
        let (wake, _rx) = crossbeam_channel::bounded(1);
        let pool = admission::CleanupPool::new(wake);
        let mut queue = PendingInput::default();
        let claim = claimed_press(&mut queue, &pool, b"", false);
        queue.settle_holds(|_| panic!("nothing is owed"));
        assert!(!queue.has_held_input());
        assert!(queue.is_empty());
        assert_eq!(claim.phase(), 2);
        assert!(
            !claim.awaits_cleanup(),
            "a late view release must find no claim"
        );
    }
    #[test]
    fn settling_forgets_a_press_without_a_release_and_marks_it_released() {
        let (wake, _rx) = crossbeam_channel::bounded(1);
        let pool = admission::CleanupPool::new(wake);
        let mut queue = PendingInput::default();
        let claim = claimed_press(&mut queue, &pool, b"a", false);
        assert_eq!(drain(&mut queue), b"a");
        queue.settle_holds(|_| panic!("a legacy press owes no release"));
        assert!(!queue.has_held_input());
        assert!(queue.is_empty());
        assert_eq!(claim.phase(), 3);
        assert!(!claim.awaits_cleanup());
    }
    #[test]
    fn settling_queues_an_owed_release_once_and_releases_its_claim_when_written() {
        let (wake, _rx) = crossbeam_channel::bounded(1);
        let pool = admission::CleanupPool::new(wake);
        let mut queue = PendingInput::default();
        let claim = claimed_press(&mut queue, &pool, b"D", true);
        assert_eq!(drain(&mut queue), b"D");
        let mut asked = Vec::new();
        queue.settle_holds(|release| {
            asked.push(release.clone());
            Some(b"U".to_vec())
        });
        assert!(matches!(
            asked.as_slice(),
            [Release::Key(KeyInput {
                action: KeyAction::Release,
                text: None,
                ..
            })]
        ));
        // A second settlement finds the release already queued.
        queue.settle_holds(|_| panic!("the release is already queued"));
        assert_eq!(claim.phase(), 1);
        assert_eq!(drain(&mut queue), b"U");
        assert!(!queue.has_held_input());
        assert_eq!(claim.phase(), 3);
        // The view's own release, arriving late, has nothing left to release.
        assert!(queue.admit_key(&key(KeyAction::Release), b"U", true, None, None));
        assert!(queue.is_empty());
    }
    #[test]
    fn settling_forgets_a_release_the_protocol_lost_and_keeps_one_it_cannot_encode() {
        let (wake, _rx) = crossbeam_channel::bounded(1);
        let pool = admission::CleanupPool::new(wake);
        for (encoded, kept) in [(Some(Vec::new()), false), (None, true)] {
            let mut queue = PendingInput::default();
            let claim = claimed_press(&mut queue, &pool, b"D", true);
            assert_eq!(drain(&mut queue), b"D");
            queue.settle_holds(|_| encoded.clone());
            assert!(queue.is_empty());
            assert_eq!(queue.has_held_input(), kept);
            assert_eq!(claim.phase(), if kept { 1 } else { 3 });
        }
    }
    #[test]
    fn settling_keeps_a_hold_whose_press_is_still_queued() {
        let (wake, _rx) = crossbeam_channel::bounded(1);
        let pool = admission::CleanupPool::new(wake);
        let mut queue = PendingInput::default();
        let claim = claimed_press(&mut queue, &pool, b"D", true);
        queue.settle_holds(|_| panic!("the press has not been written"));
        assert!(queue.has_held_input());
        assert_eq!(queue.front(), b"D");
        assert_eq!(claim.phase(), 1);
    }
    #[test]
    fn settling_keeps_a_hold_whose_release_is_too_long_to_queue() {
        let (wake, _rx) = crossbeam_channel::bounded(1);
        let pool = admission::CleanupPool::new(wake);
        let mut queue = PendingInput::default();
        let claim = claimed_press(&mut queue, &pool, b"D", true);
        assert_eq!(drain(&mut queue), b"D");
        queue.settle_holds(|_| Some(vec![b'U'; RELEASE_BYTES + 1]));
        assert!(queue.is_empty());
        assert!(queue.has_held_input());
        assert_eq!(claim.phase(), 1);
        // A release that fits is still sent later.
        queue.settle_holds(|_| Some(b"U".to_vec()));
        assert_eq!(drain(&mut queue), b"U");
        assert!(!queue.has_held_input());
        assert_eq!(claim.phase(), 3);
    }
    #[test]
    fn settling_treats_each_of_several_holds_by_what_its_child_saw() {
        let (wake, _rx) = crossbeam_channel::bounded(1);
        let pool = admission::CleanupPool::new(wake);
        let mut queue = PendingInput::default();
        let press = |c| KeyInput {
            key: TerminalKey::Character(c),
            unshifted_codepoint: Some(c),
            ..key(KeyAction::Press)
        };
        let owed = claimed_press_of(&mut queue, &pool, press('a'), b"A", true);
        let legacy = claimed_press_of(&mut queue, &pool, press('b'), b"B", false);
        assert_eq!(drain(&mut queue), b"AB");
        let unseen = claimed_press_of(&mut queue, &pool, press('c'), b"", false);
        let lost = claimed_press_of(&mut queue, &pool, press('d'), b"D", true);
        assert_eq!(drain(&mut queue), b"D");
        let queued = claimed_press_of(&mut queue, &pool, press('e'), b"E", true);

        let mut asked = Vec::new();
        queue.settle_holds(|release| {
            let Release::Key(input) = release else {
                panic!("only keys are held");
            };
            asked.push(input.key);
            match input.key {
                TerminalKey::Character('a') => Some(b"a".to_vec()),
                TerminalKey::Character('d') => Some(Vec::new()),
                other => panic!("{other:?} owes no release yet"),
            }
        });
        assert_eq!(
            asked,
            [TerminalKey::Character('a'), TerminalKey::Character('d')]
        );
        assert_eq!(legacy.phase(), 3);
        assert_eq!(unseen.phase(), 2);
        assert_eq!(lost.phase(), 3);
        assert_eq!(owed.phase(), 1);
        assert_eq!(queued.phase(), 1);
        // The queued press goes first, its hold untouched; then the release.
        assert_eq!(drain(&mut queue), b"Ea");
        assert_eq!(owed.phase(), 3);
        assert!(queue.has_held_input(), "the queued press is still held");
        assert_eq!(queued.phase(), 1);
    }

    #[test]
    fn front_chunk_never_slices_protocol_frames_paste_delimiters_or_utf8_at_budget() {
        // Short CSI protocol frame: withheld when made_progress is true,
        // falls back to budget when made_progress is false so we never stall.
        let mut queue = PendingInput::default();
        assert!(queue.admit_packet(b"\x1b[97;1:1u", None));
        assert_eq!(queue.front_chunk(4, true), b"");
        assert_eq!(queue.front_chunk(4, false), b"\x1b[97");
        assert_eq!(queue.front_chunk(9, true), b"\x1b[97;1:1u");

        // UTF-8 scalar boundary in Kind::Text.
        let mut text = PendingInput::default();
        assert!(text.admit_bytes("a€b".as_bytes(), true, None));
        // "a" is 1 byte, "€" is 3 bytes (0xe2 0x82 0xac). Budget 2 or 3 must
        // stop after "a" rather than tearing "€".
        assert_eq!(text.front_chunk(2, true), b"a");
        assert_eq!(text.front_chunk(3, true), b"a");
        text.consume(1);
        assert_eq!(text.front_chunk(2, true), b"");
        assert_eq!(text.front_chunk(2, false), &[0xe2, 0x82]);
        assert_eq!(text.front_chunk(3, true), "€".as_bytes());

        // Bracketed paste opener `\x1b[200~`, UTF-8 body, and closer `\x1b[201~`.
        let mut paste = PendingInput::default();
        let encoded = b"\x1b[200~a\xe2\x82\xac\x1b[201~";
        assert!(paste.admit_paste(encoded, true, None));
        // Budget 4 would slice `\x1b[200~`.
        assert_eq!(paste.front_chunk(4, true), b"");
        assert_eq!(paste.front_chunk(4, false), b"\x1b[20");
        // Budget 8 lands mid-`€`: stops cleanly after `a`.
        assert_eq!(paste.front_chunk(8, true), b"\x1b[200~a");
        paste.consume(7);
        // Remaining: `€\x1b[201~` (9 bytes). Budget 5 lands mid-closer: stops after `€`.
        assert_eq!(paste.front_chunk(5, true), "€".as_bytes());
        paste.consume(3);
        // Remaining: `\x1b[201~` (6 bytes). Budget 3 must not tear closer.
        assert_eq!(paste.front_chunk(3, true), b"");
        assert_eq!(paste.front_chunk(6, true), b"\x1b[201~");
    }

    #[test]
    fn crash_adopted_queue_forwards_one_unmatched_release_per_identity() {
        let mut queue = PendingInput::default();
        queue.allow_adopted_releases();
        // First unmatched key release forwards once.
        assert!(queue.admit_key(&key(KeyAction::Release), b"\x1b[97;1:3u", true, None, None));
        assert_eq!(drain(&mut queue), b"\x1b[97;1:3u");
        assert!(!queue.can_flush_kernel());
        // Duplicate unmatched release for the same key is dropped.
        assert!(queue.admit_key(&key(KeyAction::Release), b"\x1b[97;1:3u", true, None, None));
        assert!(queue.is_empty());

        // Unmatched mouse release also forwards once per button.
        let mouse_up = MouseInput {
            action: MouseAction::Release,
            button: Some(MouseButton::Left),
            modifiers: KeyModifiers::default(),
            x: 0.0,
            y: 0.0,
            screen_width: 80,
            screen_height: 24,
            cell_width: 1,
            cell_height: 1,
            any_button_pressed: false,
        };
        assert!(queue.admit_mouse(&mouse_up, b"\x1b[<0;1;1m", None, None));
        assert_eq!(drain(&mut queue), b"\x1b[<0;1;1m");
        assert!(queue.admit_mouse(&mouse_up, b"\x1b[<0;1;1m", None, None));
        assert!(queue.is_empty());

        // After a local press/release cycle for another key, a later unmatched
        // release for that key is dropped.
        let key_b = |action| KeyInput {
            key: TerminalKey::Character('b'),
            unshifted_codepoint: Some('b'),
            ..key(action)
        };
        assert!(queue.admit_key(&key_b(KeyAction::Press), b"B_DOWN", true, None, None));
        assert!(queue.admit_key(&key_b(KeyAction::Release), b"B_UP", true, None, None));
        assert_eq!(drain(&mut queue), b"B_DOWNB_UP");
        assert!(queue.admit_key(&key_b(KeyAction::Release), b"EXTRA", true, None, None));
        assert!(queue.is_empty());
    }
}
