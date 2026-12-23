//! Requests about running the person's prompt on items of the Work board; see
//! [`crate::candidates::runs`]. A run is planned and saved here. Its
//! conversations are started and followed by the [`runner`].

mod message;
mod progress;
pub(in crate::host) mod runner;
mod words;

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use uuid::Uuid;

use crate::{
    agent_execution::{
        Authority, Destination, MAX_PROMPT_BYTES, Origin, Spec, Submit, Surface, Target,
    },
    candidates::{
        items::{Comment, GivenComment, ItemRef},
        runs::{Launch, MAX_ITEMS, Makers, Run, RunRequest, RunResponse, Start, assign},
    },
    chat::{
        Attachment, Skill, attachable_size, attachment_assets,
        compose::{from_leading_skill, invocations},
    },
    github_identity::PullRequestKey,
    host::{agent_execution, state::SharedHost},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
    work::{Board, Item, ItemKey, Project, PullRequestState},
};

use super::{
    Handle, invalid, items, require_person,
    run_store::{AtStart, NewPart, Opening, PartId},
    store::Store,
};

const NOT_THE_PERSON: &str = "Only the person can run a prompt on these candidates.";

/// Begins the idempotency key of the agent run a part becomes.
const RUN_KEY: &str = "cagents-candidate-run:";

impl Handle {
    pub(in crate::host) fn process_run(
        &self,
        host: &SharedHost,
        authority: Authority,
        request: RunRequest,
    ) -> Result<RunResponse, ProtocolError> {
        let _notify = self.notify_guard(host);
        match request {
            RunRequest::Start(start) => self
                .start_run(host, &authority, &start)
                .map(RunResponse::Run),
            RunRequest::List => {
                require_person(host, &authority)?;
                self.store().runs().map(RunResponse::Runs).map_err(fault)
            }
            RunRequest::Stop { id } => {
                let _admitted = items::admit_person(host, &authority, NOT_THE_PERSON)?;
                let stopped = self.store().stop_run(id).map_err(fault)?;
                let run = stopped.ok_or_else(|| invalid(NO_SUCH_RUN))?;
                runner::runs_changed(host);
                Ok(RunResponse::Run(run))
            }
            RunRequest::PutAway { id } => {
                let _admitted = items::admit_person(host, &authority, NOT_THE_PERSON)?;
                let mut store = self.store();
                let saved = store.saved_run(id).map_err(fault)?;
                let (_, run) = saved.ok_or_else(|| invalid(NO_SUCH_RUN))?;
                if !run.is_over() {
                    return Err(invalid("This isn't over yet. Stop it first."));
                }
                store.put_away_run(id).map_err(fault)?;
                Ok(RunResponse::Run(run))
            }
        }
    }

    fn start_run(
        &self,
        host: &SharedHost,
        authority: &Authority,
        start: &Start,
    ) -> Result<Run, ProtocolError> {
        require_person(host, authority)?;
        if let Some(run) = repeated(&self.store(), start)? {
            return Ok(run);
        }
        check(start).map_err(invalid)?;
        let projects = start.items.iter().map(|item| item.project.as_path());
        let board = host
            .services()
            .work()
            .ok_or_else(|| "The Work board is unavailable".to_owned())
            .and_then(|work| work.board_of(host, &projects.collect()))
            .map_err(fault)?;
        let mut found = Shown::of(&board).find_all(&start.items);

        let _admitted = items::admit_person(host, authority, NOT_THE_PERSON)?;
        keep_attachments(&start.attachments).map_err(invalid)?;
        let mut store = self.store();
        // The same request can have come over another connection meanwhile.
        if let Some(run) = repeated(&store, start)? {
            return Ok(run);
        }
        for found in found.iter_mut().flatten() {
            let subject = items::subject(&found.item).map_err(invalid)?;
            let record = store.item_record(&subject).map_err(fault)?;
            found.comments = record.comments;
            found.comments.retain(Comment::waits);
        }
        let open = store.open_parts().map_err(fault)?;
        let makers = open.iter().map(|open| &open.part).collect();
        let parts = plan(start, found, &makers).map_err(invalid)?;
        let run = store
            .save_run(start, items::now_ms(), &parts)
            .map_err(fault)?;
        drop(store);
        runner::runs_changed(host);
        Ok(run)
    }
}

const NO_SUCH_RUN: &str = "There is no such run";

/// Something that is no fault of the request, so that sending it again can
/// help.
fn fault(error: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::Internal, error, true)
}

/// The run that was saved for this very request before.
fn repeated(store: &Store, start: &Start) -> Result<Option<Run>, ProtocolError> {
    match store.saved_run(start.id).map_err(fault)? {
        Some((saved, run)) if saved == *start => Ok(Some(run)),
        Some(_) => Err(invalid("That run ID already names another run")),
        None => Ok(None),
    }
}

/// Refuses what is wrong with a request whatever the board shows.
fn check(start: &Start) -> Result<(), String> {
    if start.id.is_nil() {
        return Err("Use a nonempty run ID".into());
    }
    if start.items.is_empty() {
        return Err("Choose at least one candidate".into());
    }
    if start.items.len() > MAX_ITEMS {
        return Err(format!("Choose at most {MAX_ITEMS} candidates at once"));
    }
    for item in &start.items {
        items::subject(item)?;
    }
    if start.prompt.len() > MAX_PROMPT_BYTES {
        return Err(format!(
            "A prompt can be at most {} KiB long",
            MAX_PROMPT_BYTES / 1024
        ));
    }
    if start.launch.account.is_some() {
        // It is there for one conversation if it is for any.
        let anywhere = Path::new("/");
        agent_execution::selected_account(&spec(&start.launch, anywhere, anywhere))?;
    }
    Ok(())
}

/// Sees to it that what is attached is still there when a conversation gets
/// it, which can be much later.
fn keep_attachments(attachments: &[Attachment]) -> Result<(), String> {
    for attachment in attachments {
        attachment_assets::retain(attachment)?;
        if attachment.reference.is_none()
            && (!attachment.path.is_absolute() || attachable_size(&attachment.path).is_none())
        {
            return Err(format!(
                "{} is not a file that can be attached",
                attachment.path.display()
            ));
        }
    }
    Ok(())
}

/// An item somebody can be given.
struct Found<'a> {
    item: ItemRef,
    /// Absent for a pull request the board does not show.
    shown: Option<&'a Item>,
    project: &'a Project,
    /// Those that wait for an agent.
    comments: Vec<Comment>,
}

impl<'a> Found<'a> {
    /// The folder it is checked out in, where there is one.
    fn folder(&self) -> Option<&'a Path> {
        Some(self.shown?.worktree.as_ref()?.path.as_path())
    }

    /// Its newest commit: that of its pull request while that is open, which
    /// is what others see, or else the one here.
    fn head(&self) -> Option<&'a str> {
        let shown = self.shown?;
        let pull_request = shown.pull_request.as_ref();
        pull_request
            .filter(|it| it.state == PullRequestState::Open)
            .map(|it| it.head_oid.as_str())
            .or_else(|| shown.head.as_ref().map(|head| head.oid.as_str()))
            .or_else(|| pull_request.map(|it| it.head_oid.as_str()))
    }

    /// What tells it from the project's other work.
    fn name(&self) -> String {
        let pull_request = self
            .item
            .pull_request
            .as_deref()
            .and_then(|url| PullRequestKey::from_url(url).ok());
        let title = pull_request.as_ref().and_then(|named| {
            let shown = self.shown?.pull_request.as_ref()?;
            (shown.number == named.number).then(|| shown.title.clone())
        });
        title
            .or_else(|| pull_request.map(|named| format!("#{}", named.number)))
            .or_else(|| self.shown?.branch.clone())
            .or_else(|| Some(self.folder()?.file_name()?.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "1 candidate".into())
    }

    fn at_start(&self) -> AtStart {
        let worktree = self.shown.and_then(|shown| shown.worktree.as_ref());
        AtStart {
            folder: self.folder().map(Path::to_owned),
            linked: worktree.is_some_and(|worktree| !worktree.primary),
            head: self.head().map(str::to_owned),
        }
    }
}

type Missing = (ItemRef, String);

/// The board, to find items on.
struct Shown<'a> {
    projects: HashMap<&'a Path, &'a Project>,
    places: HashMap<(&'a Path, &'a ItemKey), &'a Item>,
    pull_requests: HashMap<(&'a Path, String), &'a Item>,
}

impl<'a> Shown<'a> {
    fn of(board: &'a Board) -> Self {
        let projects = board.projects.iter();
        let mut shown = Self {
            projects: projects.map(|it| (it.repository.as_path(), it)).collect(),
            places: HashMap::new(),
            pull_requests: HashMap::new(),
        };
        for item in &board.items {
            let project = item.project.as_path();
            shown.places.insert((project, &item.key), item);
            if let Some(name) = pull_request(&ItemRef::of(item)) {
                // The branch and a copy of it can both show it. Work goes on
                // where it is checked out.
                let known = shown.pull_requests.entry((project, name)).or_insert(item);
                if known.worktree.is_none() {
                    *known = item;
                }
            }
        }
        shown
    }

    /// Each item once, however often it was asked for, or why nobody can be
    /// given it.
    fn find_all(&self, asked: &[ItemRef]) -> Vec<Result<Found<'a>, Missing>> {
        let mut seen = HashSet::new();
        let mut all = Vec::new();
        for item in asked {
            let found = self.find(item).map_err(|reason| (item.clone(), reason));
            let item = found.as_ref().map_or_else(|(item, _)| item, |it| &it.item);
            let place = (item.project.clone(), item.key.clone());
            if seen.insert(pull_request(item).ok_or(place)) {
                all.push(found);
            }
        }
        all
    }

    fn find(&self, asked: &ItemRef) -> Result<Found<'a>, String> {
        let path = asked.project.as_path();
        let project = *self
            .projects
            .get(path)
            .ok_or("Open its project to run a prompt on it")?;
        let here = self.places.get(&(path, &asked.key)).copied();
        let (shown, item) = if let Some(name) = pull_request(asked) {
            let shown = here
                .filter(|item| pull_request(&ItemRef::of(item)).as_ref() == Some(&name))
                .or_else(|| self.pull_requests.get(&(path, name)).copied())
                // The board can be about to hear of it.
                .or_else(|| here.filter(|item| item.pull_request.is_none()));
            let item = shown.map_or_else(
                || asked.clone(),
                |item| ItemRef {
                    pull_request: asked.pull_request.clone(),
                    ..ItemRef::of(item)
                },
            );
            (shown, item)
        } else {
            (here, here.map_or_else(|| asked.clone(), ItemRef::of))
        };
        if shown.is_none() {
            match (&project.scan_error, project.scanned_at_unix_ms) {
                (Some(error), None) => return Err(format!("Its project can't be read: {error}")),
                (None, None) => {
                    return Err("Its project is still being read. Try again in a moment.".into());
                }
                _ if asked.pull_request.is_some() => {}
                _ => {
                    return Err(match asked.key {
                        ItemKey::Branch(_) => "This branch is no longer there".into(),
                        ItemKey::Worktree(_) => "This worktree is no longer there".into(),
                    });
                }
            }
        }
        Ok(Found {
            item,
            shown,
            project,
            comments: Vec::new(),
        })
    }
}

/// The pull request an item names, however its address is written.
fn pull_request(item: &ItemRef) -> Option<String> {
    let key = PullRequestKey::from_url(item.pull_request.as_deref()?).ok()?;
    Some(key.canonical())
}

/// What each conversation is given, and what nobody is, in the order of the
/// items. Refused when nobody would be given any.
fn plan(
    start: &Start,
    found: Vec<Result<Found<'_>, Missing>>,
    makers: &Makers,
) -> Result<Vec<NewPart>, String> {
    if start.prompt.trim().is_empty()
        && start.attachments.is_empty()
        && found.iter().flatten().any(|it| it.comments.is_empty())
    {
        return Err("Say what to do".into());
    }
    let mut parts = Vec::new();
    let mut takers = Vec::new();
    let mut waiting = HashMap::new();
    for (position, found) in found.into_iter().enumerate() {
        match found {
            Ok(found) => {
                takers.push((found.item.clone(), makers.of(&found.item, found.shown)));
                waiting.insert(found.item.clone(), (position, found));
            }
            Err((item, reason)) => parts.push((
                position,
                NewPart {
                    items: vec![(item, Vec::new())],
                    opening: Err(reason),
                },
            )),
        }
    }
    // Every conversation is a new one so far. Whoever is on an item is waited
    // for when its part is about to start, as that changes until then.
    for assignment in assign(&takers, start.each, start.fresh) {
        let items = assignment.items.iter();
        let (positions, together): (Vec<_>, Vec<_>) =
            items.filter_map(|item| waiting.remove(item)).unzip();
        if let (Some(&position), Some(first)) = (positions.first(), together.first()) {
            let opening = open(start, first.project, &together)?;
            let items = together.into_iter().map(|found| {
                let comments = found.comments.iter().map(|comment| GivenComment {
                    id: comment.id,
                    revision: comment.revision,
                });
                (found.item, comments.collect())
            });
            let items = items.collect();
            parts.push((position, NewPart { items, opening }));
        }
    }
    parts.sort_by_key(|(position, _)| *position);
    let parts: Vec<_> = parts.into_iter().map(|(_, part)| part).collect();
    if let Some(Err(reason)) = parts.first().map(|part| &part.opening)
        && parts.iter().all(|part| part.opening.is_err())
    {
        return Err(match parts.len() {
            1 => reason.clone(),
            _ => format!("No agent can be given any of these. {reason}"),
        });
    }
    Ok(parts)
}

/// How the conversation that gets `items` opens, or why it can't. An error
/// is about the request as a whole.
fn open(
    start: &Start,
    project: &Project,
    items: &[Found<'_>],
) -> Result<Result<(Opening, String), String>, String> {
    let entries: Vec<_> = items
        .iter()
        .map(|found| message::Entry {
            item: &found.item,
            folder: found.folder(),
            head: found.head(),
            comments: &found.comments,
        })
        .collect();
    let list = message::list(&entries);
    let (alone, which) = match items {
        [only] => (only.folder(), only.name()),
        _ => (None, format!("{} candidates", items.len())),
    };
    let Some(directory) = alone
        .or(project.root.as_deref())
        .or_else(|| items.iter().find_map(Found::folder))
    else {
        return Ok(Err(
            "Its project has no checkout to start an agent in".into()
        ));
    };
    let opening = Opening {
        repository: project.repository.clone(),
        directory: directory.to_owned(),
        title: message::title(&start.prompt, &which),
        items: items.iter().map(Found::at_start).collect(),
    };
    let submit = submission(start, &opening, &list, RUN_KEY.into());
    if submit.prompt.len() > MAX_PROMPT_BYTES {
        return Ok(Err("Its comments are too long for one message".into()));
    }
    submit.validate_client()?;
    Ok(Ok((opening, list)))
}

/// What a new conversation is started with. The same every time for the same
/// part, as that is what tells a repeated attempt from another request.
fn submission(start: &Start, opening: &Opening, list: &str, key: String) -> Submit {
    Submit {
        name: None,
        destination: Destination::New(spec(&start.launch, &opening.repository, &opening.directory)),
        prompt: message::message(&start.prompt, list),
        idempotency_key: key,
    }
}

fn spec(launch: &Launch, repository: &Path, directory: &Path) -> Spec {
    let Launch {
        provider,
        account,
        model,
        effort,
        permission_mode,
    } = launch.clone();
    Spec {
        provider,
        account,
        target: Target {
            repository: repository.to_owned(),
            directory: directory.to_owned(),
            placement: None,
        },
        surface: Surface::Chat,
        model,
        permission_mode,
        reasoning_effort: effort,
    }
}

fn run_key(run: Uuid, part: PartId) -> String {
    format!("{RUN_KEY}{run}:{part}")
}

/// Completes `request` just before its agent is sent it, when that is what a
/// part becomes: spells the skills it names as the provider does, which can't
/// be known before the provider runs, and returns what is attached.
pub(in crate::host) fn complete_prompt(
    host: &SharedHost,
    origin: &Origin,
    request: &mut Submit,
    skills: impl FnOnce() -> Option<Vec<Skill>>,
) -> Result<Vec<Attachment>, String> {
    let run = request
        .idempotency_key
        .strip_prefix(RUN_KEY)
        .and_then(|key| Uuid::parse_str(key.split_once(':')?.0).ok())
        .filter(|_| *origin == Origin::User);
    let Some(run) = run else {
        return Ok(Vec::new());
    };
    let candidates = host.services().candidates();
    let candidates = candidates.ok_or("Its run can't be read, so nothing was sent")?;
    let attachments = candidates.store().run_attachments(run)?;
    if let Some(skills) = skills() {
        let prompt = from_leading_skill(&request.prompt, &skills);
        request.prompt = invocations(prompt, &skills).into_owned();
    }
    Ok(attachments)
}

#[cfg(test)]
mod tests;
