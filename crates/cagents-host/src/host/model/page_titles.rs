//! The startup repair that clears saved page titles.
//!
//! Windows used to save a page's own title as its browser pane's, which sent
//! it to every other window and to commands. A page writes its title, which
//! can hold a message's subject or a token, so it now stays in the window
//! that shows the page, and a browser pane is saved under its site.
use super::{Registry, views};
use crate::model::{CardId, CardKind};
use crate::workspace_model::{ModelEdit, views::Change};

impl Registry {
    /// Names each saved browser pane whose title isn't its site by its site,
    /// and says how many it named. Running it again changes nothing. A pane
    /// that can't be changed keeps no other from it.
    pub(crate) fn forget_page_titles(&mut self) -> Result<usize, String> {
        let mut named = 0;
        for id in titled(&self.db)? {
            match self.forget_page_title(id) {
                Ok(changed) => named += usize::from(changed),
                Err(error) => {
                    tracing::warn!(pane = %id, %error, "a saved page title was not cleared");
                }
            }
        }
        Ok(named)
    }

    fn forget_page_title(&mut self, id: CardId) -> Result<bool, String> {
        let Some(scope) = views::owner(&self.db, id)? else {
            return Ok(false);
        };
        let view = views::read(&self.db, &scope)?;
        let Some(before) = view.panes.into_iter().find(|pane| pane.id == id) else {
            return Ok(false);
        };
        let CardKind::Browser(session) = &before.kind else {
            return Ok(false);
        };
        let mut pane = before.clone();
        pane.title = session.site().to_owned();
        self.apply_delta(&ModelEdit::ChangeView {
            scope,
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update { before, pane },
        })?;
        Ok(true)
    }
}

/// The browser panes saved under anything but their site.
fn titled(db: &rusqlite::Connection) -> Result<Vec<CardId>, String> {
    let rows: Vec<(String, String, String)> = db
        .prepare("SELECT id, title, descriptor FROM panes WHERE kind = 'browser'")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect()
        })
        .map_err(|error| error.to_string())?;
    // A pane this version can't read is reported where it is opened.
    Ok(rows
        .into_iter()
        .filter(|(_, title, descriptor)| {
            matches!(
                serde_json::from_str(descriptor),
                Ok(CardKind::Browser(session)) if session.site() != title
            )
        })
        .filter_map(|(id, ..)| id.parse().ok())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{BrowserId, BrowserRestoreFidelity, BrowserSession, ChannelId, ProjectKind},
        workspace_model::views::{Pane, Scope},
    };

    #[test]
    fn saved_page_titles_give_way_to_their_sites_once() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let pane = |title: &str, user_title: Option<&str>, url: &str| Pane {
            id: CardId::new(),
            title: title.into(),
            user_title: user_title.map(Into::into),
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: None,
            kind: CardKind::Browser(BrowserSession {
                id: BrowserId::new(),
                current_url: url.parse().unwrap(),
                history: vec![],
                history_index: 0,
                scroll_x: 0.,
                scroll_y: 0.,
                fidelity: BrowserRestoreFidelity::UrlOnly,
            }),
        };
        let mut panes = vec![
            pane("Reset code 4711", None, "https://www.example.test/?token=s"),
            pane("Reset code 4711", Some("Mail"), "http://localhost:5173/"),
            pane("example.test", None, "https://example.test/"),
        ];
        let channel = ChannelId::new();
        let scope = Scope::Channel(channel);
        let damaged = ChannelId::new();
        let unreadable = pane("example.test", None, "https://example.test/");
        let beside = pane("Reset code 4711", None, "https://example.test/");
        for edit in [
            ModelEdit::OpenProject {
                repository: "/repo".into(),
                name: "repo".into(),
                kind: ProjectKind::Git,
            },
            ModelEdit::CreateChannel {
                id: channel,
                repository: "/repo".into(),
                title: String::new(),
                title_source: Default::default(),
                checkout: None,
            },
            ModelEdit::CreateChannel {
                id: damaged,
                repository: "/repo".into(),
                title: String::new(),
                title_source: Default::default(),
                checkout: None,
            },
            // Seeded first, so the pane that can't be read comes before the others.
            ModelEdit::SeedView {
                scope: Scope::Channel(damaged),
                panes: vec![unreadable.clone(), beside],
                closed: vec![],
            },
            ModelEdit::SeedView {
                scope: scope.clone(),
                panes: panes.clone(),
                closed: vec![],
            },
        ] {
            registry.apply(&edit).unwrap();
        }
        registry
            .db
            .execute(
                "UPDATE panes SET descriptor = 'not-json' WHERE id = ?1",
                [unreadable.id.to_string()],
            )
            .unwrap();
        let view = |registry: &Registry| views::read(&registry.db, &scope).unwrap();
        let seeded = view(&registry).revision;

        assert_eq!(registry.forget_page_titles().unwrap(), 3);
        panes[0].title = "example.test".into();
        panes[1].title = "localhost:5173".into();
        let repaired = view(&registry);
        assert_eq!(repaired.panes, panes);
        assert!(repaired.revision > seeded, "windows read it again");

        assert_eq!(registry.forget_page_titles().unwrap(), 0);
        assert_eq!(view(&registry).revision, repaired.revision);
    }
}
