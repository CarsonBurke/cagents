//! Durable acceptance for interactive requests, the mailbox, and automation
//! firings. Placement, retry identity, and run capacity are decided inside the
//! caller's write transaction.

use super::super::{
    command_runs::{self, AcceptedCommand, Prepared, SubmissionError},
    commands::remember_command_project_in,
    lineage, mailbox, repository_key, take_ordinal, views, worktree_repair,
};
use super::{
    Registry, Settler, UNACKNOWLEDGED_INTERRUPTION, UNSENT, UNVERIFIED_BEHIND, active_run,
    advance_agent_run_in, decode, encode, pin_agent_directory_in, read_agent, require_checkout,
    require_placement,
};
use crate::{
    agent_execution::{
        AcceptanceError, Accepted, Agent, Destination, DirectoryIdentity, MAX_CHILDREN,
        MAX_PARENT_DEPTH, Origin, Placement, ResultSummary, Run, Spec, State, Submit, Update,
        concurrency::{self, Holder, LimitReached, Limits},
    },
    chat::runtime::DeliveryEvidence,
    commands::RunError,
    model::{AgentId, ChannelId, RunId, TerminalId},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

#[derive(Default)]
struct Selection<'a> {
    spec: Option<&'a Spec>,
    directory: Option<DirectoryIdentity>,
}

type PaneDelivery = (TerminalId, crate::chat::DeliveryKey);
type PaneContinuationAttempt = (RunId, Option<PaneDelivery>);

impl Registry {
    /// Fence an owner's retry before delivering a person's follow-up. This
    /// fact belongs to the interrupted run and leaves its outcome intact.
    /// The caller holds the agent's dispatch gate through delivery.
    pub(crate) fn begin_pane_continuation(
        &mut self,
        agent: AgentId,
        delivery: Option<PaneDelivery>,
    ) -> Result<Option<PaneContinuationAttempt>, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(run) = unacknowledged_interruption(&tx, agent)? else {
            if active_run(&tx, agent)?.is_some() {
                return Err(
                    "The managed run has not settled. Check its status before continuing".into(),
                );
            }
            return Ok(None);
        };
        match pane_continuation(&tx, run)?.as_deref() {
            None => set_pane_continuation(&tx, run, Some("pending"), delivery)?,
            Some("accepted") => return Ok(None),
            Some(state) => return Err(pane_continuation_message(state).into()),
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some((run, delivery)))
    }

    pub(crate) fn pending_agent_pane_delivery(
        &self,
        agent: AgentId,
    ) -> Result<Option<(RunId, PaneDelivery)>, String> {
        let Some(run) = unacknowledged_interruption(&self.db, agent)? else {
            return Ok(None);
        };
        Ok(pending_pane_delivery(&self.db, run)?.map(|delivery| (run, delivery)))
    }

    pub(crate) fn pending_pane_continuation_delivery(
        &self,
        run: RunId,
    ) -> Result<Option<PaneDelivery>, String> {
        pending_pane_delivery(&self.db, run)
    }

    pub(crate) fn finish_pane_continuation(
        &mut self,
        (run, delivery): PaneContinuationAttempt,
        evidence: DeliveryEvidence,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if pane_continuation(&tx, run)?.as_deref() != Some("pending")
            || pending_pane_delivery(&tx, run)? != delivery
        {
            return Ok(());
        }
        let continuation = match evidence {
            DeliveryEvidence::Accepted => Some("accepted"),
            DeliveryEvidence::Refused => None,
        };
        set_pane_continuation(&tx, run, continuation, None)?;
        tx.commit().map_err(|error| error.to_string())
    }

    pub(crate) fn agent_run_has_pane_continuation(&self, run: RunId) -> Result<bool, String> {
        Ok(pane_continuation(&self.db, run)?.is_some())
    }

    /// Durable acceptance precedes any process creation or prompt delivery.
    /// The caller authenticates `origin` and canonicalizes the target first.
    pub(crate) fn submit_agent(
        &mut self,
        origin: &Origin,
        request: &Submit,
        now_ms: u64,
    ) -> Result<Accepted, AcceptanceError> {
        self.submit_agent_with_spec(origin, request, None, None, None, now_ms)
    }

    /// `directory` identifies the working directory the caller opened and
    /// checked for a new agent. It is recorded with the agent, so no start
    /// can find the agent accepted without the directory it was accepted in.
    pub(crate) fn submit_agent_with_spec(
        &mut self,
        origin: &Origin,
        request: &Submit,
        selected: Option<&Spec>,
        directory: Option<DirectoryIdentity>,
        acknowledge_interrupted: Option<RunId>,
        now_ms: u64,
    ) -> Result<Accepted, AcceptanceError> {
        let limits = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let accepted = Self::submit_agent_selected_in(
            &tx,
            origin,
            request,
            Selection {
                spec: selected,
                directory,
            },
            acknowledge_interrupted,
            now_ms,
            limits,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(accepted)
    }

    /// Command, agent, directory, and idempotency receipts are all accepted
    /// together. An edit, removal or concurrent run can win while the
    /// caller resolves GitHub context, so repeat the verdict here.
    pub(in crate::host) fn submit_command_agent(
        &mut self,
        origin: &Origin,
        execution: &Submit,
        selected: Option<&Spec>,
        directory: Option<DirectoryIdentity>,
        prepared: &Prepared<'_>,
        now_ms: u64,
    ) -> Result<AcceptedCommand, SubmissionError> {
        let limits = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(command_runs::unavailable)?;
        if let Some(outcome) = command_runs::previous_or_running_in(&tx, origin, prepared)? {
            tx.commit().map_err(command_runs::unavailable)?;
            return Ok(AcceptedCommand {
                outcome,
                accepted: None,
            });
        }
        if !tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE repository = ?1)",
                [repository_key(prepared.project).map_err(command_runs::unavailable)?],
                |row| row.get::<_, bool>(0),
            )
            .map_err(command_runs::unavailable)?
        {
            return Err(RunError::ProjectClosed {
                project: prepared.project.to_owned(),
            }
            .into());
        }

        let selection = Selection {
            spec: selected,
            directory,
        };
        let mut execution = execution.clone();
        // The caller's command key lives in command_run_receipts. An older
        // agent client's key can never consume the command's acceptance.
        execution.idempotency_key =
            format!("{}{}", command_runs::COMMAND_RUN_KEY, uuid::Uuid::new_v4());
        let accepted = Self::submit_agent_selected_in(
            &tx, origin, &execution, selection, None, now_ms, limits,
        )?;
        if accepted.agent.spec.target.repository != prepared.project {
            return Err(
                RunError::InvalidRequest("The agent is in a different project".into()).into(),
            );
        }
        let outcome = command_runs::record_run_in(&tx, origin, prepared, &accepted)?;
        if let Some(repository) = prepared.remember_project
            && matches!(origin, Origin::User)
        {
            remember_command_project_in(&tx, repository, prepared.project)?;
        }
        tx.commit().map_err(command_runs::unavailable)?;
        Ok(AcceptedCommand {
            outcome,
            accepted: Some(accepted),
        })
    }

    /// Shared with the scheduler's firing/revision claim. The caller owns
    /// the transaction and decides when to commit it.
    pub(in crate::host::model) fn submit_agent_in(
        tx: &Transaction<'_>,
        origin: &Origin,
        request: &Submit,
        now_ms: u64,
        limits: Limits,
    ) -> Result<Accepted, AcceptanceError> {
        Self::submit_agent_selected_in(
            tx,
            origin,
            request,
            Selection::default(),
            None,
            now_ms,
            limits,
        )
    }

    fn submit_agent_selected_in(
        tx: &Transaction<'_>,
        origin: &Origin,
        request: &Submit,
        selection: Selection<'_>,
        acknowledge_interrupted: Option<RunId>,
        now_ms: u64,
        limits: Limits,
    ) -> Result<Accepted, AcceptanceError> {
        request.validate()?;
        if let Some(previous) = previous_acceptance(tx, origin, request, acknowledge_interrupted)? {
            return Ok(previous);
        }
        let origin_json = encode(origin)?;
        check_parent_depth(tx, origin)?;

        let mut behind = false;
        let agent = match &request.destination {
            Destination::Existing(id) => {
                let agent = validate_follow_up(tx, origin, *id, acknowledge_interrupted)?;
                if acknowledge_interrupted.is_some() {
                    fail_queued_after_interruption(tx, *id, now_ms)?;
                }
                // A follow-up behind unfinished work adds no concurrent work.
                behind = active_run(tx, *id)?.is_some();
                // An automation's schedule decides when it runs; nothing waits
                // in its queue.
                if matches!(agent.origin, Origin::Automation { .. }) && behind {
                    return Err(
                        "The agent has unfinished work; wait for it before starting another run"
                            .into(),
                    );
                }
                let queued: usize = tx
                    .query_row(
                        &format!(
                            "SELECT count(*) FROM agent_runs r WHERE r.agent = ?1 AND {UNSENT}"
                        ),
                        [id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                if queued >= MAX_QUEUED {
                    return Err(format!(
                        "{QUEUE_FULL}{MAX_QUEUED} prompts waiting for its current run; wait for them or close the agent"
                    )
                    .into());
                }
                // Pending messages follow the explicit recovery prompt.
                // Until it is accepted, those messages cannot become runs.
                if acknowledge_interrupted.is_none()
                    && !request
                        .idempotency_key
                        .starts_with(crate::agent_execution::MESSAGE_RUN_KEY)
                    && lineage::takes_messages_as_runs_in(tx, &agent)?
                    && mailbox::messages_wait_for_agent(tx, *id, now_ms)?
                {
                    return Err(EARLIER_MESSAGES.into());
                }
                // A removed channel must never be resurrected by a follow-up.
                require_placement(tx, &agent.placement, &agent.spec.target.repository)?;
                let mut agent = agent;
                // Worktree strips take no new panes. An agent the startup
                // repair left in one keeps it while its pane is there; one
                // whose pane is gone moves to its checkout's channel, where
                // its pane reopens.
                if let Placement::Worktree {
                    repository: owner,
                    path,
                } = &agent.placement
                    && !views::read(tx, &agent.placement)?
                        .panes
                        .iter()
                        .any(|pane| pane.id == crate::model::CardId::from_uuid(agent.id.as_uuid()))
                {
                    let channel =
                        match worktree_channel(tx, owner, path, &agent.spec.target.repository)? {
                            Some(channel) => channel,
                            None => prompt_channel(
                                tx,
                                &agent.spec.target.repository,
                                &request.prompt,
                                &agent.spec,
                            )?,
                        };
                    agent.placement = Placement::Channel(channel);
                    agent.spec.target.placement = Some(agent.placement.clone());
                    tx.execute(
                        "UPDATE agents SET record = ?2 WHERE id = ?1",
                        params![agent.id.to_string(), encode(&agent)?],
                    )
                    .map_err(|error| error.to_string())?;
                }
                agent
            }
            Destination::New(spec) => {
                if acknowledge_interrupted.is_some() {
                    return Err("Only an existing agent can continue an interrupted run".into());
                }
                // Persist the resolved account for this accepted launch while
                // keeping the caller's original request as its retry key.
                let spec = selection.spec.unwrap_or(spec);
                // Fanout bounds delegated work, not the user's retained
                // conversations. Every origin still pays the run limits below.
                if !matches!(origin, Origin::User) {
                    let children: usize = tx
                        .query_row(
                            "SELECT count(*) FROM agents WHERE origin = ?1 AND closed = 0",
                            [&origin_json],
                            |row| row.get(0),
                        )
                        .map_err(|error| error.to_string())?;
                    if children >= MAX_CHILDREN {
                        return Err(
                            "Agent child limit reached; close an existing child first".into()
                        );
                    }
                }
                if let Some(name) = &request.name {
                    let used: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM agents WHERE origin=?1 AND closed=0 AND json_extract(record, '$.name')=?2)",
                        params![origin_json, name], |row| row.get(0),
                    ).map_err(|error| error.to_string())?;
                    if used {
                        return Err(format!("You already have an open agent named {name}").into());
                    }
                }
                let repository = repository_key(&spec.target.repository)?;
                let exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM projects WHERE repository = ?1)",
                        [&repository],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                if !exists {
                    return Err("The target project is not open".into());
                }
                // Work placed in a worktree goes to its checkout's channel, made
                // in this transaction so a refused submission leaves none.
                let placed = match &spec.target.placement {
                    Some(Placement::Worktree {
                        repository: owner,
                        path,
                    }) => worktree_channel(tx, owner, path, &spec.target.repository)?
                        .map(Placement::Channel),
                    placement => placement.clone(),
                };
                let placement = match placed {
                    Some(placement) => {
                        require_placement(tx, &placement, &spec.target.repository)?;
                        placement
                    }
                    None => Placement::Channel(prompt_channel(
                        tx,
                        &spec.target.repository,
                        &request.prompt,
                        spec,
                    )?),
                };
                let mut spec = spec.clone();
                if matches!(spec.target.placement, Some(Placement::Worktree { .. })) {
                    spec.target.placement = Some(placement.clone());
                }
                let agent = Agent {
                    name: request.name.clone(),
                    id: AgentId::new(),
                    origin: origin.clone(),
                    spec,
                    placement,
                    session: None,
                    console: None,
                    created_ms: now_ms,
                    closed: false,
                };
                tx.execute(
                    "INSERT INTO agents(id, origin, record, closed) VALUES (?1, ?2, ?3, 0)",
                    params![agent.id.to_string(), origin_json, encode(&agent)?],
                )
                .map_err(|error| error.to_string())?;
                agent
            }
        };
        // Last, so that a limit is reported only for a request that would be
        // accepted once a slot frees; the transaction's owner drops what the
        // request created so far. A continuation takes the slot already held
        // by the interrupted run, and a queued run adds no slot.
        if acknowledge_interrupted.is_none()
            && !behind
            && let Some(refusal) = concurrency_refusal(tx, &origin_json, limits)?
        {
            return Err(AcceptanceError::LimitReached(refusal));
        }
        let run = Run {
            id: RunId::new(),
            agent: agent.id,
            state: State::Accepted,
            revision: 1,
            accepted_ms: now_ms,
            started_ms: None,
            finished_ms: None,
            provider_key: None,
            result: Default::default(),
        };
        tx.execute(
            "INSERT INTO agent_runs(id, agent, origin, idempotency_key, request, state, revision, record)
             VALUES (?1, ?2, ?3, ?4, ?5, 'accepted', 1, ?6)",
            params![run.id.to_string(), agent.id.to_string(), origin_json, request.idempotency_key, encode(request)?, encode(&run)?],
        ).map_err(|error| error.to_string())?;
        if let Some(interrupted) = acknowledge_interrupted {
            tx.execute(
                "INSERT INTO agent_run_continuations(interrupted, continuation) VALUES (?1, ?2)",
                params![interrupted.to_string(), run.id.to_string()],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
        if let Some(directory) = selection.directory
            && matches!(request.destination, Destination::New(_))
        {
            pin_agent_directory_in(tx, agent.id, directory)?;
        }
        Ok(Accepted {
            agent,
            run,
            created: true,
        })
    }

    /// Whether an unacknowledged interruption blocks further work.
    pub(crate) fn agent_has_unverified_run(&self, agent: AgentId) -> Result<bool, String> {
        Ok(unacknowledged_interruption(&self.db, agent)?.is_some())
    }

    pub(crate) fn validate_agent_follow_up(
        &self,
        origin: &Origin,
        agent: AgentId,
        acknowledge_interrupted: Option<RunId>,
    ) -> Result<(), String> {
        validate_follow_up(&self.db, origin, agent, acknowledge_interrupted).map(|_| ())
    }

    pub(crate) fn previous_agent_acceptance(
        &self,
        origin: &Origin,
        request: &Submit,
    ) -> Result<Option<Accepted>, String> {
        previous_acceptance(&self.db, origin, request, None)
    }

    pub(crate) fn submitted_request(
        &self,
        origin: &Origin,
        key: &str,
    ) -> Result<Option<Submit>, String> {
        let stored: Option<String> = self
            .db
            .query_row(
                "SELECT request FROM agent_runs WHERE origin = ?1 AND idempotency_key = ?2",
                params![encode(origin)?, key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        stored.as_deref().map(decode).transpose()
    }

    pub(crate) fn previous_agent_continuation(
        &self,
        origin: &Origin,
        request: &Submit,
        interrupted: RunId,
    ) -> Result<Option<Accepted>, String> {
        previous_acceptance(&self.db, origin, request, Some(interrupted))
    }
}

fn check_parent_depth(db: &Connection, origin: &Origin) -> Result<(), String> {
    let mut current = origin.clone();
    let mut seen = std::collections::BTreeSet::new();
    while let Origin::Child { parent } = current {
        if !seen.insert(parent) || seen.len() > MAX_PARENT_DEPTH {
            return Err("Agent parent depth limit reached".into());
        }
        // The parent is an agent if any session of its lineage hosts one.
        let previous: Option<String> = db
            .query_row(
                "SELECT origin FROM agents WHERE session_id = ?1 OR session_id IN
                 (SELECT session_id FROM session_lineages WHERE lineage = ?1) LIMIT 1",
                [parent.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(previous) = previous else { break };
        current = decode(&previous)?;
    }
    Ok(())
}

/// The refusal of a submission by `origin_json` that would exceed `limits`,
/// naming the caller's own runs among those that hold the slots of the limit
/// it reached and counting the rest: another caller's agents are not this
/// caller's to wait on or close. A run holds
/// one while it is its agent's head and unfinished, or while its interruption
/// is unacknowledged and its agent is open. Runs queued behind a head wait
/// for it and hold nothing.
fn concurrency_refusal(
    db: &Connection,
    origin_json: &str,
    limits: Limits,
) -> Result<Option<LimitReached>, String> {
    let mut query = db
        .prepare_cached(&format!(
            "SELECT r.agent, r.id, r.state, r.origin = ?1
             FROM agent_runs r JOIN agents a ON a.id = r.agent
             WHERE (r.state IN ('accepted', 'running', 'waiting')
                    AND NOT EXISTS(SELECT 1 FROM agent_runs e WHERE e.agent = r.agent
                        AND e.rowid < r.rowid AND e.state IN ('accepted', 'running', 'waiting'))
                    AND NOT EXISTS(SELECT 1 FROM agent_runs r WHERE r.agent = a.id
                        AND {UNACKNOWLEDGED_INTERRUPTION}))
                OR ({UNACKNOWLEDGED_INTERRUPTION} AND a.closed = 0)
             ORDER BY r.rowid"
        ))
        .map_err(|error| error.to_string())?;
    let rows = query
        .query_map([origin_json], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })
        .map_err(|error| error.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| error.to_string())?;
    let all = rows.len();
    let mut holders = Vec::new();
    for (agent, run, state, _) in rows.into_iter().filter(|(.., mine)| *mine) {
        holders.push(Holder {
            agent: agent.parse().map_err(|_| "corrupt agent ID".to_owned())?,
            run: run.parse().map_err(|_| "corrupt run ID".to_owned())?,
            state: State::from_key(&state).ok_or_else(|| format!("corrupt run state {state}"))?,
        });
    }
    // The caller's own limit first: closing one of its own runs frees both.
    let (scope, limit, running) = if holders.len() >= limits.per_caller {
        (concurrency::Scope::Caller, limits.per_caller, holders.len())
    } else if all >= limits.total {
        (concurrency::Scope::Global, limits.total, all)
    } else {
        return Ok(None);
    };
    let yours = holders.len();
    holders.truncate(concurrency::MAX_NAMED_HOLDERS);
    Ok(Some(LimitReached {
        scope,
        running,
        limit,
        yours,
        holders,
    }))
}

/// Whether a new agent's run submitted by `origin` would be refused for a
/// limit now. Reads only, for a caller deciding whether to submit again.
pub(in crate::host::model) fn limit_reached(
    db: &Connection,
    origin: &Origin,
    limits: Limits,
) -> Result<bool, String> {
    Ok(concurrency_refusal(db, &encode(origin)?, limits)?.is_some())
}

/// How a follow-up is refused when its agent's queue is full.
pub(crate) const QUEUE_FULL: &str = "The agent already has ";
/// How a client's follow-up is refused while messages to its agent wait.
pub(crate) const EARLIER_MESSAGES: &str =
    "Messages sent to this agent earlier have not reached it yet";

/// The most prompts an agent holds while its current run continues.
pub(super) const MAX_QUEUED: usize = 8;

fn unacknowledged_interruption(db: &Connection, agent: AgentId) -> Result<Option<RunId>, String> {
    db.query_row(
        &format!(
            "SELECT r.id FROM agent_runs r WHERE r.agent = ?1
                  AND {UNACKNOWLEDGED_INTERRUPTION} ORDER BY r.rowid DESC LIMIT 1"
        ),
        [agent.to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| error.to_string())?
    .map(|id| id.parse().map_err(|_| "Invalid stored run ID".into()))
    .transpose()
}

fn pane_continuation(db: &Connection, run: RunId) -> Result<Option<String>, String> {
    db.query_row(
        "SELECT json_extract(record, '$.pane_continuation') FROM agent_runs WHERE id = ?1",
        [run.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

fn pending_pane_delivery(db: &Connection, run: RunId) -> Result<Option<PaneDelivery>, String> {
    db.query_row(
        "SELECT json_extract(record, '$.pane_continuation_lineage'),
                    json_extract(record, '$.pane_continuation_delivery')
             FROM agent_runs WHERE id = ?1
             AND json_extract(record, '$.pane_continuation') = 'pending'
             AND json_type(record, '$.pane_continuation_lineage') = 'text'",
        [run.to_string()],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )
    .optional()
    .map_err(|error| error.to_string())?
    .map(|(lineage, delivery)| {
        Ok((
            lineage
                .parse()
                .map_err(|_| "Invalid pane continuation lineage")?,
            delivery
                .parse()
                .map_err(|_| "Invalid pane continuation delivery key")?,
        ))
    })
    .transpose()
}

fn set_pane_continuation(
    tx: &Transaction<'_>,
    run: RunId,
    continuation: Option<&str>,
    delivery: Option<PaneDelivery>,
) -> Result<(), String> {
    // The terminal run's record permits private metadata without changing the
    // wire representation of Run. Its original result stays available.
    let changed = tx
        .execute(
            "UPDATE agent_runs SET revision = revision + 1, record = CASE WHEN ?2 IS NULL
            THEN json_remove(json_set(record, '$.revision', revision + 1),
                '$.pane_continuation', '$.pane_continuation_delivery', '$.pane_continuation_lineage')
            ELSE json_set(record, '$.revision', revision + 1, '$.pane_continuation', ?2,
                '$.pane_continuation_delivery', ?3, '$.pane_continuation_lineage', ?4)
            END WHERE id = ?1 AND state = 'interrupted'
            AND json_extract(record, '$.pane_continuation') IS NOT ?2",
            params![
                run.to_string(),
                continuation,
                delivery.map(|(_, key)| key.to_string()),
                delivery.map(|(lineage, _)| lineage.to_string()),
            ],
        )
        .map_err(|error| error.to_string())?;
    if changed != 0 {
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(super) fn pane_continuation_message(state: &str) -> &'static str {
    if state == "accepted" {
        "A person continued in the conversation. Check their progress before retrying this work."
    } else {
        "A person tried to continue in the conversation. Delivery is unconfirmed. Check the conversation before retrying this work."
    }
}

fn validate_follow_up(
    db: &Connection,
    origin: &Origin,
    id: AgentId,
    acknowledge_interrupted: Option<RunId>,
) -> Result<Agent, String> {
    let agent = read_agent(db, id)?;
    if &agent.origin != origin {
        return Err("This caller does not own the agent".into());
    }
    if agent.closed {
        return Err("The agent is closed".into());
    }
    let Some(run) = unacknowledged_interruption(db, id)? else {
        if acknowledge_interrupted.is_some() {
            return Err("This agent has no unacknowledged interrupted run. Check its latest status before sending more work".into());
        }
        return Ok(agent);
    };

    if let Some(continuation) = pane_continuation(db, run)? {
        return Err(pane_continuation_message(&continuation).into());
    }

    let pending_launch: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_launches WHERE agent = ?1)",
            [id.to_string()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if pending_launch {
        return Err(format!(
            "Run {run} was interrupted without proof of its outcome and left an unresolved provider launch. Close the agent to reconcile the launch"
        ));
    }
    if acknowledge_interrupted != Some(run) {
        return Err(format!(
            "Run {run} was interrupted without proof of its outcome. Inspect the conversation, then continue with cagents agent send {id} --acknowledge-interrupted {run} PROMPT"
        ));
    }
    Ok(agent)
}

/// Earlier prompts were queued before their owner knew the outcome was
/// uncertain. Keep their unsent results and give any mailbox messages back.
fn fail_queued_after_interruption(
    tx: &Transaction<'_>,
    agent: AgentId,
    now_ms: u64,
) -> Result<(), String> {
    let runs = tx
        .prepare(&format!(
            "SELECT r.record, ({UNSENT}) FROM agent_runs r WHERE r.agent = ?1
             AND r.state IN ('accepted', 'running', 'waiting') ORDER BY r.rowid"
        ))
        .map_err(|error| error.to_string())?
        .query_map([agent.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
        })
        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
        .map_err(|error| error.to_string())?;
    for (record, unsent) in runs {
        if !unsent {
            return Err(
                "The agent still has an unfinished run that may have reached its provider".into(),
            );
        }
        let run: Run = decode(&record)?;
        advance_agent_run_in(
            tx,
            run.id,
            run.revision,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary {
                    diagnostic: Some(UNVERIFIED_BEHIND.into()),
                    ..Default::default()
                },
            },
            now_ms,
            Settler::Daemon,
        )?;
    }
    Ok(())
}

fn previous_acceptance(
    db: &Connection,
    origin: &Origin,
    request: &Submit,
    acknowledge_interrupted: Option<RunId>,
) -> Result<Option<Accepted>, String> {
    let row: Option<(String, String, Option<String>)> = db
        .query_row(
            "SELECT r.request, r.record, c.interrupted FROM agent_runs r
             LEFT JOIN agent_run_continuations c ON c.continuation = r.id
             WHERE r.origin = ?1 AND r.idempotency_key = ?2",
            params![encode(origin)?, request.idempotency_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    row.map(|(stored, run, interrupted)| {
        let mut stored: Submit = decode(&stored)?;
        // The message's identity is its key. The daemon's framing can
        // change while the run it became is still unfinished.
        if request
            .idempotency_key
            .starts_with(crate::agent_execution::MESSAGE_RUN_KEY)
        {
            stored.prompt.clone_from(&request.prompt);
        }
        if stored != *request || interrupted != acknowledge_interrupted.map(|id| id.to_string()) {
            return Err("The idempotency key already identifies a different agent request".into());
        }
        let run: Run = decode(&run)?;
        Ok(Accepted {
            agent: read_agent(db, run.agent)?,
            run,
            created: false,
        })
    })
    .transpose()
}

/// A new channel for an agent placed nowhere, named from its prompt.
fn prompt_channel(
    tx: &Transaction<'_>,
    repository: &std::path::Path,
    prompt: &str,
    spec: &crate::agent_execution::Spec,
) -> Result<ChannelId, String> {
    let channel = ChannelId::new();
    let ordinal = take_ordinal(tx, "next_channel_ordinal")?;
    tx.execute(
        "INSERT INTO channels(id, repository, title, ordinal, title_source) VALUES (?1, ?2, ?3, ?4, 0)",
        params![
            channel.to_string(),
            repository_key(repository)?,
            crate::workspace_model::channel_title_from_prompt(prompt)
                .unwrap_or_else(|| format!("{} agent", spec.provider.label())),
            ordinal
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(channel)
}

/// The channel work placed in the checkout at `path` goes to: a linked
/// worktree's oldest channel, or a new one named after its branch. `None` for
/// the project's main checkout, whose work starts a channel of its own, as
/// work placed nowhere does.
fn worktree_channel(
    tx: &Transaction<'_>,
    owner: &std::path::Path,
    path: &std::path::Path,
    repository: &std::path::Path,
) -> Result<Option<ChannelId>, String> {
    let Some(checkout) = require_checkout(owner, path, repository)? else {
        return Ok(None);
    };
    let title = crate::workspace_model::checkout_branch(repository, &checkout)
        .or_else(|| {
            checkout
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| checkout.display().to_string());
    worktree_repair::checkout_channel(tx, repository, Some(&checkout), &title)
        .map(|(channel, _)| Some(channel))
}
