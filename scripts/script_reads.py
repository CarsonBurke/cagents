"""Which files under scripts/ the repository's Rust reads or runs.

A build script or a test names a script by its path, as the whole of a string
literal: `include_str!("../../scripts/fixture_home.py")` or
`root.join("scripts/cef-dist")`. A path within a sentence, as in a message that
tells a person what to run, is not a read. A script named so brings the modules
it imports and, from a shell script, the scripts it names.

A path put together some other way is not seen, and belongs in OTHERS. So that
none goes unnoticed, scripts/rust-ci builds and tests each lane in a checkout
without the scripts this does not find it using, and tests/script_reads.py
refuses a path in Rust it cannot place.
"""
import ast
import collections
import os
from pathlib import PurePosixPath
import re
import subprocess

# What runs every lane's build and tests, on any machine. scripts/cargo-gate and
# what it uses are not here: how they behave is theirs to test, not a lane's.
LANE_SCRIPTS = {"scripts/cargo-lane", "scripts/cargo_tests.py", "scripts/cargo_warnings.py",
                "scripts/lane_manifest.py"}
# Scripts used on behalf of Rust that does not name them, by that source.
OTHERS = {
    "scripts/cargo-host-test-helper.py": {"crates/cagents-host/tests/support/cli.rs"},
    "scripts/sherpa-onnx-libs": {"crates/cagents-dictate/build.rs"},
}
LITERAL = re.compile(r'"(?:[\w./-]*/)?(scripts/[\w./-]*[\w-])"')
FIXTURE_IMPORT = re.compile(r"\s*(?:from\s+([\w.]+)|import\s+(.+))")
SHELL_PATH = re.compile(r"(?:^|[\s\"'}/])(scripts/[\w./-]*[\w-])")


def git(root, *arguments, statuses=(0,)):
    result = subprocess.run(["git", "-C", str(root), *arguments], capture_output=True, text=True, errors="replace")
    if result.returncode not in statuses:
        raise subprocess.CalledProcessError(result.returncode, result.args, result.stdout, result.stderr)
    return result.stdout


def imports(path, text):
    """The files the Python script at PATH may import from scripts/."""
    try:
        tree = ast.parse(text)
    except (SyntaxError, ValueError):
        return set()
    found = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            modules = [("scripts", alias.name) for alias in node.names]
        elif isinstance(node, ast.ImportFrom):
            # An absolute import is of a module beside the entry point, in scripts/.
            parents = PurePosixPath(path).parents
            base = str(parents[min(node.level, len(parents)) - 1]) if node.level else "scripts"
            prefix = f"{node.module}." if node.module else ""
            modules = [(base, prefix + alias.name) for alias in node.names]
            modules += [(base, node.module)] if node.module else []
        else:
            continue
        for base, module in modules:
            name = f"{base}/{module.replace('.', '/')}"
            found |= {f"{name}.py", f"{name}/__init__.py"}
    return found


def uses(path, text):
    """The scripts the one at PATH loads or, from the shell, runs."""
    first = text.partition("\n")[0]
    if path.endswith(".sh") or re.match(r"#!.*\b(?:ba|da)?sh\b", first):
        code = "\n".join(line for line in text.splitlines() if not line.lstrip().startswith("#"))
        return set(SHELL_PATH.findall(code))
    return imports(path, text) if path.endswith(".py") or first.startswith("#!/usr/bin/python3") else set()


def readers(root, revision):
    """{script: the Rust sources that read it} in the tree at REVISION, with the
    test fixtures that import it, as tests run those. A script that Rust still
    names is here whether or not the tree has it."""
    found = collections.defaultdict(set, {script: set(sources) for script, sources in OTHERS.items()})
    lines = git(root, "grep", "-I", "-z", "-F", "-e", "scripts/", revision, "--", "*.rs", statuses=(0, 1))
    for line in lines.splitlines():
        source, separator, code = line.partition("\0")
        if separator and not code.lstrip().startswith("//"):
            for script in LITERAL.findall(code):
                found[os.path.normpath(script)].add(source.removeprefix(f"{revision}:"))
    present = set(git(root, "ls-tree", "-r", "-z", "--name-only", revision, "--", "scripts/").split("\0"))
    for line in git(root, "grep", "-I", "-z", "-E", "-e", "^[[:space:]]*(from|import)[[:space:]]", revision, "--",
                    "tests/fixtures/*.py", statuses=(0, 1)).splitlines():
        source, _, code = line.partition("\0")
        if module := FIXTURE_IMPORT.match(code):
            for name in (module[1] or module[2]).split(","):
                if name := re.match(r"\s*([\w.]+)", name):
                    found[f"scripts/{name[1].replace('.', '/')}.py"].add(source.removeprefix(f"{revision}:"))
    pending = list(found)
    while pending:
        script = pending.pop()
        if script not in present:
            continue
        text = git(root, "show", f"{revision}:{script}")
        for used in uses(script, text):
            if not found[script] <= found[used]:
                found[used] |= found[script]
                pending.append(used)
    return dict(found)
