"""What each package's build reaches, read from manifests and Cargo.lock.

Cargo is not asked: these answer for any commit or tree in the repository
without checking it out, and on a host without Cargo or its registry.
`tests/test_plan.py` holds the answers to `cargo tree`'s on a small workspace.
"""
import os
import posixpath
import re
import subprocess
import tomllib

# Variables that would point git at another repository than the one asked for.
GIT_LOCATION = ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX")
DEPENDENCY_KINDS = ("dependencies", "dev-dependencies", "build-dependencies")
# The build host's target, for `[target.'cfg(...)'.dependencies]`.
TARGET_CFG = {"unix": True, "windows": False, "target_os": "linux", "target_family": "unix",
              "target_arch": "x86_64", "target_env": "gnu", "target_vendor": "unknown",
              "target_pointer_width": "64", "target_endian": "little", "debug_assertions": True}


class GitError(subprocess.SubprocessError):
    """A git command failed; the message is its own."""


def git(root, *args, text=True, input=None):
    env = {name: value for name, value in os.environ.items() if name not in GIT_LOCATION}
    result = subprocess.run(["git", "-C", str(root), *args], capture_output=True, text=text, env=env, input=input)
    if result.returncode:
        error = result.stderr if text else result.stderr.decode(errors="replace")
        raise GitError(f"git {' '.join(args)} failed: {error.strip()}")
    return result


def cfg_applies(target):
    """Whether a `[target.X]` table applies on the build host; unknown is yes."""
    if not target.startswith("cfg(") or not target.endswith(")"):
        return "linux" in target
    tokens = re.findall(r'"[^"]*"|[A-Za-z_][\w]*|[(),=]', target[4:-1])
    position = 0

    def take():
        nonlocal position
        position += 1
        return tokens[position - 1] if position <= len(tokens) else ""

    def predicate():
        """True, False, or None for a predicate this table does not know."""
        name = take()
        if position < len(tokens) and tokens[position] == "(":
            take()
            values = []
            while position < len(tokens) and tokens[position] != ")":
                values.append(predicate())
                if position < len(tokens) and tokens[position] == ",":
                    take()
            take()
            if name == "not":
                return None if values[0] is None else not values[0]
            if name == "all":
                return False if False in values else None if None in values else True
            return True if True in values else None if None in values else False
        if position < len(tokens) and tokens[position] == "=":
            take()
            value = take().strip('"')
            return TARGET_CFG[name] == value if name in TARGET_CFG else None
        return TARGET_CFG.get(name)

    return predicate() is not False


def tree_files(root, head, paths):
    """{path: text} for PATHS at HEAD, in one `git cat-file`."""
    batch = git(root, "cat-file", "--batch", text=False,
                input="".join(f"{head}:{path}\n" for path in paths).encode()).stdout
    files = {}
    for path in paths:
        header, _, batch = batch.partition(b"\n")
        if header.endswith(b" missing"):
            continue
        size = int(header.split()[2])
        files[path], batch = batch[:size].decode(errors="replace"), batch[size + 1:]
    return files


def targets(manifest, directory):
    """[(kind, name, path)] of the targets MANIFEST declares, with the path from
    the repository's root, or None for one that Cargo finds by its name."""
    build = manifest["package"].get("build")
    declared = [("build", {"path": build})] if isinstance(build, str) else []
    if isinstance(manifest.get("lib"), dict):
        declared.append(("lib", manifest["lib"]))
    for kind in ("bin", "test", "example", "bench"):
        declared += [(kind, entry) for entry in manifest.get(kind, []) if isinstance(entry, dict)]
    return [(kind, entry.get("name"),
             posixpath.normpath(posixpath.join(directory, entry["path"])) if "path" in entry else None)
            for kind, entry in declared]


def workspace(root, head):
    """The packages whose manifests are in the tree at HEAD, and its Cargo.lock."""
    paths = [path for path in git(root, "ls-tree", "-r", "-z", "--name-only", head).stdout.split("\0")
             if path == "Cargo.toml" or path.endswith("/Cargo.toml")]
    files = tree_files(root, head, [*paths, "Cargo.lock"])
    manifests = {}
    for path in paths:
        try:
            manifests[path] = tomllib.loads(files[path])
        except (KeyError, tomllib.TOMLDecodeError):
            continue
    # `name = { workspace = true }` takes its source, rename and defaults from here.
    inherited = manifests.get("Cargo.toml", {}).get("workspace", {}).get("dependencies", {})
    packages = {}
    for path, manifest in manifests.items():
        if not isinstance(manifest.get("package", {}).get("name"), str):
            continue
        tables = [("", manifest), *((target, table) for target, table in manifest.get("target", {}).items()
                                    if isinstance(table, dict))]
        dependencies = []
        for target, table in tables:
            if target and not cfg_applies(target):
                continue
            for kind in DEPENDENCY_KINDS:
                for key, spec in table.get(kind, {}).items():
                    spec = spec if isinstance(spec, dict) else {}
                    default = spec.get("default-features", spec.get("default_features"))
                    base = {}
                    if spec.get("workspace") is True:
                        base = inherited.get(key, {})
                        base = base if isinstance(base, dict) else {}
                        # As Cargo: the member can turn defaults on, not off.
                        inherited_default = base.get("default-features", base.get("default_features", True))
                        default = inherited_default or default is True
                    dependencies.append({
                        "key": key, "kind": kind, "package": spec.get("package", base.get("package", key)),
                        "optional": spec.get("optional", False) is True,
                        "default": default is not False,
                        "features": [*base.get("features", []), *spec.get("features", [])]})
        directory = path.removesuffix("Cargo.toml").rstrip("/")
        packages[manifest["package"]["name"]] = {
            "directory": directory, "targets": targets(manifest, directory),
            "features": manifest.get("features", {}), "dependencies": dependencies}
    try:
        lock = tomllib.loads(files["Cargo.lock"]).get("package", [])
    except (KeyError, tomllib.TOMLDecodeError):
        lock = []
    return packages, lock


def lane_features(packages, selection):
    """What `cargo test --all-targets SELECTION` enables in the workspace and
    vendored path packages: ({package: features}, {(package, dependency)} for
    the registry and Git packages they depend on directly)."""
    selected = [value for flag, value in zip(selection, selection[1:]) if flag == "-p"]
    requested = [value for flag, value in zip(selection, selection[1:]) if flag == "--features"]
    active = {}  # package: enabled features
    enabled = {}  # package: enabled optional dependency keys
    external = set()  # (package, dependency) for dependencies outside the tree's manifests

    def request(name, features):
        before = active.get(name)
        active.setdefault(name, set()).update(features)
        return before is None or not set(features) <= before

    for name in selected:
        features = {feature.split("/", 1)[1] if "/" in feature else feature
                    for value in requested for feature in value.replace(",", " ").split()
                    if "/" not in feature or feature.split("/", 1)[0] == name}
        request(name, features | (set() if "--no-default-features" in selection else {"default"}))
    # `--features cagents/ui` also reaches a dependency that is not selected.
    asked = {}
    for value in requested:
        for feature in value.replace(",", " ").split():
            if "/" in feature and feature.split("/", 1)[0] not in selected:
                name, wanted = feature.split("/", 1)
                asked.setdefault(name, set()).add(wanted)
    changed = True
    while changed:
        changed = False
        for name in list(active):
            package = packages.get(name)
            if package is None:
                continue
            changed |= request(name, asked.get(name, set()))
            keys = {dependency["key"]: dependency for dependency in package["dependencies"]}
            optional = {key for key, dependency in keys.items() if dependency["optional"]}
            on = enabled.setdefault(name, set())
            # Features within the package, then what they ask of dependencies.
            asks, pending, seen = [], list(active[name]), set()
            while pending:
                feature = pending.pop()
                if feature in seen:
                    continue
                seen.add(feature)
                if feature in package["features"]:
                    for entry in package["features"][feature]:
                        if entry.startswith("dep:"):
                            on.add(entry[4:])
                        elif "/" in entry:
                            key, _, wanted = entry.partition("/")
                            if not key.endswith("?"):
                                on.add(key)
                            asks.append((key.rstrip("?"), wanted))
                        else:
                            pending.append(entry)
                elif feature in optional:
                    on.add(feature)
            changed |= request(name, seen)
            for dependency in package["dependencies"]:
                if dependency["kind"] == "dev-dependencies" and name not in selected:
                    continue
                if dependency["optional"] and dependency["key"] not in on:
                    continue
                features = {*dependency["features"], *(wanted for key, wanted in asks
                                                       if key == dependency["key"])}
                if dependency["default"]:
                    features.add("default")
                if dependency["package"] in packages:
                    changed |= request(dependency["package"], features)
                else:
                    external.add((name, dependency["package"]))
    return active, external


def lane_reach(packages, lock, selection):
    """Every package a lane's `cargo test --all-targets SELECTION` builds.

    Workspace and vendored path packages are resolved with the lane's features,
    so an optional dependency counts only when a feature enables it. Below the
    first registry or Git package, Cargo.lock's resolved graph is followed
    whole, which reaches vendored crates patched in under a registry crate."""
    active, external = lane_features(packages, selection)
    reached = set(active)
    if not lock:
        return reached
    by_name = {}
    for entry in lock:
        by_name.setdefault(entry["name"], []).append(entry)

    def resolve(reference):
        name, *rest = reference.split()
        matches = by_name.get(name, [])
        return [entry for entry in matches if not rest or entry.get("version") == rest[0]] or matches

    pending = []
    for owner, name in external:
        for entry in by_name.get(owner, []):
            if "source" not in entry:
                pending += [target for reference in entry.get("dependencies", [])
                            if reference.split()[0] == name for target in resolve(reference)]
    seen = set()
    while pending:
        entry = pending.pop()
        identity = (entry["name"], entry.get("version"), entry.get("source"))
        if identity in seen:
            continue
        seen.add(identity)
        if "source" not in entry:
            reached.add(entry["name"])
        for reference in entry.get("dependencies", []):
            pending += resolve(reference)
    return reached
