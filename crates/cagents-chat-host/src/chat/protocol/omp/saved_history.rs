//! A conversation read from Oh My Pi's session file, without running Oh My Pi.
use super::{earlier::Earlier, *};
use crate::chat::protocol::{SetupError, TransportSpec};

struct SavedHistory {
    /// Shows messages as it does those a running Oh My Pi sends.
    messages: Omp,
    file: Earlier,
    session: String,
    /// A page was read.
    begun: bool,
}

impl SavedHistory {
    fn page(&mut self) -> Result<Event, String> {
        loop {
            let has_earlier = loop {
                match self.file.read(&MessageKeys::default()) {
                    Ok(Some(has_earlier)) => break has_earlier,
                    Ok(None) => {}
                    // What can be read still is, and begins with why there is
                    // no more.
                    Err(reason) if self.begun => return Ok(begins_with(reason)),
                    Err(reason) => return Err(reason),
                }
            };
            self.begun = true;
            let page = self.file.take_page();
            // The file doesn't say whether a call without a result still
            // runs, was stopped or was cut off.
            let items = self.messages.page_items(&page, ToolStatus::Ended);
            if items.is_empty() && has_earlier {
                continue;
            }
            return Ok(Event::History {
                items,
                has_earlier,
                unfetched: None,
            });
        }
    }
}

fn begins_with(reason: String) -> Event {
    Event::History {
        items: vec![Item {
            id: "omp-history-broken".into(),
            role: Role::System,
            content: ItemContent::Text {
                text: reason,
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        }],
        has_earlier: false,
        unfetched: None,
    }
}

impl Adapter for SavedHistory {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step {
            events: vec![
                self.page()?,
                Event::Session {
                    id: self.session.clone(),
                    title: None,
                },
                Event::ReadOnlyHistory {
                    reason: chat::ReadOnlyReason::NOT_STARTED.into(),
                },
                Event::Exited { code: None },
            ],
            ..Step::default()
        })
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        match command {
            Command::LoadEarlier => Ok(Step {
                events: vec![self.page()?],
                ..Step::default()
            }),
            Command::Refresh => Ok(Step::default()),
            _ => Err("The saved Oh My Pi conversation is read-only".into()),
        }
    }

    fn receive(&mut self, _: Value) -> Result<Step, String> {
        Err("The saved Oh My Pi conversation has no provider connection".into())
    }
}

/// Reads the conversation's pages without starting Oh My Pi.
pub(in crate::chat::protocol) fn create_history_pages(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    let session = launch
        .session_id
        .clone()
        .ok_or("The conversation has no saved history yet")?;
    let path = crate::agent::omp_session_file(&launch.recipe, &session)
        .ok_or("Oh My Pi has no saved transcript for this conversation")?;
    let data = crate::agent::Provider::Omp.session_root(&launch.recipe);
    let file = Earlier::open_whole(&path, &session, data.as_deref())
        .ok_or("Oh My Pi's saved transcript can't be opened")?;
    let mut spec = ProcessSpec::from(&launch.recipe);
    spec.transport = TransportSpec::History;
    Ok((
        spec,
        Box::new(SavedHistory {
            messages: Omp::default(),
            file,
            session,
            begun: false,
        }),
    ))
}
