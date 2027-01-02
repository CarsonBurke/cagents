//! Durable acceptance for interactive requests, the mailbox, and automation
//! firings. Placement, retry identity, and run capacity are decided inside the
//! caller's write transaction.

use super::super::{
    command_runs::{self, AcceptedCommand, Prepared, SubmissionError},
    commands::remember_command_project_in,
    lineage, mailbox,
    records::{agent_over_stored, run_over_stored},
    repository_key, take_ordinal, views, worktree_repair,
};
use super::{
    Registry, SCHEDULED, Settler, UNACKNOWLEDGED_INTERRUPTION, UNSENT, UNVERIFIED_BEHIND,
    active_run, advance_agent_run_in, channel_open, decode, encode, holds,
    interrupted_process_gone, is_live_agent, limits, pin_agent_directory_in, read_agent,
    read_agent_run, require_checkout, require_placement, run_is_unsent,
    sandbox::{self, Led},
    saved_conversation,
};
use crate::{
    account::AccountId,
    agent_execution::{
        AcceptanceError, Accepted, Agent, Destination, DirectoryIdentity, MAX_PARENT_DEPTH, Origin,
        Placement, ResultSummary, Run, Spec, State, Submit, Submitted, Update, WAITS_FOR_SLOT,
        concurrency::{self, Holder, LimitReached, SlotOccupancy},
    },
    chat::{
        self,
        waiting_work::{For, TEXT_BYTES},
    },
    commands::{RoutingReason, RunError},
    model::{AgentId, ChannelId, RunId, TerminalId},
    workspace_model::{TARGET_PROJECT_NOT_OPEN, request_title},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

/// What the daemon settled for a request before it is accepted.
#[derive(Default)]
pub(in crate::host) struct Selection<'a> {
    /// How a new agent launches, with its account chosen.
    pub(in crate::host) spec: Option<&'a Spec>,
    /// The working directory the caller opened and checked for a new agent.
    /// It is recorded with the agent, so no start can find the agent accepted
    /// without the directory it was accepted in.
    pub(in crate::host) directory: Option<DirectoryIdentity>,
    /// What the prompt carries; see [`Registry::agent_request_attachments`].
    pub(in crate::host) attachments: &'a [chat::Attachment],
    /// Whether the run waits for a slot when every one is taken, rather than
    /// being refused. An automation's is refused either way: its schedule
    /// starts it.
    pub(in crate::host) waits_for_slot: bool,
    /// What to name a channel made for a new agent, rather than after its
    /// prompt.
    pub(in crate::host) title: Option<&'a str>,
    /// What its caller settled of a new agent by what starts it.
    pub(in crate::host) led: Led,
}

impl Registry {
    #[cfg(test)]
    pub(crate) fn submit_agent(
        &mut self,
        origin: &Origin,
        request: &Submit,
        now_ms: u64,
    ) -> Result<Accepted, AcceptanceError> {
        self.submit_agent_with_spec(origin, request, Selection::default(), None, now_ms)
    }

    /// Durable acceptance precedes any process creation or prompt delivery.
    /// The caller authenticates `origin` and canonicalizes the target first.
    pub(in crate::host) fn submit_agent_with_spec(
        &mut self,
        origin: &Origin,
        request: &Submit,
        selection: Selection<'_>,
        acknowledge_interrupted: Option<RunId>,
        now_ms: u64,
    ) -> Result<Accepted, AcceptanceError> {
        let slots = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let accepted = Self::submit_agent_selected_in(
            &tx,
            origin,
            request,
            selection,
            acknowledge_interrupted,
            now_ms,
            slots,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(accepted)
    }

    /// Accepts a follow-up whose sender stops the agent's work for it: it is
    /// what the agent reads next. What still waits unsent keeps its order
    /// behind it.
    pub(crate) fn submit_agent_next(
        &mut self,
        origin: &Origin,
        request: &Submit,
        now_ms: u64,
    ) -> Result<Accepted, AcceptanceError> {
        let slots = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let selection = Selection {
            waits_for_slot: true,
            ..Default::default()
        };
        let accepted =
            Self::submit_agent_selected_in(&tx, origin, request, selection, None, now_ms, slots)?;
        if accepted.created {
            requeue_behind(&tx, accepted.agent.id, accepted.run.id)?;
        }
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
        led: Led,
        prepared: &Prepared<'_>,
        now_ms: u64,
    ) -> Result<AcceptedCommand, SubmissionError> {
        let slots = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(command_runs::unavailable)?;
        if let Some(outcome) = command_runs::previous_or_running_in(&tx, origin, prepared, slots)? {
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

        let title = command_runs::title_in(&tx, prepared)?;
        let selection = Selection {
            spec: selected,
            directory,
            waits_for_slot: true,
            title: Some(&title),
            led,
            ..Default::default()
        };
        let mut execution = execution.clone();
        // Nobody chose this name, so one already in use is numbered rather
        // than refused.
        if let Some(name) = &mut execution.name {
            *name = encode(origin)
                .and_then(|origin| unused_name(&tx, &origin, name))
                .map_err(command_runs::unavailable)?;
        }
        // The caller's command key lives in command_run_receipts. An older
        // agent client's key can never consume the command's acceptance.
        execution.idempotency_key =
            format!("{}{}", command_runs::COMMAND_RUN_KEY, uuid::Uuid::new_v4());
        let accepted = Self::submit_agent_selected_in(
            &tx, origin, &execution, selection, None, now_ms, slots,
        )?;
        if accepted.agent.spec.target.repository != prepared.project {
            return Err(
                RunError::InvalidRequest("The agent is in a different project".into()).into(),
            );
        }
        let outcome = command_runs::record_run_in(&tx, origin, prepared, &accepted, slots)?;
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
        waits_for_slot: bool,
        now_ms: u64,
        slots: usize,
    ) -> Result<Accepted, AcceptanceError> {
        Self::submit_agent_selected_in(
            tx,
            origin,
            request,
            Selection {
                waits_for_slot,
                ..Default::default()
            },
            None,
            now_ms,
            slots,
        )
    }

    fn submit_agent_selected_in(
        tx: &Transaction<'_>,
        origin: &Origin,
        request: &Submit,
        selection: Selection<'_>,
        acknowledge_interrupted: Option<RunId>,
        now_ms: u64,
        slots: usize,
    ) -> Result<Accepted, AcceptanceError> {
        request.validate()?;
        if let Some(previous) = previous_acceptance(tx, origin, request, acknowledge_interrupted)? {
            return Ok(previous);
        }
        let origin_json = encode(origin)?;
        check_parent_depth(tx, origin)?;

        let project_agnostic_bot = match origin {
            Origin::Automation { id } => {
                crate::host::model::automations::is_project_agnostic(tx, *id)?
            }
            _ => false,
        };
        let mut ahead = None;
        let agent = match &request.destination {
            Destination::Existing(id) => {
                let agent = validate_follow_up(tx, origin, *id, acknowledge_interrupted)?;
                if acknowledge_interrupted.is_some() {
                    fail_queued_after_interruption(tx, *id, now_ms)?;
                }
                // A follow-up behind unfinished work adds no concurrent work.
                ahead = active_run(tx, *id)?;
                // An automation's schedule decides when it runs; nothing waits
                // in its queue.
                if matches!(agent.origin, Origin::Automation { .. }) && ahead.is_some() {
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
                        "{QUEUE_FULL}{MAX_QUEUED} prompts waiting for its current run. Wait for them, or withdraw yours with `cagents agent interrupt {id}`, which also stops that run"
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
                if !project_agnostic_bot {
                    require_placement(tx, &agent.placement, &agent.spec.target.repository)?;
                }
                let mut agent = agent;
                // Worktree strips take no new panes. An agent the startup
                // repair left in one keeps it while its pane is there; one
                // whose pane is gone moves to its checkout's channel, where
                // its pane reopens.
                if !project_agnostic_bot
                    && let Placement::Worktree {
                        repository: owner,
                        path,
                    } = &agent.placement
                    && !pane_in_placement(tx, &agent)?
                {
                    let creator = match &agent.origin {
                        Origin::Child { parent } => Some(*parent),
                        _ => None,
                    };
                    let channel = match worktree_channel(
                        tx,
                        owner,
                        path,
                        &agent.spec.target.repository,
                        creator,
                    )? {
                        Some(channel) => channel,
                        None => titled_channel(
                            tx,
                            &agent.spec.target.repository,
                            request_title(&request.prompt),
                            &agent.spec,
                            creator,
                        )?,
                    };
                    agent.placement = Placement::Channel(channel);
                    agent.spec.target.placement = Some(agent.placement.clone());
                    tx.execute(
                        "UPDATE agents SET record = ?2 WHERE id = ?1",
                        params![agent.id.to_string(), agent_over_stored(tx, &agent)?],
                    )
                    .map_err(|error| error.to_string())?;
                }
                agent
            }
            Destination::New(spec) | Destination::Saved(spec, _) => {
                if acknowledge_interrupted.is_some() {
                    return Err("Only an existing agent can continue an interrupted run".into());
                }
                // Persist the resolved account for this accepted launch while
                // keeping the caller's original request as its retry key.
                let spec = selection.spec.unwrap_or(spec);
                if let Some(name) = &request.name
                    && name_in_use(tx, &origin_json, name)?
                {
                    return Err(format!(
                        "You already have an open agent named {name}. `cagents agent send {name}` gives it more work; `cagents agent close {name}` frees the name"
                    )
                    .into());
                }
                let placement = if project_agnostic_bot {
                    Placement::Worktree {
                        repository: spec.target.repository.clone(),
                        path: spec.target.directory.clone(),
                    }
                } else {
                    let repository = repository_key(&spec.target.repository)?;
                    let exists: bool = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM projects WHERE repository = ?1)",
                            [&repository],
                            |row| row.get(0),
                        )
                        .map_err(|error| error.to_string())?;
                    if !exists {
                        return Err(format!(
                            "{TARGET_PROJECT_NOT_OPEN}. `cagents project open {}` opens it",
                            crate::process::shell_quote(
                                &crate::workspace_model::primary_checkout(&spec.target.repository)
                                    .to_string_lossy()
                            )
                        )
                        .into());
                    }
                    let mut left = None;
                    if let Destination::Saved(_, saved) = &request.destination {
                        saved_conversation::require_unopened(
                            tx,
                            spec.provider,
                            &saved.conversation,
                            None,
                        )?;
                        left = saved_conversation::channel_of_failed_start(
                            tx,
                            &origin_json,
                            spec,
                            &saved.conversation,
                        )?;
                    }
                    // Work placed in a worktree goes to its checkout's channel, made
                    // in this transaction so a refused submission leaves none.
                    let creator = match origin {
                        Origin::Child { parent } => Some(*parent),
                        _ => None,
                    };
                    // A saved conversation's channel is named after it rather
                    // than after the prompt that goes on with it, and a saved
                    // command's after the command.
                    match left {
                        Some(channel) => Placement::Channel(channel),
                        None => {
                            let title = selection
                                .title
                                .map(str::to_owned)
                                .or_else(|| request_title(request.subject()));
                            place_new_agent(tx, spec, title, creator)?
                        }
                    }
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
                sandbox::settle_in(tx, agent.id, origin, selection.led)?;
                agent
            }
        };
        // Last, so that the limit is reported only for a request that would be
        // accepted once a slot frees; the transaction's owner drops what the
        // request created so far. A continuation takes the slot the
        // interrupted run still holds, if it does, and a queued run adds no
        // slot. One queued behind a run that waits for a slot takes the
        // agent's slot with it.
        let transfers_slot = match acknowledge_interrupted {
            Some(interrupted) => !interrupted_process_gone(tx, agent.id, interrupted)?,
            None => false,
        };
        let waits_for_slot = match ahead {
            Some(head) => run_waits_for_slot(tx, head)?,
            None if transfers_slot => false,
            None => match concurrency_refusal(tx, origin, slots)? {
                None => false,
                Some(_)
                    if selection.waits_for_slot && !matches!(origin, Origin::Automation { .. }) =>
                {
                    true
                }
                Some(refusal) => return Err(AcceptanceError::LimitReached(refusal)),
            },
        };
        let run = Run {
            id: RunId::new(),
            agent: agent.id,
            state: State::Accepted,
            revision: 1,
            accepted_ms: now_ms,
            started_ms: None,
            finished_ms: None,
            provider_key: None,
            result: ResultSummary {
                diagnostic: waits_for_slot.then(|| WAITS_FOR_SLOT.into()),
                ..Default::default()
            },
        };
        tx.execute(
            "INSERT INTO agent_runs(id, agent, origin, idempotency_key, request, state, revision, record)
             VALUES (?1, ?2, ?3, ?4, ?5, 'accepted', 1, ?6)",
            params![run.id.to_string(), agent.id.to_string(), origin_json, request.idempotency_key, encode(request)?, encode(&run)?],
        ).map_err(|error| error.to_string())?;
        if !selection.attachments.is_empty() {
            attach_to_run(tx, run.id, selection.attachments)?;
        } else if let Some(first) = request
            .idempotency_key
            .strip_prefix(super::RESUMED_SIGN_IN_KEY)
        {
            // The agent's first prompt again, with what it carried.
            tx.execute(
                "UPDATE agent_runs SET request = json_set(request, '$.attachments',
                     json((SELECT json_extract(f.request, '$.attachments') FROM agent_runs f
                      WHERE f.id = ?2 AND f.agent = agent_runs.agent)))
                 WHERE id = ?1 AND EXISTS(SELECT 1 FROM agent_runs f
                     WHERE f.id = ?2 AND f.agent = agent_runs.agent
                       AND json_extract(f.request, '$.attachments') IS NOT NULL)",
                params![run.id.to_string(), first],
            )
            .map_err(|error| error.to_string())?;
        }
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
            && request.destination.launch().is_some()
        {
            pin_agent_directory_in(tx, agent.id, directory)?;
        }
        Ok(Accepted {
            agent,
            run,
            created: true,
        })
    }

    /// Whether `run`, the next one its agent is to be sent, has an agent
    /// slot. One that waits for a slot takes a free one, for itself and what
    /// waits behind it, or starts past the limit while someone waits for its
    /// agent to answer a question.
    pub(crate) fn take_agent_slot(&mut self, run: RunId, now_ms: u64) -> Result<bool, String> {
        let slots = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !run_waits_for_slot(&tx, run)? {
            return Ok(true);
        }
        let (agent_id, origin_json): (String, String) = tx
            .query_row(
                "SELECT agent, origin FROM agent_runs WHERE id = ?1",
                [run.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| error.to_string())?;
        let agent: AgentId = agent_id.parse().map_err(|_| "Invalid stored agent ID")?;
        if concurrency_refusal(&tx, &decode(&origin_json)?, slots)?.is_some()
            && !mailbox::agent_is_awaited(&tx, agent, now_ms)?
        {
            return Ok(false);
        }
        tx.execute(
            &format!(
                "UPDATE agent_runs AS r SET record = json_set(record, '$.result.diagnostic', NULL)
                 WHERE r.agent = ?1 AND {}",
                awaits_slot()
            ),
            [agent_id],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Settles that `agent`, of which nothing has started, starts on
    /// `account` with `run`, which `said` tells its owner. Returns both as
    /// they are then.
    pub(crate) fn settle_agent_account(
        &mut self,
        agent: &Agent,
        run: &Run,
        account: AccountId,
        said: String,
        unlisted: Option<&str>,
    ) -> Result<(Agent, Run), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut settled = read_agent(&tx, agent.id)?;
        let mut told = read_agent_run(&tx, run.id)?;
        if settled.spec != agent.spec
            || settled.session.is_some()
            || !is_live_agent(&tx, agent.id)?
            || told != *run
            || !run_is_unsent(&tx, run.id)?
        {
            return Err("The agent changed while its account was settled; try again".into());
        }
        if settled.spec.account.as_ref() != Some(&account) {
            let to = command_runs::NewAccount {
                account: &account,
                reason: Some((RoutingReason::SelectedAccount, None)),
                unlisted,
            };
            // What its history says is no reason not to start it.
            if let Err(error) = command_runs::move_in(&tx, run.id, &to) {
                tracing::warn!(run = %run.id, %error, "cannot record which account a command's run starts on");
            }
        }
        settled.spec.account = Some(account);
        told.result.diagnostic = Some(said);
        told.result.bound();
        tx.execute(
            "UPDATE agents SET record = ?2 WHERE id = ?1",
            params![agent.id.to_string(), agent_over_stored(&tx, &settled)?],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE agent_runs SET record = ?2 WHERE id = ?1",
            params![run.id.to_string(), run_over_stored(&tx, &told)?],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok((settled, told))
    }

    /// Whether `run` waits, unsent, for a free agent slot.
    pub(crate) fn agent_run_waits_for_slot(&self, run: RunId) -> Result<bool, String> {
        run_waits_for_slot(&self.db, run)
    }

    /// How many agent slots are currently held across the daemon, and how many
    /// of those are unacknowledged interrupted runs.
    pub(crate) fn slot_occupancy(&self, origin: &Origin) -> Result<SlotOccupancy, String> {
        slot_occupancy_in(&self.db, origin, self.concurrency())
    }

    /// Whether an unacknowledged interruption blocks further work.
    pub(crate) fn agent_has_unverified_run(&self, agent: AgentId) -> Result<bool, String> {
        Ok(self.unacknowledged_interruption(agent)?.is_some())
    }

    /// The run of `agent` that was interrupted without proof of its outcome
    /// and that no later prompt has gone on from.
    pub(crate) fn unacknowledged_interruption(
        &self,
        agent: AgentId,
    ) -> Result<Option<RunId>, String> {
        unacknowledged_interruption(&self.db, agent)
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

    /// What `origin` submitted under `key`, and what was accepted for it.
    pub(crate) fn submitted(
        &self,
        origin: &Origin,
        key: &str,
    ) -> Result<Option<Submitted>, String> {
        let Some(request) = self.submitted_request(origin, key)? else {
            return Ok(None);
        };
        Ok(self
            .previous_agent_acceptance(origin, &request)?
            .map(|accepted| Submitted { request, accepted }))
    }

    /// The request that created `agent`, whoever made it, and the run it
    /// became, if everything asked of the agent ended without being sent. Its
    /// prompt is followed by those that waited behind it, in their order.
    pub(crate) fn never_sent(&self, agent: AgentId) -> Result<Option<Submitted>, String> {
        // An interrupted run may have reached its provider.
        let runs = self
            .db
            .prepare(
                "SELECT request, record FROM agent_runs WHERE agent = ?1
                   AND NOT EXISTS(SELECT 1 FROM agent_runs o WHERE o.agent = ?1
                       AND o.state NOT IN ('failed', 'cancelled'))
                 ORDER BY rowid",
            )
            .and_then(|mut query| {
                query
                    .query_map([agent.to_string()], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|error| error.to_string())?;
        let Some(((request, run), behind)) = runs.split_first() else {
            return Ok(None);
        };
        let agent = self.agent(agent)?;
        if !self.agent_never_started(&agent)? {
            return Ok(None);
        }
        let mut request: Submit = decode(request)?;
        for (waited, _) in behind {
            let waited: Submit = decode(waited)?;
            request.prompt.push_str("\n\n");
            request.prompt.push_str(&waited.prompt);
        }
        Ok(Some(Submitted {
            request,
            accepted: Accepted {
                agent,
                run: decode(run)?,
                created: false,
            },
        }))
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
        // An agent session's request is kept under its session's key; see
        // `agent_execution::spawn_request`.
        let stored = match stored {
            Some(stored) => Some(stored),
            None => same_callers_acceptance(
                &self.db,
                &encode(origin)?,
                &crate::agent_execution::owner_run_tail_of(key),
            )?
            .map(|(request, _, _)| request),
        };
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

/// A run accepted for an agent whose provider has yet to be given it.
pub(in crate::host) struct WaitingRun {
    pub(in crate::host) id: RunId,
    pub(in crate::host) key: String,
    /// The start of its prompt, which is sealed where the run was made of a
    /// message.
    pub(in crate::host) prompt: String,
    pub(in crate::host) files: usize,
    pub(in crate::host) waits: For,
}

/// Follow-up work produced when [`Registry::drop_waiting_run`] removes a queued run.
pub(in crate::host) struct DropWaitingOutcome {
    /// Linked device name that now has a durable removal reply stored on the
    /// original `state = 'read'` message row and should be woken to drain it.
    pub(in crate::host) cross_device_reply: Option<String>,
}

impl Registry {
    /// `agent`'s runs that no provider has been given, in the order they go.
    /// One that carries on a turn was given before, so it only holds up the
    /// rest.
    pub(in crate::host) fn waiting_agent_runs(
        &self,
        agent: AgentId,
    ) -> Result<Vec<WaitingRun>, String> {
        let mut query = self
            .db
            .prepare_cached(&format!(
                "SELECT r.id, r.idempotency_key,
                        substr(json_extract(r.request, '$.prompt'), 1, ?2),
                        coalesce(json_array_length(r.request, '$.attachments'), 0),
                        json_extract(r.record, '$.provider_key') IS NOT NULL,
                        {slot}, {held}, {newer}
                 FROM agent_runs r
                 WHERE r.agent = ?1 AND r.state = 'accepted' AND NOT ({SCHEDULED})
                 ORDER BY r.rowid",
                slot = awaits_slot(),
                held = limits::HELD,
                newer = holds::WAITS_FOR_NEWER,
            ))
            .map_err(|error| error.to_string())?;
        let rows = query
            .query_map(params![agent.to_string(), TEXT_BYTES as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, usize>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, bool>(5)?,
                    row.get::<_, bool>(6)?,
                    row.get::<_, bool>(7)?,
                ))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        // What stopped the run that holds up those behind it.
        let mut stopped = None;
        let mut waiting = Vec::new();
        for (id, key, prompt, files, given, slot, held, newer) in rows {
            let id: RunId = id.parse().map_err(|_| "Stored agent run ID is invalid")?;
            if newer {
                stopped = Some(For::Newer);
            } else if held && stopped != Some(For::Newer) {
                stopped = Some(if limits::stopped_by_usage(&self.db, id)? {
                    For::Usage
                } else {
                    For::Access
                });
            }
            if given {
                continue;
            }
            waiting.push(WaitingRun {
                id,
                key,
                prompt,
                files,
                waits: stopped.unwrap_or(if slot { For::Slot } else { For::Turn }),
            });
        }
        Ok(waiting)
    }

    /// Ends `run`, one of `agent`'s [`Self::waiting_agent_runs`], for good
    /// and for the reason `why`, as the person dropped it. Atomically records
    /// the removal reply to the message's sender (locally or as a durable
    /// cross-device reply blob) in the same transaction. Returns `None` where
    /// the run may already have gone to the provider. `undelivered` is whether
    /// the dispatcher that claimed it is known to hold its prompt back.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::host) fn drop_waiting_run(
        &mut self,
        agent: AgentId,
        run: RunId,
        undelivered: bool,
        why: &str,
        agent_label: &str,
        agent_title: Option<&str>,
        agent_session: Option<TerminalId>,
        now_ms: u64,
    ) -> Result<Option<DropWaitingOutcome>, String> {
        let Some(waiting) = self
            .waiting_agent_runs(agent)?
            .into_iter()
            .find(|waiting| waiting.id == run)
        else {
            return Ok(None);
        };
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !undelivered && !run_is_unsent(&tx, run)? {
            return Ok(None);
        }
        mailbox::read_run_message_in(&tx, run)?;
        let dropped = Update::Finished {
            state: State::Cancelled,
            result: ResultSummary {
                diagnostic: Some(why.into()),
                ..Default::default()
            },
        };
        let revision = read_agent_run(&tx, run)?.revision;
        advance_agent_run_in(&tx, run, revision, dropped, now_ms, Settler::PutAway, None)?;
        let (local_posted, cross_device_reply) = mailbox::record_removed_run_reply_in(
            &tx,
            &waiting.key,
            agent_label,
            agent_title,
            agent_session,
            now_ms,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        if local_posted {
            self.mail_posted.notify();
        }
        Ok(Some(DropWaitingOutcome { cross_device_reply }))
    }
}

/// Keeps `attachments` beside the request of `run`, which was just accepted; see
/// [`Registry::agent_request_attachments`].
pub(in crate::host::model) fn attach_to_run(
    tx: &Transaction<'_>,
    run: RunId,
    attachments: &[chat::Attachment],
) -> Result<(), String> {
    tx.execute(
        "UPDATE agent_runs SET request = json_set(request, '$.attachments', json(?2))
         WHERE id = ?1",
        params![run.to_string(), encode(&attachments)?],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Moves the agent's prompts and messages that wait unsent behind `run`, in
/// their order. An agent's runs are ordered by rowid, so moving them there
/// holds over a restart, for an older daemon too. A run the provider already
/// had, which carries on past a usage limit or an update, keeps its place, as
/// does the agent's first task.
fn requeue_behind(tx: &Transaction<'_>, agent: AgentId, run: RunId) -> Result<(), String> {
    let waiting = tx
        .prepare_cached(&format!(
            "SELECT r.id FROM agent_runs r WHERE r.agent = ?1 AND {UNSENT}
               AND r.rowid < (SELECT rowid FROM agent_runs WHERE id = ?2)
               AND r.rowid > (SELECT min(rowid) FROM agent_runs WHERE agent = ?1)
               AND NOT EXISTS(SELECT 1 FROM agent_run_limits l WHERE l.run = r.id)
               AND NOT EXISTS(SELECT 1 FROM agent_run_update_resumptions u WHERE u.run = r.id)
             ORDER BY r.rowid"
        ))
        .and_then(|mut query| {
            query
                .query_map(params![agent.to_string(), run.to_string()], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?;
    let mut requeue = tx
        .prepare_cached(
            "UPDATE agent_runs SET rowid = (SELECT max(rowid) + 1 FROM agent_runs) WHERE id = ?1",
        )
        .map_err(|error| error.to_string())?;
    for waiting in waiting {
        requeue
            .execute([waiting])
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn check_parent_depth(db: &Connection, origin: &Origin) -> Result<(), String> {
    let mut current = origin.clone();
    let mut seen = std::collections::BTreeSet::new();
    while let Origin::Child { parent } = current {
        if !seen.insert(parent) || seen.len() > MAX_PARENT_DEPTH {
            return Err(format!(
                "Agents that start agents are {MAX_PARENT_DEPTH} deep here already; do this work yourself, or have the agent that started you start it"
            ));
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

/// An unsent run accepted while every slot was taken, and holding none. Its
/// own record says so, in the words its owner reads, so a daemon that words
/// it otherwise starts it as any queued run. Expects the run's table alias
/// `r`.
pub(in crate::host::model) fn awaits_slot() -> String {
    format!(
        "r.state = 'accepted'
         AND json_extract(r.record, '$.result.diagnostic') IS '{WAITS_FOR_SLOT}'"
    )
}

pub(super) fn run_waits_for_slot(db: &Connection, run: RunId) -> Result<bool, String> {
    db.query_row(
        &format!("SELECT {} FROM agent_runs r WHERE r.id = ?1", awaits_slot()),
        [run.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

struct SlotCount {
    running: usize,
    interrupted: usize,
    your_interrupted: usize,
    yours: usize,
    holders: Vec<Holder>,
}

fn slot_holders_in(
    db: &Connection,
    origin: &Origin,
    slots: usize,
    only_if_full: bool,
) -> Result<Option<SlotCount>, String> {
    let mut query = db
        .prepare_cached(&format!(
            "SELECT r.agent, r.id, r.state, r.origin = ?1
             FROM agent_runs r JOIN agents a ON a.id = r.agent
             WHERE (r.state IN ('accepted', 'running')
                    AND NOT EXISTS(SELECT 1 FROM agent_runs e WHERE e.agent = r.agent
                        AND e.rowid < r.rowid AND e.state IN ('accepted', 'running', 'waiting'))
                    AND NOT ({awaits_slot})
                    AND NOT ({held} AND json_extract(a.origin, '$.Automation') IS NOT NULL)
                    AND NOT (r.state = 'accepted' AND {newer})
                    AND NOT EXISTS(SELECT 1 FROM agent_runs r WHERE r.agent = a.id
                        AND {UNACKNOWLEDGED_INTERRUPTION}))
                OR ({UNACKNOWLEDGED_INTERRUPTION}
                    AND EXISTS(SELECT 1 FROM live_agents WHERE id=r.agent))
             ORDER BY r.rowid",
            awaits_slot = awaits_slot(),
            held = limits::HELD,
            newer = holds::WAITS_FOR_NEWER,
        ))
        .map_err(|error| error.to_string())?;
    let rows = query
        .query_map([encode(origin)?], |row| {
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
    if only_if_full && rows.len() < slots {
        return Ok(None);
    }
    let mut running = 0;
    let mut interrupted = 0;
    let mut your_interrupted = 0;
    let mut holders = Vec::new();
    for (agent, run, state, mine) in rows {
        let holder = Holder {
            agent: agent.parse().map_err(|_| "corrupt agent ID".to_owned())?,
            run: run.parse().map_err(|_| "corrupt run ID".to_owned())?,
            state: State::from_key(&state).ok_or_else(|| format!("corrupt run state {state}"))?,
        };
        if holder.state == State::Interrupted
            && interrupted_process_gone(db, holder.agent, holder.run)?
        {
            continue;
        }
        running += 1;
        if holder.state == State::Interrupted {
            interrupted += 1;
            if mine {
                your_interrupted += 1;
            }
        }
        if mine {
            holders.push(holder);
        }
    }
    if only_if_full && running < slots {
        return Ok(None);
    }
    let yours = holders.len();
    Ok(Some(SlotCount {
        running,
        interrupted,
        your_interrupted,
        yours,
        holders,
    }))
}

/// How many agent slots are currently held across the daemon, and how many of
/// those are unacknowledged interrupted runs.
pub(in crate::host::model) fn slot_occupancy_in(
    db: &Connection,
    origin: &Origin,
    slots: usize,
) -> Result<SlotOccupancy, String> {
    let count = slot_holders_in(db, origin, slots, false)?.unwrap_or(SlotCount {
        running: 0,
        interrupted: 0,
        your_interrupted: 0,
        yours: 0,
        holders: Vec::new(),
    });
    Ok(SlotOccupancy {
        running: count.running,
        limit: slots,
        interrupted: count.interrupted,
        your_interrupted: count.your_interrupted,
    })
}

/// The refusal of a submission by `origin` that would exceed `slots`, naming
/// the caller's own runs among those that hold them and counting the rest:
/// another caller's agents are not this caller's to wait on or close. A run
/// holds one while it is its agent's head and either starting or running, or
/// while its interruption is unacknowledged, its agent is open, and its
/// process may still run. A run whose provider waits for an answer to a
/// question or a permission prompt holds none: whoever has to answer may need
/// a slot to be reached, and with every slot held by such runs nobody could.
/// Once answered it goes on at once, even past the limit.
/// Runs queued behind a head wait for it and hold nothing. Neither does a
/// head that waits for a slot, nor an automation's run that waits for its
/// account, which may take days, nor one not sent yet that waits for a later
/// version of cagents.
fn concurrency_refusal(
    db: &Connection,
    origin: &Origin,
    slots: usize,
) -> Result<Option<LimitReached>, String> {
    // Other agents' work waits for the answers of such an automation, so it
    // doesn't wait for unrelated runs to finish.
    if let Origin::Automation { id } = origin
        && super::super::automation_prompts::answers_prompts(db, *id)?
    {
        return Ok(None);
    }
    let Some(mut count) = slot_holders_in(db, origin, slots, true)? else {
        return Ok(None);
    };
    count.holders.truncate(concurrency::MAX_NAMED_HOLDERS);
    Ok(Some(LimitReached {
        running: count.running,
        limit: slots,
        yours: count.yours,
        holders: count.holders,
        interrupted: count.interrupted,
    }))
}

/// Whether a new agent's run submitted by `origin` would find every slot taken
/// now. Reads only, for a caller deciding whether to submit again.
pub(in crate::host::model) fn limit_reached(
    db: &Connection,
    origin: &Origin,
    slots: usize,
) -> Result<bool, String> {
    Ok(concurrency_refusal(db, origin, slots)?.is_some())
}

/// How a follow-up is refused when its agent's queue is full.
pub(crate) const QUEUE_FULL: &str = "The agent already has ";
/// How a client's follow-up is refused while messages to its agent wait.
pub(crate) const EARLIER_MESSAGES: &str =
    "Messages sent to this agent earlier have not reached it yet";

/// The most prompts an agent holds while its current run continues.
pub(super) const MAX_QUEUED: usize = 64;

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

fn validate_follow_up(
    db: &Connection,
    origin: &Origin,
    id: AgentId,
    acknowledge_interrupted: Option<RunId>,
) -> Result<Agent, String> {
    let agent = read_agent(db, id)?;
    if &agent.origin != origin {
        return Err(format!(
            "This caller does not own the agent, so it can't prompt it. `cagents send {id} MESSAGE` reaches it while it is open"
        ));
    }
    if !is_live_agent(db, id)? {
        return Err(format!(
            "The agent is closed, so it takes no more prompts. `cagents agent status {id} --full` reads its last result; `cagents agent spawn` starts another"
        ));
    }
    let Some(run) = unacknowledged_interruption(db, id)? else {
        if acknowledge_interrupted.is_some() {
            return Err("This agent has no unacknowledged interrupted run. Check its latest status before sending more work".into());
        }
        return Ok(agent);
    };

    let pending_launch: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_launches WHERE agent = ?1)",
            [id.to_string()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if pending_launch {
        return Err(format!(
            "Run {run} was interrupted without proof of its outcome and left an unresolved provider launch. `cagents agent close {id}` settles that and closes the agent"
        ));
    }
    if acknowledge_interrupted != Some(run) {
        return Err(format!(
            "Run {run} was interrupted without proof of its outcome. `cagents transcript {id}` shows what it did; its owner goes on from there with `cagents agent send {id} PROMPT`"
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
            None,
        )?;
    }
    Ok(())
}

type AcceptanceRow = (String, String, Option<String>);

/// The run `origin` accepted for the caller key an owner run key ends in
/// `tail`: one sent under it from another session of the same lineage, such
/// as a relaunch of the one asking now, or one accepted before runs kept the
/// session that asked, under the key as the caller gave it. Either is the
/// same request, as the caller's key was all that told them apart before.
///
/// A key kept as it came is also what the person's own follow-up is kept
/// under, so an agent of the lineage that reuses a key the person gave finds
/// the person's run, as any two callers of one lineage sharing a key did
/// before. Keys are random unless a caller chooses one, and a different
/// request under a found key is refused, never merged.
fn same_callers_acceptance(
    db: &Connection,
    origin_json: &str,
    tail: &str,
) -> Result<Option<AcceptanceRow>, String> {
    use crate::agent_execution::{OWNER_RUN_KEY, OWNER_RUN_SESSION_LEN, owner_run_tail_of};
    // An owner run key's prefix and session are ASCII, so SQLite's character
    // positions are its byte offsets there.
    let tail_at = OWNER_RUN_KEY.len() + OWNER_RUN_SESSION_LEN + 1;
    // Owner run keys sort together, after the prefix and before the prefix
    // with its last character's successor, so the unique index on (origin,
    // key) reads only the origin's owner runs.
    let prefix_end = format!("{}{}", &OWNER_RUN_KEY[..OWNER_RUN_KEY.len() - 1], ';');
    let found = db
        .query_row(
            &format!(
                "SELECT r.request, r.record, c.interrupted FROM agent_runs r
                 LEFT JOIN agent_run_continuations c ON c.continuation = r.id
                 WHERE r.origin = ?1 AND r.idempotency_key > ?3 AND r.idempotency_key < ?4
                   AND substr(r.idempotency_key, {tail_at}, 1) = ':'
                   AND substr(r.idempotency_key, {}) = ?2
                 ORDER BY r.rowid LIMIT 1",
                tail_at + 1
            ),
            params![origin_json, tail, OWNER_RUN_KEY, prefix_end],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let found = match found {
        Some(found) => Some(found),
        None => db
            .query_row(
                "SELECT r.request, r.record, c.interrupted FROM agent_runs r
                 LEFT JOIN agent_run_continuations c ON c.continuation = r.id
                 WHERE r.origin = ?1 AND r.idempotency_key = ?2",
                params![origin_json, tail],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?,
    };
    if found.is_some() || !tail.starts_with("sha256:") {
        return Ok(found);
    }
    // A key too long to keep beside a session is kept by its digest; one an
    // older daemon kept as it came is found by digesting it. Such keys are
    // rare, and only a lookup that missed every other way reads them.
    let mut query = db
        .prepare_cached(
            "SELECT r.idempotency_key, r.request, r.record, c.interrupted FROM agent_runs r
             LEFT JOIN agent_run_continuations c ON c.continuation = r.id
             WHERE r.origin = ?1 AND length(CAST(r.idempotency_key AS BLOB)) > ?2
               AND substr(r.idempotency_key, 1, ?3) != ?4
             ORDER BY r.rowid",
        )
        .map_err(|error| error.to_string())?;
    let mut rows = query
        .query(params![
            origin_json,
            256 - tail_at,
            OWNER_RUN_KEY.len(),
            OWNER_RUN_KEY
        ])
        .map_err(|error| error.to_string())?;
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let key: String = row.get(0).map_err(|error| error.to_string())?;
        if owner_run_tail_of(&key) == tail {
            return Ok(Some((
                row.get(1).map_err(|error| error.to_string())?,
                row.get(2).map_err(|error| error.to_string())?,
                row.get(3).map_err(|error| error.to_string())?,
            )));
        }
    }
    Ok(None)
}

/// What `origin` submitted as `request` before. A request that names the
/// interrupted run it goes on from must name the one it was accepted for; one
/// that names none was accepted for whichever there was.
fn previous_acceptance(
    db: &Connection,
    origin: &Origin,
    request: &Submit,
    acknowledge_interrupted: Option<RunId>,
) -> Result<Option<Accepted>, String> {
    let origin_json = encode(origin)?;
    let row: Option<AcceptanceRow> = db
        .query_row(
            "SELECT r.request, r.record, c.interrupted FROM agent_runs r
             LEFT JOIN agent_run_continuations c ON c.continuation = r.id
             WHERE r.origin = ?1 AND r.idempotency_key = ?2",
            params![origin_json, request.idempotency_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let row = match (
        row,
        crate::agent_execution::owner_run_tail(&request.idempotency_key),
    ) {
        (None, Some(tail)) => same_callers_acceptance(db, &origin_json, tail)?,
        (row, _) => row,
    };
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
        // A run found under the caller's key as another of its lineage's
        // sessions, or an older daemon, kept it is this request's own.
        stored.idempotency_key.clone_from(&request.idempotency_key);
        let same_run = acknowledge_interrupted
            .is_none_or(|run| interrupted.as_deref() == Some(run.to_string().as_str()));
        if stored != *request || !same_run {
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

/// Whether the view `agent` is placed in still shows its pane.
fn pane_in_placement(db: &Connection, agent: &Agent) -> Result<bool, String> {
    let card = crate::model::CardId::from_uuid(agent.id.as_uuid());
    Ok(views::owner(db, card)?.as_ref() == Some(&agent.placement))
}

/// Whether a follow-up can no longer be shown where `agent` is placed: its
/// channel or worktree view is gone, or its pane left a view whose checkout,
/// where the pane would reopen, is gone.
fn placement_lost(db: &Connection, agent: &Agent) -> Result<bool, String> {
    if super::is_project_agnostic_bot_agent(db, &agent.origin)? {
        return Ok(false);
    }
    let repository = &agent.spec.target.repository;
    match &agent.placement {
        Placement::Channel(channel) => Ok(!channel_open(db, *channel)?),
        Placement::Worktree {
            repository: owner,
            path,
        } => {
            let shown = match path.to_str() {
                Some(path) if owner == repository => {
                    views::store::worktree_exists(db, repository_key(repository)?, path)?
                }
                _ => false,
            };
            Ok(!shown
                || (!pane_in_placement(db, agent)?
                    && require_checkout(owner, path, repository).is_err()))
        }
    }
}

/// A stale window can delete a channel before it sees the reused provider.
/// Rehome the same conversation on the next accepted run, applying the
/// definition's ordinary placement rules and never reviving a deleted ID.
pub(in crate::host::model) fn rehome_automation_agent(
    tx: &Transaction<'_>,
    id: AgentId,
    preferred: Option<ChannelId>,
    spec: &Spec,
    prompt: &str,
) -> Result<bool, AcceptanceError> {
    let mut agent = read_agent(tx, id).map_err(|error| error.to_string())?;
    if !placement_lost(tx, &agent)? {
        return Ok(false);
    }
    let mut destination = spec.clone();
    if let Some(channel) = preferred {
        destination.target.placement = Some(Placement::Channel(channel));
    }
    agent.placement = place_new_agent(tx, &destination, request_title(prompt), None)?;
    tx.execute(
        "UPDATE agents SET record=CASE WHEN json_extract(record,'$.process_end') IS NULL THEN ?2
             ELSE json_set(?2,'$.process_end',json_extract(record,'$.process_end')) END
         WHERE id=?1",
        params![id.to_string(), agent_over_stored(tx, &agent)?],
    )
    .map_err(|error| error.to_string())?;
    Ok(true)
}

/// Whether an open agent of `origin`'s goes by `name`.
fn name_in_use(tx: &Transaction<'_>, origin: &str, name: &str) -> Result<bool, String> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM live_agents WHERE origin=?1 AND json_extract(record, '$.name')=?2)",
        params![origin, name],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// `name`, or the first of `name-2`, `name-3` and so on that no open agent of
/// `origin`'s goes by.
fn unused_name(tx: &Transaction<'_>, origin: &str, name: &str) -> Result<String, String> {
    let mut candidate = name.to_owned();
    let mut next = 2_u32;
    while name_in_use(tx, origin, &candidate)? {
        candidate = format!("{name}-{next}");
        next += 1;
    }
    Ok(candidate)
}

fn place_new_agent(
    tx: &Transaction<'_>,
    spec: &Spec,
    title: Option<String>,
    creator: Option<crate::agent_execution::Lineage>,
) -> Result<Placement, String> {
    let repository = &spec.target.repository;
    let placed = match &spec.target.placement {
        Some(Placement::Worktree {
            repository: owner,
            path,
        }) => worktree_channel(tx, owner, path, repository, creator)?.map(Placement::Channel),
        placement => placement.clone(),
    };
    if let Some(placement) = placed {
        require_placement(tx, &placement, repository)?;
        Ok(placement)
    } else {
        titled_channel(tx, repository, title, spec, creator).map(Placement::Channel)
    }
}

/// A new channel for an agent placed nowhere, named after its work.
fn titled_channel(
    tx: &Transaction<'_>,
    repository: &std::path::Path,
    title: Option<String>,
    spec: &crate::agent_execution::Spec,
    creator: Option<crate::agent_execution::Lineage>,
) -> Result<ChannelId, String> {
    let channel = ChannelId::new();
    let ordinal = take_ordinal(tx, "next_channel_ordinal")?;
    tx.execute(
        "INSERT INTO channels(id, repository, title, ordinal, title_source, creator_lineage) \
         VALUES (?1, ?2, ?3, ?4, 0, ?5)",
        params![
            channel.to_string(),
            repository_key(repository)?,
            title.unwrap_or_else(|| format!("{} agent", spec.provider.label())),
            ordinal,
            creator.map(|lineage| lineage.to_string()),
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
    creator: Option<crate::agent_execution::Lineage>,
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
    worktree_repair::checkout_channel(tx, repository, Some((&checkout, &title)), creator)
        .map(|(channel, _)| Some(channel))
}
