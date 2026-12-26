//! Linear commands use the official GraphQL schema; all mutations are single attempts.
use super::{AppError, CommandOutput};
use cagents::control::grammar::linear::*;
use cagents::linear::{self, api::Client};

use serde_json::{Value, json};
use std::{collections::BTreeSet, io::Read, path::PathBuf};

#[path = "linear_output.rs"]
mod human;
#[path = "linear_key.rs"]
mod key;
pub(super) use key::hosted_refusal;

const ISSUE: &str = "id identifier title description url priority estimate dueDate team { id key name } state { id name type } assignee { id name email } project { id name } parent { id identifier title } labels(first:100) { nodes { id name } pageInfo { hasNextPage endCursor } }";
const PAGE_INFO: &str = "pageInfo { hasNextPage endCursor }";
fn error(message: impl Into<String>) -> AppError {
    AppError::new("linear_input", message.into())
}
fn convert(error: linear::Error) -> AppError {
    AppError {
        kind: error.kind,
        message: error.message,
        details: error.details,
    }
}
fn output(
    command: &'static str,
    data: Value,
    list: Option<(human::List, human::Again)>,
) -> CommandOutput {
    let human = match list {
        Some((list, again)) => human::render(list, &data, super::budget::line_width(), &again),
        None => serde_json::to_string_pretty(&data).unwrap_or_default(),
    };
    CommandOutput {
        command,
        data,
        human,
    }
}
fn request(client: &Client, query: &str, vars: Value, mutation: bool) -> Result<Value, AppError> {
    let identity = if mutation {
        let issue_id = if query.contains("issueUpdate(") {
            vars.get("id")
        } else if query.contains("issueCreate(") {
            vars["input"].get("id")
        } else {
            vars["input"].get("issueId")
        };
        let object_id = if query.contains("issueRelationDelete(") {
            vars.get("id")
        } else {
            vars["input"].get("id")
        };
        Some(json!({
            "workspace": client.workspace(),
            "issueId": issue_id,
            "objectId": object_id,
            "requestId": vars["input"].get("id"),
            "reconcile": "Read the issue and supplied request UUID before repeating a write"
        }))
    } else {
        None
    };
    let result = client
        .request(query, vars, mutation)
        .map_err(convert)
        .and_then(|data| {
            if mutation
                && !data.as_object().is_some_and(|o| {
                    o.values()
                        .any(|v| v.get("success").and_then(Value::as_bool).is_some())
                })
            {
                return Err(AppError {
                    kind: "linear_write_unconfirmed",
                    message: "Linear omitted the mutation confirmation; read back before retrying"
                        .into(),
                    details: Some(data),
                });
            }
            Ok(data)
        });
    result.map_err(|mut e| {
        if let Some(identity) = identity {
            if e.kind == "linear_write_unconfirmed" {
                e.message.push_str(&format!(
                    " (issue: {}; object UUID: {}; workspace: {})",
                    identity["issueId"].as_str().unwrap_or("not applicable"),
                    identity["objectId"].as_str().unwrap_or("existing object"),
                    client.workspace().unwrap_or("default"),
                ));
            }
            let mut details = e.details.take().unwrap_or_else(|| json!({}));
            if let Some(object) = details.as_object_mut() {
                object.insert("writeContext".into(), identity);
            } else {
                details = json!({"response":details,"writeContext":identity});
            }
            e.details = Some(details);
        }
        e
    })
}
fn result_field(data: Value, field: &str) -> Result<Value, AppError> {
    let value = data
        .get(field)
        .filter(|v| !v.is_null())
        .ok_or_else(|| error(format!("Linear returned no {field}")))?;
    Ok(value.clone())
}
fn mutation(
    client: &Client,
    field: &str,
    input_type: &str,
    input: Value,
    selection: &str,
) -> Result<Value, AppError> {
    let query = format!(
        "mutation($input:{input_type}!) {{ {field}(input:$input) {{ success {selection} }} }}"
    );
    checked_mutation(result_field(
        request(client, &query, json!({"input":input}), true)?,
        field,
    )?)
}
fn checked_mutation(value: Value) -> Result<Value, AppError> {
    if value.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(AppError {
            kind: if value.get("success").and_then(Value::as_bool) == Some(false) {
                "linear_mutation_failed"
            } else {
                "linear_write_unconfirmed"
            },
            message: "Linear did not confirm the mutation".into(),
            details: Some(value),
        });
    }
    Ok(value)
}
fn target(target: Target, workspace: Option<String>) -> Result<(String, Option<String>), AppError> {
    if target.current {
        let linked = linear::context::resolve_current().map_err(convert)?;
        Ok((
            linked.issue_id,
            linked_workspace(workspace, linked.workspace)?,
        ))
    } else {
        Ok((
            linear::issue_reference(
                target
                    .id
                    .as_deref()
                    .ok_or_else(|| error("Name an issue, such as ENG-123, or use --current for the one linked to this worktree"))?,
            )
            .map_err(convert)?,
            workspace,
        ))
    }
}
fn linked_workspace(
    explicit: Option<String>,
    linked: Option<String>,
) -> Result<Option<String>, AppError> {
    if let Some(a) = &explicit
        && !linked.as_ref().is_some_and(|b| a.eq_ignore_ascii_case(b))
    {
        return Err(error(
            "--workspace conflicts with the linked issue's workspace",
        ));
    }
    Ok(explicit.or(linked))
}
fn client(workspace: Option<&str>) -> Result<Client, AppError> {
    Client::from_workspace(workspace).map_err(convert)
}
fn issue(client: &Client, id: &str, full: bool) -> Result<Value, AppError> {
    let extras = if full {
        "comments(first:100) { nodes { id body createdAt user { id name } } pageInfo { hasNextPage endCursor } } attachments(first:100) { nodes { id title url } pageInfo { hasNextPage endCursor } } relations(first:100) { nodes { id type relatedIssue { id identifier title } } pageInfo { hasNextPage endCursor } } children(first:100) { nodes { id identifier title description url } pageInfo { hasNextPage endCursor } } inverseRelations(first:100) { nodes { id type issue { id identifier title } } pageInfo { hasNextPage endCursor } }"
    } else {
        ""
    };
    result_field(
        request(
            client,
            &format!("query($id:String!) {{ issue(id:$id) {{ {ISSUE} {extras} }} }}"),
            json!({"id":id}),
            false,
        )?,
        "issue",
    )
}
fn issue_id(client: &Client, reference: &str) -> Result<String, AppError> {
    let reference = linear::issue_reference(reference).map_err(convert)?;
    string(&issue(client, &reference, false)?, "id")
}
fn string(value: &Value, field: &str) -> Result<String, AppError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| error(format!("Linear response omitted {field}")))
}
fn page(client: &Client, field: &str, selection: &str, page: &Page) -> Result<Value, AppError> {
    result_field(
        request(
            client,
            &format!(
                "query($first:Int!,$after:String) {{ {field}(first:$first,after:$after) {{ nodes {{ {selection} }} {PAGE_INFO} }} }}"
            ),
            json!({"first":first(page),"after":page.after}),
            false,
        )?,
        field,
    )
}
/// Exact server-side filters keep lookups cheap; ambiguity still prevents writes.
fn resolve(
    client: &Client,
    field: &str,
    selection: &str,
    reference: &str,
    team: Option<&str>,
) -> Result<String, AppError> {
    let references = [reference.to_owned()];
    let mut ids = resolve_references(client, field, selection, &references, team, |node| {
        team.is_none_or(|t| node["team"]["id"].as_str() == Some(t))
    })?;
    Ok(ids.remove(0))
}

/// Fetch exact metadata matches in one filtered connection for all requested
/// names. Explicit UUIDs need no lookup. The bounded fallback is only for
/// connection types for which no name filter is defined.
fn resolve_references(
    client: &Client,
    field: &str,
    selection: &str,
    references: &[String],
    team: Option<&str>,
    eligible: impl Fn(&Value) -> bool,
) -> Result<Vec<String>, AppError> {
    let explicit = references
        .iter()
        .map(|r| uuid::Uuid::parse_str(r).ok().map(|id| id.to_string()))
        .collect::<Vec<_>>();
    if explicit.iter().all(Option::is_some) {
        return Ok(explicit.into_iter().flatten().collect());
    }
    let mut matches = vec![Vec::new(); references.len()];
    let mut cursor = None;
    for _ in 0..10 {
        let (query, variables) =
            metadata_query(field, selection, references, team, cursor.as_deref());
        let data = result_field(request(client, &query, variables, false)?, field)?;
        let nodes = data["nodes"]
            .as_array()
            .ok_or_else(|| error("Linear response omitted nodes"))?;
        for node in nodes.iter().filter(|node| eligible(node)) {
            for (index, reference) in references
                .iter()
                .enumerate()
                .filter(|(i, _)| explicit[*i].is_none())
            {
                if ["name", "key", "email"].iter().any(|k| {
                    node[*k]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(reference))
                }) {
                    matches[index].push(string(node, "id")?);
                }
            }
        }
        if !data["pageInfo"]["hasNextPage"]
            .as_bool()
            .ok_or_else(|| error("Linear response omitted pagination status"))?
        {
            return references
                .iter()
                .enumerate()
                .map(|(i, r)| match &explicit[i] {
                    Some(id) => Ok(id.clone()),
                    None => unique(
                        std::mem::take(&mut matches[i]),
                        r,
                        field,
                        client.workspace(),
                    ),
                })
                .collect();
        }
        let next = string(&data["pageInfo"], "endCursor")?;
        if cursor.as_ref() == Some(&next) {
            return Err(error("Linear repeated its pagination cursor"));
        }
        cursor = Some(next);
    }
    Err(error(format!(
        "Linear has too many entries to search by name; use the ID from `{}`",
        listing_command(client.workspace(), metadata_listing(field).1)
    )))
}

fn metadata_query(
    field: &str,
    selection: &str,
    references: &[String],
    team: Option<&str>,
    after: Option<&str>,
) -> (String, Value) {
    let definition = match field {
        "teams" => Some(("TeamFilter", &["name", "key"][..])),
        "workflowStates" => Some(("WorkflowStateFilter", &["name"][..])),
        "users" => Some(("UserFilter", &["name", "email"][..])),
        "projects" => Some(("ProjectFilter", &["name"][..])),
        "issueLabels" => Some(("IssueLabelFilter", &["name"][..])),
        _ => None,
    };
    let mut variables = json!({"first":100,"after":after});
    let (declaration, argument) = if let Some((filter_type, fields)) = definition {
        let alternatives: Vec<_> = references
            .iter()
            .filter(|reference| uuid::Uuid::parse_str(reference).is_err())
            .flat_map(|reference| {
                fields
                    .iter()
                    .map(move |field| json!({(*field): {"eqIgnoreCase":reference}}))
            })
            .collect();
        let mut filter = json!({"or":alternatives});
        if field == "workflowStates"
            && let Some(team) = team
        {
            filter["team"] = json!({"id":{"eq":team}});
        }
        variables["filter"] = filter;
        (format!(",$filter:{filter_type}!"), ",filter:$filter")
    } else {
        (String::new(), "")
    };
    (
        format!(
            "query($first:Int!,$after:String{declaration}) {{ {field}(first:$first,after:$after{argument}) {{ nodes {{ {selection} }} {PAGE_INFO} }} }}"
        ),
        variables,
    )
}

fn label_eligible(node: &Value, teams: &BTreeSet<String>) -> bool {
    node.get("team").is_some_and(|team| {
        team.is_null() || team["id"].as_str().is_some_and(|id| teams.contains(id))
    })
}
fn visit_label_team(teams: &mut BTreeSet<String>, id: &str) -> Result<(), AppError> {
    if teams.contains(id) {
        return Err(error("Linear team ancestry contains a cycle"));
    }
    if teams.len() >= 64 {
        return Err(error("Linear team ancestry exceeds 64 teams"));
    }
    teams.insert(id.to_owned());
    Ok(())
}
fn label_teams(client: &Client, team_id: &str) -> Result<BTreeSet<String>, AppError> {
    let mut teams = BTreeSet::new();
    let mut id = team_id.to_owned();
    loop {
        visit_label_team(&mut teams, &id)?;
        let team = result_field(
            request(
                client,
                "query($id:String!){team(id:$id){id parent{id}}}",
                json!({"id":id}),
                false,
            )?,
            "team",
        )?;
        if string(&team, "id")? != id {
            return Err(error(
                "Linear returned a different team during ancestry lookup",
            ));
        }
        let parent = team
            .get("parent")
            .ok_or_else(|| error("Linear response omitted team parent"))?;
        if parent.is_null() {
            return Ok(teams);
        }
        id = string(parent, "id")?;
    }
}
fn resolve_labels(
    client: &Client,
    references: &[String],
    team_id: &str,
) -> Result<Vec<String>, AppError> {
    if references.iter().all(|r| uuid::Uuid::parse_str(r).is_ok()) {
        return references
            .iter()
            .map(|r| {
                uuid::Uuid::parse_str(r)
                    .map(|id| id.to_string())
                    .map_err(|e| AppError::new("linear_input", e))
            })
            .collect();
    }
    let teams = label_teams(client, team_id)?;
    resolve_references(
        client,
        "issueLabels",
        "id name team { id }",
        references,
        None,
        |node| label_eligible(node, &teams),
    )
}

/// What an entry of the metadata `field` is called, and what lists them.
fn metadata_listing(field: &str) -> (&'static str, &'static str) {
    match field {
        "teams" => ("team", "team list"),
        "workflowStates" => ("workflow state", "team states TEAM"),
        "issueLabels" => ("label", "team labels TEAM"),
        "users" => ("user", "team members TEAM"),
        _ => ("project", "project list"),
    }
}

/// The `cagents linear` command `listing` in the workspace being used.
fn listing_command(workspace: Option<&str>, listing: &str) -> String {
    let program = super::format::program();
    match workspace {
        Some(name) => format!("{program} linear --workspace {name} {listing}"),
        None => format!("{program} linear {listing}"),
    }
}

/// The one ID among `ids`, the matches for `reference` in the metadata
/// `field` of `workspace`, or how to find the right one.
fn unique(
    mut ids: Vec<String>,
    reference: &str,
    field: &str,
    workspace: Option<&str>,
) -> Result<String, AppError> {
    ids.sort();
    ids.dedup();
    match ids.len() {
        1 => Ok(ids.remove(0)),
        0 => {
            let (what, listing) = metadata_listing(field);
            Err(error(format!(
                "No Linear {what} is named {reference:?}; `{}` lists them",
                listing_command(workspace, listing)
            )))
        }
        _ => Err(error(format!(
            "{reference:?} matches {}; use one of those IDs",
            ids.join(", ")
        ))),
    }
}
fn team(client: &Client, name: &str) -> Result<String, AppError> {
    resolve(client, "teams", "id key name", name, None)
}
fn field_value(
    client: &Client,
    field: Field,
    value: &str,
    team_id: &str,
) -> Result<(&'static str, Value), AppError> {
    let clear = value == "none";
    let pair = match field {
        Field::Title => {
            if value.trim().is_empty() {
                return Err(error("Title must not be empty"));
            }
            ("title", json!(value))
        }
        Field::Description => ("description", json!(value)),
        Field::Status => (
            "stateId",
            json!(resolve(
                client,
                "workflowStates",
                "id name team { id }",
                value,
                Some(team_id)
            )?),
        ),
        Field::Assignee => (
            "assigneeId",
            if clear {
                Value::Null
            } else if value == "me" {
                result_field(
                    request(client, "query { viewer { id } }", json!({}), false)?,
                    "viewer",
                )?["id"]
                    .clone()
            } else {
                json!(resolve(client, "users", "id name email", value, None)?)
            },
        ),
        Field::Project => (
            "projectId",
            if clear {
                Value::Null
            } else {
                json!(resolve(client, "projects", "id name", value, None)?)
            },
        ),
        Field::Parent => (
            "parentId",
            if clear {
                Value::Null
            } else {
                json!(issue_id(client, value)?)
            },
        ),
        Field::Priority => {
            let priority = priority(value).map_err(error)?;
            ("priority", json!(priority))
        }
        Field::Estimate => (
            "estimate",
            if clear {
                Value::Null
            } else {
                let estimate = value
                    .parse::<i32>()
                    .map_err(|_| error("Estimate must be a nonnegative 32-bit integer"))?;
                if estimate < 0 {
                    return Err(error("Estimate must be nonnegative"));
                }
                json!(estimate)
            },
        ),
        Field::DueDate => (
            "dueDate",
            if clear {
                Value::Null
            } else {
                validate_date(value)?;
                json!(value)
            },
        ),
    };
    Ok(pair)
}
fn validate_date(value: &str) -> Result<(), AppError> {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return Err(error("Due date must be YYYY-MM-DD"));
    }
    let y = value[..4].parse::<u16>().unwrap();
    let m = value[5..7].parse::<u8>().unwrap();
    let d = value[8..].parse::<u8>().unwrap();
    let max = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 0,
    };
    if y == 0 || d == 0 || d > max {
        return Err(error("Due date is not a valid calendar date"));
    }
    Ok(())
}
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

fn body(path: &PathBuf) -> Result<String, AppError> {
    if super::standard_input(path) {
        read_body(std::io::stdin().lock())
    } else {
        let file = std::fs::File::open(path).map_err(|e| AppError::new("linear_body", e))?;
        read_body(file)
    }
}

fn read_body(reader: impl Read) -> Result<String, AppError> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_BODY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| AppError::new("linear_body", e))?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err(error("Body exceeds 2 MiB"));
    }
    String::from_utf8(bytes).map_err(|e| AppError::new("linear_body", e))
}
fn update(client: &Client, id: &str, input: Value) -> Result<Value, AppError> {
    let query = format!(
        "mutation($id:String!,$input:IssueUpdateInput!) {{ issueUpdate(id:$id,input:$input) {{ success issue {{ {ISSUE} }} }} }}"
    );
    checked_mutation(result_field(
        request(client, &query, json!({"id":id,"input":input}), true)?,
        "issueUpdate",
    )?)
}

/// How many rows a page asks Linear for: `--limit`, or a page as long as
/// the output's reader wants by default.
fn first(page: &Page) -> usize {
    super::budget::page_size(page.limit.map(usize::from))
}

/// How `command` is shown when it lists rows: as which list, and the
/// command that lists its next page given the cursor, with the workspace,
/// filters and `--limit` it was given. None for a command that lists
/// nothing.
fn listing(command: &Operation, workspace: Option<&str>) -> Option<(human::List, human::Again)> {
    use super::format::shell_word;
    use human::List;
    // A value clap would read as a flag is joined to its option with `=`,
    // and a positional one follows `--`, after the rest.
    let option = |flag: &str, value: &str| {
        let separator = if value.starts_with('-') { '=' } else { ' ' };
        format!("{flag}{separator}{}", shell_word(value))
    };
    let mut words = vec![format!("{} linear", super::format::program())];
    if let Some(workspace) = workspace {
        words.push(option("--workspace", workspace));
    }
    let mut trailing = Vec::new();
    let mut positional = |words: &mut Vec<String>, value: &str| {
        if value.starts_with('-') {
            trailing.push(shell_word(value));
        } else {
            words.push(shell_word(value));
        }
    };
    let target = |target: &Target| {
        target
            .id
            .as_deref()
            .map_or_else(|| "--current".to_owned(), |id| option("--id", id))
    };
    let (list, page) = match command {
        Operation::Comments { target: t, page } => {
            words.push(format!("comments {}", target(t)));
            (List::Comments, page)
        }
        Operation::Attachments { target: t, page } => {
            words.push(format!("attachments {}", target(t)));
            (List::Attachments, page)
        }
        Operation::Children { target: t, page } => {
            words.push(format!("children {}", target(t)));
            (List::Issues, page)
        }
        Operation::Relations {
            target: t,
            page,
            inverse,
        } => {
            words.push(format!("relations {}", target(t)));
            if *inverse {
                words.push("--inverse".into());
            }
            (List::Relations, page)
        }
        Operation::Search { query, page } => {
            words.push("search".into());
            positional(&mut words, query);
            (List::Issues, page)
        }
        Operation::List {
            page,
            team,
            state,
            assignee,
            priority,
        } => {
            words.push("list".into());
            for (flag, value) in [
                ("--team", team),
                ("--state", state),
                ("--assignee", assignee),
            ] {
                if let Some(value) = value {
                    words.push(option(flag, value));
                }
            }
            if let Some(priority) = priority {
                words.push(format!("--priority {priority}"));
            }
            (List::Issues, page)
        }
        Operation::Team { command } => {
            let (list, name, team, page) = match command {
                TeamCommand::List { page } => (List::Teams, "list", None, page),
                TeamCommand::States { team, page } => (List::States, "states", Some(team), page),
                TeamCommand::Labels { team, page } => (List::Labels, "labels", Some(team), page),
                TeamCommand::Members { team, page } => (List::Members, "members", Some(team), page),
            };
            words.push(format!("team {name}"));
            if let Some(team) = team {
                positional(&mut words, team);
            }
            (list, page)
        }
        Operation::Project {
            command: ProjectCommand::List { page },
        } => {
            words.push("project list".into());
            (List::Projects, page)
        }
        _ => return None,
    };
    if let Some(limit) = page.limit {
        words.push(format!("--limit {limit}"));
    }
    let again = human::Again {
        before: words.join(" "),
        after: if trailing.is_empty() {
            String::new()
        } else {
            format!(" -- {}", trailing.join(" "))
        },
    };
    Some((list, again))
}

pub(super) fn execute(args: LinearCommand) -> Result<CommandOutput, AppError> {
    let workspace = args.workspace;
    if let Operation::Key { command } = &args.command {
        return key::execute(command, workspace.as_deref());
    }
    let list = listing(&args.command, workspace.as_deref());
    let (name, data) = match args.command {
        Operation::Key { .. } => unreachable!("answered above"),
        Operation::Unlink => {
            linear::context::unlink().map_err(convert)?;
            ("linear.unlink", json!({"unlinked":true}))
        }
        Operation::Link { id } => {
            let c = client(workspace.as_deref())?;
            let id = issue_id(&c, &id)?;
            let linked = linear::context::link(&id, workspace.as_deref()).map_err(convert)?;
            (
                "linear.link",
                json!({"issueId":linked.issue_id,"workspace":linked.workspace}),
            )
        }
        Operation::Issue { target: t, full } => {
            let (id, w) = target(t.into(), workspace)?;
            ("linear.issue", issue(&client(w.as_deref())?, &id, full)?)
        }
        Operation::Comments { target: t, page: p } => (
            "linear.comments",
            issue_connection(
                t,
                workspace,
                &p,
                "comments",
                "id body url createdAt user { id name }",
            )?,
        ),
        Operation::Attachments { target: t, page: p } => (
            "linear.attachments",
            issue_connection(t, workspace, &p, "attachments", "id title url")?,
        ),
        Operation::Children { target: t, page: p } => (
            "linear.children",
            issue_connection(t, workspace, &p, "children", ISSUE)?,
        ),
        Operation::Relations {
            target: t,
            page: p,
            inverse,
        } => (
            "linear.relations",
            issue_connection(
                t,
                workspace,
                &p,
                if inverse {
                    "inverseRelations"
                } else {
                    "relations"
                },
                "id type issue { id identifier title } relatedIssue { id identifier title }",
            )?,
        ),
        Operation::Search { query, page: p } => {
            let c = client(workspace.as_deref())?;
            let q = format!(
                "query($term:String!,$first:Int!,$after:String) {{ searchIssues(term:$term,first:$first,after:$after) {{ nodes {{ {ISSUE} }} {PAGE_INFO} }} }}"
            );
            (
                "linear.search",
                result_field(
                    request(
                        &c,
                        &q,
                        json!({"term":query,"first":first(&p),"after":p.after}),
                        false,
                    )?,
                    "searchIssues",
                )?,
            )
        }
        Operation::List {
            page: p,
            team: t,
            state,
            assignee,
            priority,
        } => {
            let c = client(workspace.as_deref())?;
            let mut filter = json!({});
            let tid = t.as_deref().map(|t| team(&c, t)).transpose()?;
            if let Some(t) = &tid {
                filter["team"] = json!({"id":{"eq":t}});
            }
            if let Some(s) = state {
                filter["state"] = json!({"id":{"eq":resolve(&c,"workflowStates","id name team { id }",&s,tid.as_deref())?}});
            }
            if let Some(a) = assignee {
                let (_, v) = field_value(&c, Field::Assignee, &a, "")?;
                filter["assignee"] = if v.is_null() {
                    json!({"null":true})
                } else {
                    json!({"id":{"eq":v}})
                };
            }
            if let Some(p) = priority {
                filter["priority"] = json!({"eq":p});
            }
            let q = format!(
                "query($filter:IssueFilter!,$first:Int!,$after:String) {{ issues(filter:$filter,first:$first,after:$after) {{ nodes {{ {ISSUE} }} {PAGE_INFO} }} }}"
            );
            (
                "linear.list",
                result_field(
                    request(
                        &c,
                        &q,
                        json!({"filter":filter,"first":first(&p),"after":p.after}),
                        false,
                    )?,
                    "issues",
                )?,
            )
        }
        Operation::Team { command } => {
            let c = client(workspace.as_deref())?;
            let data = match &command {
                TeamCommand::List { page: p } => page(&c, "teams", "id key name", p)?,
                TeamCommand::States { team: t, page: p }
                | TeamCommand::Labels { team: t, page: p }
                | TeamCommand::Members { team: t, page: p } => {
                    let tid = team(&c, t)?;
                    // Choose connection using the already parsed command discriminant below.
                    let (field, selection) = match &command {
                        TeamCommand::States { .. } => ("states", "id name type"),
                        TeamCommand::Labels { .. } => ("labels", "id name"),
                        _ => ("members", "id name email"),
                    };
                    let q = format!(
                        "query($id:String!,$first:Int!,$after:String) {{ team(id:$id) {{ {field}(first:$first,after:$after) {{ nodes {{ {selection} }} {PAGE_INFO} }} }} }}"
                    );
                    result_field(
                        result_field(
                            request(
                                &c,
                                &q,
                                json!({"id":tid,"first":first(p),"after":p.after}),
                                false,
                            )?,
                            "team",
                        )?,
                        field,
                    )?
                }
            };
            ("linear.team", data)
        }
        Operation::Project {
            command: ProjectCommand::List { page: p },
        } => (
            "linear.project.list",
            page(
                &client(workspace.as_deref())?,
                "projects",
                "id name url",
                &p,
            )?,
        ),
        Operation::Create(save) => ("linear.save", save_issue(save, workspace)?),
        Operation::Set {
            target: t,
            field,
            value,
        } => ("linear.set", set_field(t, workspace, field, &value)?),
        Operation::Status {
            command: StatusCommand::Set { target: t, state },
        } => (
            "linear.status.set",
            set_field(t, workspace, Field::Status, &state)?,
        ),
        Operation::Comment {
            command:
                CommentCommand::Add {
                    target: t,
                    body: b,
                    body_file,
                    request_id,
                },
        } => {
            let text = if let Some(p) = body_file {
                body(&p)?
            } else {
                b.unwrap_or_default()
            };
            if text.trim().is_empty() {
                return Err(error("Comment body must not be empty"));
            }
            let (id, w) = target(t, workspace)?;
            let c = client(w.as_deref())?;
            let id = issue_id(&c, &id)?;
            (
                "linear.comment.add",
                mutation(
                    &c,
                    "commentCreate",
                    "CommentCreateInput",
                    json!({"issueId":id,"body":text,"id":request_id.unwrap_or_else(uuid::Uuid::new_v4)}),
                    "comment { id body url }",
                )?,
            )
        }
        Operation::Attach {
            target: t,
            url,
            title,
        } => {
            if title.trim().is_empty() {
                return Err(error("Attachment title must not be empty"));
            }
            let parsed = url::Url::parse(&url)
                .map_err(|_| error("Attachment URL must be absolute HTTP(S)"))?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err(error("Attachment URL must be absolute HTTP(S)"));
            }
            let (id, w) = target(t, workspace)?;
            let c = client(w.as_deref())?;
            let id = issue_id(&c, &id)?;
            (
                "linear.attach",
                mutation(
                    &c,
                    "attachmentCreate",
                    "AttachmentCreateInput",
                    json!({"issueId":id,"url":url,"title":title,"id":uuid::Uuid::new_v4()}),
                    "attachment { id title url }",
                )?,
            )
        }
        Operation::Label { command } => {
            let (t, labels, key) = match command {
                LabelCommand::Add { target, labels } => (target, labels, "addedLabelIds"),
                LabelCommand::Remove { target, labels } => (target, labels, "removedLabelIds"),
                LabelCommand::Set { target, labels } => (target, labels, "labelIds"),
            };
            if labels.is_empty() && key != "labelIds" {
                return Err(error("Specify at least one label"));
            }
            let (id, w) = target(t, workspace)?;
            let c = client(w.as_deref())?;
            let i = issue(&c, &id, false)?;
            let tid = string(&i["team"], "id")?;
            let ids = resolve_labels(&c, &labels, &tid)?;
            (
                "linear.label",
                update(&c, &string(&i, "id")?, json!({key:ids}))?,
            )
        }
        Operation::Relation { command } => match command {
            RelationCommand::Add {
                target: t,
                related,
                kind,
                request_id,
            } => {
                let (id, w) = target(t, workspace)?;
                let c = client(w.as_deref())?;
                let id = issue_id(&c, &id)?;
                let related = issue_id(&c, &related)?;
                if id == related {
                    return Err(error("An issue cannot relate to itself"));
                }
                let kind = match kind {
                    RelationType::Blocks => "blocks",
                    RelationType::Duplicate => "duplicate",
                    RelationType::Related => "related",
                    RelationType::Similar => "similar",
                };
                (
                    "linear.relation.add",
                    mutation(
                        &c,
                        "issueRelationCreate",
                        "IssueRelationCreateInput",
                        json!({"id":request_id.unwrap_or_else(uuid::Uuid::new_v4),"issueId":id,"relatedIssueId":related,"type":kind}),
                        "issueRelation { id type }",
                    )?,
                )
            }
            RelationCommand::Remove { id } => {
                let c = client(workspace.as_deref())?;
                (
                    "linear.relation.remove",
                    checked_mutation(result_field(
                        request(
                            &c,
                            "mutation($id:String!) { issueRelationDelete(id:$id) { success } }",
                            json!({"id":id}),
                            true,
                        )?,
                        "issueRelationDelete",
                    )?)?,
                )
            }
        },
    };
    Ok(output(name, data, list))
}
fn issue_connection(
    t: Target,
    workspace: Option<String>,
    p: &Page,
    field: &str,
    selection: &str,
) -> Result<Value, AppError> {
    let (id, w) = target(t, workspace)?;
    let c = client(w.as_deref())?;
    let q = format!(
        "query($id:String!,$first:Int!,$after:String) {{ issue(id:$id) {{ {field}(first:$first,after:$after) {{ nodes {{ {selection} }} {PAGE_INFO} }} }} }}"
    );
    result_field(
        result_field(
            request(
                &c,
                &q,
                json!({"id":id,"first":first(p),"after":p.after}),
                false,
            )?,
            "issue",
        )?,
        field,
    )
}
fn set_field(t: Target, w: Option<String>, field: Field, value: &str) -> Result<Value, AppError> {
    let (id, w) = target(t, w)?;
    let c = client(w.as_deref())?;
    let i = issue(&c, &id, false)?;
    let (k, v) = field_value(&c, field, value, &string(&i["team"], "id")?)?;
    update(&c, &string(&i, "id")?, json!({k:v}))
}
fn save_issue(save: Save, mut workspace: Option<String>) -> Result<Value, AppError> {
    let existing = if save.current || save.id.is_some() {
        let (id, w) = target(
            Target {
                id: save.id,
                current: save.current,
            },
            workspace,
        )?;
        workspace = w;
        Some(id)
    } else {
        None
    };
    let parent = if save.parent_current {
        let linked = linear::context::resolve_current().map_err(convert)?;
        workspace = linked_workspace(workspace, linked.workspace)?;
        Some(linked.issue_id)
    } else {
        save.parent
    };
    let c = client(workspace.as_deref())?;
    let current = existing
        .as_deref()
        .map(|id| issue(&c, id, false))
        .transpose()?;
    let tid = if let Some(t) = save.team {
        team(&c, &t)?
    } else if let Some(i) = &current {
        string(&i["team"], "id")?
    } else {
        return Err(error(format!(
            "Creating an issue requires --team; `{}` lists them",
            listing_command(c.workspace(), metadata_listing("teams").1)
        )));
    };
    let mut input = json!({});
    if let Some(title) = save.title {
        let (k, v) = field_value(&c, Field::Title, &title, &tid)?;
        input[k] = v;
    } else if current.is_none() {
        return Err(error("Creating an issue requires --title"));
    }
    if let Some(path) = save.body_file {
        input["description"] = json!(body(&path)?);
    }
    for (f, v) in [
        (Field::Status, save.status),
        (Field::Assignee, save.assignee),
        (Field::Project, save.project),
        (Field::Parent, parent),
        (Field::Priority, save.priority.map(|p| p.to_string())),
        (Field::Estimate, save.estimate.map(|p| p.to_string())),
        (Field::DueDate, save.due_date),
    ] {
        if let Some(v) = v {
            let (k, v) = field_value(&c, f, &v, &tid)?;
            input[k] = v;
        }
    }
    if let Some(labels) = save.labels {
        input["labelIds"] = json!(resolve_labels(&c, &labels, &tid)?);
    }
    if let Some(i) = current {
        if save.request_id.is_some() {
            return Err(error("--request-id applies only to creates"));
        }
        // Explicit team selection can move an existing issue.
        if i["team"]["id"].as_str() != Some(&tid) {
            input["teamId"] = json!(tid);
        }
        if input.as_object().is_none_or(|o| o.is_empty()) {
            return Err(error("Specify at least one field to update"));
        }
        update(&c, &string(&i, "id")?, input)
    } else {
        input["teamId"] = json!(tid);
        input["id"] = json!(save.request_id.unwrap_or_else(uuid::Uuid::new_v4));
        mutation(
            &c,
            "issueCreate",
            "IssueCreateInput",
            input,
            &format!("issue {{ {ISSUE} }}"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metadata_lookups_use_one_exact_filtered_query() {
        for (field, kind) in [
            ("teams", "TeamFilter"),
            ("workflowStates", "WorkflowStateFilter"),
            ("users", "UserFilter"),
        ] {
            let (query, variables) = metadata_query(
                field,
                "id name",
                &["In Progress".into()],
                Some("team-id"),
                None,
            );
            assert!(query.contains(&format!("$filter:{kind}!")));
            assert!(query.contains("filter:$filter"));
            assert_eq!(
                variables["filter"]["or"][0]["name"]["eqIgnoreCase"],
                "In Progress"
            );
            assert!(variables["after"].is_null());
            if field == "workflowStates" {
                assert_eq!(variables["filter"]["team"]["id"]["eq"], "team-id");
            }
        }
    }

    /// #7395: a listing's next page is named by its whole command.
    #[test]
    fn a_next_page_is_named_by_the_whole_command() {
        use clap::Parser;
        let again_for = |args: &[&str]| {
            let cli = super::super::Cli::try_parse_from(
                ["cagents", "linear"].iter().chain(args).copied(),
            )
            .unwrap();
            let super::super::TopCommand::Linear(command) = cli.command else {
                panic!("expected Linear");
            };
            let (_, again) = listing(&command.command, command.workspace.as_deref()).unwrap();
            let program = super::super::format::program();
            (
                again.before.strip_prefix(&program).unwrap().to_owned(),
                again.after,
            )
        };
        assert_eq!(
            again_for(&[
                "--workspace",
                "work",
                "comments",
                "--id",
                "ENG-7",
                "--limit",
                "5"
            ]),
            (
                " linear --workspace work comments --id ENG-7 --limit 5".into(),
                String::new()
            )
        );
        assert_eq!(
            again_for(&["relations", "--current", "--inverse"]),
            (
                " linear relations --current --inverse".into(),
                String::new()
            )
        );
        assert_eq!(
            again_for(&[
                "list",
                "--team",
                "ENG",
                "--assignee",
                "Ada L",
                "--priority",
                "2"
            ]),
            (
                " linear list --team ENG --assignee 'Ada L' --priority 2".into(),
                String::new()
            )
        );
        assert_eq!(
            again_for(&["search", "--", "-draft"]),
            (" linear search".into(), " -- -draft".into())
        );
        assert_eq!(
            again_for(&["list", "--assignee=-ada"]),
            (" linear list --assignee=-ada".into(), String::new())
        );
        assert_eq!(
            again_for(&["team", "states", "ENG"]),
            (" linear team states ENG".into(), String::new())
        );
    }

    #[test]
    fn readable_linear_actual_commands_select_columns_and_preserve_json() {
        use clap::Parser;
        let data = json!({"nodes":[{"id":"one","identifier":"ENG-7","title":"Issue","name":"A name","key":"ENG","type":"started","state":{"name":"In progress"},"assignee":null}],"opaque":{"Provider":"Claude","raw_ms":123}});
        for (args, header) in [
            (vec!["list"], "ISSUE"),
            (vec!["search", "a query"], "ISSUE"),
            (vec!["children", "--id", "ENG-1"], "ISSUE"),
            (vec!["comments", "--id", "ENG-1"], "COMMENT"),
            (vec!["attachments", "--id", "ENG-1"], "ATTACHMENT"),
            (vec!["relations", "--id", "ENG-1"], "RELATION"),
            (vec!["team", "list"], "TEAM"),
            (vec!["team", "states", "ENG"], "STATE"),
            (vec!["team", "labels", "ENG"], "LABEL"),
            (vec!["team", "members", "ENG"], "MEMBER"),
            (vec!["project", "list"], "PROJECT"),
        ] {
            let cli =
                super::super::Cli::try_parse_from(["cagents", "linear"].into_iter().chain(args))
                    .unwrap();
            let super::super::TopCommand::Linear(command) = cli.command else {
                panic!("expected Linear");
            };
            let result = output("linear.test", data.clone(), listing(&command.command, None));
            assert!(result.human.starts_with(header), "{}", result.human);
            assert_eq!(result.data, data);
        }
        let cli = super::super::Cli::try_parse_from([
            "cagents",
            "linear",
            "set",
            "--id",
            "ENG-1",
            "title",
            "New title",
        ])
        .unwrap();
        let super::super::TopCommand::Linear(command) = cli.command else {
            panic!("expected Linear");
        };
        let result = output("linear.set", data.clone(), listing(&command.command, None));
        assert_eq!(result.human, serde_json::to_string_pretty(&data).unwrap());
        assert_eq!(result.data, data);
    }

    #[test]
    fn dates_validate_calendar() {
        for d in ["2024-02-29", "2026-10-09"] {
            assert!(validate_date(d).is_ok());
        }
        for d in [
            "2025-02-29",
            "2026-04-31",
            "0000-01-01",
            "2026-0x-10",
            "2026-01-00",
        ] {
            assert!(validate_date(d).is_err());
        }
    }
    #[test]
    fn labels_accept_global_and_ancestor_teams_only() {
        let teams = BTreeSet::from(["child".to_owned(), "parent".to_owned()]);
        for node in [
            json!({"team":null}),
            json!({"team":{"id":"child"}}),
            json!({"team":{"id":"parent"}}),
        ] {
            assert!(label_eligible(&node, &teams));
        }
        for node in [
            json!({"team":{"id":"sibling"}}),
            json!({}),
            json!({"team":{}}),
        ] {
            assert!(!label_eligible(&node, &teams));
        }
    }
    #[test]
    fn ancestry_rejects_cycles_and_excessive_depth() {
        let mut teams = BTreeSet::new();
        visit_label_team(&mut teams, "child").unwrap();
        visit_label_team(&mut teams, "parent").unwrap();
        assert!(visit_label_team(&mut teams, "child").is_err());
        for i in 2..64 {
            visit_label_team(&mut teams, &i.to_string()).unwrap();
        }
        assert_eq!(teams.len(), 64);
        assert!(visit_label_team(&mut teams, "too-deep").is_err());
    }
    #[test]
    fn a_priority_goes_by_its_name_or_number() {
        for (given, expected) in [
            ("Urgent", 1),
            ("high", 2),
            ("medium", 3),
            ("0", 0),
            ("4", 4),
        ] {
            assert_eq!(priority(given).unwrap(), expected);
        }
        for wrong in ["5", "-1", "asap", ""] {
            assert!(priority(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn names_require_unique_ids() {
        assert_eq!(
            unique(vec!["a".into(), "a".into()], "x", "teams", None).unwrap(),
            "a"
        );
        let missing = unique(vec![], "Doing", "workflowStates", Some("ACME")).unwrap_err();
        assert!(
            missing
                .message
                .starts_with("No Linear workflow state is named \"Doing\"; `")
                && missing
                    .message
                    .ends_with(" linear --workspace ACME team states TEAM` lists them"),
            "{}",
            missing.message
        );
        assert_eq!(
            unique(vec!["b".into(), "a".into()], "x", "teams", None)
                .unwrap_err()
                .message,
            "\"x\" matches a, b; use one of those IDs"
        );
    }
    #[test]
    fn false_mutations_are_errors() {
        assert!(checked_mutation(json!({"success":false})).is_err());
        assert!(checked_mutation(json!({})).is_err());
        assert!(checked_mutation(json!({"success":true})).is_ok());
    }
    #[test]
    fn workspace_conflicts_are_rejected() {
        assert!(linked_workspace(Some("a".into()), Some("b".into())).is_err());
        assert_eq!(
            linked_workspace(None, Some("b".into())).unwrap(),
            Some("b".into())
        );
    }
    #[test]
    fn current_targets_skip_issue_position() {
        use clap::Parser;
        for args in [
            vec![
                "cagents",
                "linear",
                "set",
                "--current",
                "title",
                "new title",
            ],
            vec!["cagents", "linear", "status", "set", "--current", "Done"],
            vec![
                "cagents",
                "linear",
                "relation",
                "add",
                "--current",
                "ENG-2",
                "--kind",
                "related",
            ],
            vec!["cagents", "linear", "label", "add", "--current", "bug"],
            vec!["cagents", "linear", "label", "set", "--current"],
            vec![
                "cagents",
                "linear",
                "set",
                "--id",
                "ENG-1",
                "title",
                "new title",
            ],
        ] {
            assert!(
                super::super::Cli::try_parse_from(args.clone()).is_ok(),
                "{args:?}"
            );
        }
    }
    #[test]
    fn label_target_and_values_are_unambiguous() {
        use clap::Parser;
        let cli = super::super::Cli::try_parse_from([
            "cagents",
            "linear",
            "label",
            "add",
            "--current",
            "bug",
            "enhancement",
        ])
        .unwrap();
        let super::super::TopCommand::Linear(args) = cli.command else {
            panic!("expected Linear")
        };
        let Operation::Label {
            command: LabelCommand::Add { target, labels },
        } = args.command
        else {
            panic!("expected labels")
        };
        assert!(target.current);
        assert_eq!(target.id, None);
        assert_eq!(labels, vec!["bug", "enhancement"]);
        let cli = super::super::Cli::try_parse_from([
            "cagents", "linear", "label", "set", "--id", "ENG-1",
        ])
        .unwrap();
        let super::super::TopCommand::Linear(args) = cli.command else {
            panic!("expected Linear")
        };
        let Operation::Label {
            command: LabelCommand::Set { target, labels },
        } = args.command
        else {
            panic!("expected labels")
        };
        assert!(!target.current);
        assert_eq!(target.id.as_deref(), Some("ENG-1"));
        assert!(labels.is_empty());
    }
    #[test]
    fn body_limit_rejects_oversized_multibyte_utf8_as_size_error() {
        for (prefix_len, suffix) in [
            (MAX_BODY_BYTES - 1, "😀"),
            (MAX_BODY_BYTES - 2, "😀"),
            (MAX_BODY_BYTES - 1, "€"),
            (MAX_BODY_BYTES, "😀"),
        ] {
            let mut input = vec![b'a'; prefix_len];
            input.extend_from_slice(suffix.as_bytes());
            assert!(input.len() > MAX_BODY_BYTES);
            let err = read_body(input.as_slice()).unwrap_err();
            assert_eq!(err.kind, "linear_input");
            assert_eq!(err.message, "Body exceeds 2 MiB");
        }
    }

    #[test]
    fn body_accepts_exact_limit_and_rejects_invalid_utf8_within_limit() {
        let mut exact = vec![b'a'; MAX_BODY_BYTES - 4];
        exact.extend_from_slice("😀".as_bytes());
        assert_eq!(exact.len(), MAX_BODY_BYTES);
        let text = read_body(exact.as_slice()).unwrap();
        assert_eq!(text.len(), MAX_BODY_BYTES);
        assert!(text.ends_with('😀'));

        let invalid = [b'o', b'k', 0xff, 0xfe];
        let err = read_body(invalid.as_slice()).unwrap_err();
        assert_eq!(err.kind, "linear_body");
        assert!(err.message.contains("utf-8"), "{}", err.message);
    }

    #[test]
    fn command_tree_is_consistent() {
        use clap::CommandFactory;
        super::super::Cli::command().debug_assert();
    }
}
