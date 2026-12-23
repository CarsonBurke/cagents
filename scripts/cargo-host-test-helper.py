#!/usr/bin/python3
"""Prepare the matched daemon used by HOST unit tests, inside an admitted build.

Stable Cargo supplies CARGO_BIN_EXE_* to integration tests, not library tests,
and only for the tested package's own binaries. The daemon's integration tests
also run the `cagents` command line beside cagentsd. Build both from this
checkout before running even a narrowed selection of those tests.
The gate calls this before its test build; the offload runs it in the slot before
Cargo. Neither a guessed target path nor an older daemon is a valid substitute.
"""
import json
import os
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from cargo_artifacts import CargoArtifactError, CargoArtifacts


HELPER = "CAGENTS_TEST_RETAINED_ACTOR_HELPER"
VALUED = {"-p", "--package", "--bin", "--example", "--test", "--bench", "-F", "--features",
          "-j", "--jobs", "--profile", "--target", "--target-dir", "--manifest-path",
          "--message-format", "--color", "--config", "-Z", "--lockfile-path", "--exclude"}
SELECTION = {"--lib", "--bins", "--bin", "--examples", "--example", "--tests", "--test",
             "--benches", "--bench", "--all-targets", "-p", "--package", "--workspace",
             "--all", "--exclude", "--no-run", "--no-fail-fast", "--message-format"}
FEATURE_OPTIONS = {"--features", "-F", "--all-features"}
# Selected beside a package whose library tests build alone, as scripts/test-lib
# does, with a feature naming the lane whose features Cargo resolves.
TEST_GRAPHS = "cagents-test-graphs"
METADATA = {"--manifest-path", "--config", "--locked", "--offline", "--frozen",
            "--lockfile-path"}


def options(arguments):
    """Keep option/value pairs intact, including attached short options."""
    words = iter(arguments)
    for word in words:
        if word == "--":
            break
        if word.startswith("--") and "=" in word:
            name, value = word.split("=", 1)
            yield name, value, [word]
        elif word in VALUED:
            value = next(words, None)
            yield word, value, [word] + ([value] if value is not None else [])
        elif len(word) > 2 and word[:2] in VALUED:
            yield word[:2], word[2:], [word]
        else:
            yield word, None, [word]


def has_bin(package, name):
    return any(target["name"] == name and "bin" in target["kind"] for target in package.get("targets", []))


def is_selected(metadata, package, parsed):
    """Whether the command selects the package, as Cargo would."""
    requested = [value for name, value, _ in parsed if name in ("-p", "--package")]
    excluded = [value for name, value, _ in parsed if name == "--exclude"]
    name = package["name"]
    matches = lambda spec: spec in (package["id"], name, f"{name}@{package['version']}")
    if any(matches(spec) for spec in excluded):
        return False
    if requested:
        return any(matches(spec) for spec in requested)
    if any(option in ("--workspace", "--all") for option, _, _ in parsed):
        return True
    # Metadata's default members describes the workspace root. A member
    # invoked by --manifest-path or from its directory selects itself.
    manifest = next((value for option, value, _ in parsed if option == "--manifest-path"), None)
    invoked = Path(manifest).resolve() if manifest else next(
        (parent / "Cargo.toml" for parent in [Path.cwd(), *Path.cwd().parents]
         if (parent / "Cargo.toml").is_file()), None)
    if invoked != Path(metadata["workspace_root"]) / "Cargo.toml":
        return invoked == Path(package["manifest_path"])
    return package["id"] in metadata.get("workspace_default_members", [])


def explicit_features(parsed):
    return {feature for name, value, _ in parsed if name in ("--features", "-F") and value
            for feature in value.replace(",", " ").split()}


def test_graph(metadata, parsed, *, omitted_features):
    """What selects the tests' graph for the daemon's build too, so both use
    one copy of the libraries they share."""
    graphs = next((package for package in metadata.get("packages", []) if package["name"] == TEST_GRAPHS), None)
    if graphs is None or not is_selected(metadata, graphs, parsed):
        return []
    selection = ["--package", graphs["id"]]
    if omitted_features:
        for feature in sorted(explicit_features(parsed)):
            if feature.startswith(f"{TEST_GRAPHS}/"):
                selection += ["--features", feature]
    return selection


def enables_host(package, parsed):
    """Whether the command's features select the shared library's `host`."""
    features = explicit_features(parsed)
    if not any(name == "--no-default-features" for name, _, _ in parsed):
        features.add("default")
    if any(name == "--all-features" for name, _, _ in parsed):
        features.update(package.get("features", {}))
    pending = list(features)
    while pending:
        feature = pending.pop()
        feature = feature.removeprefix("cagents/")
        if feature == "host":
            return True
        for enabled in package.get("features", {}).get(feature, []):
            if enabled not in features:
                features.add(enabled)
                pending.append(enabled)
    return False


def selected_host(metadata, parsed):
    """The daemon, shared library and optional CLI whose binaries HOST tests need.

    Only the daemon package's tests run the CLI. The native chat package's
    tests need just the retained daemon. In older checkouts, the shared
    library ran those tests with the host feature."""
    packages = metadata.get("packages", [])
    daemon = next((package for package in packages if has_bin(package, "cagentsd")), None)
    library = next((package for package in packages if package["name"] == "cagents"), None)
    if daemon is None:
        return None
    if daemon["name"] != "cagents" and is_selected(metadata, daemon, parsed):
        cli = next((package for package in packages if has_bin(package, "cagents")), None)
        return daemon, library, cli, True
    native_chat = next((package for package in packages if package["name"] == "cagents-chat-host"), None)
    if native_chat is not None and is_selected(metadata, native_chat, parsed):
        return daemon, library, None, False
    if native_chat is None and library and is_selected(metadata, library, parsed) and enables_host(library, parsed):
        return daemon, library, None, False
    return None


def build_arguments(parsed, *, omit_features=False):
    excluded = SELECTION | FEATURE_OPTIONS if omit_features else SELECTION
    build = [word for name, _, words in parsed
             if name.startswith("-") and name not in excluded for word in words]
    if not any(name in ("--profile", "--release", "-r") for name, _, _ in parsed):
        build += ["--profile", "test"]
    return build


def cli_identity(parsed, daemon, cli):
    """Translate product identity flags without bringing the host graph along."""
    supported = {"full", "development"} & set(cli.get("features", {}))
    if any(name == "--all-features" for name, _, _ in parsed):
        return sorted(supported)
    owners = {"", "cagents", daemon["name"], cli["name"]}
    requested = set()
    for spec in explicit_features(parsed):
        owner, _, feature = spec.rpartition("/")
        if owner in owners:
            requested.add(feature)
    if "default" in requested:
        requested.add("full")
    return sorted(requested & supported)


def prepare(cargo, arguments):
    if os.environ.get(HELPER) or not arguments:
        return None
    toolchain = []
    if arguments[0].startswith("+"):
        toolchain, arguments = arguments[:1], arguments[1:]
    if not arguments or arguments[0] not in ("test", "t"):
        return None
    parsed = list(options(arguments[1:]))
    if any(name in ("--doc", "--no-run", "--help", "-h") for name, _, _ in parsed):
        return None
    metadata_args = [word for name, _, words in parsed if name in METADATA for word in words]
    described = subprocess.run([cargo, *toolchain, "metadata", "--format-version", "1",
                                "--no-deps", *metadata_args], stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, close_fds=False)
    if described.returncode:
        return None  # Cargo itself diagnoses an invalid original command.
    try:
        metadata = json.loads(described.stdout)
        selected = selected_host(metadata, parsed)
    except (ValueError, KeyError, TypeError):
        return None
    if selected is None:
        return None
    daemon, library, cli, tests_daemon = selected
    legacy_cli = cli is not None and cli["name"] == "cagents"
    # The daemon's dependency already selects `host` when only the shared
    # library's tests are running. The library's flags may not name features
    # the daemon package itself supports.
    omit_features = not tests_daemon and daemon != library
    build = build_arguments(parsed, omit_features=omit_features)
    graph = test_graph(metadata, parsed, omitted_features=omit_features)
    # A caller that reads the tests' messages as JSON, such as scripts/cargo-lane,
    # judges the warnings of what the tests compile. Forward only errors and
    # other diagnostics from the side builds to that caller.
    formats = ",".join(value or "" for name, value, _ in parsed if name == "--message-format")
    errors_only = any(part.strip().startswith("json") for part in formats.split(","))
    command = [cargo, *toolchain, "build"]
    selection = ["--package", daemon["id"]]
    if graph:
        # It names every feature the tests give the daemon's dependencies.
        selection += graph
    elif tests_daemon and library:
        selection += ["--package", library["id"]]
        if "test-support" in library.get("features", {}):
            # The daemon's tests enable this on their copy of the shared
            # library, so the retained helper needs those same paths.
            build += ["--features", "cagents/test-support"]
        # Likewise on the daemon's own crates, such as its native chat.
        parts = {dependency["name"] for dependency in daemon.get("dependencies", []) if dependency.get("path")}
        for package in metadata.get("packages", []):
            if package["name"] in parts and package is not library and "test-support" in package.get("features", {}):
                build += ["--features", f"{package['name']}/test-support"]
        # Forward unconditional dev-dependency features on the daemon's normal
        # external dependencies (such as tokio/test-util) using weak dependency
        # syntax (?/) so Cargo reuses the compiled library graph for
        # `cargo test --no-run` instead of rebuilding cagents and every host
        # crate a second time, without force-enabling an optional dependency of
        # the same name on the shared library.
        normal_deps = {
            dependency.get("rename") or dependency["name"]
            for dependency in daemon.get("dependencies", [])
            if dependency.get("kind") in (None, "normal")
            and not dependency.get("path")
            and not dependency.get("optional")
            and not dependency.get("target")
        }
        dev_features = sorted({
            f"{dependency.get('rename') or dependency['name']}?/{feature}"
            for dependency in daemon.get("dependencies", [])
            if dependency.get("kind") == "dev"
            and not dependency.get("target")
            and not dependency.get("path")
            and (dependency.get("rename") or dependency["name"]) in normal_deps
            for feature in dependency.get("features", [])
        })
        for feature in dev_features:
            build += ["--features", feature]
    selection += ["--bin", "cagentsd"]
    if legacy_cli:
        selection += ["--bin", "cagents"]
    built = "cagentsd and its cagents" if cli else "cagentsd"
    print(f"cargo-gate: building the matched {built} helper for HOST tests", file=sys.stderr)
    daemon_path = build_products([*command, *build, *selection], errors_only).executable("cagentsd")
    if cli is not None and not legacy_cli:
        cli_build = build_arguments(parsed, omit_features=True)
        identity = cli_identity(parsed, daemon, cli)
        if identity:
            cli_build += ["--features", ",".join(identity)]
        cli_path = build_products(
            [*command, *cli_build, "--package", cli["id"], "--bin", "cagents"], errors_only
        ).executable("cagents")
        if cli_path != daemon_path.with_name("cagents" + daemon_path.suffix):
            raise CargoArtifactError(f"Cargo reported {cli_path} outside the matched cagentsd layout: {daemon_path}")
    return str(daemon_path)


def build_products(command, errors_only):
    command = [*command, "--message-format=" + ("json" if errors_only else "json-render-diagnostics")]
    artifacts = CargoArtifacts()
    # Cargo keeps the jobserver descriptors MAKEFLAGS names.
    with subprocess.Popen(command, stdout=subprocess.PIPE, text=True, close_fds=False) as child:
        for line in child.stdout:
            message = artifacts.read(line, diagnostics=None if errors_only else sys.stderr)
            if not errors_only:
                continue
            if message is None:
                sys.stderr.write(line)
                continue
            diagnostic = message.get("message") if message.get("reason") == "compiler-message" else None
            if isinstance(diagnostic, dict) and diagnostic.get("level") != "warning":
                rendered = diagnostic.get("rendered")
                sys.stderr.write(rendered if isinstance(rendered, str) and rendered
                                 else f"{diagnostic.get('message', '')}\n")
        status = child.wait()
    if status:
        raise SystemExit(status if status > 0 else 128 - status)
    return artifacts


def main():
    arguments = sys.argv[1:]
    if not arguments:
        raise SystemExit("usage: cargo-host-test-helper.py CARGO COMMAND...")
    cargo, arguments = arguments[0], arguments[1:]
    helper = prepare(cargo, arguments)
    if helper:
        print(helper)


if __name__ == "__main__":
    try:
        main()
    except (OSError, CargoArtifactError) as error:
        raise SystemExit(f"cargo-gate: could not prepare the HOST test helper: {error}")
