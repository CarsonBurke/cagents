"""Single declarative loader for build, check, test, and isolation lanes.

`mise.toml`'s `[vars]` table is the repository's canonical source of truth for
each Cargo lane's package and feature selection. This module parses those
selections once and derives the check and test lane definitions consumed by
`scripts/main-build-sentinel`, `scripts/check-lane-isolation`, and tests so
workspace package lists never have to be duplicated across multiple scripts.
"""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
import shlex
import tomllib

OPT_IN = "_opt_in"
DAEMON_EXCLUDED_PACKAGES: frozenset[str] = frozenset({"ghostty-vt", "ghostty-vt-sys"})
APP_EXCLUDED_PACKAGES: frozenset[str] = frozenset(
    {
        "cagents",
        "cagents-os",
        "cagents-ids",
        "cagents-repository",
        "cagents-window-store",
    }
)


@dataclass(frozen=True)
class LaneSelection:
    """Parsed Cargo selection from one `[vars]` entry in `mise.toml`."""

    name: str
    packages: tuple[str, ...]
    features: tuple[str, ...]
    no_default_features: bool
    locked: bool
    raw_args: tuple[str, ...]

    def cargo_package_args(
        self,
        *,
        exclude: frozenset[str] = frozenset(),
        include_no_default_features: bool = False,
        extra_features: tuple[str, ...] = (),
        features_override: tuple[str, ...] | None = None,
    ) -> list[str]:
        """Formats `-p ...` and `--features ...` arguments for Cargo."""
        args: list[str] = []
        if include_no_default_features and self.no_default_features:
            args.append("--no-default-features")
        for package in self.packages:
            if package not in exclude:
                args.extend(["-p", package])
        selected_features = (
            list(features_override)
            if features_override is not None
            else [*self.features, *extra_features]
        )
        if selected_features:
            args.extend(["--features", ",".join(selected_features)])
        return args


def parse_lane(name: str, raw: str) -> LaneSelection:
    """Parses one shell-style Cargo lane string from `mise.toml [vars]`."""
    tokens = tuple(shlex.split(raw))
    packages: list[str] = []
    features: list[str] = []
    no_default_features = False
    locked = False
    index = 0
    while index < len(tokens):
        token = tokens[index]
        if token in {"-p", "--package"} and index + 1 < len(tokens):
            packages.append(tokens[index + 1])
            index += 2
        elif token == "--features" and index + 1 < len(tokens):
            features.extend(
                feature for feature in tokens[index + 1].split(",") if feature
            )
            index += 2
        elif token == "--no-default-features":
            no_default_features = True
            index += 1
        elif token == "--locked":
            locked = True
            index += 1
        else:
            index += 1
    return LaneSelection(
        name=name,
        packages=tuple(packages),
        features=tuple(features),
        no_default_features=no_default_features,
        locked=locked,
        raw_args=tokens,
    )


def load_lanes(root: Path) -> dict[str, LaneSelection]:
    """Loads every lane defined in `<root>/mise.toml`'s `[vars]` table."""
    config = tomllib.loads((root / "mise.toml").read_text())
    variables: dict[str, str] = config["vars"]
    return {name: parse_lane(name, value) for name, value in variables.items() if not name.endswith(OPT_IN)}


def opt_in_features(root: Path) -> dict[str, tuple[str, ...]]:
    """The features each lane's `--all-targets` adds for test code that
    ordinary builds leave out, from its `<lane>_opt_in` entry."""
    variables = tomllib.loads((root / "mise.toml").read_text())["vars"]
    return {name.removesuffix(OPT_IN): tuple(value.split(",")) for name, value in variables.items()
            if name.endswith(OPT_IN)}


def workspace_package_manifests(root: Path) -> dict[str, Path]:
    """Maps each workspace package name in `<root>/Cargo.toml` to its manifest path."""
    root_manifest = root / "Cargo.toml"
    workspace = tomllib.loads(root_manifest.read_text())["workspace"]
    manifests: dict[str, Path] = {}
    for member in workspace["members"]:
        manifest = (root / member / "Cargo.toml").resolve()
        package = tomllib.loads(manifest.read_text())["package"]["name"]
        manifests[package] = manifest
    return manifests


def lane_arguments(root: Path, required: tuple[str, ...] | set[str] | list[str]) -> dict[str, list[str]]:
    """Returns tokenized Cargo arguments for each required lane in `mise.toml`."""
    lanes = load_lanes(root)
    missing = set(required) - set(lanes)
    if missing:
        raise KeyError(f"mise.toml has no lane {', '.join(sorted(missing))}")
    return {name: list(lanes[name].raw_args) for name in required}


def sentinel_check_lanes(root: Path) -> dict[str, list[str]]:
    """Derives `scripts/main-build-sentinel`'s `LANES` table from `mise.toml`."""
    lanes = load_lanes(root)
    return {
        "cli": lanes["cli"].cargo_package_args(),
        "host": lanes["host"].cargo_package_args(),
        "daemon": lanes["host"].cargo_package_args(exclude=DAEMON_EXCLUDED_PACKAGES),
        "ui": ["-p", "cagents", "--features", "ui"],
        "app": lanes["ui"].cargo_package_args(
            exclude=APP_EXCLUDED_PACKAGES,
            features_override=(),
        ),
        "dictate": lanes["dictate"].cargo_package_args(),
        "cef": lanes["cef"].cargo_package_args(),
        "editor": lanes["editor"].cargo_package_args(),
        "transcript": lanes["transcript"].cargo_package_args(),
    }


def sentinel_test_lanes(root: Path) -> dict[str, list[str]]:
    """Derives `scripts/main-build-sentinel`'s `TEST_LANES` table from `mise.toml`."""
    lanes = load_lanes(root)
    return {
        "cli": lanes["cli"].cargo_package_args(include_no_default_features=True),
        "host": lanes["host"].cargo_package_args(include_no_default_features=True),
        "ui": lanes["ui"].cargo_package_args(
            include_no_default_features=True,
            extra_features=("cagents-ui/browser-protocol-fixture",),
        ),
        "editor": lanes["editor"].cargo_package_args(include_no_default_features=True),
        "dictate": lanes["dictate"].cargo_package_args(include_no_default_features=True),
        "cef": lanes["cef"].cargo_package_args(include_no_default_features=True),
    }
