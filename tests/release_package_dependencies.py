#!/usr/bin/env python3
"""Inspect generated Linux packages using disposable executable fixtures."""
import importlib.machinery
import importlib.util
import io
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]
VERSION = "9.9.9"
# Bounds only a hang; a passing run returns as soon as its process exits.
HANG_GUARD = 60
# Every executable a package builds, in the order the packager strips them.
EXECUTABLES = ("cagents", "cagents-ui", "cagentsd", "cagents-dictate", "ceditor", "cagents-browser")
# The fixture CEF distribution's shared libraries.
CEF_LIBRARIES = ("libcef.so", "libvk_swiftshader.so", "libvulkan.so.1")
# Every ELF a package ships, in the order the packager inspects them.
PACKAGED = (*EXECUTABLES, *CEF_LIBRARIES)


# Runtime-image packages that provide a dependency under another name:
# Ubuntu 24.04 renamed these for its 64-bit time_t transition.
RUNTIME_PROVIDERS = {
    package: package + "t64"
    for package in ("libasound2", "libatk1.0-0", "libatk-bridge2.0-0", "libatspi2.0-0",
                    "libcups2", "libglib2.0-0")
}


def packaged_binaries(variant):
    return PACKAGED if variant == "full" else PACKAGED[:4]


def executables(variant):
    return EXECUTABLES if variant == "full" else EXECUTABLES[:4]


def cef_dist():
    """scripts/cef-dist as a module, to record a fixture distribution the way
    it records the one it prepares."""
    loader = importlib.machinery.SourceFileLoader("cef_dist", str(ROOT / "scripts/cef-dist"))
    module = importlib.util.module_from_spec(importlib.util.spec_from_loader("cef_dist", loader))
    loader.exec_module(module)
    return module


def runtime_table():
    rows = [line.split() for line in (ROOT / "packaging/cef-runtime-depends").read_text().splitlines()
            if line.strip() and not line.lstrip().startswith("#")]
    return dict(rows)


def provisioned_runtime_packages():
    source = (ROOT / "scripts/prepare-release-smoke-rootfs").read_text()
    parts = source.split("<<'PROVISION'\n")
    if len(parts) != 2 or "\nPROVISION\n" not in parts[1]:
        raise ValueError("expected one literal provisioning heredoc")
    lines = parts[1].split("\nPROVISION\n", 1)[0].splitlines()
    installs = []
    for index, line in enumerate(lines):
        if not line.startswith("apt-get "):
            continue
        command = line
        while command.endswith("\\"):
            index += 1
            if index >= len(lines):
                raise ValueError("unterminated provisioning apt command")
            command = command[:-1] + lines[index]
        arguments = shlex.split(command)
        if "install" in arguments:
            installs.append(arguments)
    if len(installs) != 1:
        raise ValueError("expected one provisioning apt install command")
    arguments = installs[0]
    if arguments[:4] != ["apt-get", "-o", "Dir::Bin::dpkg=/usr/local/sbin/cagents-dpkg", "install"]:
        raise ValueError("unsupported provisioning apt install prefix")
    if arguments[4:6] != ["--yes", "--no-install-recommends"]:
        raise ValueError("unsupported provisioning apt install options")
    packages = arguments[6:]
    if not packages or any(not re.fullmatch(r"[a-z0-9][a-z0-9+.-]*", name) for name in packages):
        raise ValueError("expected literal provisioning package names")
    return set(packages)


def native_package_host_supported():
    if (platform.system() != "Linux" or platform.machine() != "x86_64"
            or not shutil.which("dpkg-deb")):
        return False
    try:
        result = subprocess.run(
            ["getconf", "GNU_LIBC_VERSION"], stdin=subprocess.DEVNULL,
            capture_output=True, text=True, check=False, timeout=HANG_GUARD,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    # Match package-linux.sh's `getconf ... || :`: stdout decides support,
    # including when getconf returns nonzero. Do not impose a glibc version.
    return result.stdout.startswith("glibc ")


class HostRequirements(unittest.TestCase):
    def test_host_requirements_match_native_packager(self):
        query = ["getconf", "GNU_LIBC_VERSION"]

        def output(version, returncode=0):
            return subprocess.CompletedProcess(query, returncode, version, "")

        cases = (
            ("glibc", "Linux", "x86_64", "/fixture/dpkg-deb", output("glibc 2.35\n"), True),
            ("newer glibc", "Linux", "x86_64", "/fixture/dpkg-deb", output("glibc 2.39\n"), True),
            ("non-Linux", "Darwin", "x86_64", "/fixture/dpkg-deb", None, False),
            ("aarch64", "Linux", "aarch64", "/fixture/dpkg-deb", None, False),
            ("no dpkg-deb", "Linux", "x86_64", None, None, False),
            ("musl", "Linux", "x86_64", "/fixture/dpkg-deb", output("musl 1.2.5\n"), False),
            ("empty failed query", "Linux", "x86_64", "/fixture/dpkg-deb", output("", 1), False),
            ("failed query with glibc stdout", "Linux", "x86_64", "/fixture/dpkg-deb",
             output("glibc 2.35\n", 1), True),
            ("unavailable query", "Linux", "x86_64", "/fixture/dpkg-deb", FileNotFoundError(), False),
            ("timed-out query", "Linux", "x86_64", "/fixture/dpkg-deb",
             subprocess.TimeoutExpired(query, 5), False),
        )
        for name, system, machine, dpkg, result, expected in cases:
            with self.subTest(host=name), \
                    mock.patch.object(platform, "system", return_value=system), \
                    mock.patch.object(platform, "machine", return_value=machine), \
                    mock.patch.object(shutil, "which", return_value=dpkg), \
                    mock.patch.object(subprocess, "run") as run:
                if isinstance(result, Exception):
                    run.side_effect = result
                else:
                    run.return_value = result
                self.assertEqual(native_package_host_supported(), expected)
                if result is None:
                    run.assert_not_called()
                else:
                    run.assert_called_once_with(
                        query, stdin=subprocess.DEVNULL, capture_output=True,
                        text=True, check=False, timeout=HANG_GUARD,
                    )

        with mock.patch(f"{__name__}.native_package_host_supported", return_value=False):
            with self.assertRaisesRegex(unittest.SkipTest, "Linux x86_64 glibc and dpkg-deb"):
                PackageDependencies.setUpClass()
        with mock.patch(f"{__name__}.native_package_host_supported", return_value=True):
            PackageDependencies.setUpClass()


class PackageDependencies(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not native_package_host_supported():
            raise unittest.SkipTest("Linux x86_64 glibc and dpkg-deb are required")

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(
            dir=os.environ.get("TMPDIR") or "/var/tmp", prefix="cagents-package-deps-",
        )
        self.addCleanup(self.temporary.cleanup)
        self.work = Path(self.temporary.name)
        self.tools = self.work / "tools"
        self.binaries = self.work / "target/release"
        self.tools.mkdir()
        self.binaries.mkdir(parents=True)
        # Shell fixtures, never application ELFs. Only version queries and the
        # fake CLI protocol query execute; UI/daemon startup still fails.
        fixtures = {
            self.tools / "cargo": '#!/bin/sh\n[ "$1" = tree ] || exit 91\nprintf "fixture v1\\n"\n',
            self.tools / "strip": "#!/bin/sh\nexit 0\n",
            self.binaries / "cagents": '#!/bin/sh\ncase "$*" in\n'
            f'--version) printf "cagents {VERSION}\\n" ;;\n'
            "'daemon protocol-version') printf '1\\n' ;;\n*) exit 92 ;;\nesac\n",
            self.binaries / "cagents-ui": '#!/bin/sh\n[ "$*" = --version ] || exit 93\n'
            f'printf "cagents-ui {VERSION}\\n"\n',
            self.binaries / "cagentsd": '#!/bin/sh\n[ "$*" = --version ] || exit 94\n'
            f'printf "cagentsd {VERSION}\\n"\n',
            self.binaries / "cagents-dictate": '#!/bin/sh\n[ "$*" = --version ] || exit 98\n'
            f'printf "cagents-dictate {VERSION}\\n"\n',
            self.binaries / "ceditor": '#!/bin/sh\n[ "$*" = --version ] || exit 99\n'
            f'printf "ceditor {VERSION}\\n"\n',
            self.binaries / "cagents-browser": '#!/bin/sh\n[ "$*" = --version ] || exit 89\n'
            f'printf "cagents-browser {VERSION}\\n"\n',
        }
        for path, contents in fixtures.items():
            path.write_text(contents)
            path.chmod(0o755)
        self.environment = os.environ.copy()
        self.environment.pop("CARGO_BUILD_TARGET", None)
        self.environment.pop("CAGENTS_SKIP_STRIP", None)
        self.environment.update(
            PATH=f"{self.tools}:{os.environ['PATH']}",
            CARGO_TARGET_DIR=str(self.work / "target"),
            CAGENTS_SKIP_BUILD="1",
            CAGENTS_RELEASE_TARGET="x86_64-unknown-linux-gnu",
            VERSION=VERSION,
            SOURCE_DATE_EPOCH="0",
            CEF_PATH=str(self.work / "cef"),
        )
        self.cef = self.prepare_cef(self.work / "cef")
        self.invocations = self.work / "readelf-calls"
        self.packages = 0
        self.readelf({})

    @staticmethod
    def prepare_cef(root):
        """A distribution as `scripts/cef-dist ensure` leaves it: its ELFs are
        fixtures the fixture readelf answers for."""
        module = cef_dist()
        destination = module.directory(root)
        (destination / "locales").mkdir(parents=True)
        (destination / "include").mkdir()
        (destination / "include/cef_version.h").write_text("fixture header\n")
        for name in CEF_LIBRARIES:
            (destination / name).write_bytes(b"\x7fELF fixture " + name.encode() + b"\n")
        for name in ("icudtl.dat", "v8_context_snapshot.bin", "resources.pak",
                     "chrome_100_percent.pak", "chrome_200_percent.pak", "chrome-sandbox",
                     "vk_swiftshader_icd.json", "locales/en-US.pak"):
            (destination / name).write_text(f"fixture {name}\n")
        (destination / "CREDITS.html").write_text("<html>fixture credits</html>\n")
        _, platform_name = module.target()
        (destination / "archive.json").write_text(json.dumps({
            "type": "minimal", "name": module.ARCHIVE.format(platform=platform_name),
            "sha256": module.SHA256[platform_name], "files": module.inventory(destination)}))
        return destination

    @staticmethod
    def version_info(*versions):
        # A deliberately higher exported definition and symbol-table label
        # must NOT determine the executable's required glibc minimum.
        names = "\n".join(
            f"  0x{16 * (index + 1):04x}: Name: {version} Flags: none Version: {index + 2}"
            for index, version in enumerate(versions)
        )
        return (
            "Version symbols section '.gnu.version' contains 2 entries:\n"
            " Addr: 0x0000000000000400 Offset: 0x400 Link: 3 (.dynsym)\n"
            "  000: 0 (*local*) 2 (GLIBC_999.0)\n\n"
            "Version definition section '.gnu.version_d' contains 1 entry:\n"
            " Addr: 0x0000000000000500 Offset: 0x500 Link: 4 (.dynstr)\n"
            "  0x0000: Rev: 1 Flags: none Index: 2 Cnt: 1 Name: GLIBC_999.0\n\n"
            "Version needs section '.gnu.version_r' contains 1 entry:\n"
            " Addr: 0x0000000000000600 Offset: 0x600 Link: 4 (.dynstr)\n"
            f"  0x0000: Version: 1 File: libc.so.6 Cnt: {len(versions)}\n"
            f"{names}\n"
        )

    @staticmethod
    def dynamic_section(needed, runpath=None):
        entries = [f" 0x0000000000000001 (NEEDED) Shared library: [{soname}]\n" for soname in needed]
        if runpath is not None:
            entries.append(f" 0x000000000000001d (RUNPATH) Library runpath: [{runpath}]\n")
        return (f"\nDynamic section at offset 0x2000 contains {len(entries) + 1} entries:\n"
                "  Tag        Type                         Name/Value\n"
                + "".join(entries) + " 0x0000000000000000 (NULL) 0x0\n")

    def dynamic_sections(self, overrides):
        """What each browser ELF needs: libcef every library the table maps."""
        sections = {
            "cagents-browser": self.dynamic_section(
                ["libcef.so", "libc.so.6", "libgcc_s.so.1", "libm.so.6"], "$ORIGIN"),
            "libcef.so": self.dynamic_section(sorted(runtime_table()), "$ORIGIN"),
            "libvk_swiftshader.so": self.dynamic_section(["libdl.so.2", "libc.so.6"]),
            "libvulkan.so.1": self.dynamic_section(["libpthread.so.0", "libc.so.6"]),
        }
        return sections | overrides

    def readelf(self, outputs, failures=None, warnings=None, dynamic=None):
        failures = failures or {}
        warnings = warnings or {}
        source = (
            '#!/bin/sh\n'
            # Full UI font visibility is a separate pre-publication inspection.
            # Keep this log/count dedicated to the existing GLIBC version needs.
            'if [ "$#" = 3 ] && [ "$1" = --wide ] && [ "$2" = --dyn-syms ]; then\n'
            '  [ "${3##*/}" = cagents-ui ] || exit 95\n'
            '  cat <<EOF\n'
            "Symbol table '.dynsym' contains 2 entries:\n"
            ' Num: Value Size Type Bind Vis Ndx Name\n'
            ' 0: 0000000000000000 0 NOTYPE LOCAL DEFAULT UND\n'
            ' 1: 0000000000000000 0 FUNC GLOBAL DEFAULT UND FT_Init_FreeType\n'
            'EOF\n'
            '  exit 0\n'
            'fi\n'
            'if [ "$#" = 3 ] && [ "$1" = --wide ] && [ "$2" = --dynamic ]; then\n'
            '  case ${3##*/} in\n'
        )
        for binary, text in self.dynamic_sections(dynamic or {}).items():
            source += f"  {binary}) printf '%s' {shlex.quote(text)} ;;\n"
        source += (
            '  *) exit 95 ;;\n'
            '  esac\n'
            '  exit 0\n'
            'fi\n'
            '[ "$#" = 3 ] && [ "$1" = --wide ] '
            '&& [ "$2" = --version-info ] || exit 95\n'
            f'printf "%s\\n" "${{3##*/}}" >> {shlex.quote(str(self.invocations))}\n'
            'case ${3##*/} in\n'
        )
        for binary in PACKAGED:
            output = outputs.get(binary, self.version_info("GLIBC_2.2.5", "GLIBC_2.35"))
            source += (
                f"{binary})\n"
                f"  printf '%s' {shlex.quote(output)}\n"
                f"  printf '%s' {shlex.quote(warnings.get(binary, ''))} >&2\n"
                f"  exit {failures.get(binary, 0)} ;;\n"
            )
        source += "*) exit 96 ;;\nesac\n"
        path = self.tools / "readelf"
        path.write_text(source)
        path.chmod(0o755)

    def package(self, variant):
        self.packages += 1
        self.invocations.unlink(missing_ok=True)
        dist = self.work / f"{variant}-{self.packages}"
        result = subprocess.run(
            ["/bin/sh", str(ROOT / "scripts/package-linux.sh"), "--variant", variant],
            env=self.environment | {"CAGENTS_DIST_DIR": str(dist)},
            capture_output=True, text=True, timeout=HANG_GUARD,
        )
        return result, dist

    def dependencies(self, variant):
        result, dist = self.package(variant)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(
            self.invocations.read_text().splitlines(),
            list(packaged_binaries(variant)),
        )
        name = "cagents" if variant == "full" else "cagents-browserless"
        metadata = subprocess.check_output(
            ["dpkg-deb", "--field", str(dist / f"{name}_{VERSION}_amd64.deb"), "Depends"],
            text=True,
        )
        return {dependency.strip() for dependency in metadata.split(",")}

    def refused(self, variant, diagnostic):
        result, dist = self.package(variant)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(diagnostic, result.stderr)
        self.assertFalse(dist.exists() and any(dist.iterdir()), "no partial package may be published")

    def test_only_integrated_package_requires_egl(self):
        runtime_packages = provisioned_runtime_packages()
        for variant in ("full", "browserless"):
            with self.subTest(variant=variant):
                dependencies = self.dependencies(variant)
                self.assertIn("libc6 (>= 2.35)", dependencies)
                self.assertEqual("libegl1" in dependencies, variant == "full")
                self.assertEqual("xdg-utils" in dependencies, variant == "browserless")
                # The dictation helper captures audio through ALSA in both.
                self.assertIn("libasound2", dependencies)
                # Keep preparation self-contained for every declared runtime
                # package instead of relying on incidental apt transitivity.
                required_packages = set()
                for dependency in dependencies:
                    match = re.fullmatch(
                        r"([a-z0-9][a-z0-9+.-]*)(?: \((?:<<|<=|=|>=|>>) [^()\s]+\))?",
                        dependency,
                    )
                    self.assertIsNotNone(match, f"unsupported Debian dependency: {dependency}")
                    required_packages.add(match.group(1))
                # Ubuntu 24.04's 64-bit time_t transition renamed ALSA's
                # library; the renamed package provides the old name.
                required_packages = {
                    RUNTIME_PROVIDERS.get(package, package) for package in required_packages
                }
                self.assertEqual(
                    required_packages - runtime_packages, set(),
                    f"{variant} runtime dependencies missing from rootfs provisioning",
                )

    def test_full_package_depends_on_what_the_browser_tree_loads_from_the_system(self):
        dependencies = self.dependencies("full")
        names = [dependency.split(" ", 1)[0] for dependency in dependencies]
        self.assertEqual(len(names), len(set(names)))
        self.assertLessEqual(set(runtime_table().values()), set(names))
        self.assertIn("libc6 (>= 2.35)", dependencies)
        browserless = self.dependencies("browserless")
        self.assertNotIn("libnss3", {dependency.split(" ", 1)[0] for dependency in browserless})

    def test_only_full_debian_package_ships_browser_apparmor_profile_and_maintainer_scripts(self):
        expected_profile = (ROOT / "packaging/apparmor/cagents-browser").read_bytes()
        for variant in ("full", "browserless"):
            with self.subTest(variant=variant):
                result, dist = self.package(variant)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                name = "cagents" if variant == "full" else "cagents-browserless"
                deb = dist / f"{name}_{VERSION}_amd64.deb"
                fsys = subprocess.check_output(["dpkg-deb", "--fsys-tarfile", str(deb)], timeout=HANG_GUARD)
                ctrl = subprocess.check_output(["dpkg-deb", "--ctrl-tarfile", str(deb)], timeout=HANG_GUARD)
                with tarfile.open(fileobj=io.BytesIO(fsys), mode="r:") as data, \
                        tarfile.open(fileobj=io.BytesIO(ctrl), mode="r:") as control:
                    control_names = {Path(member).name for member in control.getnames()}
                    if variant == "full":
                        member = data.getmember("./usr/share/cagents/apparmor/cagents-browser")
                        self.assertEqual(member.mode, 0o644)
                        self.assertEqual(data.extractfile(member).read(), expected_profile)
                        for phase in ("postinst", "postrm"):
                            self.assertIn(phase, control_names)
                            script = next(info for info in control.getmembers() if Path(info.name).name == phase)
                            self.assertEqual(script.mode, 0o755)
                            body = control.extractfile(script).read().decode()
                            self.assertIn(f"mode={phase}\n", body)
                            self.assertNotIn("@MODE@", body)
                    else:
                        self.assertEqual([m for m in data.getnames() if "apparmor" in m], [])
                        for phase in ("postinst", "postrm"):
                            self.assertNotIn(phase, control_names)

    def test_only_the_distribution_cef_dist_prepared_is_shipped(self):
        library = self.cef / "libvulkan.so.1"
        original = library.read_bytes()
        # Same size, other bytes: only the recorded SHA-256 tells them apart.
        library.write_bytes(original[:-2] + b"X\n")
        self.refused("full", "the CEF distribution is not as scripts/cef-dist prepared it")
        library.write_bytes(original)
        (self.cef / "locales/fr.pak").write_text("unrecorded\n")
        self.refused("full", "the CEF distribution is not as scripts/cef-dist prepared it")
        (self.cef / "locales/fr.pak").unlink()
        self.dependencies("full")

    def test_a_browser_library_without_a_package_or_a_stale_entry_refuses(self):
        self.readelf({}, dynamic={"libvulkan.so.1": self.dynamic_section(
            ["libc.so.6", "libwayland-client.so.0"])})
        self.refused("full", "no package for libwayland-client.so.0")
        self.readelf({}, dynamic={"libcef.so": self.dynamic_section(
            sorted(set(runtime_table()) - {"libudev.so.1"}), "$ORIGIN")})
        self.refused("full", "no browser ELF needs libudev.so.1")
        self.readelf({}, dynamic={"cagents-browser": self.dynamic_section(
            ["libcef.so", "libc.so.6"], "$ORIGIN/../lib")})
        self.refused("full", "build it with CAGENTS_CEF_RUNPATH=origin")

    def test_explicit_strip_opt_out_preserves_all_executable_payloads(self):
        strip_calls = self.work / "strip-calls"
        marker = b"# fixture strip mutation\n"
        # A real byte change makes both an ignored opt-out and accidentally
        # disabled default stripping observable in the generated artifacts.
        (self.tools / "strip").write_text(
            '#!/bin/sh\n[ "$1" = --strip-unneeded ] || exit 97\n'
            'shift\nfor binary in "$@"; do\n'
            f'  printf "%s\\n" "${{binary##*/}}" >> {shlex.quote(str(strip_calls))}\n'
            '  printf "# fixture strip mutation\\n" >> "$binary"\ndone\n'
        )
        for variant in ("full", "browserless"):
            originals = {binary: (self.binaries / binary).read_bytes()
                         for binary in executables(variant)}
            for preserve in (False, True):
                with self.subTest(variant=variant, preserve=preserve):
                    strip_calls.unlink(missing_ok=True)
                    self.environment.pop("CAGENTS_SKIP_STRIP", None)
                    if preserve:
                        self.environment["CAGENTS_SKIP_STRIP"] = "1"
                    result, dist = self.package(variant)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertEqual(
                        strip_calls.read_text().splitlines() if strip_calls.exists() else [],
                        [] if preserve else list(originals),
                    )
                    self.assertEqual(self.invocations.read_text().splitlines(),
                                     list(packaged_binaries(variant)))
                    name = "cagents" if variant == "full" else "cagents-browserless"
                    archive = dist / f"{name}-{VERSION}-x86_64-unknown-linux-gnu.tar.gz"
                    deb = dist / f"{name}_{VERSION}_amd64.deb"
                    deb_payload = subprocess.check_output(
                        ["dpkg-deb", "--fsys-tarfile", str(deb)], timeout=HANG_GUARD,
                    )
                    with tarfile.open(archive, "r:gz") as portable, \
                            tarfile.open(fileobj=io.BytesIO(deb_payload), mode="r:") as debian:
                        for binary, original in originals.items():
                            expected = original if preserve else original + marker
                            path = "browser/" + binary if binary == "cagents-browser" else binary
                            for payload, member in (
                                (portable, f"{name}-{VERSION}/bin/{path}"),
                                (debian, f"./usr/libexec/{name}/{path}"),
                            ):
                                with self.subTest(binary=binary, member=member):
                                    self.assertEqual(payload.extractfile(member).read(), expected)
                            self.assertEqual((self.binaries / binary).read_bytes(), original)

    def test_newer_requirement_from_each_packaged_elf_raises_its_variants(self):
        for newer in PACKAGED:
            self.readelf({newer: self.version_info("GLIBC_2.2.5", "GLIBC_2.39")})
            for variant in ("full", "browserless"):
                with self.subTest(binary=newer, variant=variant):
                    dependencies = self.dependencies(variant)
                    expected = "2.39" if newer in packaged_binaries(variant) else "2.35"
                    self.assertIn(f"libc6 (>= {expected})", dependencies)

    def test_numeric_maximum_preserves_baseline_and_orders_double_and_patch_versions(self):
        for versions, expected in [
            (("2.9", "2.2.5", "2.34"), "2.35"),
            (("2.39", "2.9", "2.100"), "2.100"),
            (("2.35.1", "2.9", "2.35"), "2.35.1"),
        ]:
            self.readelf({
                binary: self.version_info(f"GLIBC_{version}")
                for binary, version in zip(PACKAGED, versions)
            })
            for variant in ("full", "browserless"):
                with self.subTest(versions=versions, variant=variant):
                    self.assertIn(f"libc6 (>= {expected})", self.dependencies(variant))

    def test_failed_inspection_is_not_hidden_by_valid_stdout_or_later_binaries(self):
        for variant in ("full", "browserless"):
            for binary in packaged_binaries(variant):
                self.readelf({}, failures={binary: 7})
                with self.subTest(binary=binary, variant=variant):
                    label = binary if binary in EXECUTABLES[:5] else "browser/" + binary
                    self.refused(variant, f"cannot inspect glibc requirements for {label}")

    def test_missing_malformed_or_unsupported_version_needs_refuse_packaging(self):
        valid = self.version_info("GLIBC_2.35")
        for name, output in [
            ("empty", ""),
            ("no version information", "No version information found in this file.\n"),
            ("no glibc needs despite exported glibc", self.version_info("CXXABI_1.3")),
            ("malformed numeric version", self.version_info("GLIBC_2.bad")),
            ("private ABI", self.version_info("GLIBC_PRIVATE")),
            ("unmapped named ABI", self.version_info("GLIBC_ABI_DT_RELR")),
            ("mixed valid and malformed", self.version_info("GLIBC_2.35", "GLIBC_2.39_suffix")),
            ("malformed name record", valid.replace("Name: GLIBC_2.35", "Name:GLIBC_2.35")),
            ("duplicate needs sections", valid + valid),
        ]:
            self.readelf({"cagents-ui": output})
            for variant in ("full", "browserless"):
                with self.subTest(output=name, variant=variant):
                    self.refused(variant, "missing or malformed required glibc versions for cagents-ui")

    def test_readelf_warning_and_missing_tool_refuse_before_package_output(self):
        self.readelf({}, warnings={"cagentsd": "readelf: Warning: invalid version data\n"})
        for variant in ("full", "browserless"):
            with self.subTest(reason="warning", variant=variant):
                self.refused(variant, "readelf reported invalid version information for cagentsd")
        # Leave only explicit ordinary commands and fixtures on PATH, so a real
        # host readelf cannot accidentally satisfy the missing-tool control.
        for command in (
            "awk", "date", "dpkg-deb", "gzip", "install", "mktemp", "mv", "sed",
            "sha256sum", "sort", "tar", "touch", "wc", "dirname", "uname", "getconf", "od", "tr",
        ):
            executable = shutil.which(command)
            self.assertIsNotNone(executable, command)
            (self.tools / command).symlink_to(executable)
        (self.tools / "readelf").unlink()
        self.environment["PATH"] = str(self.tools)
        for variant in ("full", "browserless"):
            with self.subTest(reason="missing tool", variant=variant):
                self.refused(variant, "required command not found: readelf")


if __name__ == "__main__":
    unittest.main()
