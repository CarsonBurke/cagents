# Notify 9 for COSMIC configuration

This is the `cosmic-config` package from
[libcosmic at caec74c](https://github.com/pop-os/libcosmic/tree/caec74c2559924443f12fc6faf97a5bcefe6271d/cosmic-config).
The manifest expands upstream workspace dependencies and pins sibling
packages to that same revision. The crate root carries the checkout identity
hook used by vendored crates that share a Cargo target across worktrees.

The package uses Notify 9 so that libcosmic and cosmic-theme share the
workspace's Notify version. Notify 9 keeps the watcher API and the default
event mask used here. The `cosmic_config_watch` integration test in Ceditor
checks that an atomic config write still reports the changed key.

Remove this patch when the pinned libcosmic revision's
`cosmic-config` accepts Notify 9.
