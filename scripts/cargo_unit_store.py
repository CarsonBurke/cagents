"""Compiled units shared by the build slots of one repository.

Each slot has its own checkout and target directory, so without this every
slot compiles each revision of a crate for itself. The compiler wrapper asks
the store before it runs rustc: when another slot already compiled the same
unit from the same inputs, its outputs are cloned into place and its
diagnostics replayed.

A unit is found in two steps, as rustc says which files it read only once it
has compiled. The first key covers what is known beforehand: the compiler, its
arguments, the crates and native archives it links to by content, and the
package. Under it, each
entry lists the files and environment variables its compile read, with their
digests; an entry matches when all of them still hold.

Outputs may not name the slot that made them. Rustc is told to write a fixed
directory in place of the slot's, and an output that names the slot anyway is
not kept.

Nothing here may fail a build. An error looking up or keeping a unit leaves
the compile as it would be without the store.
"""

import contextlib
import fcntl
import hashlib
import json
import mmap
import os
from pathlib import Path
import re
import shutil
import stat
import time


SETTING = "CAGENTS_UNIT_STORE"
SIZE_SETTING = "CAGENTS_UNIT_STORE_GIB"
DEFAULT_GIB = 40
# Beside that, for crates from outside the repository. Every edit makes new
# units of the repository's own, which in one budget soon push these out,
# though they hardly ever change and all of them are small together.
OUTSIDE_GIB = 10
GIB = 1024 ** 3
# Below this much free space the store keeps a quarter of its size.
PRESSED_FREE_BYTES = 80 * GIB
TRIM_SECONDS = 600
ENTRIES_TRIED = 64
# Raise this when a key covers something else, or when entries kept before can
# no longer be read. That starts a new store.
FORMAT = "v1"
JOURNAL = "unit-store.jsonl"
# An empty file in the entry of a crate from outside the repository.
OUTSIDE = "outside"
JOURNAL_BYTES = 1024 * 1024
# What outputs name instead of the slot's directory.
VIRTUAL = "/cagents-slot"
CHECKOUT_ROOT = "CAGENTS_CHECKOUT_ROOT"
# Rustc doesn't report the variables a procedural macro reads, so key these
# for every unit. Those read through `env!` are in the unit's dep-info.
MACRO_ENVIRONMENT = re.compile(r"CARGO_(?:PKG_\w+|MANIFEST_DIR|MANIFEST_PATH|CRATE_NAME|BIN_NAME)|OUT_DIR"
                               r"|RUSTC_BOOTSTRAP|DEFMT_LOG|STRUM_DEBUG|CLIPPY_CONF_DIR")
DIGEST_ATTRIBUTE = "user.cagents.digest"
ORIGIN_ATTRIBUTE = "user.cagents.origin"
BELOW_ATTRIBUTE = "user.cagents.below"
# In the build directory, where Cargo and the layout reader ignore it. What a
# killed wrapper leaves there goes when the slot is next leased.
STAGING = ".cagents-units"
FICLONE = 0x40049409


class Unsupported(Exception):
    """This unit can't be shared; compile it as usual."""


def digest_of(value):
    return hashlib.blake2b(json.dumps(value, separators=(",", ":")).encode(), digest_size=20).hexdigest()


def file_digest(path):
    with open(path, "rb") as file:
        return hashlib.file_digest(file, lambda: hashlib.blake2b(digest_size=20)).hexdigest()


def artifact_digest(path):
    """The digest of a build output, remembered on the file: a crate near the
    root of the graph links to hundreds of megabytes of them."""
    status = os.stat(path)
    stamp = f"{status.st_ino}:{status.st_size}:{status.st_mtime_ns}:"
    with contextlib.suppress(OSError):
        kept = os.getxattr(path, DIGEST_ATTRIBUTE).decode()
        if kept.startswith(stamp):
            return kept[len(stamp):]
    digest = file_digest(path)
    with contextlib.suppress(OSError):
        os.setxattr(path, DIGEST_ATTRIBUTE, (stamp + digest).encode())
    return digest


def clone(source, destination):
    """Copy a file, sharing its data where the file system can."""
    with open(source, "rb") as read, open(destination, "xb") as write:
        try:
            fcntl.ioctl(write, FICLONE, read.fileno())
        except OSError:
            shutil.copyfileobj(read, write, 1024 * 1024)
        os.fchmod(write.fileno(), stat.S_IMODE(os.fstat(read.fileno()).st_mode))


def names(path, needle):
    with open(path, "rb") as file:
        if not os.fstat(file.fileno()).st_size:
            return False
        with mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as data:
            return needle.search(data) is not None


def parse_dep_info(text):
    """The files and variables a compile read, from rustc's dep-info."""
    files, environment = set(), {}
    for line in text.splitlines():
        if "\\" in line:
            raise Unsupported("escaped dep-info")
        if line.startswith("# env-dep:"):
            name, given, value = line.removeprefix("# env-dep:").partition("=")
            environment[name] = value if given else None
        elif line.endswith(":") and not line.startswith("#"):
            # Rustc also gives every input a rule of its own, without
            # prerequisites, which names it unambiguously.
            files.add(line[:-1])
    if not files:
        raise Unsupported("no inputs")
    return sorted(files), environment


def source_key(arguments, slot, dep_info):
    """What a compile was of, whichever slot ran it: its command, the files it
    read and the variables it used, but not the crates it links to. Two
    compiles of one key repeat each other unless a crate below them changed."""
    named = re.compile(re.escape(str(slot)) + r"(?![\w.-])")
    words, given = [], iter(arguments)
    for word in given:
        value = word
        if word in ("-C", "-L", "--extern"):
            value = next(given, "")
        name = value.removeprefix("-C").removeprefix("--extern=")
        if (word.startswith("-L") or name.startswith(("incremental=", "codegen-units="))
                or word.startswith(("--remap-path-prefix=", "-Zthreads="))):
            continue
        if word.startswith("--extern"):
            value = name.partition("=")[0]
        words.append(named.sub(VIRTUAL, value))
    text = dep_info.read_text()
    files, environment = parse_dep_info(re.sub(re.escape(VIRTUAL) + r"(?![\w.-])", lambda _: str(slot), text))
    return digest_of([words, [[named.sub(VIRTUAL, name), file_digest(name)] for name in files],
                      sorted((name, value and named.sub(VIRTUAL, value)) for name, value in environment.items())])


def package_files(package, workspace):
    """The files a procedural macro might read from a package in the checkout
    without rustc reporting it: manifests, as `proc-macro-crate` does, and
    translations and assets, as `i18n-embed-fl` and `rust-embed` do. Clippy
    looks for its settings in the directories above a package too.

    The workspace's root package holds the whole repository, so there this
    covers `src` alone."""
    for name in ("Cargo.toml", "clippy.toml", ".clippy.toml"):
        yield workspace / name
    root = package / "src" if package == workspace else package
    if package != workspace:
        yield package / "Cargo.toml"
    for directory, folders, files in os.walk(root):
        here = Path(directory)
        folders[:] = sorted(name for name in folders if name not in ("target", "tests", "benches", "examples")
                            and not name.startswith(".") and not (here / name / "Cargo.toml").exists())
        for name in sorted(files):
            if not name.endswith((".rs", ".md")) and here / name != package / "Cargo.toml":
                yield here / name


def archives(names, directories, made):
    """The static libraries rustc copies into a crate, which its dep-info
    leaves out: those named with `-l`, and any that the package's build script
    made, as a `#[link]` attribute can name one without a flag."""
    found = set()
    for value in names:
        kind, given, name = value.rpartition("=")
        name = name.rpartition(":")[2]
        candidates = {path for directory in directories
                      for path in (directory / name, directory / f"lib{name}.a", directory / f"{name}.lib")
                      if path.is_file()}
        if not candidates and given and kind.partition(":")[0] == "static":
            raise Unsupported("links a static library from an unknown place")
        found |= candidates
    if made:
        for directory in directories:
            if directory.is_relative_to(made) and directory.is_dir():
                found.update(path for path in directory.iterdir()
                             if path.suffix in (".a", ".lib") and path.is_file())
    return sorted(found)


def origins(libraries):
    """What every library that would be linked along with these was built from.

    A library may be compiled while those below it are still generating code,
    so each says only which it used, and this follows them once all are done."""
    found, pending = {}, list(libraries)
    while pending:
        path = pending.pop()
        if path.name in found:
            continue
        try:
            key, entry, below = json.loads(os.getxattr(path, ORIGIN_ATTRIBUTE))
        except (OSError, ValueError):
            raise Unsupported("links a crate of unknown origin") from None
        found[path.name] = [key, entry]
        pending += [path.with_name(name) for name in below]
    return sorted(found.items())


class Unit:
    """One rustc command that the store can serve or keep."""

    def __init__(self, arguments, slot, workspace, build):
        self.slot = str(slot)
        self.staging = build / STAGING
        self.workspace = workspace
        self.slot_name = re.compile(re.escape(self.slot) + r"(?![\w.-])")
        self.slot_bytes = re.compile(re.escape(self.slot.encode()) + rb"(?![\w.-])")
        self.virtual_bytes = re.compile(re.escape(VIRTUAL.encode()) + rb"(?![\w.-])")
        self.store = slot.parent / "unit-store" / FORMAT
        self.verify = os.environ.get(SETTING) == "verify"
        self.expected = None
        self.checked = {}
        self.parse(arguments)
        self.key = self.first_key(arguments)
        self.arguments = [*arguments, f"--remap-path-prefix={self.slot}={VIRTUAL}"]
        if CHECKOUT_ROOT in os.environ:
            # Owned crates record the checkout they were built in so that
            # Cargo rebuilds them for another. `finish` puts the real path
            # back in the dep-info, where Cargo looks for it.
            os.environ[CHECKOUT_ROOT] = self.portable(os.environ[CHECKOUT_ROOT])
        self.started = time.time_ns()

    def portable(self, value):
        return self.slot_name.sub(VIRTUAL, value)

    def local(self, value):
        return re.sub(re.escape(VIRTUAL) + r"(?![\w.-])", lambda _: self.slot, value)

    def parse(self, arguments):
        """Split the command into its compiler, outputs, links and the rest."""
        self.compiler, self.externs, self.rest = [], [], []
        self.native, self.search = [], []
        words = iter(arguments)
        options = {"--crate-name": None, "--crate-type": None, "--emit": None, "--out-dir": None}
        extra = None
        for word in words:
            if word.startswith("@"):
                raise Unsupported("argument file")
            if not self.rest and not word.startswith("-") and os.path.isabs(word):
                self.compiler.append(word)
                continue
            name, equal, value = word.partition("=")
            if name in options or name in ("--extern", "-L", "-C", "-l"):
                if not equal or name in ("-L", "-C", "-l"):
                    value = next(words, "")
            elif word.startswith(("-L", "-C", "-l")) and len(word) > 2:
                name, value = word[:2], word[2:]
            else:
                self.rest.append(word)
                continue
            if name == "--extern":
                self.externs.append(value)
            elif name in options:
                if options[name] is not None:
                    raise Unsupported(f"repeated {name}")
                options[name] = value
            elif name == "-C" and value.startswith("incremental="):
                pass
            elif name == "-L" and value.startswith("dependency="):
                pass
            else:
                if name == "-C" and value.startswith("extra-filename="):
                    extra = value.partition("=")[2]
                elif name == "-l":
                    self.native.append(value)
                elif name == "-L":
                    kind, given, path = value.partition("=")
                    self.search.append(Path(path if given and "/" not in kind else value))
                self.rest.append(name + value)
        self.crate = options["--crate-name"]
        kind = options["--crate-type"]
        emit = (options["--emit"] or "").split(",")
        test = "--test" in self.rest
        if (not self.compiler or not self.crate or not extra or not options["--out-dir"]
                or not re.fullmatch(r"\w+", self.crate) or not re.fullmatch(r"-[0-9a-f]+", extra)
                or "dep-info" not in emit or "metadata" not in emit and "link" not in emit
                or not set(emit) <= {"dep-info", "metadata", "link"}):
            raise Unsupported("not a Cargo unit")
        self.links = "link" in emit and (test or kind not in ("lib", "rlib"))
        script = kind == "bin" and self.crate.startswith("build_script_")
        if self.links and (test or kind != "proc-macro" and not script):
            raise Unsupported("linked executable")
        self.shape = [self.crate, kind, sorted(emit), extra]
        self.out = Path(options["--out-dir"])
        if not self.slot_name.match(str(self.out)):
            raise Unsupported("outputs outside the slot")
        stem = self.crate + extra
        self.dep_info = f"{stem}.d"
        self.outputs = [f"lib{stem}.rmeta"] if "metadata" in emit else []
        self.library = None
        if script and self.links:
            self.outputs.append(stem)
        elif "link" in emit:
            self.library = f"lib{stem}.so" if self.links else f"lib{stem}.rlib"
            self.outputs.append(self.library)

    def linked(self):
        """The crates this one uses, by content. A library reads only their
        metadata, so a change that leaves that alone leaves its key alone.

        Rustc also reads the metadata of the crates below those, and refers
        to what is in it by position. Each library's metadata carries a digest
        of what lies below it, since two compiles of one crate may differ
        without the crates above them showing it."""
        found, below = [], []
        for value in self.externs:
            name, equal, path = value.partition("=")
            if not equal:
                found.append([name, None])
                continue
            path = Path(path)
            below.append(path.with_suffix(".rlib") if path.suffix == ".rmeta" else path)
            if path.suffix == ".rlib":
                metadata = path.with_suffix(".rmeta")
                path = metadata if metadata.exists() else path
            lower = None
            if path.suffix != ".so":
                try:
                    lower = os.getxattr(path, BELOW_ATTRIBUTE).decode()
                except OSError:
                    raise Unsupported("uses a crate of unknown origin") from None
            found.append([name, artifact_digest(path), lower])
        self.below = [path.name for path in below]
        self.graph = digest_of(found)
        # An executable's code also comes from the crates below these.
        return [found, origins(below) if self.links else None]

    def first_key(self, arguments):
        compiler = []
        for path in self.compiler:
            real = os.path.realpath(path)
            status = os.stat(real)
            compiler.append([real, status.st_size, status.st_mtime_ns])
        manifest = Path(os.environ["CARGO_MANIFEST_DIR"])
        self.outside = (not manifest.is_relative_to(self.workspace)
                        or manifest.is_relative_to(self.workspace / "vendor"))
        package = []
        if manifest.is_relative_to(self.workspace):
            package = [[self.portable(str(path)), file_digest(path)]
                       for path in package_files(manifest, self.workspace) if path.is_file()]
        environment = sorted((name, self.portable(value)) for name, value in os.environ.items()
                             if MACRO_ENVIRONMENT.fullmatch(name))
        if "--no-deps" in os.environ.get("CLIPPY_ARGS", ""):
            # Clippy then lints only the packages Cargo was asked for.
            environment.append(["CARGO_PRIMARY_PACKAGE", os.environ.get("CARGO_PRIMARY_PACKAGE")])
        made = os.environ.get("OUT_DIR")
        native = [[self.portable(str(path)), artifact_digest(path)]
                  for path in archives(self.native, self.search, made and Path(made))]
        return digest_of([compiler, self.portable(os.getcwd()), self.shape,
                          [self.portable(word) for word in self.rest], environment, package, native,
                          self.linked()])

    def input_digest(self, name):
        if name not in self.checked:
            try:
                self.checked[name] = file_digest(self.local(name))
            except OSError:
                self.checked[name] = None
        return self.checked[name]

    def find(self):
        """The newest entry whose inputs are all as they are now."""
        folder = self.store / self.key[:2] / self.key
        entries = []
        with contextlib.suppress(OSError):
            for entry in os.scandir(folder):
                with contextlib.suppress(OSError):
                    entries.append((os.stat(os.path.join(entry.path, "entry.json")).st_mtime_ns, entry.path))
        for _, path in sorted(entries, reverse=True)[:ENTRIES_TRIED]:
            try:
                record = json.loads(Path(path, "entry.json").read_text())
                if (all(self.environment(name) == value for name, value in record["environment"].items())
                        and all(self.input_digest(name) == digest for name, digest in record["inputs"])):
                    return Path(path), record
            except (ValueError, KeyError):
                self.drop(Path(path))
            except OSError:
                pass  # Trimmed meanwhile.
        return None

    def drop(self, entry):
        """Remove an entry, whole for anyone who has yet to look at it."""
        doomed = self.store / f"staged-{os.getpid()}-{time.time_ns()}"
        with contextlib.suppress(OSError):
            entry.rename(doomed)
            shutil.rmtree(doomed, ignore_errors=True)

    def stage(self, name):
        """A place on the build directory's file system to write an output, so
        that it appears whole and a killed wrapper leaves nothing in `deps`."""
        self.staging.mkdir(exist_ok=True)
        return self.staging / f"{os.getpid()}-{name}"

    def environment(self, name):
        value = os.environ.get(name)
        return None if value is None else self.portable(value)

    def restore(self):
        """Put a stored compile's outputs in place. Returns its diagnostics,
        or None when rustc has to run."""
        found = self.find()
        if found is None:
            return None
        path, record = found
        if self.verify:
            self.expected = path.name, record["outputs"]
            return None
        staged = []
        try:
            for name, (size, _) in record["outputs"].items():
                staged.append((self.stage(name), self.out / name))
                staged[-1][0].unlink(missing_ok=True)
                clone(path / name, staged[-1][0])
                if staged[-1][0].stat().st_size != size:
                    self.drop(path)
                    return None
                self.mark_below(staged[-1][0])
            staged.append((self.stage(self.dep_info), self.out / self.dep_info))
            staged[-1][0].write_text(self.local(record["dep_info"]))
            for temporary, final in staged:
                os.replace(temporary, final)
        except OSError:
            return None
        finally:
            for temporary, _ in staged:
                with contextlib.suppress(OSError):
                    temporary.unlink(missing_ok=True)
        self.mark(path.name)
        with contextlib.suppress(OSError):
            os.utime(path / "entry.json")
        return [self.local(line).encode() for line in record["diagnostics"]]

    def mark_below(self, path):
        """Say on a crate's metadata, or a library that stands in for it, what
        its compile read below it. Cargo starts the crates above as soon as it
        hears of the metadata, so this comes first."""
        if path.suffix in (".rmeta", ".rlib"):
            with contextlib.suppress(OSError):
                os.setxattr(path, BELOW_ATTRIBUTE, self.graph.encode())

    def reported(self, record):
        """Rustc printed this line, which Cargo hasn't seen yet. Returns it with
        the slot's real paths."""
        if b'"artifact"' in record:
            for name in self.outputs:
                if name.encode() in record:
                    self.mark_below(self.out / name)
        return self.virtual_bytes.sub(lambda _: self.slot.encode(), record)

    def mark(self, entry):
        """Say on a library what it was built from, for what links it later."""
        if self.library is not None:
            with contextlib.suppress(OSError):
                os.setxattr(self.out / self.library, ORIGIN_ATTRIBUTE,
                            json.dumps([self.key, entry, self.below], separators=(",", ":")).encode())

    def finish(self, status, diagnostics, *, keep=True):
        """After rustc: give Cargo the dep-info it expects, and keep a
        successful compile. Returns why it wasn't kept, or None."""
        dep_info = self.out / self.dep_info
        try:
            text = dep_info.read_text()
            local = self.local(text)
            if local != text:
                # Left as it is, Cargo only builds the unit again next time.
                temporary = self.stage(self.dep_info)
                temporary.write_text(local)
                os.replace(temporary, dep_info)
            if status != 0 or not keep:
                return "failed or retried"
            return self.keep(self.portable(text), diagnostics)
        except Unsupported as error:
            return str(error)
        except (OSError, ValueError) as error:
            return type(error).__name__

    def keep(self, dep_info, diagnostics):
        files, tracked = parse_dep_info(dep_info)
        inputs = []
        for name in files:
            status = os.stat(self.local(name))
            if max(status.st_mtime_ns, status.st_ctime_ns) >= self.started:
                raise Unsupported("an input changed while compiling")
            inputs.append([name, file_digest(self.local(name))])
        for name, value in tracked.items():
            if self.environment(name) != value:
                raise Unsupported("the dep-info environment is not the compiler's")
        entry = digest_of([inputs, sorted(tracked.items())])
        for name in self.outputs:
            if names(self.out / name, self.slot_bytes):
                self.note({"refused": f"{name} names the slot"})
                raise Unsupported(f"{name} names the slot")
        outputs = {name: [(self.out / name).stat().st_size, artifact_digest(self.out / name)]
                   for name in self.outputs}
        if self.expected is not None:
            self.journal(entry, outputs)
        folder = self.store / self.key[:2] / self.key
        self.mark(entry)
        if (folder / entry).exists():
            # `find` looks at the newest entries only, and missed this one.
            with contextlib.suppress(OSError):
                os.utime(folder / entry / "entry.json")
            return None
        folder.mkdir(parents=True, exist_ok=True)
        staged = self.store / f"staged-{os.getpid()}-{time.time_ns()}"
        staged.mkdir(mode=0o700)
        try:
            for name in self.outputs:
                clone(self.out / name, staged / name)
            (staged / "entry.json").write_text(json.dumps({
                "crate": self.crate, "inputs": inputs, "environment": tracked, "outputs": outputs,
                "dep_info": dep_info,
                "diagnostics": [self.portable(line.decode()) for line in diagnostics]}))
            if self.outside:
                (staged / OUTSIDE).touch()
            with contextlib.suppress(FileExistsError):
                staged.rename(folder / entry)
        except OSError as error:
            # Another slot may have kept the same unit meanwhile.
            if not (folder / entry).exists():
                raise error
        finally:
            shutil.rmtree(staged, ignore_errors=True)
        self.trim()
        return None

    def journal(self, entry, outputs):
        """Note whether compiling again gave what the store would have."""
        kept, expected = self.expected
        self.note({"same_inputs": kept == entry,
                   "same": {Path(name).suffix: outputs[name][1] == expected.get(name, [None, None])[1]
                            for name in outputs}})

    def note(self, what):
        line = json.dumps({"time": int(time.time()), "slot": Path(self.slot).name, "crate": self.crate} | what) + "\n"
        path = self.store.parent / JOURNAL
        path.parent.mkdir(exist_ok=True)
        if not path.exists() or path.stat().st_size < JOURNAL_BYTES:
            with path.open("a") as file:
                file.write(line)

    def trim(self):
        """Drop the units used longest ago once the store outgrows its size,
        apart for the repository's own crates and those from outside it."""
        stamp = self.store / "trimmed"
        with contextlib.suppress(OSError):
            if time.time() - stamp.stat().st_mtime < TRIM_SECONDS:
                return
        with open(self.store / "trim.lock", "a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return
            stamp.touch()
            setting = os.environ.get(SIZE_SETTING, "")
            budgets = {False: (int(setting) if setting.isdecimal() else DEFAULT_GIB) * GIB,
                       True: OUTSIDE_GIB * GIB}
            if shutil.disk_usage(self.store).free < PRESSED_FREE_BYTES:
                budgets = {outside: budget // 4 for outside, budget in budgets.items()}
            entries = []
            for path in self.store.glob("??/*/*/entry.json"):
                with contextlib.suppress(OSError):
                    sizes = {file.name: file.stat().st_size for file in os.scandir(path.parent)}
                    entries.append((path.stat().st_mtime_ns, sum(sizes.values()), path.parent, OUTSIDE in sizes))
            for _, size, path, outside in sorted(entries, reverse=True):
                budgets[outside] -= size
                if budgets[outside] < 0:
                    self.drop(path)
                    with contextlib.suppress(OSError):
                        path.parent.rmdir()  # Unless it holds other entries.
            # What a killed wrapper left.
            for path in self.store.glob("staged-*"):
                with contextlib.suppress(OSError):
                    if time.time() - path.stat().st_mtime > 3600:
                        shutil.rmtree(path, ignore_errors=True)


# Why `unit` gave None for a command the store can't share.
unsupported = None


def unit(arguments):
    """The store's view of this rustc command, or None to compile it as is."""
    global unsupported
    if os.environ.get(SETTING, "1") in ("", "0"):
        return None
    try:
        slot = Path(os.environ["CAGENTS_OFFLOAD_SLOT"]).resolve(strict=True)
        build = os.environ.get("CAGENTS_BUILD_OFFLOAD_BUILD_DIR")
        if not build:
            return None
        if (slot.parent / "unit-store/off").exists():
            return None  # For every caller of this host at once.
        return Unit(arguments, slot, slot / "src", Path(build))
    except Unsupported as error:
        unsupported = str(error)
        return None
    except (OSError, KeyError, ValueError) as error:
        unsupported = type(error).__name__
        return None
