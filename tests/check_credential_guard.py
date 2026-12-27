"""Contracts for scripts/check-credential-guard."""

import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

SCRIPT = ROOT / "scripts" / "check-credential-guard"
guard = script_loader.load_script("check_credential_guard", SCRIPT)

# Needles assembled here too, so this suite does not name them literally.
SIGN_IN = "".join(("auth", ".json"))
REFRESH = "".join(("refresh", "Token"))
SERVICE = "".join(("api.open", "ai.com"))

ACCOUNTS = '''pub fn credential_overrides(provider: Provider) -> &'static [&'static str] {
    match provider {
        Provider::Claude => &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"],
        _ => &[],
    }
}
'''


class Repository(unittest.TestCase):
    def tree(self, files):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        (root / "src").mkdir()
        (root / "src/account.rs").write_text(ACCOUNTS)
        # Enough ordinary sources for the scan to mean something.
        for index in range(60):
            (root / "src" / f"plain_{index}.rs").write_text("fn plain() {}\n")
        for name, text in files.items():
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            (root / name).write_text(text)
        return root

    def test_this_repository_passes(self):
        self.assertEqual(guard.problems(ROOT), [])

    def test_a_service_host_or_credential_field_in_code_is_named(self):
        root = self.tree({
            "src/client.rs": f'const HOST: &str = "https://{SERVICE}";\n',
            "scripts/helper": f"jq .{REFRESH} \"$HOME/.codex/{SIGN_IN}\"\n",
            "tests/fixtures/flow.sh": f"curl https://{SERVICE}\n",
        })
        found = guard.problems(root)
        self.assertIn(f"src/client.rs names {SERVICE[4:]}", found)
        self.assertIn(f"scripts/helper names {REFRESH}", found)
        self.assertIn(f"scripts/helper names {SIGN_IN}", found)
        self.assertIn(f"tests/fixtures/flow.sh names {SERVICE[4:]}", found)

    def test_recorded_data_and_the_reset_transport_are_outside_the_scan(self):
        root = self.tree({
            "tests/fixtures/recorded.jsonl": f'{{"url": "https://{SERVICE}"}}\n',
            "scripts/fixture.py": f"URL = 'https://{SERVICE}'\n",
            guard.RESET_TRANSPORT: f'const HOST: &str = "https://{SERVICE}";\n',
        })
        self.assertEqual(guard.problems(root), [])

    def test_only_the_exact_quoted_credential_variable_names_are_permitted(self):
        root = self.tree({
            "src/launch.rs": 'env.remove("CLAUDE_CODE_OAUTH_TOKEN");\n',
            "src/leak.rs": 'let token = env::var("CLAUDE_CODE_OAUTH_TOKEN_VALUE");\n',
        })
        self.assertEqual(guard.problems(root), ["src/leak.rs names OAUTH_TOKEN"])

    def test_a_tree_with_too_few_sources_is_refused(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        (root / "src").mkdir()
        (root / "src/account.rs").write_text(ACCOUNTS)
        self.assertIn("too few", guard.problems(root)[0])


class Exceptions(unittest.TestCase):
    def test_install_exception_allows_only_the_published_page_and_command(self):
        host = "".join(("chat", "gpt.com"))
        install = Path("src/account/install.rs")
        command = f'"curl -fsSL https://{host}/codex/install.sh | sh"'
        self.assertNotIn(host, guard.permitted(install, command, []))
        for file, source in [
            (Path("crates/cagents-ui/src/app/account_ui.rs"), command),
            (install, f'"https://{host}/codex/install.sh"'),
            (install, command.replace("install.sh", "usage")),
            (install, command.replace("| sh", "| sh -s -- --token")),
        ]:
            with self.subTest(file=file, source=source):
                self.assertIn(host, guard.permitted(file, source, []))

    def test_claude_address_exception_allows_only_the_settings_constant(self):
        host = "".join(("anthropic", ".com"))
        settings = Path("src/account/claude_settings.rs")
        constant = f'pub const CLAUDE_ADDRESS: &str = "https://api.{host}";'
        self.assertNotIn(host, guard.permitted(settings, constant, []))
        for file, source in [
            (Path("src/account.rs"), constant),
            (settings, f'"https://api.{host}"'),
            (settings, f'pub const CLAUDE_ADDRESS: &str = "https://api.{host}/v1";'),
        ]:
            with self.subTest(file=file, source=source):
                self.assertIn(host, guard.permitted(file, source, []))

    def test_muse_sign_in_exception_allows_only_its_named_mentions(self):
        probe = Path("src/account/probe/inputs.rs")
        fixture = Path("tests/fixtures/fixture-acp.sh")
        evidence = Path("scripts/native-evidence")
        path = f'account.home_directory(environment)?.join("{SIGN_IN}")'
        join = f"Some({path})"
        record = f'"$fixture/config/muse/{SIGN_IN}"'
        self.assertNotIn(SIGN_IN, guard.without_muse_sign_in_record(probe, join))
        self.assertNotIn(SIGN_IN, guard.without_muse_sign_in_record(fixture, record))
        self.assertNotIn(SIGN_IN, guard.without_muse_sign_in_record(evidence, record))
        for file, source in [
            (probe, f'std::fs::read("{SIGN_IN}")'),
            (probe, f"Some(std::fs::read({path}))"),
            (probe, f'home.join("{SIGN_IN}")'),
            (probe, record),
            (fixture, f'"$HOME/.codex/{SIGN_IN}"'),
            (fixture, join),
            (Path("src/account.rs"), join),
            (Path("scripts/other"), record),
        ]:
            with self.subTest(file=file, source=source):
                self.assertIn(SIGN_IN, guard.without_muse_sign_in_record(file, source))

    def test_site_sign_in_exception_allows_only_chromiums_two_names(self):
        table = "".join(("auth_", "credential"))
        host = Path("crates/cagents-browser/src/host")
        method = f"        fn {table}s(\n            &self,"
        call = f"        context.clear_http_{table}s(Some(&mut done));"
        self.assertNotIn(table, guard.without_site_sign_in(host / "client.rs", method))
        self.assertNotIn(table, guard.without_site_sign_in(host / "host.rs", call))
        for file, source in (
            (host / "client.rs", call),
            (host / "host.rs", method),
            (host / "client.rs", f'"SELECT * FROM {table}s"'),
            (host / "host.rs", f'"SELECT * FROM {table}s"'),
            (host / "host.rs", f"read_{table}s(path)"),
            (host / "dialogs.rs", method),
            (Path("src/account.rs"), call),
        ):
            with self.subTest(file=file, source=source):
                self.assertIn(table, guard.without_site_sign_in(file, source))

    def test_native_refresh_exception_allows_only_the_boolean_request_expression(self):
        replacement = guard.without_native_refresh_request
        source = f'json!({{"{REFRESH}":true}})'
        for file in map(Path, ("src/chat/protocol/codex/adapter.rs", "src/chat/protocol/codex/tests.rs")):
            with self.subTest(file=file):
                self.assertNotIn(REFRESH, replacement(file, source))
                self.assertIn(REFRESH, replacement(Path("src/account.rs"), source))
                self.assertIn(REFRESH, replacement(file, source.replace("true", '"credential-value"')))
                self.assertIn(REFRESH, replacement(file, source.replace("true", "true_credentials")))
                self.assertIn(REFRESH, replacement(file, f'result["{REFRESH}"].as_str()'))

    def test_a_usage_check_may_not_ask_for_a_renewal(self):
        """A check can be killed before Codex saves the login it renewed."""
        for file in ("src/account/probe.rs",
                     "crates/cagents-host/src/host/agent_execution/account_selection.rs"):
            for request in (f'json!({{"{REFRESH}": true}})', f'json!({{"{REFRESH}":true}})'):
                with self.subTest(file=file, request=request):
                    self.assertIn(REFRESH, guard.without_native_refresh_request(Path(file), request))


if __name__ == "__main__":
    unittest.main()
