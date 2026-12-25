# Experiments

An experiment puts a feature whose user experience is still being worked out
behind a switch that is off by default. People who want it turn it on under
**Settings → Experimental**. Everyone else keeps today's behaviour until the
experiment is either adopted or dropped.

An experiment is for unsettled UX. It isn't a way to ship unfinished code
paths that would break if turned on, to set a per-user preference (make that
a setting), or to roll a change out gradually.

## Reading an experiment

Experiments are declared once, in `cagents::settings::Experiment`, and stored
in `settings.toml` under `[experiments]`, keyed by the experiment's key. Read
one through the settings you already hold:

```rust
use cagents::settings::Experiment;

if settings.experiment(Experiment::WorkspaceView) {
    // the experimental behaviour
}
```

`AppSettings::experiment` is a map lookup, cheap enough to call while
drawing. Call it at the point that decides behaviour rather than copying it
into a `bool` field at startup: the window's settings change as soon as the
switch is toggled, and other windows pick up the change from the settings
file. An experiment read only at startup has to say so (see
`requires_restart` below).

The UI, the CLI and the daemon all read the same file: the UI through the
window's `AppSettings`, the CLI and the daemon through `settings::load`, as
the daemon already does to check provider CLIs for updates
(`crates/cagents-host/src/host/provider_update.rs`). Don't copy a reader that
parses a single key, such as `work::stale_after_days`: it never sees
`[experiments]`. An experiment needs no protocol of its own.

## Adding an experiment

1. Add a variant to `Experiment` in `src/settings.rs`, and add it to
   `Experiment::ALL` in the order Settings should list it.
2. Fill in its methods:
   - `key`: a stable `snake_case` name written to `settings.toml`. Never
     reuse a retired key for something else: files that still hold it would
     turn the new experiment on.
   - `title`: what the switch says, in the person's terms, such as
     "Worktrees in the sidebar".
   - `description`: one sentence on what changes when it is on. Describe what
     the person sees and does, not the implementation.
   - `requires_restart`: `false` if the change applies as soon as the switch
     is toggled. Prefer this. If it is `true`, Settings adds "Takes effect
     when cagents restarts." to the description.
3. Read it with `settings.experiment(Experiment::YourExperiment)` wherever
   the behaviour forks. Keep the off path exactly as it was.

Nothing else is required. Settings lists every experiment in `ALL` with a
switch, and the settings file keeps the choice. The tests in `src/settings.rs`
check that keys are unique and descriptions are sentences.

An experiment that doesn't yet do what its title says stays out of `ALL`.
Settings then doesn't offer it, and a settings file that turns it on still
does, for whoever is building it. `MultiDeviceWindow` is one.

## Retiring an experiment

When an experiment is settled, retire it in one pull request:

- **Graduating** keeps the behaviour for everyone: delete the variant, its
  `settings.experiment(...)` checks and the code on the off path. If people
  should still be able to choose, add an ordinary setting instead.
- **Dropping** removes the behaviour: delete the variant and the code on the
  on path.

In both cases, leave the key in people's settings files alone. Unknown keys
under `[experiments]` are kept and ignored, so an older or newer build that
still offers the experiment can read it. When the last experiment is
retired, Settings hides the Experimental page by itself.

Don't let experiments pile up. Each one doubles the states a change near it
has to consider, so retire it as soon as the experience is decided.
