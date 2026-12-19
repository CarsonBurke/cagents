"""Shared loader for extensionless Python scripts under `scripts/`.

Scripts such as `scripts/land-pr`, `scripts/gh-test-sentinel`, and many script
contract tests under `tests/` import sibling executables that carry no `.py`
suffix. Centralizing `SourceFileLoader` setup here avoids repeating boilerplate
and ensures each loaded module is registered in `sys.modules` before execution
so `dataclasses`, `typing`, and `pickle` resolve its module cleanly.
"""

from __future__ import annotations

import importlib.machinery
import importlib.util
from pathlib import Path
import sys
from types import ModuleType


def load_script(name: str, path: Path | str, *, register: bool = True) -> ModuleType:
    """Loads a Python module from `path` (with or without `.py` suffix)."""
    script_path = Path(path).resolve()
    loader = importlib.machinery.SourceFileLoader(name, str(script_path))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    if spec is None:
        raise ImportError(f"cannot create module spec for {script_path}")
    module = importlib.util.module_from_spec(spec)
    previous = sys.modules.get(loader.name)
    if register:
        sys.modules[loader.name] = module
    try:
        loader.exec_module(module)
    except BaseException:
        if register:
            if previous is None:
                sys.modules.pop(loader.name, None)
            else:
                sys.modules[loader.name] = previous
        raise
    return module


def load_sibling(
    script_file: Path | str,
    name: str,
    filename: str,
    *,
    register: bool = True,
) -> ModuleType:
    """Loads a sibling script sitting next to `script_file`."""
    return load_script(name, Path(script_file).resolve().parent / filename, register=register)


def load_repo_script(
    root: Path | str,
    rel_path: str,
    name: str | None = None,
    *,
    register: bool = True,
) -> ModuleType:
    """Loads a script located at `<root>/<rel_path>`."""
    target = Path(root).resolve() / rel_path
    module_name = name or target.stem.replace("-", "_")
    return load_script(module_name, target, register=register)
