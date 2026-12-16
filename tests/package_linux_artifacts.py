#!/usr/bin/env python3
"""Real shell/TAR checks of artifact selection, with a private Debian boundary fixture."""
import hashlib
import io
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
NATIVE = "x86_64-unknown-linux-gnu"
PRODUCTS = ("cagents", "cagentsd", "cagents-ui", "cagents-dictate", "ceditor", "cagents-browser")
# Only the full variant ships the editor and the CEF browser host.
FULL_ONLY = ("ceditor", "cagents-browser")
# The order the packager probes prebuilt versions.
INSPECTED = ("cagents", "cagents-ui", "cagentsd", "cagents-dictate", "ceditor", "cagents-browser")
# The fixture CEF runtime: its ELFs carry the ELF magic, the rest do not.
CEF_ELFS = ("libcef.so", "libvk_swiftshader.so", "libvulkan.so.1")
CEF_DATA = ("icudtl.dat", "v8_context_snapshot.bin", "resources.pak", "chrome_100_percent.pak",
            "chrome_200_percent.pak", "vk_swiftshader_icd.json")
CEF_LOCALES = ("en-US.pak", "de.pak")
# What the packager inspects for glibc needs, in its order.
GLIBC_INSPECTED = ("cagents", "cagents-ui", "cagentsd", "cagents-dictate", "ceditor",
                   "cagents-browser", *CEF_ELFS)
EDITOR_ID = "io.github.cagents.ceditor"
VERSION = "9.9.9"
# Bounds only a hang; a passing run returns as soon as its process exits.
HANG_GUARD = 60


def for_variant(variant, products):
    return tuple(product for product in products
                 if variant == "full" or product not in FULL_ONLY)


def shipped_path(product):
    """Where a product lives below the package's executable directory."""
    return "browser/" + product if product == "cagents-browser" else product


def runtime_table():
    """The system libraries the checked-in table maps, each to its package."""
    rows = [line.split() for line in (ROOT / "packaging/cef-runtime-depends").read_text().splitlines()
            if line.strip() and not line.lstrip().startswith("#")]
    return {soname: package for soname, package in rows}


class PackageLinuxArtifacts(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="package-linux-artifacts-")
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.checkout = self.directory / "checkout"
        for leaf in ("scripts", "packaging"):
            (self.checkout / leaf).mkdir(parents=True)
        for name in ("package-linux.sh", "package-ceditor-linux.sh", "package-release-linux",
                     "package-portable-linux", "build-ceditor-product", "cargo_artifacts.py"):
            shutil.copy2(ROOT / "scripts" / name, self.checkout / "scripts" / name)
        for name in ("dev.cagents.Cagents.desktop", "dev.cagents.Cagents.Daemon.desktop",
                     "dev.cagents.Cagents.svg", "dev.cagents.Cagents.png",
                     "dev.cagents.Cagents.metainfo.xml", "cagents-package-lifecycle",
                     "cagents-uninstall", "THIRD-PARTY-NOTICES", "cef-runtime-depends",
                     f"{EDITOR_ID}.desktop", f"{EDITOR_ID}.svg"):
            shutil.copy2(ROOT / "packaging" / name, self.checkout / "packaging" / name)
        shutil.copytree(ROOT / "packaging/apparmor", self.checkout / "packaging/apparmor")
        # Never downloads: names the fixture libraries and records the cache.
        self.sherpa = self.directory / "sherpa-onnx libraries"
        self.executable(self.checkout / "scripts/sherpa-onnx-libs",
                        '#!/bin/sh\nprintf "%s\\n" "$1" >> "$MOCK_SHERPA_CALLS"\n'
                        f'printf "%s\\n" {shlex.quote(str(self.sherpa))}\n')
        # A prepared CEF distribution as scripts/cef-dist verifies it, with
        # the members the package leaves out.
        self.cef = self.directory / "cef runtime"
        (self.cef / "locales").mkdir(parents=True)
        (self.cef / "include").mkdir()
        (self.cef / "include/cef_app.h").write_text("header\n")
        for name in CEF_ELFS:
            (self.cef / name).write_bytes(b"\x7fELF fixture " + name.encode() + b"\n")
        for name in (*CEF_DATA, "archive.json", "chrome-sandbox"):
            (self.cef / name).write_text(f"fixture {name}\n")
        for name in CEF_LOCALES:
            (self.cef / "locales" / name).write_text(f"fixture locale {name}\n")
        (self.cef / "CREDITS.html").write_text("<html>fixture credits</html>\n")
        self.executable(self.checkout / "scripts/cef-dist",
                        '#!/bin/sh\nprintf \'["cef-dist", ["%s"]]\\n\' "$*" >> "$MOCK_CALLS"\n'
                        'case $* in verify|ensure) ;; *) exit 2 ;; esac\n'
                        '[ -z "$MOCK_CEF_VERIFY_FAILURE" ] || exit 1\n'
                        'printf "%s\\n" "$MOCK_CEF_RUNTIME"\n')
        for name in ("LICENSE", "install.sh"):
            shutil.copy2(ROOT / name, self.checkout / name)
        (self.checkout / "Cargo.toml").write_text('[package]\nversion = "9.9.9"\n')
        (self.directory / ".cargo").mkdir()
        self.configuration = self.directory / ".cargo/config.toml"
        self.configuration.write_text(f'[build]\ntarget="{NATIVE}"\n')
        self.target = self.directory / 'target with spaces "quote" \\backslash'
        self.reported = self.directory / 'reported products "quote" \\path'
        self.dist = self.directory / "dist"
        self.tools = self.directory / "tools"
        self.tools.mkdir()
        self.calls = self.directory / "calls.jsonl"
        self.protocol = self.directory / "protocol-calls"
        self.prebuilt_bytes = {}
        self.decoys = {}
        for layout in ("release", f"{NATIVE}/release"):
            for name in PRODUCTS:
                path = self.target / layout / name
                self.executable(path, f"#!/bin/sh\n# stale {layout} {name}\nexit 88\n")
                self.decoys[path] = path.read_bytes()
        self.tool("cargo", r'''
import tomllib
args = sys.argv[1:]
if args[0] == 'tree':
    print('fixture v1')
    sys.exit(0)
if args[0] == 'metadata':
    print(json.dumps({'packages': [{'name': name, 'version': os.environ['VERSION']}
        for name in ('cagents', 'ceditor')]}))
    sys.exit(0)
assert args[0] == 'build', args
name = args[args.index('--bin') + 1] if '--bin' in args else 'ceditor'
# Only the verified libraries may reach the helper's link.
if 'MOCK_RELEASE_PIPELINE' not in os.environ or name == 'cagents-dictate':
    assert os.environ.get('SHERPA_ONNX_LIB_DIR') == os.environ['MOCK_SHERPA_LIB_DIR'], os.environ.get('SHERPA_ONNX_LIB_DIR')
if 'MOCK_EXPECTED_BUILD_METADATA' in os.environ:
    assert os.environ.get('CAGENTS_BUILD_METADATA') == os.environ['MOCK_EXPECTED_BUILD_METADATA']
# Only the browser host links with a RUNPATH of exactly $ORIGIN.
assert os.environ.get('CAGENTS_CEF_RUNPATH') == ('origin' if name == 'cagents-browser' else None), name
if os.environ.get('MOCK_BUILD_FAILURE') == name:
    print('fixture compiler failure: ' + name, file=sys.stderr)
    sys.exit(101)
if name == 'cagents' and '--no-default-features' in args and 'MOCK_PACKAGING_READY' in os.environ:
    assert Path(os.environ['MOCK_PACKAGING_READY']).read_text() == 'ready\n'
    print('fixture browserless compiler failure during full packaging', file=sys.stderr)
    sys.exit(101)
config_path = Path.cwd() / '.cargo/config.toml'
if not config_path.is_file():
    config_path = Path.cwd().parent / '.cargo/config.toml'
config = tomllib.loads(config_path.read_text())
triple = args[args.index('--target') + 1] if '--target' in args else config['build']['target']
product = Path(os.environ['MOCK_PRODUCTS']) / name / triple / name
product.parent.mkdir(parents=True, exist_ok=True)
body = '#!/bin/sh\n# fresh:' + name + ':' + triple + '\n'
variant = 'shared'
if name in ('cagents', 'cagentsd'):
    variant = 'browserless' if '--no-default-features' in args else 'full'
if name == 'cagents-ui':
    variant = 'full' if 'integrated-browser' in args else 'browserless'
if '--timings' in args:
    timings = Path(args[args.index('--target-dir') + 1]) / 'cargo-timings'
    timings.mkdir(exist_ok=True)
    (timings / 'cargo-timing.html').write_text(f'{variant} {name}\n')
body += '# variant: ' + variant + '\n'
body += '[ "$*" != "--version" ] || { printf "%s\\n" "' + name + ' ' + os.environ['VERSION'] + '"; exit 0; }\n'
if name == 'cagents':
    body += '[ "$*" = "daemon protocol-version" ] || exit 92\n'
    body += 'printf "fresh\\n" >> "$MOCK_PROTOCOL"\nprintf "127\\n"\n'
else:
    body += 'exit 93\n'
product.write_text(body)
product.chmod(0o755)
message = {'reason': 'compiler-artifact', 'target': {'name': name, 'kind': ['bin']},
           'executable': str(product)}
if name == 'cagentsd' and 'MOCK_MISSING_GHOSTTY' not in os.environ:
    archive_dir = Path(os.environ['MOCK_PRODUCTS']) / 'ghostty' / variant
    archive_dir.mkdir(parents=True, exist_ok=True)
    (archive_dir / 'libghostty-vt.a').write_text(os.environ.get(
        'MOCK_GHOSTTY_INSTRUCTION', '   0:\tc5 f5 ef c0\t vpxor %ymm0,%ymm1,%ymm0\n'))
    print(json.dumps({'reason': 'build-script-executed',
                      'linked_libs': ['static=ghostty-vt'],
                      'linked_paths': ['native=' + str(archive_dir)]}))
if os.environ.get('MOCK_MISSING_ARTIFACT') != name:
    print(json.dumps(message))
if os.environ.get('MOCK_AMBIGUOUS_ARTIFACT') == name:
    other = product.with_name('other-' + name)
    other.write_bytes(product.read_bytes())
    other.chmod(0o755)
    print(json.dumps(dict(message, executable=str(other))))
''')
        self.tool("jq", """
metadata = json.load(sys.stdin)
name = 'ceditor' if 'ceditor' in sys.argv[-1] else 'cagents'
print(next(package['version'] for package in metadata['packages'] if package['name'] == name))
""")
        self.tool("zig", "print(json.dumps({'zig_exe': str(Path(sys.argv[0]).resolve())}, indent=2))\n")
        self.tool("strip", "pass\n")
        self.tool("objdump", r'''
assert sys.argv[1:3] == ['-d', '--insn-width=16'], sys.argv
archive = Path(sys.argv[3])
assert archive.name == 'libghostty-vt.a', archive
assert archive.parent.parent == Path(os.environ['MOCK_PRODUCTS']) / 'ghostty', archive
print(archive.read_text(), end='')
''')
        self.tool("uname", "print('Linux' if sys.argv[1] == '-s' else 'x86_64')\n")
        self.tool("getconf", "print('glibc 2.99')\n")
        # Inspect the exact staged Debian tree/control bytes without requiring
        # host dpkg. This fixture archive is not a Debian-format qualification.
        self.tool("dpkg-deb", r'''
import tarfile
args = sys.argv[1:]
if args[:2] == ['--root-owner-group', '--build']:
    assert len(args) == 4, args
    with tarfile.open(args[3], 'w') as archive:
        archive.add(args[2], arcname='.')
elif args[0] == '--fsys-tarfile':
    assert len(args) == 2, args
    sys.stdout.buffer.write(Path(args[1]).read_bytes())
elif args[0] == '--field':
    assert len(args) == 3, args
    with tarfile.open(args[1], 'r:') as archive:
        control = archive.extractfile('./DEBIAN/control').read().decode()
    print(next(line.split(': ', 1)[1] for line in control.splitlines()
               if line.startswith(args[2] + ': ')))
else:
    raise AssertionError(args)
''')
        self.tool("readelf", r'''
if sys.argv[1:3] == ['--wide', '--dyn-syms']:
    assert len(sys.argv) == 4 and Path(sys.argv[3]).name == 'cagents-ui', sys.argv
    default = "\nSymbol table '.dynsym' contains 3 entries:\n" + \
        "   Num: Value Size Type Bind Vis Ndx Name\n" + \
        "     0: 0000000000000000 0 NOTYPE LOCAL DEFAULT UND\n" + \
        "     1: 0000000000000000 0 FUNC GLOBAL DEFAULT UND FT_Init_FreeType@FREETYPE_2.0 (2)\n" + \
        "     2: 0000000000000020 8 FUNC GLOBAL DEFAULT 15 unrelated_runtime_api\n"
    print(os.environ.get('MOCK_UI_DYNSYM', default), end='')
    print(os.environ.get('MOCK_UI_DYNSYM_WARNING', ''), end='', file=sys.stderr)
    sys.exit(int(os.environ.get('MOCK_UI_DYNSYM_EXIT', '0')))
name = Path(sys.argv[3]).name
if sys.argv[1:3] == ['--wide', '--dynamic']:
    assert len(sys.argv) == 4 and Path(sys.argv[3]).parent.name == 'browser', sys.argv
    table = json.loads(os.environ['MOCK_RUNTIME_TABLE'])
    needed = {'cagents-browser': ['libcef.so', 'libc.so.6', 'libgcc_s.so.1'],
              'libcef.so': sorted(table), 'libvk_swiftshader.so': ['libm.so.6', 'libc.so.6'],
              'libvulkan.so.1': ['libdl.so.2', 'libc.so.6']}[name]
    entries = [('NEEDED', 'Shared library: [' + soname + ']') for soname in needed]
    if name in ('cagents-browser', 'libcef.so'):
        entries.append(('RUNPATH', 'Library runpath: [$ORIGIN]'))
    entries += [('NULL', '0x0')]
    text = f"\nDynamic section at offset 0x1000 contains {len(entries)} entries:\n" + \
        "  Tag        Type                         Name/Value\n" + \
        ''.join(f" 0x0000000000000001 ({kind}) {value}\n" for kind, value in entries)
    print(json.loads(os.environ.get('MOCK_DYNAMIC', '{}')).get(name, text), end='')
    sys.exit(0)
assert sys.argv[1:3] == ['--wide', '--version-info'], sys.argv
version = {'cagents': '2.2.5', 'cagentsd': '2.36', 'cagents-ui': '2.39',
           'cagents-dictate': '2.34', 'ceditor': '2.35', 'cagents-browser': '2.34',
           'libcef.so': '2.29', 'libvk_swiftshader.so': '2.17', 'libvulkan.so.1': '2.17'}[name]
print("Version definition section '.gnu.version_d' contains 1 entry:")
print('  0x0000: Rev: 1 Flags: none Index: 2 Cnt: 1 Name: GLIBC_999.0')
print("Version needs section '.gnu.version_r' contains 1 entry:")
print('  0x0000: Version: 1 File: libc.so.6 Cnt: 1')
print('  0x0010: Name: GLIBC_' + version + ' Flags: none Version: 2')
''')
        self.environment = os.environ.copy()
        for key in ("CARGO_BUILD_TARGET", "CAGENTS_SKIP_BUILD", "CAGENTS_SKIP_STRIP"):
            self.environment.pop(key, None)
        self.environment.update(
            PATH=str(self.tools) + os.pathsep + os.defpath,
            HOME=str(self.directory / "home"), CARGO_TARGET_DIR=str(self.target),
            CAGENTS_DIST_DIR=str(self.dist), CAGENTS_RELEASE_TARGET=NATIVE,
            VERSION=VERSION, SOURCE_DATE_EPOCH="0",
            MOCK_CALLS=str(self.calls), MOCK_PRODUCTS=str(self.reported),
            MOCK_PROTOCOL=str(self.protocol),
            MOCK_SHERPA_CALLS=str(self.directory / "sherpa-calls"),
            MOCK_SHERPA_LIB_DIR=str(self.sherpa),
            MOCK_CEF_RUNTIME=str(self.cef), MOCK_RUNTIME_TABLE=json.dumps(runtime_table()),
        )
        self.environment.pop("SHERPA_ONNX_LIB_DIR", None)

    @staticmethod
    def executable(path, text):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        path.chmod(0o755)

    def tool(self, name, body):
        self.executable(self.tools / name, f"#!{sys.executable}\n" + """
import json,os,sys
from pathlib import Path
with Path(os.environ['MOCK_CALLS']).open('a') as output:
    output.write(json.dumps([Path(sys.argv[0]).name, sys.argv[1:]]) + '\\n')
""" + body)

    def reset_outputs(self):
        self.calls.unlink(missing_ok=True)
        self.protocol.unlink(missing_ok=True)
        shutil.rmtree(self.dist, ignore_errors=True)

    def package(self, variant, *arguments, **overrides):
        return subprocess.run(
            ["/bin/sh", str(self.checkout / "scripts/package-linux.sh"), "--variant", variant,
             *arguments],
            cwd=self.directory, env=self.environment | overrides,
            capture_output=True, text=True, timeout=HANG_GUARD,
        )

    def package_release(self, **overrides):
        return subprocess.run(
            ["/bin/bash", "scripts/package-release-linux"], cwd=self.checkout,
            env=self.environment | {"MOCK_RELEASE_PIPELINE": "1"} | overrides,
            capture_output=True, text=True, timeout=HANG_GUARD,
        )

    def events(self, tool):
        return [args for name, args in map(json.loads, self.calls.read_text().splitlines())
                if name == tool]

    def builds(self):
        return [args for args in self.events("cargo") if args[0] == "build"]

    def prebuilt_product(self, name, *, version=VERSION, output=None, status=0, profile="release"):
        if output is None:
            output = f"{name} {version}\n"
        path = self.target / profile / name
        version_call = shlex.quote(json.dumps(["version", [name]]))
        source = ("#!/bin/sh\ncase \"$*\" in\n"
                  "  --version)\n"
                  f"    printf '%s\\n' {version_call} >> \"$MOCK_CALLS\"\n"
                  f"    printf '%s' {shlex.quote(output)}\n    exit {status} ;;\n")
        if name == "cagents":
            source += ("  'daemon protocol-version')\n"
                       "    printf 'fresh\\n' >> \"$MOCK_PROTOCOL\"\n"
                       "    printf '127\\n' ;;\n")
        self.executable(path, source + "  *) exit 93 ;;\nesac\n")
        self.prebuilt_bytes[path] = path.read_bytes()

    def version_probes(self):
        return [args[0] for args in self.events("version")]

    def forbid_packaging_after_version_failure(self):
        for name in ("mktemp", "install"):
            self.tool(name, "raise SystemExit('version rejection must precede packaging')\n")

    def assert_prebuilt_failure(self, result, product, message, *, sentinel=None):
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(message, result.stderr)
        self.assertIn(product, result.stderr)
        self.assertEqual(self.builds(), [])
        self.assertFalse(self.protocol.exists())
        for tool in ("mktemp", "install", "strip", "readelf", "dpkg-deb"):
            self.assertEqual(self.events(tool), [], tool)
        for path, original in self.prebuilt_bytes.items():
            self.assertEqual(path.read_bytes(), original)
        if sentinel is None:
            self.assertFalse(self.dist.exists())
        else:
            self.assertEqual(list(self.dist.iterdir()), [sentinel])
            self.assertEqual(sentinel.read_bytes(), b"existing output\n")

    def assert_build_prefix(self, count):
        self.assertEqual([args[args.index("--bin") + 1] for args in self.builds()],
                         list(PRODUCTS[:count]))

    def assert_packages(self, variant, fresh=True, *, version=VERSION, profile="release"):
        name = "cagents" if variant == "full" else "cagents-browserless"
        archive = self.dist / f"{name}-{version}-{NATIVE}.tar.gz"
        deb = self.dist / f"{name}_{version}_amd64.deb"
        deb_payload = subprocess.check_output(["dpkg-deb", "--fsys-tarfile", str(deb)],
                                              env=self.environment, timeout=HANG_GUARD)
        with tarfile.open(archive, "r:gz") as portable, \
                tarfile.open(fileobj=io.BytesIO(deb_payload), mode="r:") as debian:
            for product in for_variant(variant, PRODUCTS):
                expected = ((self.reported / product / NATIVE / product).read_bytes() if fresh
                            else (self.target / profile / product).read_bytes())
                for payload, prefix in ((portable, f"{name}-{version}/bin/"),
                                        (debian, f"./usr/libexec/{name}/")):
                    with self.subTest(product=product, prefix=prefix):
                        member = payload.getmember(prefix + shipped_path(product))
                        self.assertEqual(member.mode, 0o755)
                        self.assertEqual(payload.extractfile(member).read(), expected)
            editor_entry = f"share/applications/{EDITOR_ID}.desktop"
            editor_icon = f"share/icons/hicolor/scalable/apps/{EDITOR_ID}.svg"
            if variant == "full":
                self.assertEqual(debian.getmember("./usr/bin/ceditor").linkname,
                                 "../libexec/cagents/ceditor")
                self.assertIn(b"Exec=ceditor %F\n", portable.extractfile(
                    f"{name}-{version}/{editor_entry}").read())
                self.assertIn(b"Exec=/usr/bin/ceditor %F\n", debian.extractfile(
                    f"./usr/{editor_entry}").read())
                expected_icon = (ROOT / f"packaging/{EDITOR_ID}.svg").read_bytes()
                self.assertEqual(portable.extractfile(f"{name}-{version}/{editor_icon}").read(), expected_icon)
                self.assertEqual(debian.extractfile(f"./usr/{editor_icon}").read(), expected_icon)
                self.assert_browser_tree(portable, f"{name}-{version}/bin/browser",
                                         f"{name}-{version}/share/doc/cagents/CEF-CREDITS.html")
                self.assert_browser_tree(debian, f"./usr/libexec/{name}/browser",
                                         f"./usr/share/doc/{name}/CEF-CREDITS.html")
                profile_member = debian.getmember(f"./usr/share/{name}/apparmor/cagents-browser")
                self.assertEqual(profile_member.mode, 0o644)
                self.assertEqual(
                    debian.extractfile(profile_member).read(),
                    (ROOT / "packaging/apparmor/cagents-browser").read_bytes(),
                )
                self.assertEqual([member for member in portable.getnames() if "apparmor" in member], [])
            else:
                for names in (portable.getnames(), debian.getnames()):
                    self.assertEqual([member for member in names
                                      if "/browser" in member or "CEF" in member or "apparmor" in member], [])
                self.assertNotIn("./usr/bin/ceditor", debian.getnames())
                self.assertNotIn(f"./usr/{editor_entry}", debian.getnames())
                self.assertNotIn(f"{name}-{version}/bin/ceditor", portable.getnames())
            daemon = ((self.reported / "cagentsd" / NATIVE / "cagentsd").read_bytes() if fresh
                      else (self.target / profile / "cagentsd").read_bytes())
            notices = (ROOT / "packaging/THIRD-PARTY-NOTICES").read_bytes()
            self.assertEqual(
                portable.extractfile(f"{name}-{version}/share/doc/cagents/THIRD-PARTY-NOTICES").read(),
                notices)
            copyright = debian.extractfile(f"./usr/share/doc/{name}/copyright").read()
            self.assertEqual(copyright, (ROOT / "LICENSE").read_bytes() + b"\n" + notices)
            marker = debian.extractfile(f"./usr/libexec/{name}/.cagents-daemon-protocol").read()
            self.assertEqual(marker, f"127 {hashlib.sha256(daemon).hexdigest()}\n".encode())
            debian_names = set(debian.getnames())
            for phase in ("postinst", "postrm"):
                script_path = f"./DEBIAN/{phase}"
                if variant == "full":
                    self.assertIn(script_path, debian_names)
                    member = debian.getmember(script_path)
                    self.assertEqual(member.mode, 0o755)
                    body = debian.extractfile(member).read().decode()
                    self.assertIn(f"mode={phase}\n", body)
                    self.assertNotIn("@MODE@", body)
                    syntax = subprocess.run(["sh", "-n"], input=body, text=True, capture_output=True,
                                            timeout=HANG_GUARD)
                    self.assertEqual(syntax.returncode, 0, syntax.stderr)
                else:
                    self.assertNotIn(script_path, debian_names)
        depends = subprocess.check_output(["dpkg-deb", "--field", str(deb), "Depends"],
                                          env=self.environment, text=True, timeout=HANG_GUARD)
        self.assertIn("libc6 (>= 2.39)", depends)
        self.assertIn("libasound2", [dependency.strip() for dependency in depends.split(",")])
        self.assertEqual("libegl1" in depends, variant == "full")
        self.assertEqual("xdg-utils" in depends, variant == "browserless")
        dependencies = [dependency.strip().split(" ", 1)[0] for dependency in depends.split(",")]
        self.assertEqual(len(dependencies), len(set(dependencies)), depends)
        browser = set(runtime_table().values())
        if variant == "full":
            self.assertLessEqual(browser, set(dependencies))
        else:
            self.assertEqual(browser & set(dependencies),
                             {"libc6", "libgcc-s1", "libxkbcommon0", "libasound2"})
        sizes = dict(line.split("=", 1) for line in
                     (self.dist / f"{name}-{version}-sizes.txt").read_text().splitlines())
        runtime = sum((self.cef / item).stat().st_size for item in
                      (*CEF_ELFS, *CEF_DATA, *(f"locales/{locale}" for locale in CEF_LOCALES)))
        self.assertEqual(int(sizes["browser_runtime_bytes"]), runtime if variant == "full" else 0)
        checksum = "SHA256SUMS" if variant == "full" else "SHA256SUMS-browserless"
        entries = (self.dist / checksum).read_text().splitlines()
        expected = {archive.name, deb.name, f"{name}-{version}-sizes.txt"}
        if variant == "full":
            expected.add("install.sh")
        self.assertEqual({line.split("  ", 1)[1] for line in entries}, expected)
        self.assertEqual(len(entries), len(expected))
        self.assertEqual({path.name for path in self.dist.iterdir()}, expected | {checksum})
        for line in entries:
            digest, filename = line.split("  ", 1)
            self.assertEqual(hashlib.sha256((self.dist / filename).read_bytes()).hexdigest(), digest)
        self.assertEqual(self.protocol.read_text().splitlines(), ["fresh"])
        inspections = self.events("readelf")
        if variant == "full":
            self.assertEqual(inspections[0][:2], ["--wide", "--dyn-syms"])
            self.assertEqual(Path(inspections[0][2]).name, "cagents-ui")
            inspections = inspections[1:]
        glibc = [GLIBC_INSPECTED[:4], GLIBC_INSPECTED][variant == "full"]
        dynamic = GLIBC_INSPECTED[5:] if variant == "full" else ()
        self.assertEqual([(args[:2], Path(args[2]).name) for args in inspections],
                         [(["--wide", "--version-info"], binary) for binary in glibc]
                         + [(["--wide", "--dynamic"], binary) for binary in dynamic])

    def assert_browser_tree(self, payload, tree, credits):
        """The host and the CEF runtime beside it, and nothing CEF ships besides."""
        members = {member.name[len(tree) + 1:]: member for member in payload.getmembers()
                   if member.name.startswith(tree + "/")}
        self.assertEqual(set(members), {"cagents-browser", *CEF_ELFS, *CEF_DATA, "locales",
                                        *(f"locales/{locale}" for locale in CEF_LOCALES)})
        self.assertEqual(payload.getmember(tree).mode, 0o755)
        self.assertTrue(payload.getmember(tree).isdir())
        for path, member in members.items():
            with self.subTest(member=path):
                if path == "locales":
                    self.assertTrue(member.isdir())
                    self.assertEqual(member.mode, 0o755)
                    continue
                self.assertTrue(member.isfile())
                self.assertEqual(member.mode, 0o755 if path == "cagents-browser" else 0o644)
                if path != "cagents-browser":
                    self.assertEqual(payload.extractfile(member).read(), (self.cef / path).read_bytes())
        self.assertEqual(payload.extractfile(credits).read(), (self.cef / "CREDITS.html").read_bytes())

    def test_native_build_uses_exact_artifacts_for_both_variants_and_configured_targets(self):
        for variant in ("full", "browserless"):
            for configured in (NATIVE, "aarch64-unknown-linux-gnu"):
                with self.subTest(variant=variant, configured=configured):
                    self.reset_outputs()
                    self.configuration.write_text(f'[build]\ntarget="{configured}"\n')
                    result = self.package(variant)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assert_packages(variant)
                    self.assertEqual(self.version_probes(), [])
                    common = ["build", "--manifest-path", str(self.checkout / "Cargo.toml"),
                              "--locked", "--profile", "release", "--target-dir", str(self.target),
                              "--target", NATIVE]
                    defaults = ["--no-default-features"] if variant == "browserless" else []
                    ui = [] if variant == "browserless" else ["--features", "integrated-browser"]
                    message = ["--message-format=json-render-diagnostics"]
                    expected = [
                        common + defaults + ["-p", "cagents-cli", "--bin", "cagents"] + message,
                        common + defaults + ["-p", "cagents-host", "--bin", "cagentsd"] + message,
                        common + ["-p", "cagents-ui"] + ui + ["--bin", "cagents-ui"] + message,
                        common + ["-p", "cagents-dictate", "--features", "engine",
                                  "--bin", "cagents-dictate"] + message,
                    ]
                    if variant == "full":
                        expected.append(common + ["--package", "ceditor", "--bin", "ceditor"] + message)
                        expected.append(common + ["--no-default-features", "-p", "cagents-browser",
                                                  "--features", "engine", "--bin", "cagents-browser"]
                                        + message)
                    self.assertEqual(self.builds(), expected)
                    tree, = (args for args in self.events("cargo") if args[0] == "tree")
                    packages = [tree[i + 1] for i, option in enumerate(tree) if option == "-p"]
                    self.assertEqual(packages, ["cagents-cli", "cagents-host", "cagents-ui", "cagents-dictate"]
                                     + (["ceditor", "cagents-browser"] if variant == "full" else []))
                    self.assertEqual("cagents-browser/engine" in tree[tree.index("--features") + 1],
                                     variant == "full")
                    self.assertEqual(self.events("cef-dist"), [["verify"]] if variant == "full" else [])
                    for path, original in self.decoys.items():
                        self.assertEqual(path.read_bytes(), original)

    def test_release_reuses_shared_products_without_overwriting_variant_bytes(self):
        gzip = shutil.which("gzip", path=os.defpath)
        self.assertIsNotNone(gzip)
        self.tool("gzip", f"os.execv({gzip!r}, sys.argv)\n")
        result = self.package_release()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.events("gzip"), [["-n", "-8", "-c"]] * 3)
        builds = self.builds()
        products = [args[args.index("--bin") + 1] if "--bin" in args else "ceditor" for args in builds]
        self.assertEqual(products, [*PRODUCTS, *PRODUCTS[:3]])
        self.assertEqual([product for product, args in zip(products, builds) if "tokio/signal" in args],
                         ["ceditor"])
        self.assertEqual([Path(args[-1]).parent.name for args in self.events("objdump")],
                         ["full", "browserless"])
        self.assertEqual((self.directory / "sherpa-calls").read_text().splitlines(),
                         [str(self.target / "sherpa-onnx")])

        def archive_bytes(product, prefix, names):
            path = self.dist / f"{product}-{VERSION}-{NATIVE}.tar.gz"
            with tarfile.open(path, "r:gz") as archive:
                return {name: archive.extractfile(f"{product}-{VERSION}/{prefix}{name}").read()
                        for name in names}

        full = archive_bytes("cagents", "bin/", map(shipped_path, PRODUCTS))
        browserless = archive_bytes("cagents-browserless", "bin/", for_variant("browserless", PRODUCTS))
        editor = archive_bytes("ceditor", f"lib/ceditor/releases/{VERSION}/bin/",
                               ("cagents", "cagentsd", "ceditor"))
        for product in PRODUCTS[:3]:
            self.assertIn(b"# variant: full\n", full[product])
            self.assertIn(b"# variant: browserless\n", browserless[product])
        self.assertEqual(full["cagents-dictate"], browserless["cagents-dictate"])
        self.assertEqual(full["ceditor"], editor["ceditor"])
        deb = self.dist / f"cagents_{VERSION}_amd64.deb"
        with tarfile.open(deb) as debian:
            self.assertEqual(full["ceditor"], debian.extractfile("./usr/libexec/cagents/ceditor").read())
        for product in ("cagents", "cagentsd"):
            self.assertEqual(browserless[product], editor[product])
        for package in ("cagents", "cagents-browserless"):
            report = (self.dist / f"{package}-{VERSION}-sizes.txt").read_text()
            self.assertRegex(report, r"(?m)^build_seconds=[0-9]+$")
            self.assertRegex(report, r"(?m)^editor_build_seconds=[0-9]+$")
            self.assertRegex(report, r"(?m)^browser_build_seconds=[0-9]+$")

    def test_sharded_release_builds_and_assembles_exact_variant_packages(self):
        shards = self.directory / "shards"
        shards.mkdir()
        sherpa_cache = self.directory / "custom-sherpa"
        env = dict(self.environment, MOCK_RELEASE_PIPELINE="1",
                   CAGENTS_SHERPA_ONNX_CACHE_DIR=str(sherpa_cache))
        for shard in ("full-ui", "core", "browserless-ui"):
            result = subprocess.run(
                [str(self.checkout / "scripts/package-release-linux"),
                 "--build-shard", shard, "--output", str(shards)],
                cwd=self.checkout, env=env, capture_output=True, text=True, timeout=HANG_GUARD,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # Only the core shard fetches sherpa-onnx, using the configured cache path.
        self.assertEqual((self.directory / "sherpa-calls").read_text().splitlines(),
                         [str(sherpa_cache)])
        builds = self.builds()
        products = [args[args.index("--bin") + 1] if "--bin" in args else "ceditor" for args in builds]
        self.assertEqual(sorted(products), sorted([*PRODUCTS, *PRODUCTS[:3]]))
        self.assertEqual([product for product, args in zip(products, builds) if "tokio/signal" in args],
                         ["ceditor"])
        self.assertEqual([Path(args[-1]).parent.name for args in self.events("objdump")],
                         ["full", "browserless"])
        self.assertEqual(sum(1 for args in self.events("cargo") if args[0] == "tree"), 2)

        # Simulate actions/download-artifact dropping POSIX execute bits.
        for path in shards.rglob("*"):
            if path.is_file():
                path.chmod(0o644)

        assemble = subprocess.run(
            [str(self.checkout / "scripts/package-release-linux"),
             "--assemble-shards", str(shards)],
            cwd=self.checkout, env=env, capture_output=True, text=True, timeout=HANG_GUARD,
        )
        self.assertEqual(assemble.returncode, 0, assemble.stdout + assemble.stderr)
        # Assembly must not invoke Cargo (no cold Servo git clone on empty CARGO_HOME).
        self.assertEqual(sum(1 for args in self.events("cargo") if args[0] == "tree"), 2)

        def archive_bytes(product, prefix, names):
            path = self.dist / f"{product}-{VERSION}-{NATIVE}.tar.gz"
            with tarfile.open(path, "r:gz") as archive:
                return {name: archive.extractfile(f"{product}-{VERSION}/{prefix}{name}").read()
                        for name in names}

        full = archive_bytes("cagents", "bin/", map(shipped_path, PRODUCTS))
        browserless = archive_bytes("cagents-browserless", "bin/", for_variant("browserless", PRODUCTS))
        editor = archive_bytes("ceditor", f"lib/ceditor/releases/{VERSION}/bin/",
                               ("cagents", "cagentsd", "ceditor"))
        for product in PRODUCTS[:3]:
            self.assertIn(b"# variant: full\n", full[product])
            self.assertIn(b"# variant: browserless\n", browserless[product])
        self.assertEqual(full["cagents-dictate"], browserless["cagents-dictate"])
        self.assertEqual(full["ceditor"], editor["ceditor"])
        # The editor's shard builds the browser host; assembly ships it as built
        # beside the distribution it prepares and verifies.
        self.assertEqual(full["browser/cagents-browser"], (shards / "editor/cagents-browser").read_bytes())
        self.assertEqual(self.events("cef-dist"), [["ensure"], ["verify"]])
        for product in ("cagents", "cagentsd"):
            self.assertEqual(browserless[product], editor[product])
        for package in ("cagents", "cagents-browserless"):
            report = (self.dist / f"{package}-{VERSION}-sizes.txt").read_text()
            self.assertRegex(report, r"(?m)^build_seconds=[0-9]+$")
            self.assertRegex(report, r"(?m)^editor_build_seconds=[0-9]+$")
            self.assertRegex(report, r"(?m)^browser_build_seconds=[0-9]+$")
            self.assertRegex(report, r"(?m)^resolved_package_ids=[1-9][0-9]*$")

        # Reject invalid shard and --only combinations cleanly.
        bad_shard = subprocess.run(
            [str(self.checkout / "scripts/package-release-linux"),
             "--build-shard", "bogus", "--output", str(shards)],
            cwd=self.checkout, env=env, capture_output=True, text=True, timeout=HANG_GUARD,
        )
        self.assertNotEqual(bad_shard.returncode, 0)
        bad_only = subprocess.run(
            [str(self.checkout / "scripts/package-linux.sh"),
             "--variant", "browserless", "--stage", str(self.directory / "bad-stage"),
             "--only", "ceditor"],
            cwd=self.checkout, env=env, capture_output=True, text=True, timeout=HANG_GUARD,
        )
        self.assertNotEqual(bad_only.returncode, 0)
        glob_only = subprocess.run(
            [str(self.checkout / "scripts/package-linux.sh"),
             "--variant", "full", "--stage", str(self.directory / "glob-stage"),
             "--only", "cagents*"],
            cwd=self.checkout, env=env, capture_output=True, text=True, timeout=HANG_GUARD,
        )
        self.assertNotEqual(glob_only.returncode, 0)
        missing_shards = self.directory / "incomplete-shards"
        missing_shards.mkdir()
        bad_assemble = subprocess.run(
            [str(self.checkout / "scripts/package-release-linux"),
             "--assemble-shards", str(missing_shards)],
            cwd=self.checkout, env=env, capture_output=True, text=True, timeout=HANG_GUARD,
        )
        self.assertNotEqual(bad_assemble.returncode, 0)

    def test_release_rejects_non_baseline_instructions_in_the_linked_ghostty_archive(self):
        for mnemonic, instruction in (
            ("vpxord", "   0:\t62 f1 7d 29 ef c0\t vpxord %ymm0,%ymm0,%ymm0{%k1}\n"),
            ("shlx", "   0:\tc4 e2 f1 f7 c0\t shlx %rcx,%rax,%rax\n"),
        ):
            with self.subTest(mnemonic=mnemonic):
                self.reset_outputs()
                result = self.package_release(MOCK_GHOSTTY_INSTRUCTION=instruction)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("contains a non-baseline x86-64 instruction", result.stderr)
                self.assertIn(mnemonic, result.stderr)
                self.assert_build_prefix(2)
                self.assertFalse(self.dist.exists())

    def test_release_accepts_simdutfs_cpuid_dispatched_avx512_kernels_only(self):
        kernel = ("0000000000000000 <_ZNK7simdutf7icelake14implementation13validate_utf8EPKcm>:\n"
                  "   0:\t62 f1 7d 29 ef c0\t vpxord %ymm0,%ymm0,%ymm0{%k1}\n"
                  "   6:\tc4 e2 f1 f7 c0\t shlx %rcx,%rax,%rax\n")
        self.reset_outputs()
        result = self.package_release(MOCK_GHOSTTY_INSTRUCTION=kernel)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        # The same instruction in any other function still fails the release.
        self.reset_outputs()
        result = self.package_release(MOCK_GHOSTTY_INSTRUCTION=kernel + (
            "0000000000000040 <ghostty_terminal_vt_write>:\n"
            "  40:\t62 f1 7d 29 ef c0\t vpxord %ymm0,%ymm0,%ymm0{%k1}\n"))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("non-baseline x86-64 instruction in ghostty_terminal_vt_write", result.stderr)
        self.assertFalse(self.dist.exists())

    def test_release_requires_a_disassembled_ghostty_archive(self):
        for overrides, error in (
            ({"MOCK_MISSING_GHOSTTY": "1"}, "expected exactly one linked Ghostty archive"),
            ({"MOCK_GHOSTTY_INSTRUCTION": ""}, "could not disassemble Ghostty archive"),
        ):
            with self.subTest(overrides=overrides):
                self.reset_outputs()
                result = self.package_release(**overrides)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(error, result.stderr)
                self.assert_build_prefix(2)
                self.assertFalse(self.dist.exists())

    def test_release_reports_a_failed_archive_worker(self):
        result = self.package_release(MOCK_UI_DYNSYM_EXIT="7")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("cannot inspect full UI dynamic symbols", result.stderr)
        self.assertEqual(len(self.builds()), 9)
        self.assertFalse(self.dist.exists())

    def test_failed_compressor_leaves_the_previous_portable_archive_intact(self):
        self.dist.mkdir()
        archive = self.dist / f"cagents-{VERSION}-{NATIVE}.tar.gz"
        archive.write_bytes(b"previous archive")
        self.tool("gzip", 'print("partial gzip output")\nsys.exit(17)\n')
        result = self.package("full", "--archive-only")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.events("gzip"), [["-n", "-1", "-c"]])
        self.assertEqual(archive.read_bytes(), b"previous archive")
        self.assertEqual(list(self.dist.iterdir()), [archive])

    def test_failed_debian_writer_leaves_the_previous_bundle_intact(self):
        first = self.package("full")
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        prior = {path.name: hashlib.sha256(path.read_bytes()).hexdigest() for path in self.dist.iterdir()}
        self.tool("dpkg-deb", r'''
assert sys.argv[1:3] == ['--root-owner-group', '--build']
Path(sys.argv[-1]).write_bytes(b'partial Debian package')
sys.exit(17)
''')
        result = self.package("full", SOURCE_DATE_EPOCH="1")
        self.assertEqual(result.returncode, 17, result.stdout + result.stderr)
        self.assertEqual({path.name for path in self.dist.iterdir()}, set(prior))
        for name, checksum in prior.items():
            with self.subTest(asset=name):
                self.assertEqual(hashlib.sha256((self.dist / name).read_bytes()).hexdigest(), checksum)

    def test_streaming_keeps_the_spooled_archive_bytes_at_each_compression_level(self):
        stage = self.directory / "staged packages"
        tree = stage / "fixture"
        tree.mkdir(parents=True)
        self.executable(tree / "command", "#!/bin/sh\nprintf fixture\n")
        (tree / "alias").symlink_to("command")
        spool = self.directory / "old.tar"
        subprocess.run(
            ["tar", "--sort=name", "--mtime=@42", "--owner=0", "--group=0",
             "--numeric-owner", "--format=gnu", "-cf", str(spool), "fixture"],
            cwd=stage, env=self.environment, check=True, timeout=HANG_GUARD,
        )
        self.dist.mkdir()
        archive = self.dist / "fixture.tar.gz"
        helper = self.checkout / "scripts/package-portable-linux"
        for level in ("-1", "-8", "-9"):
            with self.subTest(level=level):
                before = subprocess.check_output(
                    ["gzip", "-n", level, "-c", str(spool)],
                    env=self.environment, timeout=HANG_GUARD,
                )
                subprocess.run(
                    [str(helper), str(stage), "fixture", str(archive), "42", level],
                    env=self.environment, check=True, timeout=HANG_GUARD,
                )
                self.assertEqual(archive.read_bytes(), before)
                self.assertEqual(list(self.dist.iterdir()), [archive])

    def test_release_keeps_each_cargo_timing_outside_the_bundle(self):
        timings = self.directory / "qualification-timings"
        timings.mkdir()
        result = self.package_release(CAGENTS_RELEASE_CARGO_TIMINGS_DIR=str(timings))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(len(self.builds()), 9)
        self.assertTrue(all("--timings" in args for args in self.builds()))
        self.assertEqual({path.name: path.read_text().strip() for path in timings.iterdir()}, {
            "full-cagents.html": "full cagents",
            "full-cagentsd.html": "full cagentsd",
            "full-cagents-ui.html": "full cagents-ui",
            "full-cagents-dictate.html": "shared cagents-dictate",
            "full-ceditor.html": "shared ceditor",
            "full-cagents-browser.html": "shared cagents-browser",
            "browserless-cagents.html": "browserless cagents",
            "browserless-cagentsd.html": "browserless cagentsd",
            "browserless-cagents-ui.html": "browserless cagents-ui",
        })
        self.assertEqual(list(self.dist.glob("*.html")), [])
        self.assertRegex(result.stdout, r"(?m)^full archive and Debian package took [0-9]+s$")
        self.assertRegex(result.stdout, r"(?m)^browserless archive and Debian package took [0-9]+s$")

    def test_release_stops_the_overlapping_compressor_when_the_build_fails(self):
        ready = self.directory / "packaging-ready"
        stopped = self.directory / "compressor-stopped"
        os.mkfifo(ready)
        self.tool("gzip", r'''
import signal
assert len(os.sched_getaffinity(0)) == 1
def stop(*_):
    Path(os.environ['MOCK_COMPRESSOR_STOPPED']).touch()
    sys.exit(143)
signal.signal(signal.SIGTERM, stop)
signal.alarm(10)  # Keep the fixture bounded even if the caller leaks its worker.
Path(os.environ['MOCK_PACKAGING_READY']).write_text('ready\n')
signal.pause()
''')
        result = self.package_release(MOCK_PACKAGING_READY=str(ready),
                                      MOCK_COMPRESSOR_STOPPED=str(stopped))
        self.assertEqual(result.returncode, 101, result.stdout + result.stderr)
        self.assertIn("fixture browserless compiler failure during full packaging", result.stderr)
        self.assertTrue(stopped.is_file())

    def test_local_profile_archive_only_builds_and_checksums_just_the_archive(self):
        result = self.package("full", "--archive-only", CAGENTS_CARGO_PROFILE="local")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for args in self.builds():
            self.assertEqual(args[args.index("--profile") + 1], "local")
        self.assert_build_prefix(len(PRODUCTS))
        self.assertEqual([args for args in self.events("cargo") if args[0] == "tree"], [])
        archive = f"cagents-{VERSION}-{NATIVE}.tar.gz"
        self.assertEqual({path.name for path in self.dist.iterdir()}, {archive, "SHA256SUMS"})
        digest = hashlib.sha256((self.dist / archive).read_bytes()).hexdigest()
        self.assertEqual((self.dist / "SHA256SUMS").read_text(), f"{digest}  {archive}\n")
        with tarfile.open(self.dist / archive, "r:gz") as portable:
            for product in PRODUCTS:
                member = portable.getmember(f"cagents-{VERSION}/bin/{shipped_path(product)}")
                self.assertEqual(portable.extractfile(member).read(),
                                 (self.reported / product / NATIVE / product).read_bytes())

    def test_unsafe_profile_is_refused_before_building(self):
        result = self.package("full", CAGENTS_CARGO_PROFILE="../release")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unsafe Cargo profile", result.stderr)
        self.assertFalse(self.calls.exists() and self.builds())

    def test_each_build_failure_preserves_101_before_protocol_or_package_output(self):
        for variant in ("full", "browserless"):
            for count, product in enumerate(for_variant(variant, PRODUCTS), 1):
                with self.subTest(variant=variant, product=product):
                    self.reset_outputs()
                    result = self.package(variant, MOCK_BUILD_FAILURE=product)
                    self.assertEqual(result.returncode, 101, result.stdout + result.stderr)
                    self.assertIn("fixture compiler failure: " + product, result.stderr)
                    self.assert_build_prefix(count)
                    self.assertFalse(self.protocol.exists())
                    self.assertEqual(self.events("readelf"), [])
                    self.assertFalse(self.dist.exists())

    def test_missing_or_ambiguous_artifact_refuses_before_protocol_or_package_output(self):
        for variant in ("full", "browserless"):
            for variable in ("MOCK_MISSING_ARTIFACT", "MOCK_AMBIGUOUS_ARTIFACT"):
                for count, product in enumerate(for_variant(variant, PRODUCTS), 1):
                    with self.subTest(variant=variant, variable=variable, product=product):
                        self.reset_outputs()
                        result = self.package(variant, **{variable: product})
                        self.assertNotEqual(result.returncode, 0)
                        found = 0 if variable == "MOCK_MISSING_ARTIFACT" else 2
                        self.assertIn(f"exactly one executable for {product} (found {found})",
                                      result.stderr)
                        self.assert_build_prefix(count)
                        self.assertFalse(self.protocol.exists())
                        self.assertEqual(self.events("readelf"), [])
                        self.assertFalse(self.dist.exists())

    @staticmethod
    def dynamic_symbols(name="unrelated_runtime_api", binding="GLOBAL", index="15"):
        return (
            "Symbol table '.dynsym' contains 3 entries:\n"
            " Num: Value Size Type Bind Vis Ndx Name\n"
            " 0: 0000000000000000 0 NOTYPE LOCAL DEFAULT UND\n"
            " 1: 0000000000000000 0 FUNC GLOBAL DEFAULT UND FT_Init_FreeType\n"
            f" 2: 0000000000000020 8 FUNC {binding} DEFAULT {index} {name}\n"
        )

    def test_full_package_refuses_bundled_definitions_in_build_and_prebuilt_modes(self):
        # Future names, weak/versioned definitions and both families must be
        # rejected without mistaking legitimate undefined FT imports for leaks.
        for prebuilt in (False, True):
            for name, binding in (("hb_new_future_api", "GLOBAL"),
                                  ("FT_New_Face", "GLOBAL"),
                                  ("hb_blob_destroy@@HB_1.0", "WEAK"),
                                  ("hb_unique_object", "<OS specific>: 10")):
                with self.subTest(prebuilt=prebuilt, name=name):
                    self.reset_outputs()
                    overrides = {"MOCK_UI_DYNSYM": self.dynamic_symbols(name, binding)}
                    if prebuilt:
                        # The original layout contains intentionally failing
                        # stale binaries. Supply products that report the
                        # requested version so this negative reaches the
                        # export guard.
                        for product in PRODUCTS:
                            self.prebuilt_product(product)
                        overrides.update(CAGENTS_SKIP_BUILD="1", CAGENTS_SKIP_STRIP="1")
                    result = self.package("full", **overrides)
                    self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertIn("forbidden bundled font export: " + name, result.stderr)
                    self.assertFalse(self.dist.exists())
                    self.assertEqual(len(self.events("readelf")), 1)
                    self.assertEqual(self.events("readelf")[0][:2], ["--wide", "--dyn-syms"])

    def test_font_inspector_errors_and_malformed_output_cannot_publish(self):
        valid = self.dynamic_symbols()
        faults = (
            {"MOCK_UI_DYNSYM_EXIT": "7"},
            {"MOCK_UI_DYNSYM_WARNING": "readelf: Warning: invalid dynamic table\n"},
            {"MOCK_UI_DYNSYM": ""},
            {"MOCK_UI_DYNSYM": "tool unexpectedly succeeded\n"},
            {"MOCK_UI_DYNSYM": valid.rsplit("\n", 2)[0] + "\n"},
            {"MOCK_UI_DYNSYM": valid.replace("3 entries:", "4 entries:")},
            {"MOCK_UI_DYNSYM": valid.replace(" 2:", " 1:")},
            {"MOCK_UI_DYNSYM": valid + valid},
            {"MOCK_UI_DYNSYM": valid + "unknown trailing record\n"},
        )
        for fault in faults:
            with self.subTest(fault=fault):
                self.reset_outputs()
                result = self.package("full", **fault)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("full UI dynamic symbol", result.stderr)
                self.assertFalse(self.dist.exists())
                self.assertEqual(len(self.events("readelf")), 1)

    def test_font_imports_remain_valid_and_browserless_does_not_gain_full_link_policy(self):
        self.reset_outputs()
        result = self.package("full", MOCK_UI_DYNSYM=self.dynamic_symbols("hb_system_import", index="UND"))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_packages("full")
        # C++ GNU_UNIQUE objects are legitimate exports; readelf prints their
        # binding as a reserved value rather than a single word.
        self.reset_outputs()
        result = self.package("full", MOCK_UI_DYNSYM=self.dynamic_symbols(
            "_ZN2sh9BuiltInId17gl_MaxDrawBuffersE", binding="<OS specific>: 10"))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_packages("full")
        self.reset_outputs()
        result = self.package("browserless", MOCK_UI_DYNSYM="not used", MOCK_UI_DYNSYM_EXIT="7")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_packages("browserless")

    def test_prebuilt_layout_does_not_require_python(self):
        for command in ("awk", "date", "gzip", "install", "mktemp", "mv", "sed",
                        "sha256sum", "sort", "tar", "touch", "wc", "dirname", "rm",
                        "chmod", "ln", "find", "cat", "od", "tr", "ls", "cp"):
            (self.tools / command).symlink_to(shutil.which(command))
        self.assertIsNone(shutil.which("python3", path=str(self.tools)))
        self.configuration.write_text('[build]\ntarget="aarch64-unknown-linux-gnu"\n')
        for product in PRODUCTS:
            self.prebuilt_product(product)
        for variant in ("full", "browserless"):
            with self.subTest(variant=variant):
                self.reset_outputs()
                result = self.package(variant, CAGENTS_SKIP_BUILD="1", PATH=str(self.tools))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(self.builds(), [])
                self.assertEqual(self.version_probes(), list(for_variant(variant, INSPECTED)))
                self.assert_packages(variant, fresh=False)

    def test_matching_prebuilt_full_versions_package_exact_bytes(self):
        for variant in ("full", "browserless"):
            for version, newline in ((VERSION, "\n"), (VERSION + "+local.1234567", "")):
                with self.subTest(variant=variant, version=version, newline=newline):
                    self.reset_outputs()
                    for product in PRODUCTS:
                        self.prebuilt_product(product, output=f"{product} {version}" + newline)
                    result = self.package(variant, CAGENTS_SKIP_BUILD="1", VERSION=version)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertEqual(self.builds(), [])
                    self.assertEqual(self.version_probes(), list(for_variant(variant, INSPECTED)))
                    self.assert_packages(variant, fresh=False, version=version)
                    for path, original in self.prebuilt_bytes.items():
                        self.assertEqual(path.read_bytes(), original)

    def test_each_prebuilt_product_rejects_mismatched_or_malformed_versions_before_outputs(self):
        self.forbid_packaging_after_version_failure()
        version = VERSION + "+local.1234567"
        for variant in ("full", "browserless"):
            for product in for_variant(variant, PRODUCTS):
                for output in (f"other-product {version}\n", f"{product} 9.9.8\n",
                               f"{product} {VERSION}\n", f"{product} {VERSION}+local.other\n", "",
                               f" {product} {version}\n", f"{product} {version} \n",
                               f"{product} {version}\nextra output\n", f"{product} {version}\n\n"):
                    with self.subTest(variant=variant, product=product, output=output):
                        self.reset_outputs()
                        for companion in PRODUCTS:
                            self.prebuilt_product(companion, version=version)
                        self.prebuilt_product(product, output=output)
                        self.dist.mkdir()
                        sentinel = self.dist / "existing-output"
                        sentinel.write_bytes(b"existing output\n")
                        result = self.package(variant, CAGENTS_SKIP_BUILD="1", VERSION=version)
                        self.assert_prebuilt_failure(
                            result, product, "does not report requested version", sentinel=sentinel)

    def test_each_prebuilt_product_requires_success_even_with_matching_output(self):
        self.forbid_packaging_after_version_failure()
        for variant in ("full", "browserless"):
            for product in for_variant(variant, PRODUCTS):
                with self.subTest(variant=variant, product=product):
                    self.reset_outputs()
                    for companion in PRODUCTS:
                        self.prebuilt_product(companion)
                    self.prebuilt_product(product, status=17)
                    result = self.package(variant, CAGENTS_SKIP_BUILD="1", CAGENTS_SKIP_STRIP="1")
                    self.assert_prebuilt_failure(result, product, "could not verify prebuilt")

    def test_local_profile_prebuilt_archive_only_validates_and_preserves_inputs(self):
        version = VERSION + "+local.1234567"
        for product in PRODUCTS:
            self.prebuilt_product(product, version=version, profile="local")
        for variant in ("full", "browserless"):
            with self.subTest(variant=variant):
                self.reset_outputs()
                result = self.package(variant, "--archive-only", CAGENTS_SKIP_BUILD="1",
                                      CAGENTS_CARGO_PROFILE="local", CAGENTS_SKIP_STRIP="1",
                                      VERSION=version)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(self.builds(), [])
                self.assertEqual(self.events("cargo"), [])
                self.assertEqual(self.version_probes(), list(for_variant(variant, INSPECTED)))
                name = "cagents" if variant == "full" else "cagents-browserless"
                archive = f"{name}-{version}-{NATIVE}.tar.gz"
                checksum = "SHA256SUMS" if variant == "full" else "SHA256SUMS-browserless"
                self.assertEqual({path.name for path in self.dist.iterdir()}, {archive, checksum})
                digest = hashlib.sha256((self.dist / archive).read_bytes()).hexdigest()
                self.assertEqual((self.dist / checksum).read_text(), f"{digest}  {archive}\n")
                with tarfile.open(self.dist / archive, "r:gz") as portable:
                    for product in for_variant(variant, PRODUCTS):
                        self.assertEqual(portable.extractfile(
                                             f"{name}-{version}/bin/{shipped_path(product)}").read(),
                                         self.prebuilt_bytes[self.target / "local" / product])
        self.reset_outputs()
        self.prebuilt_product("cagentsd", version=VERSION, profile="local")
        self.forbid_packaging_after_version_failure()
        result = self.package("full", "--archive-only", CAGENTS_SKIP_BUILD="1",
                              CAGENTS_CARGO_PROFILE="local", CAGENTS_SKIP_STRIP="1", VERSION=version)
        self.assert_prebuilt_failure(result, "cagentsd", "does not report requested version")

    def test_the_helper_links_only_verified_or_caller_named_sherpa_libraries(self):
        calls = self.directory / "sherpa-calls"
        result = self.package("full", "--archive-only")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls.read_text().splitlines(), [str(self.target / "sherpa-onnx")])
        # The fixture cargo refuses any other library directory.
        named = self.directory / "caller libraries"
        for overrides in ({"SHERPA_ONNX_LIB_DIR": str(named), "MOCK_SHERPA_LIB_DIR": str(named)},
                          {"CAGENTS_SKIP_BUILD": "1", "CAGENTS_SKIP_STRIP": "1"}):
            with self.subTest(overrides=overrides):
                self.reset_outputs()
                calls.unlink(missing_ok=True)
                if "CAGENTS_SKIP_BUILD" in overrides:
                    for product in PRODUCTS:
                        self.prebuilt_product(product)
                result = self.package("full", "--archive-only", **overrides)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertFalse(calls.exists())
        self.reset_outputs()
        self.executable(self.checkout / "scripts/sherpa-onnx-libs", "#!/bin/sh\nexit 1\n")
        result = self.package("full")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("could not provide the verified sherpa-onnx libraries", result.stderr)
        self.assertEqual(self.builds(), [])
        self.assertFalse(self.dist.exists())

    @staticmethod
    def dynamic_section(*entries):
        return ("\nDynamic section at offset 0x1000 contains 2 entries:\n"
                "  Tag        Type                         Name/Value\n"
                + "".join(f" 0x0000000000000001 ({kind}) {value}\n" for kind, value in entries))

    def test_browser_dependencies_come_only_from_the_table_its_elfs_need(self):
        libc = ("NEEDED", "Shared library: [libc.so.6]")
        origin = ("RUNPATH", "Library runpath: [$ORIGIN]")
        host = ("NEEDED", "Shared library: [libcef.so]")
        table = self.checkout / "packaging/cef-runtime-depends"
        original = table.read_text()
        for name, change, message in (
            ("unmapped library", {"MOCK_DYNAMIC": json.dumps({"libvulkan.so.1": self.dynamic_section(
                libc, ("NEEDED", "Shared library: [libunmapped.so.1]"))})}, "no package for libunmapped.so.1"),
            ("stale entry", original + "libgone.so.1 libgone1\n", "no browser ELF needs libgone.so.1"),
            ("repeated entry", original + "libc.so.6 libc6\n", "malformed or repeated entry"),
            ("host without RUNPATH", {"MOCK_DYNAMIC": json.dumps({"cagents-browser": self.dynamic_section(
                host, libc)})}, "build it with CAGENTS_CEF_RUNPATH=origin"),
            ("host naming this machine", {"MOCK_DYNAMIC": json.dumps({"cagents-browser": self.dynamic_section(
                host, libc, ("RUNPATH", "Library runpath: [$ORIGIN:/var/tmp/cagents-cef]"))})},
             "build it with CAGENTS_CEF_RUNPATH=origin"),
            ("library with RPATH", {"MOCK_DYNAMIC": json.dumps({"libvulkan.so.1": self.dynamic_section(
                libc, ("RPATH", "Library rpath: [$ORIGIN]"))})}, "browser/libvulkan.so.1 has an unexpected"),
            ("unprepared distribution", {"MOCK_CEF_VERIFY_FAILURE": "1"},
             "the CEF distribution is not as scripts/cef-dist prepared it"),
        ):
            with self.subTest(name):
                self.reset_outputs()
                table.write_text(change if isinstance(change, str) else original)
                result = self.package("full", **({} if isinstance(change, str) else change))
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(message, result.stderr)
                self.assertFalse(self.dist.exists())
        table.write_text(original)
        # The browserless package neither verifies CEF nor reads the table.
        self.reset_outputs()
        table.write_text("not a table\n")
        result = self.package("browserless", MOCK_CEF_VERIFY_FAILURE="1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.events("cef-dist"), [])

    def test_the_browser_tree_ships_only_plain_files_with_plain_names(self):
        sandbox = self.cef / "chrome-sandbox"
        for name, damage, message in (
            ("symbolic link", lambda: (self.cef / "libextra.so").symlink_to("libcef.so"),
             "libextra.so, which is not a regular file"),
            ("unsupported name", lambda: (self.cef / "two words.pak").write_text("x\n"),
             "unsupported CEF runtime file name: ./two words.pak"),
            ("hidden locale", lambda: (self.cef / "locales/.hidden").write_text("x\n"),
             "unsupported CEF runtime file name: locales/.hidden"),
            ("nested directory", lambda: (self.cef / "swiftshader").mkdir(),
             "swiftshader, which is not a regular file"),
            ("missing locale", lambda: (self.cef / "locales/en-US.pak").unlink(),
             "the CEF runtime has no locales/en-US.pak"),
            ("missing library", lambda: (self.cef / "libcef.so").unlink(),
             "the CEF runtime has no libcef.so"),
        ):
            with self.subTest(name):
                self.reset_outputs()
                saved = self.directory / "cef saved"
                shutil.copytree(self.cef, saved, symlinks=True)
                try:
                    damage()
                    result = self.package("full")
                finally:
                    shutil.rmtree(self.cef)
                    saved.rename(self.cef)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(message, result.stderr)
                self.assertFalse(self.dist.exists())
        self.assertTrue(sandbox.is_file())

    def test_normal_build_metadata_still_reaches_cargo_without_prebuilt_probes(self):
        metadata = "local.1234567"
        version = VERSION + "+" + metadata
        result = self.package("full", VERSION=version, MOCK_EXPECTED_BUILD_METADATA=metadata)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.version_probes(), [])
        self.assert_packages("full", version=version)


if __name__ == "__main__":
    unittest.main()
