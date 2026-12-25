//! What a person sees: places in conversations, what is unfolded, open menus
//! and dialogs, and the window itself.

use super::*;

impl Cagents {
    pub(super) fn carry_looks(&mut self) {}

    pub(super) fn restore_looks(&mut self) -> Task<Message> {
        Task::none()
    }
}
