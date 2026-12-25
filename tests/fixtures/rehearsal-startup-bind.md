This Linux fixture models a transient address-in-use failure at the selected
candidate daemon's serving-socket bind. It hooks only libc `bind`; every other
bind calls the real function. The updater reports that the replacement
background service did not confirm startup, and must restore and verify the
original service and workload.

`scripts/rehearse_update_retry.py` compiles the shim with the private root and
candidate executable fixed into it. Before binding or logging, its shared C
guard resolves that root and the log directory and requires an ancestor holding
`.cagents-fixture-root`; an environment HOME cannot provide a fallback.
`scripts/rehearse-update` loads it only from
that marked root's `.fixture` directory into its private environment, and only
once the workload is seeded and recorded: until then it lies there under another
name. The armed
sentinel blocks only that exact candidate executable and serving socket. The
retry orchestrator removes it only after real rollback, census verification,
provider activity and run-preservation checks pass. Decisions, including the old
daemon's pass-through bind, are logged with PID and executable.

The installed archive and executables remain unchanged across attempts. The
existing `--fail-new-daemon` archive wrapper remains a separate persistent fault.
Run native retries from a genuine shell on fw16; compilation of the C shim and
native execution belong there. Python-only tests can run elsewhere.

Both suites run in CI as part of the `update rehearsal` script-contract job.
Run the pure contracts with `/usr/bin/python3 -I -B tests/rehearse_update_retry.py`.
`/usr/bin/python3 -I -B tests/rehearse_update_retry_bind.py` compiles the shim in a
private temporary root and preloads it into a copied Python executable. It proves
repeated armed refusal, source and unrelated-socket pass-through, disarmed success
and byte stability. It needs only a C compiler, and it skips without `cc`. This C
check does not qualify the installed app.

For each native retry, use a new root and run the standalone orchestrator from
the frozen checkout. OLD and NEW are directories holding a release archive, its
`SHA256SUMS` and its `install.sh`. NEW must report a failed start in the words
above and its installer must support `--select`; 0.2.19 and earlier do not
qualify for `startup`:

```sh
python3 -B scripts/rehearse_update_retry.py \
  --root /var/tmp/cr/uff-retry-startup --mode startup \
  --old-dir "$old_dir" --old-version "$old_version" \
  --old-installer "$old_dir/install.sh" \
  --new-dir "$new_dir" --new-version "$new_version" \
  --new-installer "$new_dir/install.sh"
```

`--ceditor BIN_DIR` also opens an editor window. Each run holds one native slot
for at most 1200 seconds, the desktop's own limit. Before it asks for one, it
builds the shim, installs OLD, stages NEW, and checks that OLD keeps running,
that NEW's installer can select the staged version, and that NEW's recovery
inspection and diagnostics answer as the later checks expect.

For cancellation followed by consent, change only the root to
`/var/tmp/cr/uff-retry-cancel` and mode to `cancel`. Defaults seed four fake chats,
two ordinary terminals (one with a long-lived child), and one managed console.
`--no-console` is available only for explicitly recorded compatibility limits.
No real provider is used. Both attempts run the staged build's
`cagents daemon upgrade`, as the stage-only installer says to. A cancelled update
leaves the staged version selected, so the second attempt follows directly. A
failed one selects OLD again, so the orchestrator first selects NEW with
`install.sh --select VERSION --stage-only`. Both attempts retain raw pre-answer
confirmations, controlling-PTY transcripts, job/census/recovery files and native
observations under `retry/` and `records/`. A failure preserves the root; cleanup
stops the private processes but does not remove the evidence. Inspect
`retry-result.json`; an unqualified first restoration never releases the fault.

Claude launches and prompts, Codex thread starts, and Codex turn starts must stay
unchanged. Codex listener launches and `thread/resume` are diagnostic: a compatible
listener may attach to a thread already recorded before the update, once per
thread per listener. The shared comparison separately forbids reattaching a
receipt-accounted paused Codex chat or its recorded child. Missing original
native-thread or listener bindings for paused Codex history fail validation.
