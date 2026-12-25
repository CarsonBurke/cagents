use super::*;
use std::hash::Hash;

impl Runtime {
    pub(super) fn follow_resolved_subagent(&mut self, snapshot: &Snapshot) {
        let Some(from) = self.selected_subagent.as_ref() else {
            return;
        };
        if self.session.launch.provider != Provider::Antigravity
            || snapshot.session_id.is_none()
            || snapshot.session_id != self.snapshot.session_id
        {
            return;
        }
        let Some(into) = resolved_child(from, &snapshot.subagents) else {
            return;
        };
        move_state(&mut self.subagent_scroll, from, into.clone());
        move_state(&mut self.child_expanded, from, into.clone());
        move_state(&mut self.child_unfolded, from, into.clone());
        move_state(&mut self.child_find_disclosure, from, into.clone());
        self.scroll_memory.move_child(from, into);
        let new_scope = Some(into.clone());
        move_state(
            &mut self.observed_scroll.borrow_mut(),
            &self.selected_subagent,
            new_scope.clone(),
        );
        move_state(
            self.selection_bookmarks.get_mut(),
            &self.selected_subagent,
            new_scope.clone(),
        );
        // Queued actions and Find navigation still name the old scope.
        self.find_navigation.stand_down();
        self.row_owners.clear();
        self.selected_subagent = new_scope;
    }
}

fn resolved_child<'a>(from: &str, children: &'a [chat::Subagent]) -> Option<&'a String> {
    if uuid::Uuid::try_parse(from).is_err() || children.iter().any(|child| child.id == from) {
        return None;
    }
    // ACP gives a provisional child its session UUID. When the daemon moves
    // its transcript to the invocation's tool ID, the steps keep their
    // tool:<session UUID>:<call ID> identities, even across skipped snapshots.
    let mut matches = children.iter().filter(|child| {
        child.id.starts_with("tool:")
            && child.items.iter().any(|item| {
                item.id
                    .strip_prefix("tool:")
                    .and_then(|id| id.split_once(':'))
                    .is_some_and(|(session, call)| session == from && !call.is_empty())
            })
    });
    let child = matches.next()?;
    matches.next().is_none().then_some(&child.id)
}

fn move_state<K: Eq + Hash, V>(states: &mut HashMap<K, V>, from: &K, into: K) {
    if let Some(state) = states.remove(from) {
        states.insert(into, state);
    } else {
        states.remove(&into);
    }
}
