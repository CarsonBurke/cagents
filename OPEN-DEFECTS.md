# To settle before runs ship

A review reported these. None is verified yet. Each needs a test that shows it
fixed or shows it can't happen, and this file goes away with the last one.

1. A part with several items reports none of them back until all are done.
   (`host/candidates/runs/runner.rs` around 429-443)
2. Every maker is `fresh`, so a conversation that still has its context is
   never reused, and the runner panics on a destination other than a new one.
   (`src/candidates/runs.rs` around 303-314, `runs/runner.rs` around 518)
3. With runs held by a usage limit, `runs/progress.rs` around 58 reports work
   going on, and stopping one that already edited files may report that it
   never started. The account shown after a move stays the old one
   (`runs/runner.rs` around 422).
4. The runs now use the comment store that landed on main (`Comment::given`).
   That merge has not been compiled or tested, and the wire recording
   `candidate.run.v1.json` still has to be made
   (`CAGENTS_RECORD_WIRE_FORMAT=1`).

Two that another reader confirmed in the code:

5. `runs/runner.rs` takes over `conversation.session` after an account move but
   never `conversation.account`. `agent.spec.account` follows a move from #8918
   on, so copy it from there.
6. A run held for a usage limit shows as Working.
   `Registry::agent_run_is_held` (#8921) tells it apart for OutOfUsage.

#8921 conflicts with this branch in `agent_execution.rs` and `model.rs`.
