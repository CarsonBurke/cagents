//! Automations written to a file, added from one, and copied.
use super::facts::Facts;
use super::*;
use cagents::{
    agent_execution::Target,
    automations::{
        MAX_HISTORY_PAGE, REMOVED_SINCE, SAVED_OTHERWISE,
        share::{
            HOLDS_AS_WRITTEN, MAX_AUTOMATIONS, MAX_FILE_BYTES, OpenProject, Project, Shared, read,
            remote_identity, write,
        },
    },
    commands,
    hidden_text::shown_line,
    model::ProjectKind,
    workspace_model::ModelProject,
};

/// What these commands ask of the daemon, and of the repositories here.
trait Service {
    fn send(&mut self, request: Request) -> Result<Response, ControlError>;

    /// `request`, asked again of a daemon that takes over from this one.
    fn send_again(&mut self, request: Request) -> Result<Response, ControlError>;

    fn projects(&mut self) -> Result<Vec<ModelProject>, ControlError>;

    /// The identity of each remote of `project` that has one, the preferred
    /// first.
    fn remotes(&self, project: &ModelProject) -> Vec<String>;

    /// The saved command called `name`, if there is one, or why that can't be
    /// told.
    fn command(&mut self, name: &str) -> Result<Option<commands::Command>, String>;
}

struct Connection {
    client: ControlClient,
    authority: Authority,
}

impl Connection {
    fn open(context: &ServiceRequestContext) -> Result<Self, AppError> {
        Ok(Self {
            client: context.connect()?,
            authority: context.authority.clone(),
        })
    }
}

impl Service for Connection {
    fn send(&mut self, request: Request) -> Result<Response, ControlError> {
        self.client
            .automation_with_visibility(self.authority.clone(), request)
    }

    fn send_again(&mut self, request: Request) -> Result<Response, ControlError> {
        let authority = &self.authority;
        super::super::patience::repeating(&mut self.client, |client| {
            client.automation_with_visibility(authority.clone(), request.clone())
        })
    }

    fn projects(&mut self) -> Result<Vec<ModelProject>, ControlError> {
        Ok(self.client.read_workspace_projects()?.1)
    }

    fn remotes(&self, project: &ModelProject) -> Vec<String> {
        // Git would answer for the repository a plain folder is in.
        if cagents::device::is_remote() || project.kind != ProjectKind::Git {
            return Vec::new();
        }
        let mut remotes = cagents::repository::RepositoryService::system("git")
            .remotes(
                &project.repository,
                &cagents::process::CancellationToken::new(),
            )
            .unwrap_or_default();
        let preferred = cagents::repository::preferred_remote(&remotes).map(str::to_owned);
        remotes.sort_by_key(|remote| Some(&remote.name) != preferred.as_ref());
        remotes
            .iter()
            .filter_map(|remote| remote_identity(remote.fetch_url.as_deref()?))
            .collect()
    }

    fn command(&mut self, name: &str) -> Result<Option<commands::Command>, String> {
        let request = commands::Request::Find { name: name.into() };
        match self
            .client
            .command_before(self.authority.clone(), request, None)
        {
            Ok(commands::Response::Command(command)) => Ok(Some(*command)),
            Ok(commands::Response::Refused(commands::RunError::CommandUnavailable { .. })) => {
                Ok(None)
            }
            Ok(commands::Response::Refused(refusal)) => Err(refusal.to_string()),
            Ok(_) => Err(unexpected().message),
            Err(error) => Err(protocol_error(error).message),
        }
    }
}

pub(super) fn export(
    ids: Vec<Uuid>,
    output: Option<&Path>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let output = output.filter(|path| !cagents::control::grammar::standard_input(path));
    let exported = export_from(ids, output, &mut Connection::open(context)?)?;
    if output.is_none() {
        // Beside the file rather than in it.
        for line in &exported.beside {
            eprintln!("{line}");
        }
    }
    Ok(exported.output)
}

pub(super) fn import(
    file: &Path,
    project: Option<PathBuf>,
    request: Option<Uuid>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    person_only(
        context,
        "An inherited agent capability cannot import automations",
    )?;
    let shared = read_file(file)?;
    let folder = project
        .clone()
        .map(|project| project_directory(Some(project)))
        .transpose()?;
    let asked = Import {
        shared,
        folder,
        request: request.unwrap_or_else(Uuid::new_v4),
        again: again(file, project.as_deref()),
        width: super::super::budget::line_width(),
    };
    import_with(asked, &mut Connection::open(context)?)
}

pub(super) fn duplicate(
    id: Uuid,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    person_only(
        context,
        "An inherited agent capability cannot copy automations",
    )?;
    let made = duplicate_with(id, &mut Connection::open(context)?)?;
    Ok(response_output(
        "automation.duplicate",
        Response::Automation(made),
        false,
        true,
        false,
        "",
        0,
        now_ms(),
    ))
}

fn unexpected() -> AppError {
    AppError::new(
        "protocol",
        "The background service sent an unexpected reply",
    )
}

fn show(id: Uuid, service: &mut impl Service) -> Result<Box<Automation>, AppError> {
    match service.send(Request::Show { id }).map_err(protocol_error)? {
        Response::Automation(automation) => Ok(automation),
        _ => Err(unexpected()),
    }
}

/// The ID and name of every automation.
fn all(service: &mut impl Service) -> Result<Vec<(Uuid, String)>, AppError> {
    let mut found: Vec<(Uuid, String)> = Vec::new();
    loop {
        let request = Request::List {
            after: found.last().map(|(id, _)| *id),
            limit: MAX_HISTORY_PAGE,
        };
        let Response::Listed(page) = service.send(request).map_err(protocol_error)? else {
            return Err(unexpected());
        };
        let full = page.len() >= MAX_HISTORY_PAGE;
        found.extend(page.into_iter().map(|entry| (entry.id, entry.name)));
        if !full {
            return Ok(found);
        }
    }
}

/// "1 automation", "2 automations".
fn count(automations: usize) -> String {
    match automations {
        1 => "1 automation".into(),
        several => format!("{several} automations"),
    }
}

struct Exported {
    output: CommandOutput,
    /// What there is to say of a file that is itself the output.
    beside: Vec<String>,
}

/// "“Review”: why".
fn named(name: &str, why: &str) -> String {
    format!("“{}”: {}", shown_line(name), shown_line(why))
}

fn failures(failed: &[(String, String)]) -> Value {
    failed
        .iter()
        .map(|(name, error)| json!({ "name": name, "error": error }))
        .collect()
}

/// Writes those of `ids` that can be written, or all there are, to `output` or
/// as the output itself.
fn export_from(
    mut ids: Vec<Uuid>,
    output: Option<&Path>,
    service: &mut impl Service,
) -> Result<Exported, AppError> {
    let failed = |error: String| AppError::new("automation_export", error);
    if ids.is_empty() {
        ids = all(service)?.into_iter().map(|(id, _)| id).collect();
        if ids.is_empty() {
            return Err(failed("There are no automations to export".into()));
        }
    } else {
        let mut seen = std::collections::HashSet::new();
        ids.retain(|id| seen.insert(*id));
    }
    if ids.len() > MAX_AUTOMATIONS {
        return Err(failed(format!(
            "A file has at most {MAX_AUTOMATIONS} automations, and these are {}. \
             Name the ones to export by their IDs.",
            ids.len()
        )));
    }
    let mut definitions = Vec::with_capacity(ids.len());
    for id in &ids {
        definitions.push(show(*id, service)?.definition);
    }
    let projects = if definitions.iter().all(Definition::is_project_agnostic) {
        Vec::new()
    } else {
        service.projects().map_err(protocol_error)?
    };
    // Git is asked once for a project, however many work in it.
    let mut known = std::collections::HashMap::new();
    let (mut shared, mut exported, mut left_out) = (Vec::new(), Vec::new(), Vec::new());
    for (id, definition) in ids.into_iter().zip(&definitions) {
        let repository = &definition.agent.target.repository;
        let project = known.entry(repository).or_insert_with(|| {
            let open = projects
                .iter()
                .find(|open| open.repository == *repository)?;
            Some(Project {
                name: open.name.clone(),
                remote: service.remotes(open).into_iter().next(),
            })
        });
        let one = Shared::new(definition, project.clone());
        // Such as one saved before what it asks for was checked.
        match one.check() {
            Ok(()) => {
                shared.push(one);
                exported.push(id);
            }
            Err(why) => left_out.push((one.name, why)),
        }
    }
    let mut beside: Vec<_> = left_out
        .iter()
        .map(|(name, why)| format!("Not exported: {}", named(name, why)))
        .collect();
    if shared.is_empty() {
        return Err(failed(beside.join("\n")));
    }
    let text = write(shared).map_err(failed)?;
    beside.push(HOLDS_AS_WRITTEN.to_owned());
    let (mut data, human) = if let Some(path) = output {
        std::fs::write(path, &text)
            .map_err(|error| in_definition(path, AppError::new("io", error)))?;
        let path_shown = super::super::format::plain(&path.to_string_lossy());
        (
            json!({ "exported": exported, "output": path }),
            format!(
                "Exported {} to {path_shown}\n{}",
                count(exported.len()),
                beside.join("\n")
            ),
        )
    } else {
        let file: Value = serde_json::from_str(&text).map_err(|error| failed(error.to_string()))?;
        (json!({ "file": file }), text.trim_end().into())
    };
    if !left_out.is_empty() {
        data["failed"] = failures(&left_out);
        data["outcome"] = json!(WaitOutcome::Failed);
    }
    Ok(Exported {
        output: CommandOutput {
            command: "automation.export",
            data,
            human,
        },
        beside,
    })
}

fn read_file(path: &Path) -> Result<Vec<Shared>, AppError> {
    let read_from = || -> io::Result<Vec<u8>> {
        let reader: Box<dyn Read> = if cagents::control::grammar::standard_input(path) {
            Box::new(io::stdin())
        } else {
            Box::new(std::fs::File::open(path)?)
        };
        let mut bytes = Vec::new();
        reader
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    read_from()
        .map_err(|error| AppError::new("io", error))
        .and_then(|bytes| read(&bytes).map_err(|error| AppError::new("automation_import", error)))
        .map_err(|error| in_definition(path, error))
}

/// The command that imports `file` as this one did.
fn again(file: &Path, project: Option<&Path>) -> String {
    let word = |path: &Path| super::super::format::shell_word(&path.to_string_lossy());
    let mut again = format!(
        "{} automation import {}",
        super::super::format::program(),
        word(file)
    );
    if let Some(project) = project {
        again.push_str(&format!(" --project {}", word(project)));
    }
    again
}

struct Import {
    shared: Vec<Shared>,
    /// Where those work whose Git remote no open project has.
    folder: Option<PathBuf>,
    /// Which import this is: one repeated finds what it already added.
    request: Uuid,
    /// The command that asked for it.
    again: String,
    width: usize,
}

/// The IDs that import `request` gives the automations of a file: the first
/// half says which import it is, the rest what was imported.
struct Ids {
    request: Uuid,
    /// The digest of the file's automations and the folder given for them.
    of: String,
}

impl Ids {
    fn new(request: Uuid, shared: &[Shared], folder: Option<&Path>) -> Result<Self, AppError> {
        let of = serde_json::to_string(&(shared, folder.map(Path::to_string_lossy)))
            .map_err(|error| AppError::new("automation_import", error))?;
        Ok(Self {
            request,
            of: cagents::digest::sha256_hex(of),
        })
    }

    fn at(&self, index: usize) -> Uuid {
        let half = |of: String| {
            u64::from_str_radix(&cagents::digest::sha256_hex(of)[..16], 16)
                .expect("a digest is hexadecimal")
        };
        let request = half(format!("automation import {} {index}", self.request));
        let of = half(format!("{} {index}", self.of));
        let bytes = (u128::from(request) << 64) | u128::from(of);
        uuid::Builder::from_custom_bytes(bytes.to_be_bytes()).into_uuid()
    }

    /// Whether one of `saved` came of this request with something else to
    /// import.
    fn reused(&self, saved: impl IntoIterator<Item = Uuid>) -> bool {
        let ours: std::collections::HashMap<_, _> = (0..MAX_AUTOMATIONS)
            .map(|index| self.at(index))
            .map(|id| (id.as_u64_pair().0, id))
            .collect();
        saved.into_iter().any(|id| {
            ours.get(&id.as_u64_pair().0)
                .is_some_and(|ours| *ours != id)
        })
    }
}

/// Where each of `shared` works, all of them found before any is added.
fn places(
    shared: &[Shared],
    folder: Option<&Path>,
    service: &mut impl Service,
) -> Result<Vec<Target>, AppError> {
    let at = |repository: PathBuf, directory: PathBuf| Target {
        repository,
        directory,
        placement: None,
    };
    if shared.iter().all(|shared| shared.project.is_none()) {
        let nowhere = || at(PathBuf::new(), PathBuf::new());
        return Ok(shared.iter().map(|_| nowhere()).collect());
    }
    let projects = service.projects().map_err(protocol_error)?;
    let open: Vec<_> = projects
        .iter()
        .map(|project| OpenProject {
            name: project.name.clone(),
            remotes: service.remotes(project),
        })
        .collect();
    let mut missing: Vec<String> = Vec::new();
    let mut found = Vec::with_capacity(shared.len());
    for shared in shared {
        let Some(project) = &shared.project else {
            found.push(at(PathBuf::new(), PathBuf::new()));
            continue;
        };
        // A folder the person gave wins over a name, which anyone may have
        // put in the file.
        let open = match folder {
            Some(_) => project.find_by_remote(&open),
            None => project.find(&open),
        };
        if let Some(index) = open {
            let repository = &projects[index].repository;
            found.push(at(
                repository.clone(),
                super::super::format::project_folder(repository),
            ));
        } else if let Some(folder) = folder {
            found.push(at(folder.into(), folder.into()));
        } else {
            let mut named = format!("“{}”", shown_line(&project.name));
            if let Some(remote) = &project.remote {
                named.push_str(&format!(" ({})", shown_line(remote)));
            }
            if !missing.contains(&named) {
                missing.push(named);
            }
        }
    }
    if missing.is_empty() {
        return Ok(found);
    }
    Err(AppError::new(
        "automation_import",
        format!(
            "Nothing was imported: no single open project matches {}. Open it in cagents, \
             or choose a folder to work in instead with --project FOLDER.",
            missing.join(", ")
        ),
    ))
}

fn import_with(asked: Import, service: &mut impl Service) -> Result<CommandOutput, AppError> {
    let Import {
        shared,
        folder,
        request,
        again,
        width,
    } = asked;
    let ids = Ids::new(request, &shared, folder.as_deref())?;
    if ids.reused(all(service)?.into_iter().map(|(id, _)| id)) {
        return Err(AppError::new(
            "automation_import",
            format!(
                "Nothing was imported: request {request} imported another file, or for another \
                 --project. Leave out --request-id to import this one."
            ),
        ));
    }
    let places = places(&shared, folder.as_deref(), service)?;
    let mut definitions = Vec::with_capacity(shared.len());
    // Whether there is a command of the name each one's has.
    let mut has_command = Vec::with_capacity(shared.len());
    for (shared, place) in shared.iter().zip(places) {
        let mut definition = shared.definition(place);
        let mut found = None;
        if let Some(command) = &shared.command {
            found = service.command(&command.name).map_err(|why| {
                let why = named(&command.name, &why);
                AppError::new(
                    "automation_import",
                    format!("Nothing was imported: couldn't look up your saved command {why}"),
                )
            })?;
        }
        has_command.push(found.is_some());
        definition.command = found.and_then(|command| shared.follows(&command));
        definitions.push(definition);
    }
    let total = definitions.len();
    let mut saved: Vec<(usize, Box<Automation>)> = Vec::new();
    let mut failed = Vec::new();
    // Added by the import this one repeats, and the person's own since.
    let mut before = Vec::new();
    let mut lost = false;
    for (index, definition) in definitions.into_iter().enumerate() {
        let name = shared[index].name.clone();
        if lost {
            failed.push((name, "Not tried".to_owned()));
            continue;
        }
        let create = Request::Create {
            id: Some(ids.at(index)),
            definition,
        };
        match service.send_again(create) {
            Ok(Response::Automation(automation)) => saved.push((index, automation)),
            Ok(_) => failed.push((name, unexpected().message)),
            Err(ControlError::Remote { message, .. }) if message.contains(SAVED_OTHERWISE) => {
                before.push((name, "changed"));
            }
            Err(ControlError::Remote { message, .. }) if message.contains(REMOVED_SINCE) => {
                before.push((name, "removed"));
            }
            Err(error) => {
                // One refusal says nothing of the others; no answer does.
                lost = !matches!(error, ControlError::Remote { .. });
                failed.push((name, protocol_error(error).message));
            }
        }
    }
    let mut parts = Vec::new();
    if !saved.is_empty() {
        let paused = if saved.iter().any(|(_, automation)| automation.enabled) {
            // Turned on since an import that this one repeats.
            ""
        } else if saved.len() == 1 {
            ", paused until you turn it on"
        } else {
            ", paused until you turn them on"
        };
        let of = if saved.len() == total {
            count(total)
        } else {
            format!("{} of {}", saved.len(), count(total))
        };
        parts.push(format!("Imported {of}{paused}."));
    }
    for (index, automation) in &saved {
        parts.push(added(
            &shared[*index],
            has_command[*index],
            automation,
            width,
        ));
    }
    let listed = |name: &str, why: &str| {
        super::super::budget::folded(&format!("  {}", named(name, why)), width)
    };
    if !before.is_empty() {
        let mut lines = vec!["Imported before, and left as you have them now:".to_owned()];
        lines.extend(before.iter().map(|(name, since)| listed(name, since)));
        parts.push(lines.join("\n"));
    }
    if !failed.is_empty() {
        let mut lines = vec!["Not imported:".to_owned()];
        lines.extend(failed.iter().map(|(name, why)| listed(name, why)));
        lines.push(super::super::format::hint(&[(
            format!("{again} --request-id {request}"),
            "tries again and adds nothing twice",
        )]));
        parts.push(lines.join("\n"));
    }
    let mut data = json!({
        "request_id": request,
        "automations": saved.iter().map(|(_, automation)| automation).collect::<Vec<_>>(),
        "failed": failures(&failed),
        "imported_before": before
            .iter()
            .map(|(name, since)| json!({ "name": name, "since": since }))
            .collect::<Vec<_>>(),
    });
    if !failed.is_empty() {
        data["outcome"] = json!(WaitOutcome::Failed);
    }
    Ok(CommandOutput {
        command: "automation.import",
        data,
        human: parts.join("\n\n"),
    })
}

/// All that `automation`, just added as `shared` has it, does once it is on.
/// `has_command` says whether there is a saved command of its command's name.
fn added(shared: &Shared, has_command: bool, automation: &Automation, width: usize) -> String {
    let definition = &automation.definition;
    let agent = &definition.agent;
    let state = if automation.enabled { "on" } else { "paused" };
    let mut facts = Facts::new(format!("{} · {state}", automation.id), width);
    facts.fact("Name", &definition.name);
    facts.starts(definition);
    facts.agent(agent);
    facts.settings(agent);
    if definition.is_project_agnostic() {
        facts.fact("Project", "None");
    } else {
        facts.fact(
            "Project",
            &super::super::format::project_location(&agent.target.repository),
        );
        let directory = &agent.target.directory;
        if *directory != super::super::format::project_folder(&agent.target.repository) {
            facts.fact(
                "Directory",
                &super::super::format::location(directory, None),
            );
        }
    }
    if let Some(command) = &shared.command {
        let follows = if definition.command.is_some() {
            "each run follows it as it is then"
        } else if has_command {
            "yours doesn't say the same, so only its instructions were imported"
        } else {
            "you have none of that name, so only its instructions were imported"
        };
        facts.fact("Saved command", &format!("{}, {follows}", command.name));
        if let Some(input) = &command.input {
            facts.fact("Its input", input);
        }
    }
    facts.runs(definition);
    if !automation.enabled {
        facts.say(super::super::format::hint(&[enabling(automation)]));
    }
    facts.finish()
}

fn duplicate_with(id: Uuid, service: &mut impl Service) -> Result<Box<Automation>, AppError> {
    let original = show(id, service)?;
    let names: std::collections::HashSet<_> =
        all(service)?.into_iter().map(|(_, name)| name).collect();
    let create = Request::Create {
        id: Some(Uuid::new_v4()),
        definition: original.definition.duplicate(|name| names.contains(name)),
    };
    match service.send_again(create).map_err(protocol_error)? {
        Response::Automation(made) => Ok(made),
        _ => Err(unexpected()),
    }
}

#[cfg(test)]
mod tests;
