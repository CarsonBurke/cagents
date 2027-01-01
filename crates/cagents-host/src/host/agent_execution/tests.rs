pub(in crate::host) mod acp_mode;
mod arrange;
mod automation_removal;
mod automation_transcript_durability;
mod browser_panes;
mod file_opens;
mod full_access;
mod kept_chat;
mod late_stop;
pub(super) use late_stop::ask_by_name;
mod lead_mode;
mod lost_helper;
mod missing_cli;
mod new_chat_defaults;
mod observation_retry;
#[cfg(target_os = "linux")]
mod owned_late_decision;
mod pane_move;
mod pane_names;
mod person_answers;
mod person_shell;
mod resume;
pub(in crate::host) use resume::{confirmed_conversation, save_confirmed_claude_history};
mod retained_automation;
pub(in crate::host) use retained_automation::{HandedOver, isolated_retained};
mod sandbox_approval;
mod saved_run;
mod transcript;
mod waiting_account;
mod waiting_automation;
mod working_directory;

use super::*;
use crate::{
    account::{Account, registry::Store},
    agent::Provider,
    agent_execution::{Control, Operation, Reply, Spec, Target},
    host::state::HostState,
    model::{HostIncarnation, HostSessionId, HostSessionProof, ProjectKind},
    workspace_model::ModelEdit,
};
use std::{os::unix::fs::PermissionsExt, path::Path};

// Environment isolation also proves the service does not depend on any user's
// account, project, provider installation, or running daemon.
pub(in crate::host) fn isolated(name: &str) -> Option<tempfile::TempDir> {
    isolated_child(name, false, false, false)
}

/// The console CLI [`isolated_with_console_cli`] names, which prints nothing
/// and stays until it is closed.
pub(in crate::host) fn install_console(root: &Path) {
    let cli = root.join("console/cagents");
    std::fs::write(&cli, "#!/bin/sh\nexec cat >/dev/null\n").unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// The offline Codex as `bin/codex` in the fixture `root`, where what it says
/// on its error output is kept. It ends each turn at once, without the pause
/// that lets a person watch one: a test that needs a turn under way asks for it
/// with `running` in `fixture-turn.json`, or with `fixture-turn-pause`.
#[cfg(target_os = "linux")]
pub(in crate::host) fn install_codex(root: &Path) {
    std::fs::write(root.join(".cagents-fixture-root"), "").unwrap();
    let program = root.join("bin/codex");
    let peer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/codex-tool-rows.py");
    std::fs::write(
        &program,
        format!(
            r#"#!/bin/sh
set -eu
export CODEX_HOME=${{CODEX_HOME:-"$HOME/.codex"}}
export CAGENTS_TOOL_ROWS_PAUSE=0
export CAGENTS_TOOL_ROWS_FIXTURE_ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd -P)
exec /usr/bin/python3 -I "{}" "$@" 2>>"$CAGENTS_TOOL_ROWS_FIXTURE_ROOT/codex.stderr"
"#,
            peer.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// Give Linux census fixtures a real procfs containing only their own processes.
/// Other platforms use the ordinary private fixture environment.
pub(in crate::host) fn isolated_with_private_linux_proc(name: &str) -> Option<tempfile::TempDir> {
    isolated_child(name, cfg!(target_os = "linux"), false, false)
}

/// Also points the matched console CLI at `console/cagents` in the fixture
/// root, which the test installs. Other fixtures keep the real lookup, which
/// finds no CLI beside the test executable.
pub(in crate::host) fn isolated_with_console_cli(name: &str) -> Option<tempfile::TempDir> {
    isolated_child(name, false, true, false)
}

/// Finds programs only in the fixture's own folders, before and after it asks
/// the person's shell. A test that takes its provider away from there needs
/// this: otherwise the person's own could start, with their sign-in.
#[cfg(target_os = "linux")]
pub(in crate::host) fn isolated_with_own_programs(name: &str) -> Option<tempfile::TempDir> {
    isolated_child(name, false, false, true)
}

/// Has every shell started in the fixture `root` set `PATH` to `folders`
/// there, whatever this computer's own startup files put in it.
#[cfg(target_os = "linux")]
pub(in crate::host) fn set_shell_path(root: &Path, folders: &[&str]) {
    let folders: Vec<_> = folders
        .iter()
        .map(|folder| root.join(folder).to_str().unwrap().to_owned())
        .collect();
    let fish = root.join("config/fish");
    std::fs::create_dir_all(&fish).unwrap();
    let line = format!("set -gx PATH {}\n", folders.join(" "));
    std::fs::write(fish.join("config.fish"), line).unwrap();
    let line = format!("export PATH={}\n", folders.join(":"));
    for profile in [".profile", ".bash_profile", ".bashrc", ".zshrc"] {
        std::fs::write(root.join("home").join(profile), &line).unwrap();
    }
}

fn isolated_child(
    name: &str,
    private_proc: bool,
    console_cli: bool,
    own_programs: bool,
) -> Option<tempfile::TempDir> {
    const OUTER_PID_NAMESPACE: &str = "CAGENTS_EXECUTION_OUTER_PID_NAMESPACE";
    const CHILD: &str = "CAGENTS_EXECUTION_SERVICE_TEST";
    const INHERITED_SCOPE: &str = "CAGENTS_EXECUTION_TEST_AUTHORITY_PRESENCE";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        if private_proc {
            let outer = std::env::var_os(OUTER_PID_NAMESPACE)
                .expect("process-census fixture requires its outer namespace receipt");
            let namespace = std::fs::read_link("/proc/self/ns/pid").unwrap();
            assert!(
                std::process::id() > 1,
                "fixture must have a PID the daemon lease accepts"
            );
            assert_ne!(namespace, std::path::PathBuf::from(outer));
            assert_eq!(
                std::fs::read_link("/proc/1/ns/pid").unwrap(),
                namespace,
                "fixture requires procfs mounted for its private PID namespace"
            );
        }
        // Only this helper sets the presence marker. The separate owned-late-
        // decision controller also uses CHILD, without this helper's spawn.
        if let Ok(expected) = std::env::var(INHERITED_SCOPE) {
            let expected = match expected.as_str() {
                "present" => true,
                "absent" => false,
                _ => panic!("invalid fixture authority presence marker"),
            };
            assert_eq!(
                Authority::from_environment() != Authority::default(),
                expected,
                "isolated child lost its inherited authority scope"
            );
        }
        // A failure shows what the daemon logged on its way there.
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .try_init();
        return None;
    }
    use crate::{host::fixture_test, process::CommandSpec};
    // Darwin's usual per-user TMPDIR can exceed Unix socket address limits
    // once runtime and Codex listener paths are appended.
    #[cfg(target_os = "macos")]
    let base = std::path::PathBuf::from("/var/tmp");
    #[cfg(not(target_os = "macos"))]
    let base = std::env::temp_dir();
    let directory = fixture_test::root(".tmp", &base);
    let root = directory.path();
    for path in [
        "bin",
        "home/.claude",
        "home/.codex",
        "tmp",
        "project",
        "console",
    ] {
        std::fs::create_dir_all(root.join(path)).unwrap();
    }
    install_claude(&root.join("bin/claude"));
    let executable = std::env::current_exe().unwrap();
    let command = if private_proc {
        // Keep other host tests and the developer's processes outside the
        // fixture's procfs. Its own processes still supply real kernel evidence.
        // The shell stays at PID 1 because daemon lease validation rejects it.
        // When unshare is killed, killing that shell tears down the namespace.
        CommandSpec::new("/usr/bin/unshare")
            .args([
                "--user",
                "--map-root-user",
                "--pid",
                "--fork",
                "--kill-child",
                "--mount-proc",
                "/bin/sh",
                "-c",
                r#""$@"; exit "$?""#,
                "fixture-init",
            ])
            .arg(executable)
            .env(
                OUTER_PID_NAMESPACE,
                std::fs::read_link("/proc/self/ns/pid").unwrap(),
            )
    } else {
        CommandSpec::new(executable)
    };
    let command = if console_cli {
        command.env("CAGENTS_TEST_CONSOLE_CLI", root.join("console/cagents"))
    } else {
        command
    };
    // Retained mode still requires its separate explicit opt-in. Ordinary
    // service fixtures continue using the local transport.
    let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
    let selector = if name.contains("::") {
        name.to_owned()
    } else {
        format!("host::agent_execution::tests::{name}")
    };
    let command = fixture_test::exact(command, &selector);
    let command = fixture_test::private_paths(command, root, &root.join("run"))
        .env(CHILD, name)
        .env(
            INHERITED_SCOPE,
            if Authority::from_environment() != Authority::default() {
                "present"
            } else {
                "absent"
            },
        )
        .env("CAGENTS_EXECUTION_FIXTURE", root)
        .env("TMPDIR", root.join("tmp"))
        .env(
            "PATH",
            if own_programs {
                format!("{0}/bin:{0}/tools", root.display())
            } else {
                format!("{}:/usr/bin:/bin", root.join("bin").display())
            },
        )
        .timeout(std::time::Duration::from_secs(120));
    #[cfg(target_os = "linux")]
    if own_programs {
        let tools = root.join("tools");
        std::fs::create_dir(&tools).unwrap();
        // What the fixture's launcher and the daemon need of the computer's.
        for name in ["busctl", "dirname", "git", "env", "sh"] {
            let system = Path::new("/usr/bin").join(name);
            if system.exists() {
                std::os::unix::fs::symlink(system, tools.join(name)).unwrap();
            }
        }
        set_shell_path(root, &["bin", "tools"]);
    }
    let output = fixture_test::run(&command);
    print!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    Some(directory)
}

pub(in crate::host) fn install_claude(path: &Path) {
    std::fs::write(path, r#"#!/bin/sh
set -eu
# Copies a conversation up to a message, once the test lets it.
case " $* " in
  *" --fork-session "*)
    for argument in "$@"; do
      case "$argument" in
        --resume=*) from=${argument#*=} ;;
        --session-id=*) new=${argument#*=} ;;
        --resume-session-at=*) at=${argument#*=} ;;
      esac
    done
    : > "$HOME/../copy-asked"
    while [ ! -e "$HOME/../copy-release" ]; do sleep 0.01; done
    rm "$HOME/../copy-release" "$HOME/../copy-asked"
    source=$(echo "${CLAUDE_CONFIG_DIR:-$HOME/.claude}"/projects/*/"$from.jsonl")
    sed "/\"uuid\":\"$at\"/q" "$source" > "$(dirname "$source")/$new.jsonl"
    printf '{"type":"result","subtype":"success","is_error":false,"session_id":"%s"}\n' "$new"
    exit
    ;;
esac
printf 'spawn\n' >> "$HOME/../spawns"
# The account of each, where it isn't the one of the CLI's own home.
printf '%s\n' "${CLAUDE_CONFIG_DIR:-}" >> "$HOME/../spawn-accounts"
# The latest provider, which a test can end as a crash ends it.
printf '%s\n' "$$" > "$HOME/../provider-pid"
pwd -P >> "$HOME/../directories"
printf '%s\n' "$@" > "$HOME/../claude-arguments"
# Refuses to run under an account a test spoils, or waits there.
[ ! -e "${CLAUDE_CONFIG_DIR:-/nonexistent}/refuse-start" ] || exit 4
# As above under any account, but only the first time.
if [ -e "$HOME/../refuse-start-once" ]; then
  rm "$HOME/../refuse-start-once"
  exit 4
fi
# Starts something that outlives it, but only the first time.
if [ -e "$HOME/../outlive-start-once" ]; then
  rm "$HOME/../outlive-start-once"
  sleep 300 </dev/null >/dev/null 2>&1 &
  printf '%s\n' "$!" > "$HOME/../survivor-pid"
fi
# Never gets ready, and ends with whatever ran it, but only the first time.
if [ -e "$HOME/../hold-start-once" ]; then
  mv "$HOME/../hold-start-once" "$HOME/../start-held"
  cat > /dev/null
  exit 4
fi
n=0
held=0
# The question the open turn waits on, if any.
asked=
taking=0
lifecycles=0
session=aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa
# Confirms the mode it was launched in, as Claude's initialize reply does.
confirmed='{}'
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session-id|--resume) shift; session=$1 ;;
    --session-id=*|--resume=*) session=${1#*=} ;;
    --permission-mode) shift; confirmed="{\"current_permission_mode\":\"$1\"}" ;;
  esac
  shift
done
# Starts in another one, as settings above its launch can have it.
if [ -e "$HOME/../starts-in-mode" ]; then
  confirmed="{\"current_permission_mode\":\"$(cat "$HOME/../starts-in-mode")\"}"
fi
if [ -e "$HOME/../runtime-settings" ]; then
  confirmed='{"current_permission_mode":"manual","model":"launch-model","models":[{"value":"updated-model","supportedEffortLevels":["high"]}],"fast_mode_state":"off"}'
fi
# A version that takes messages during a turn.
if [ -e "$HOME/../takes-steers" ]; then
  confirmed='{"claude_code_version":"2.1.325"}'
  lifecycles=1
fi
# Keeps the history a test gives each new conversation, where Claude does.
if [ -e "$HOME/../new-history" ]; then
  history="${CLAUDE_CONFIG_DIR:-$HOME/.claude}/projects/$(pwd -P | sed 's/[^[:alnum:]]/-/g')"
  mkdir -p "$history"
  [ -e "$history/$session.jsonl" ] || cp "$HOME/../new-history" "$history/$session.jsonl"
fi
while IFS= read -r frame; do
  case "$frame" in
    *'"type":"control_request"'*)
      if [ -e "$HOME/../runtime-settings" ]; then
        printf '%s\n' "$frame" >> "$HOME/../settings-frames"
      fi
      case "$frame" in
        *'"subtype":"interrupt"'*)
          printf 'interrupt\n' >> "$HOME/../interrupts"
          # Let the retry fixture leave the first Stop unanswered.
          if [ "$held" = 1 ] && [ -e "$HOME/../withhold-first-interrupt" ]; then
            rm "$HOME/../withhold-first-interrupt"
            continue
          fi
          # A turn left open ends as Claude ends an interrupted one.
          if [ "$held" = 1 ]; then
            held=0
            taking=0
            # It takes back what it asked, which would keep the chat at work.
            if [ -n "$asked" ]; then
              printf '{"type":"control_cancel_request","request_id":"%s"}\n' "$asked"
              asked=
            fi
            printf '{"type":"result","uuid":"interrupted-%s","subtype":"success","is_error":false,"terminal_reason":"aborted_streaming","session_id":"%s"}\n' "$n" "$session"
          fi
          ;;
      esac
      id=${frame#*'"request_id":"'}
      id=${id%%'"'*}
      result=$confirmed
      if [ -e "$HOME/../compact-provider" ]; then
        result='{"commands":[{"name":"compact","builtin":true}]}'
      fi
      if [ -e "$HOME/../runtime-settings" ]; then
        case "$frame" in
          *'"subtype":"initialize"'*) ;;
          *) result='{}' ;;
        esac
      fi
      # Refuses the setting a test names, under the account it spoils.
      if [ -e "${CLAUDE_CONFIG_DIR:-/nonexistent}/refuse-setting" ]; then
        case "$frame" in
          *"\"subtype\":\"$(cat "$CLAUDE_CONFIG_DIR/refuse-setting")\""*)
            printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"not now"}}\n' "$id"
            : > "$HOME/../setting-refused"
            continue
            ;;
        esac
      fi
      case "$frame" in
        # Stay in initialization until the test releases the provider.
        *'"subtype":"initialize"'*)
          if [ -e "$HOME/../hold-initialize" ] || [ -e "${CLAUDE_CONFIG_DIR:-/nonexistent}/hold-initialize" ]; then
            while [ ! -e "$HOME/../initialize-release" ]; do sleep 0.01; done
          fi
          ;;
        # Ends the subagent COURIER_BACKGROUND left at work.
        *'"subtype":"stop_task"'*'"courier-agent"'*|*'"courier-agent"'*'"subtype":"stop_task"'*)
          printf 'stopped\n' >> "$HOME/../stopped-tasks"
          printf '{"type":"system","subtype":"task_notification","uuid":"courier-child-stopped","task_id":"courier-agent","tool_use_id":"courier-child","status":"stopped","summary":"Stopped"}\n'
          ;;
        # Ends the subagent SIGNED_OUT_BEHIND_SUBAGENT left at work.
        *'"subtype":"stop_task"'*'"signed-out-agent"'*|*'"signed-out-agent"'*'"subtype":"stop_task"'*)
          printf 'stopped\n' >> "$HOME/../stopped-tasks"
          printf '{"type":"system","subtype":"task_notification","uuid":"signed-out-child-stopped","task_id":"signed-out-agent","tool_use_id":"signed-out-child","status":"stopped","summary":"Stopped"}\n'
          ;;
        # Its login works once the person has signed in again.
        *'"subtype":"get_usage"'*)
          if [ -e "$HOME/../signed-in" ]; then
            result='{"rate_limits_available":false}'
          fi
          ;;
        # Records each permission mode it is given. Ends instead under an
        # account a test spoils, which can't start another from then on.
        *'"subtype":"set_permission_mode"'*)
          if [ -e "${CLAUDE_CONFIG_DIR:-/nonexistent}/end-at-mode" ]; then
            mv "$CLAUDE_CONFIG_DIR/end-at-mode" "$CLAUDE_CONFIG_DIR/refuse-start"
            exit 4
          fi
          mode=${frame#*'"mode":"'}
          printf '%s\n' "${mode%%'"'*}" >> "$HOME/../permission-modes"
          # A process takes this mode only when launched for it.
          if [ "${mode%%'"'*}" = bypassPermissions ] && [ -e "$HOME/../refuse-unlaunched-bypass" ]; then
            printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"not launched for it","error_code":"bypass_not_launched"}}\n' "$id"
            continue
          fi
          ;;
        # Report the context usage a test supplies.
        *'"subtype":"get_context_usage"'*)
          if [ -e "$HOME/../context-usage" ]; then
            result=$(cat "$HOME/../context-usage")
          fi
          ;;
        # Answer background settings-watcher refreshes with valid empty settings.
        *'"subtype":"get_settings"'*)
          result='{"effective":{},"sources":[]}'
          ;;
      esac
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":%s}}\n' "$id" "$result"
      ;;
    *'"type":"control_response"'*)
      # The answer to a permission request raised below finishes its turn;
      # a background one is only recorded, since its turn already ended.
      case "$frame" in
        *'"background-'*)
          case "$frame" in
            *'"behavior":"allow"'*) printf 'allow\n' >> "$HOME/../decisions" ;;
            *) printf 'deny\n' >> "$HOME/../decisions" ;;
          esac
          continue
          ;;
      esac
      case "$frame" in
        # An approved plan names the mode the session goes on in.
        *'"behavior":"allow"'*'"mode":"'*)
          mode=${frame#*'"mode":"'}
          printf 'allow %s\n' "${mode%%'"'*}" >> "$HOME/../decisions"
          ;;
        *'"behavior":"allow"'*) printf 'allow\n' >> "$HOME/../decisions" ;;
        *) printf 'deny\n' >> "$HOME/../decisions" ;;
      esac
      held=0
      asked=
      printf '{"type":"assistant","uuid":"message-%s","message":{"id":"message-%s","role":"assistant","content":[{"type":"text","text":"SERVICE_RESULT_%s"}],"usage":{"input_tokens":7,"output_tokens":3}}}\n' "$n" "$n" "$n"
      printf '{"type":"result","uuid":"result-%s","subtype":"success","is_error":false,"session_id":"%s","usage":{"input_tokens":7,"output_tokens":3}}\n' "$n" "$session"
      ;;
    *'"type":"user"'*)
      # The open turn takes what comes meanwhile, unless that says to drop it,
      # and ends once told to.
      if [ "$taking" = 1 ]; then
        id=${frame#*'"uuid":"'}
        id=${id%%'"'*}
        printf '%s\n' "$frame" >> "$HOME/../steered-frames"
        taken=started
        case "$frame" in *DROP_IT*) taken=discarded ;; esac
        printf '{"type":"command_lifecycle","command_uuid":"%s","state":"%s","session_id":"%s"}\n' "$id" "$taken" "$session"
        case "$frame" in
          *END_THE_TURN*)
            held=0
            taking=0
            printf '{"type":"assistant","uuid":"message-%s","message":{"id":"message-%s","role":"assistant","content":[{"type":"text","text":"SERVICE_RESULT_%s"}],"usage":{"input_tokens":7,"output_tokens":3}}}\n' "$n" "$n" "$n"
            printf '{"type":"result","uuid":"result-%s","subtype":"success","is_error":false,"session_id":"%s","usage":{"input_tokens":7,"output_tokens":3}}\n' "$n" "$session"
            ;;
        esac
        continue
      fi
      n=$((n + 1))
      if [ -e "$HOME/../runtime-settings" ]; then
        printf 'first prompt\n' >> "$HOME/../settings-frames"
      fi
      printf 'prompt\n' >> "$HOME/../prompts"
      if [ -e "$HOME/../capture-user-frames" ]; then
        printf '%s\n' "$frame" >> "$HOME/../user-frames"
      fi
      if [ "$lifecycles" = 1 ]; then
        id=${frame#*'"uuid":"'}
        printf '{"type":"command_lifecycle","command_uuid":"%s","state":"started","session_id":"%s"}\n' "${id%%'"'*}" "$session"
      fi
      # Refuses whatever it is asked, as an account that is out does.
      [ ! -e "$HOME/../out-of-usage" ] || frame="$frame USAGE_LIMIT"
      # Read the prompt, then exit cleanly without a result.
      [ ! -e "$HOME/../exit-before-result" ] || exit 0
      # Says something, then crashes in the middle of the turn.
      if [ -e "$HOME/../crash-mid-turn" ]; then
        printf '{"type":"assistant","uuid":"half-%s","message":{"id":"half-%s","role":"assistant","content":[{"type":"text","text":"HALF_OF_THE_WORK"}],"usage":{"input_tokens":7,"output_tokens":3}}}\n' "$n" "$n"
        exit 3
      fi
      case "$frame" in
        *'"/compact"'*)
          if [ -e "$HOME/../compact-provider" ]; then
            printf 'compact\n' >> "$HOME/../compactions"
            printf '{"type":"system","subtype":"status","status":"compacting"}\n'
            printf '{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual"}}\n'
          fi
          ;;
      esac
      case "$frame" in
        # Records the order queued work reaches the provider; carrying on
        # a turn an update stopped comes first, as 0.
        *QUEUE_ORDER_*)
          order=${frame#*QUEUE_ORDER_}
          printf '%s\n' "${order%%[!0-9]*}" >> "$HOME/../order"
          ;;
        *'carry on with the task from where you left off'*)
          printf '0\n' >> "$HOME/../order"
          ;;
      esac
      case "$frame" in
        # Ends the provider mid-turn, as a usage limit does.
        *EXIT_NOW*) exit 3 ;;
        # Refuses the turn as Claude does when the login has run out.
        *SIGNED_OUT*)
          case "$frame" in
            *SIGNED_OUT_ONCE_RELEASED*)
              printf '{"type":"assistant","uuid":"before-sign-out-%s","message":{"id":"before-sign-out-%s","role":"assistant","content":[{"type":"text","text":"WORK_BEFORE_SIGN_OUT"}],"usage":{"input_tokens":5,"output_tokens":2}}}\n' "$n" "$n"
              : > "$HOME/../turn-open"
              attempts=0
              while [ ! -e "$HOME/../limit-release" ]; do
                attempts=$((attempts + 1))
                [ "$attempts" -lt 1000 ] || exit 1
                sleep 0.01
              done
              ;;
            # A subagent stays listed as working until it is stopped.
            *SIGNED_OUT_BEHIND_SUBAGENT*)
              printf '{"type":"assistant","uuid":"launch-child","message":{"id":"launch-child","role":"assistant","content":[{"type":"tool_use","id":"signed-out-child","name":"Agent","input":{"run_in_background":true}}]}}\n'
              printf '{"type":"user","uuid":"child-launch-result","tool_use_result":{"status":"async_launched","agentId":"signed-out-agent"},"message":{"content":[{"type":"tool_result","tool_use_id":"signed-out-child","content":"Launched"}]}}\n'
              printf '{"type":"system","subtype":"task_started","task_id":"signed-out-agent","tool_use_id":"signed-out-child","task_type":"local_agent"}\n'
              ;;
          esac
          refused='Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again'
          printf '{"type":"assistant","uuid":"refused-%s","error":"authentication_failed","message":{"id":"refused-%s","role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"%s"}]}}\n' "$n" "$n" "$refused"
          printf '{"type":"result","uuid":"result-%s","subtype":"success","is_error":true,"result":"%s","session_id":"%s","usage":{"input_tokens":0,"output_tokens":0}}\n' "$n" "$refused" "$session"
          continue
          ;;
        # Refuses the turn as Claude does when the account is out of usage.
        *USAGE_LIMIT*)
          case "$frame" in
            # Works until it is told to run out.
            *LIMIT_ONCE_RELEASED*)
              printf '{"type":"assistant","uuid":"before-limit-%s","message":{"id":"before-limit-%s","role":"assistant","content":[{"type":"text","text":"WORK_BEFORE_THE_LIMIT"}],"usage":{"input_tokens":5,"output_tokens":2}}}\n' "$n" "$n"
              : > "$HOME/../turn-open"
              attempts=0
              while [ ! -e "$HOME/../limit-release" ]; do
                attempts=$((attempts + 1))
                [ "$attempts" -lt 1000 ] || exit 1
                sleep 0.01
              done
              ;;
            # A subagent goes on in the background until it is released.
            # A wakeup the provider keeps itself is an hour away.
            *LIMIT_BEFORE_WAKEUP*)
              printf '{"type":"assistant","uuid":"set-wakeup","message":{"id":"set-wakeup","role":"assistant","content":[{"type":"tool_use","id":"wakeup","name":"ScheduleWakeup","input":{"delaySeconds":3600,"reason":"watching CI","prompt":"check CI"}}]}}\n'
              printf '{"type":"user","uuid":"wakeup-set","tool_use_result":{"clampedDelaySeconds":3600,"wasClamped":false},"message":{"content":[{"type":"tool_result","tool_use_id":"wakeup","content":"Next wakeup scheduled"}]}}\n'
              ;;
            *LIMIT_BEHIND_SUBAGENT*)
              printf '{"type":"assistant","uuid":"launch-child","message":{"id":"launch-child","role":"assistant","content":[{"type":"tool_use","id":"limited-child","name":"Agent","input":{"run_in_background":true}}]}}\n'
              printf '{"type":"user","uuid":"child-launch-result","tool_use_result":{"status":"async_launched","agentId":"limited-agent"},"message":{"content":[{"type":"tool_result","tool_use_id":"limited-child","content":"Launched"}]}}\n'
              printf '{"type":"system","subtype":"task_started","task_id":"limited-agent","tool_use_id":"limited-child","task_type":"local_agent"}\n'
              ;;
          esac
          limit="You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)"
          case "$frame" in
            # As Codex reports a turn it refused before it began.
            *USAGE_LIMIT_BEFORE_TURN*) limit='Codex RPC error: usage limit reached' ;;
          esac
          case "$frame" in
            # Names its conversation only once it is told to.
            *LIMIT_BEFORE_SESSION*)
              printf '{"type":"result","uuid":"result-%s","subtype":"success","is_error":true,"result":"%s","usage":{"input_tokens":0,"output_tokens":0}}\n' "$n" "$limit"
              attempts=0
              while [ ! -e "$HOME/../name-session" ]; do
                attempts=$((attempts + 1))
                [ "$attempts" -lt 1000 ] || exit 1
                sleep 0.01
              done
              printf '{"type":"system","subtype":"session_state_changed","state":"idle","session_id":"%s"}\n' "$session"
              continue
              ;;
          esac
          printf '{"type":"result","uuid":"result-%s","subtype":"success","is_error":true,"result":"%s","session_id":"%s","usage":{"input_tokens":0,"output_tokens":0}}\n' "$n" "$limit" "$session"
          case "$frame" in
            *LIMIT_BEHIND_SUBAGENT*)
              attempts=0
              while [ ! -e "$HOME/../subagent-release" ]; do
                attempts=$((attempts + 1))
                [ "$attempts" -lt 1000 ] || exit 1
                sleep 0.01
              done
              printf '{"type":"system","subtype":"task_notification","uuid":"limited-child-done","task_id":"limited-agent","tool_use_id":"limited-child","status":"completed","summary":"Done"}\n'
              # Then begins a turn by itself to read what that came to, which
              # the account refuses too where the test says so.
              if [ -e "$HOME/../reads-reports" ]; then
                attempts=0
                while [ ! -e "$HOME/../report-turn" ]; do
                  attempts=$((attempts + 1))
                  [ "$attempts" -lt 1000 ] || exit 1
                  sleep 0.01
                done
                printf '{"type":"user","uuid":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb","session_id":"%s","promptSource":"system","turnOrigin":"task_notification","origin":{"kind":"task-notification"},"message":{"role":"user","content":"<task-notification><task-id>limited-agent</task-id><status>completed</status><summary>Agent finished</summary><result>Done</result></task-notification>"}}\n' "$session"
                printf '{"type":"stream_event","uuid":"report-start","event":{"type":"message_start","message":{"id":"report-message","usage":{"input_tokens":7}}}}\n'
                failed=false
                said=Read
                if [ -s "$HOME/../report-turn" ]; then
                  failed=true
                  said=$limit
                fi
                printf '{"type":"result","uuid":"report-result","subtype":"success","is_error":%s,"result":"%s","session_id":"%s","usage":{"input_tokens":0,"output_tokens":0}}\n' "$failed" "$said" "$session"
              fi
              ;;
          esac
          continue
          ;;
      esac
      # Refuses the turn as a provider does for a sign-in that ended, a
      # model with no capacity, or a network it can't get through.
      for refusal in 'SIGNED_OUT Invalid API key · Please run /login' 'NO_CAPACITY Selected model is at capacity. Please try a different model.' 'NO_NETWORK API Error: Unable to connect to API (ConnectionRefused)'; do
        name=${refusal%% *}
        case "$frame" in
          *"$name"*) ;;
          *) continue ;;
        esac
        printf '{"type":"result","uuid":"result-%s","subtype":"success","is_error":true,"result":"%s","session_id":"%s","usage":{"input_tokens":0,"output_tokens":0}}\n' "$n" "${refusal#* }" "$session"
        continue 2
      done
      case "$frame" in
        # Leaves the turn open until it is interrupted.
        *HOLD_UNTIL_INTERRUPT*)
          held=1
          # A tool that outlives its provider, in the provider's group.
          if [ -e "$HOME/../leave-survivor" ]; then
            sleep 300 </dev/null >/dev/null 2>&1 &
            printf '%s\n' "$!" > "$HOME/../survivor-pid"
          fi
          : > "$HOME/../turn-open"
          continue
          ;;
        # Works on one turn that takes messages, as `taking` says.
        *HOLD_TAKING_MESSAGES*)
          held=1
          taking=1
          printf '{"type":"stream_event","uuid":"taking-%s","event":{"type":"message_start","message":{"id":"taking-%s","usage":{"input_tokens":7}}}}\n' "$n" "$n"
          : > "$HOME/../turn-open"
          continue
          ;;
        *HOLD_CLEANUP_BUSY*)
          : > "$HOME/../cleanup-busy"
          attempts=0
          while [ ! -e "$HOME/../cleanup-release" ]; do
            attempts=$((attempts + 1))
            [ "$attempts" -lt 1000 ] || exit 1
            sleep 0.01
          done
          ;;
        *COURIER_BACKGROUND*)
          printf '{"type":"assistant","uuid":"launch-child","message":{"id":"launch-child","role":"assistant","content":[{"type":"tool_use","id":"courier-child","name":"Agent","input":{"run_in_background":true}}]}}\n'
          printf '{"type":"user","uuid":"child-launch-result","tool_use_result":{"status":"async_launched","agentId":"courier-agent"},"message":{"content":[{"type":"tool_result","tool_use_id":"courier-child","content":"Launched"}]}}\n'
          printf '{"type":"system","subtype":"task_started","task_id":"courier-agent","tool_use_id":"courier-child","task_type":"local_agent"}\n'
          : > "$HOME/../courier-busy"
          attempts=0
          while [ ! -e "$HOME/../courier-release" ]; do
            attempts=$((attempts + 1))
            [ "$attempts" -lt 500 ] || exit 1
            sleep 0.01
          done
          ;;
      esac
      case "$frame" in
        *START_DETACHED_WORK*)
          /usr/bin/setsid /bin/sh -c 'printf "%s\n" "$$" > "$1"; exec sleep 30' fixture "$HOME/../detached-pid" </dev/null >/dev/null 2>&1 &
          ;;
        # A command goes on in the background once the turn is over.
        *LEAVE_DEV_SERVER*)
          printf '{"type":"system","subtype":"background_tasks_changed","uuid":"dev-server","tasks":[{"task_id":"dev-server","task_type":"local_bash","description":"Dev server"}]}\n'
          ;;
        *BACKGROUND_PERMISSION*)
          # A background subagent asks, then the main turn ends without it.
          printf '{"type":"control_request","request_id":"background-%s","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"tool-%s","input":{"command":"true"}}}\n' "$n" "$n"
          ;;
        *BACKGROUND_PLAN*)
          printf '{"type":"control_request","request_id":"background-plan-%s","request":{"subtype":"can_use_tool","tool_name":"ExitPlanMode","tool_use_id":"tool-%s","requires_user_interaction":true,"input":{"plan":"1. Edit"}}}\n' "$n" "$n"
          ;;
      esac
      case "$frame" in
        *ASK_PERMISSION*)
          held=1
          asked=permission-$n
          printf '{"type":"control_request","request_id":"%s","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"tool-%s","input":{"command":"true"}}}\n' "$asked" "$n"
          continue
          ;;
        # One that can be answered for the rest of the session.
        *ASK_LASTING*)
          held=1
          asked=lasting-$n
          printf '{"type":"control_request","request_id":"%s","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"tool-%s","input":{"command":"true"},"permission_suggestions":[{"type":"addRules","behavior":"allow","destination":"localSettings","rules":[{"toolName":"Bash","ruleContent":"true"}]}]}}\n' "$asked" "$n"
          continue
          ;;
        *ASK_PLAN*)
          held=1
          asked=plan-$n
          printf '{"type":"control_request","request_id":"%s","request":{"subtype":"can_use_tool","tool_name":"ExitPlanMode","tool_use_id":"tool-%s","requires_user_interaction":true,"input":{"plan":"1. Edit"}}}\n' "$asked" "$n"
          continue
          ;;
      esac
      printf '{"type":"assistant","uuid":"message-%s","message":{"id":"message-%s","role":"assistant","content":[{"type":"text","text":"SERVICE_RESULT_%s"}],"usage":{"input_tokens":7,"output_tokens":3}}}\n' "$n" "$n" "$n"
      printf '{"type":"result","uuid":"result-%s","subtype":"success","is_error":false,"session_id":"%s","usage":{"input_tokens":7,"output_tokens":3}}\n' "$n" "$session"
      case "$frame" in
        # Adds to the transcript once the turn is over, starting no other.
        *TRAILING_OUTPUT*)
          (
            attempts=0
            while [ ! -e "$HOME/../trailing-output" ]; do
              attempts=$((attempts + 1))
              [ "$attempts" -lt 1000 ] || exit 1
              sleep 0.01
            done
            for part in 1 2 3 4; do
              printf '{"type":"system","subtype":"local_command_output","uuid":"trailing-%s","content":"Trailing output"}\n' "$part"
              sleep 0.1
            done
          ) &
          ;;
        *SELF_RESUMED_TURN*)
          attempts=0
          while [ ! -e "$HOME/../resume-turn" ]; do
            attempts=$((attempts + 1))
            [ "$attempts" -lt 1000 ] || exit 1
            sleep 0.01
          done
          printf '{"type":"stream_event","uuid":"resumed-start","event":{"type":"message_start","message":{"id":"resumed-message","usage":{"input_tokens":7}}}}\n'
          attempts=0
          while [ ! -e "$HOME/../resume-result" ]; do
            attempts=$((attempts + 1))
            [ "$attempts" -lt 1000 ] || exit 1
            sleep 0.01
          done
          printf '{"type":"result","uuid":"resumed-result","subtype":"success","is_error":false,"session_id":"%s","usage":{"input_tokens":7,"output_tokens":3}}\n' "$session"
          ;;
      esac
      ;;
  esac
done
"#).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// A candidate no session wrote, in a channel of `project`.
fn candidate_in_a_channel(
    host: &SharedHost,
    project: &Path,
) -> (crate::candidates::Candidate, crate::model::ChannelId) {
    let channel = crate::model::ChannelId::new();
    registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .apply(&ModelEdit::CreateChannel {
            id: channel,
            repository: project.to_owned(),
            title: "Candidate".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    let candidate = crate::candidates::Candidate {
        id: uuid::Uuid::new_v4(),
        title: "Candidate".into(),
        description: "Candidate description".into(),
        project: project.to_owned(),
        worktree: project.to_owned(),
        branch: "topic".into(),
        base_branch: "main".into(),
        author: None,
        created_ms: 1,
        updated_ms: 1,
        state: crate::candidates::State::Open,
        channel: Some(channel),
        last_viewed_ms: None,
        worktree_gone: false,
        session_ended: false,
    };
    (candidate, channel)
}

#[test]
fn candidate_feedback_starts_one_session_in_its_channel_with_only_the_users_text() {
    use crate::{candidates::FeedbackDelivery, host::candidates::SentFeedback};

    if isolated("candidate_feedback_starts_one_session_in_its_channel_with_only_the_users_text")
        .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    std::fs::write(root.join("capture-user-frames"), "").unwrap();
    let project = root.join("project");
    let registry = registry(&host).unwrap();
    let (candidate, channel) = candidate_in_a_channel(&host, &project);
    let feedback_id = uuid::Uuid::new_v4();
    let text = format!(
        "Candidate {}\n\nsrc/lib.rs:4\nPlease simplify this.",
        candidate.id
    );
    let feedback = candidates::FeedbackText::plain(&text);
    let FeedbackDelivery::Started { agent, .. } = candidates::deliver_new(
        &host,
        &candidate,
        channel,
        &SentFeedback {
            id: feedback_id,
            by: None,
            authority: &Authority::default(),
        },
        &feedback,
        None,
        None,
    )
    .unwrap() else {
        panic!("feedback agent was not accepted");
    };
    let run = registry.lock().unwrap().latest_agent_run(agent).unwrap();
    assert_eq!(settled(&host, run.id).state, State::Succeeded);
    let accepted = registry.lock().unwrap().agent(agent).unwrap();
    let session = accepted.session.unwrap().id();
    assert_eq!(accepted.spec.target.directory, project);
    assert_eq!(accepted.spec.target.channel(), Some(channel));
    assert_eq!(accepted.spec.provider, Provider::Claude);
    assert_eq!(
        accepted.spec.account,
        Some(Account::system(Provider::Claude).id())
    );
    assert_eq!(
        candidates::previous_new_feedback(
            &host,
            &candidate,
            None,
            feedback_id,
            &feedback,
            None,
            None
        )
        .unwrap(),
        Some(FeedbackDelivery::Started {
            agent,
            session: Some(session)
        }),
    );
    let frames = std::fs::read_to_string(root.join("user-frames")).unwrap();
    let frames: Vec<serde_json::Value> = frames
        .lines()
        .map(|frame| serde_json::from_str(frame).unwrap())
        .collect();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["origin"]["kind"], "human");
    assert_eq!(
        frames[0]["message"]["content"],
        serde_json::json!([{"type": "text", "text": text}])
    );
    close(&host, &Authority::default(), agent).unwrap();
}

/// Where nobody chose an agent, one that needs signing in again gives way to
/// one that can answer.
#[test]
fn new_candidate_feedback_starts_on_an_agent_that_is_signed_in() {
    use crate::account::{
        UsageSnapshot, UsageStatus,
        cache::{Cache, Entry},
    };

    if isolated("new_candidate_feedback_starts_on_an_agent_that_is_signed_in").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    let codex = root.join("bin/codex");
    std::fs::write(&codex, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (candidate, _) = candidate_in_a_channel(&host, &root.join("project"));
    let signed = |provider, status| {
        let now = crate::chat::now_ms().unwrap();
        let entry = Entry {
            identity: None,
            snapshot: UsageSnapshot::state(status, "", now),
            inventory_observed_at: None,
        };
        let cache = Cache::installation().unwrap();
        (cache.store_account(&Account::system(provider), entry)).unwrap();
    };
    let chosen = || candidates::choose_provider(&host, &candidate, None, None).unwrap();
    signed(Provider::Claude, UsageStatus::NeedsLogin);
    assert_eq!(chosen(), Provider::Codex);
    signed(Provider::Claude, UsageStatus::Ok);
    signed(Provider::Codex, UsageStatus::NeedsLogin);
    assert_eq!(chosen(), Provider::Claude);
}

#[test]
fn owning_close_retires_a_restored_chat_without_a_ui_subscriber() {
    if isolated("owning_close_retires_a_restored_chat_without_a_ui_subscriber").is_some() {
        return;
    }
    let (host, request, _) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap();
    let HostedSession::Chat(model_source) = agent.session.unwrap() else {
        panic!("fixture did not create a native chat");
    };
    // The fake provider confirms its selected UUID only after the first user
    // frame, after the fresh launch descriptor has been bound in the model.
    assert_eq!(model_source.launch.session_id, None);
    let id = model_source.id;
    let handle = {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&id).unwrap();
        // Startup restoration has no UI attachment. In particular, execution
        // ownership is not represented by a synthetic client-zero subscriber.
        record.stream().subscribers.clear();
        let confirmed = record
            .handle()
            .confirmed_session_id()
            .expect("settled provider UUID");
        record.set_launch_session_id(Some(confirmed));
        assert_ne!(
            record.session().launch.session_id,
            model_source.launch.session_id
        );
        assert!(crate::agent_execution::same_chat_process(
            &record.session(),
            &model_source
        ));
        record.handle()
    };
    let refusal = super::super::chat::process(&host, 0, ClientRequest::ChatClose { chat_id: id })
        .expect_err("unattached UI close unexpectedly succeeded");
    assert_eq!(
        refusal.code,
        crate::terminal_ipc::ProtocolErrorCode::PermissionDenied
    );
    assert!(refusal.message.contains("not attached"), "{refusal:?}");
    assert!(!handle.is_completed());
    assert!(
        host.lock().unwrap().chats[&id]
            .stream()
            .subscribers
            .is_empty()
    );
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );

    let reply = process(
        &host,
        Authority::default(),
        Operation::Close(accepted.agent.id),
    )
    .expect("authenticated owning Close must not require UI subscription");
    let Reply::Closed(closed) = reply else {
        panic!("unexpected close reply: {reply:?}")
    };
    assert!(closed.closed);
    assert!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
    assert!(!host.lock().unwrap().chats.contains_key(&id));
    assert!(
        handle.is_completed(),
        "owning Close did not retire the exact provider"
    );
}

#[test]
fn owning_close_refuses_a_current_chat_outside_the_model_process_identity() {
    if isolated("owning_close_refuses_a_current_chat_outside_the_model_process_identity").is_some()
    {
        return;
    }
    let (host, request, _) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap();
    let id = agent.session.unwrap().id();
    let (original, handle) = {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&id).unwrap();
        record.stream().subscribers.clear();
        let original = record.session();
        record.with_session_mut(|session| {
            session
                .launch
                .recipe
                .environment
                .insert("CAGENTS_FIXTURE_CHANGED_OWNER".into(), "different".into());
        });
        (original, record.handle())
    };
    let error = process(
        &host,
        Authority::default(),
        Operation::Close(accepted.agent.id),
    )
    .unwrap_err();
    assert!(error.contains("ownership changed"), "{error}");
    assert!(!handle.is_completed());
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
    assert!(host.lock().unwrap().chats.contains_key(&id));
    handle.command(Command::Refresh).unwrap();
    host.lock()
        .unwrap()
        .chats
        .get_mut(&id)
        .unwrap()
        .set_session_for_test(original);
    assert!(
        matches!(process(&host, Authority::default(), Operation::Close(accepted.agent.id)).unwrap(), Reply::Closed(agent) if agent.closed)
    );
}

#[test]
fn captured_owning_close_refuses_a_distinct_proxy_for_the_same_retained_actor() {
    if isolated("captured_owning_close_refuses_a_distinct_proxy_for_the_same_retained_actor")
        .is_some()
    {
        return;
    }
    let (host, request, _) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap();
    let HostedSession::Chat(source) = agent.session.unwrap() else {
        panic!("not a chat")
    };
    let (first, second) = chat::runtime::Handle::fixture_remote_attachment_pair();
    assert!(first.same_actor(&second));
    assert_eq!(first.actor_identity(), second.actor_identity());
    assert!(!first.same_attachment(&second));
    let (target, real_handle, session, instance) = {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&source.id).unwrap();
        let real_handle = record.handle();
        record.set_handle_for_test(first);
        let session = record.session();
        let instance = record.execution_instance();
        let target = super::super::chat::CloseTarget::for_execution(
            &state,
            &state.chats[&source.id],
            &source,
        )
        .unwrap();
        (target, real_handle, session, instance)
    };
    // This is an owning-entry counterfactual, not an actual helper adoption:
    // replacing only Arc allocation must revoke the captured close capability.
    host.lock()
        .unwrap()
        .chats
        .get_mut(&source.id)
        .unwrap()
        .set_handle_for_test(second.clone());
    let error = super::super::chat::close_captured(&host, target).unwrap_err();
    assert_eq!(
        error.code,
        crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable,
        "{error:?}"
    );
    {
        let state = host.lock().unwrap();
        let record = &state.chats[&source.id];
        assert_eq!(record.session(), session);
        assert_eq!(record.execution_instance(), instance);
        assert!(record.handle().same_attachment(&second));
    }
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
    assert!(!real_handle.is_completed());
    real_handle.command(Command::Refresh).unwrap();
    host.lock()
        .unwrap()
        .chats
        .get_mut(&source.id)
        .unwrap()
        .set_handle_for_test(real_handle.clone());
    assert!(
        matches!(process(&host, Authority::default(), Operation::Close(accepted.agent.id)).unwrap(), Reply::Closed(agent) if agent.closed)
    );
    assert!(real_handle.is_completed());
}

#[test]
fn blocking_owning_close_preserves_a_replacement_installed_during_provider_join() {
    if isolated("blocking_owning_close_preserves_a_replacement_installed_during_provider_join")
        .is_some()
    {
        return;
    }
    use chat::protocol::{Adapter, ProcessSpec, Step, TransportSpec};
    struct BlockingDrop {
        entered: std::sync::mpsc::SyncSender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }
    impl Adapter for BlockingDrop {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    impl Drop for BlockingDrop {
        fn drop(&mut self) {
            // A disconnected test owner cancels this barrier. The deadline
            // also bounds cleanup if an assertion unwinds inside thread::scope.
            if self.entered.send(()).is_ok() {
                let _ = self.release.recv_timeout(Duration::from_secs(10));
            }
        }
    }
    struct ReleaseOnDrop(Option<std::sync::mpsc::SyncSender<()>>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.try_send(());
            }
        }
    }
    let (host, request, path) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap();
    let HostedSession::Chat(source) = agent.session.unwrap() else {
        panic!("not a chat")
    };
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: path.parent().unwrap().join("project"),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let mut initial = Step::default();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let blocking = chat::runtime::Handle::start(
        spec,
        Box::new(BlockingDrop {
            entered: entered_tx,
            release: release_rx,
        }),
        initial,
        store,
        None,
        |_| {},
    )
    .unwrap();
    let (target, successor, original_source, original_instance) = {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&source.id).unwrap();
        let successor = record.handle();
        record.set_handle_for_test(blocking.clone());
        let original_source = record.session();
        let original_instance = record.execution_instance();
        let target = super::super::chat::CloseTarget::for_execution(
            &state,
            &state.chats[&source.id],
            &source,
        )
        .unwrap();
        (target, successor, original_source, original_instance)
    };
    let replacement_instance = uuid::Uuid::new_v4();
    std::thread::scope(|scope| {
        // This guard drops on every assertion/receive failure before scope
        // joins its worker, so teardown need not wait for the fallback timeout.
        let mut release = ReleaseOnDrop(Some(release_tx));
        let worker = scope.spawn(|| super::super::chat::close_captured(&host, target));
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("actor worker never entered adapter Drop during close join");
        assert!(
            !worker.is_finished(),
            "close returned before its actor worker joined"
        );
        assert!(
            blocking.is_completed(),
            "old actor did not finish its actual process teardown"
        );
        {
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&source.id).unwrap();
            record.set_handle_for_test(successor.clone());
            record.set_execution_instance_for_test(replacement_instance);
        }
        release.0.take().unwrap().send(()).unwrap();
        let error = worker.join().unwrap().unwrap_err();
        assert!(error.message.contains("thread changed"), "{error:?}");
    });
    {
        let state = host.lock().unwrap();
        let record = &state.chats[&source.id];
        assert_eq!(record.session(), original_source);
        assert_eq!(record.execution_instance(), replacement_instance);
        assert!(record.handle().same_attachment(&successor));
    }
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
    assert!(!successor.is_completed());
    successor.command(Command::Refresh).unwrap();
    // Restore the fixture generation solely for its normal authenticated cleanup.
    host.lock()
        .unwrap()
        .chats
        .get_mut(&source.id)
        .unwrap()
        .set_execution_instance_for_test(original_instance);
    assert!(
        matches!(process(&host, Authority::default(), Operation::Close(accepted.agent.id)).unwrap(), Reply::Closed(agent) if agent.closed)
    );
    assert!(successor.is_completed());
}

#[test]
fn captured_owning_close_refuses_a_replaced_host_execution_instance() {
    if isolated("captured_owning_close_refuses_a_replaced_host_execution_instance").is_some() {
        return;
    }
    let (host, request, _) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap();
    let HostedSession::Chat(source) = agent.session.unwrap() else {
        panic!("not a chat")
    };
    let (target, handle, original_instance) = {
        let state = host.lock().unwrap();
        let record = &state.chats[&source.id];
        (
            super::super::chat::CloseTarget::for_execution(&state, record, &source).unwrap(),
            record.handle(),
            record.execution_instance(),
        )
    };
    // A deterministic generation cutpoint: keep the same ID and attachment so
    // the execution-instance fence, independently, must reject this capability.
    host.lock()
        .unwrap()
        .chats
        .get_mut(&source.id)
        .unwrap()
        .set_execution_instance_for_test(uuid::Uuid::new_v4());
    let error = super::super::chat::close_captured(&host, target).unwrap_err();
    assert_eq!(
        error.code,
        crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable,
        "{error:?}"
    );
    assert!(!handle.is_completed());
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
    handle.command(Command::Refresh).unwrap();
    host.lock()
        .unwrap()
        .chats
        .get_mut(&source.id)
        .unwrap()
        .set_execution_instance_for_test(original_instance);
    assert!(
        matches!(process(&host, Authority::default(), Operation::Close(accepted.agent.id)).unwrap(), Reply::Closed(agent) if agent.closed)
    );
}

#[test]
fn uncertain_private_startup_can_retry_exact_cleanup_without_losing_capacity() {
    if isolated("uncertain_private_startup_can_retry_exact_cleanup_without_losing_capacity")
        .is_some()
    {
        return;
    }
    use chat::protocol::{ExecutionContext, LaunchCleanup, LaunchOutcome};
    struct Owner(Mutex<LaunchOutcome>);
    impl LaunchCleanup for Owner {
        fn cleanup(&self) -> Result<LaunchOutcome, String> {
            Ok(*self.0.lock().unwrap())
        }
    }
    let (host, request, _) = fixture();
    let registry = registry(&host).unwrap();
    let accepted = registry
        .lock()
        .unwrap()
        .submit_agent(&Origin::User, &request, now())
        .unwrap();
    let mut session = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        accepted.agent.spec.target.directory.clone(),
        &Account::system(Provider::Claude),
    )
    .unwrap();
    session.proof = Some(host.lock().unwrap().proof().clone());
    let source = HostedSession::Chat(session);
    registry
        .lock()
        .unwrap()
        .reserve_agent_launch(accepted.agent.id, &source)
        .unwrap();
    let owner = Arc::new(Owner(Mutex::new(LaunchOutcome::Uncertain)));
    let context = Arc::new(ExecutionContext::default());
    context.claim_owner(owner.clone());
    host.lock()
        .unwrap()
        .execution_startups
        .insert(accepted.agent.id, (source.clone(), context));
    super::super::finish_chat_shutdown(&host).unwrap();
    assert!(
        close(&host, &Authority::default(), accepted.agent.id)
            .unwrap_err()
            .contains("unconfirmed")
    );
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .pending_agent_launch(accepted.agent.id)
            .unwrap(),
        Some(source)
    );
    assert!(
        !registry
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
    *owner.0.lock().unwrap() = LaunchOutcome::TeardownProved;
    assert!(
        close(&host, &Authority::default(), accepted.agent.id)
            .unwrap()
            .closed
    );
    assert!(
        registry
            .lock()
            .unwrap()
            .pending_agent_launch(accepted.agent.id)
            .unwrap()
            .is_none()
    );
    assert!(host.lock().unwrap().execution_startups.is_empty());
}

#[test]
fn omp_service_waits_for_correlated_result_and_reuses_one_provider() {
    if isolated("omp_service_waits_for_correlated_result_and_reuses_one_provider").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    let program = root.join("bin/omp");
    std::fs::write(&program, r#"#!/bin/sh
set -eu
printf 'spawn\n' >> "$HOME/../omp-spawns"
printf '%s\n' "$@" > "$HOME/../omp-arguments"
printf '{"type":"ready"}\n'
n=0
pending_result=
while IFS= read -r frame; do
  id=${frame#*'"id":"'}; id=${id%%'"'*}
  kind=${frame#*'"type":"'}; kind=${kind%%'"'*}
  data='{}'
  case "$kind" in
    negotiate_protocol) ;;
    get_state) data='{"sessionId":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","isStreaming":false,"isCompacting":false,"isSettled":true}' ;;
    get_available_models) data='{"models":[]}' ;;
    get_available_commands) data='{"commands":[]}' ;;
    get_subagents) data='{"subagents":[]}' ;;
    set_subagent_subscription) data='{"level":"events"}' ;;
    get_messages_page) data='{"messages":[],"nextCursor":null}' ;;
    get_session_stats)
      data=$(printf '{"tokens":{"input":%s,"output":%s},"cost":%se-4}' "$((7 * n))" "$((3 * n))" "$n")
      ;;
    prompt)
      n=$((n + 1))
      printf 'prompt\n' >> "$HOME/../omp-prompts"
      # Ordinary RPC prompts are acknowledged on admission before the model loop.
      printf '{"type":"response","id":"%s","command":"prompt","success":true}\n' "$id"
      printf '{"type":"agent_start"}\n'
      reply=$(printf '{"id":"message-%s","role":"assistant","content":[{"type":"text","text":"OMP_RESULT_%s"}],"stopReason":"stop","timestamp":%s,"usage":{"input":7,"output":3,"cost":{"total":0.0001}}}' "$n" "$n" "$n")
      printf '{"type":"message_end","message":%s}\n' "$reply"
      printf '{"type":"agent_end","isTerminal":true,"yielded":true,"messages":[%s]}\n' "$reply"
      pending_result=$id
      continue
      ;;
    abort) ;;
    *) exit 17 ;;
  esac
  printf '{"type":"response","id":"%s","command":"%s","success":true,"data":%s}\n' "$id" "$kind" "$data"
  # The post-turn state request proves the host consumed the terminal frame.
  if [ "$kind" = get_state ] && [ -n "$pending_result" ]; then
    printf 'settled\n' > "$HOME/../omp-before-result"
    while [ ! -e "$HOME/../omp-release-result" ]; do /bin/sleep 0.01; done
    printf '{"type":"prompt_result","id":"%s","status":"completed","agentInvoked":true,"sessionSettled":true}\n' "$pending_result"
    pending_result=
  fi
done
"#).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Omp;
    spec.model = Some("fixture/model".into());
    spec.permission_mode = Some("write".into());
    spec.reasoning_effort = Some("low".into());
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root.join("omp-before-result").exists() {
        assert!(
            Instant::now() < deadline,
            "OMP did not settle its first turn: {:?}",
            registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .agent_run(accepted.run.id)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let before = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent_run(accepted.run.id)
        .unwrap();
    assert!(
        !before.state.is_terminal(),
        "agent_end is not correlated prompt completion"
    );
    assert_upgrade_environment(&host, accepted.agent.id);
    std::fs::write(root.join("omp-release-result"), b"release").unwrap();
    let done = settled(&host, accepted.run.id);
    assert_eq!(done.state, State::Succeeded, "{done:?}");
    assert_eq!(done.result.text, "OMP_RESULT_1");
    assert_eq!(done.result.usage.input_tokens, 7);
    assert_eq!(done.result.usage.output_tokens, 3);
    // It can't be given another permission mode, so it waits for none, whether
    // an earlier version saved one or its settings changed since.
    let conversation = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .choose_agent_mode(accepted.agent.id, Some("always-ask"))
        .unwrap();
    let (agent, _) = status(&host, &Authority::default(), accepted.agent.id).unwrap();
    continuation::owe_chosen_mode(&host, &agent).unwrap();
    let modes = host.services().owed_modes();
    assert_eq!(modes.kept(conversation), None);
    owed_modes::owe(&host, conversation, Some("always-ask")).unwrap();
    let followup = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "follow-up".into(),
            idempotency_key: "omp-followup".into(),
        },
    )
    .unwrap();
    let second = settled(&host, followup.run.id);
    assert_eq!(second.state, State::Succeeded);
    assert_eq!(modes.kept(conversation), None);
    assert_eq!(second.result.text, "OMP_RESULT_2");
    assert_eq!(second.result.usage.input_tokens, 14);
    assert_eq!(second.result.usage.output_tokens, 6);
    assert_ne!(second.provider_key, done.provider_key);
    assert_eq!(
        std::fs::read_to_string(root.join("omp-spawns")).unwrap(),
        "spawn\n"
    );
    let arguments = std::fs::read_to_string(root.join("omp-arguments")).unwrap();
    assert!(arguments.contains("--model\nfixture/model\n"));
    assert!(arguments.contains("--approval-mode\nwrite\n"));
    assert!(arguments.contains("--thinking\nlow\n"));
    assert_upgrade_environment(&host, accepted.agent.id);
    close(&host, &Authority::default(), accepted.agent.id).unwrap();
}

fn assert_upgrade_environment(host: &SharedHost, agent: AgentId) {
    let session = registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap()
        .session
        .unwrap()
        .id();
    let mut state = host.lock().unwrap();
    let record = state.chats.get(&session).unwrap();
    if record.session().launch.provider == Provider::Claude {
        let project: String = record
            .session()
            .launch
            .recipe
            .working_directory
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let directory = std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(".claude/projects")
            .join(project);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join(format!(
                "{}.jsonl",
                record.handle().confirmed_session_id().unwrap()
            )),
            b"",
        )
        .unwrap();
    }
    let execution = record.handle().execution_environment();
    assert!(
        execution
            .0
            .contains_key(crate::agent_execution::AUTHORITY_ENV)
    );
    super::super::chat::validate_upgrade_environment(
        &record.session().launch,
        false,
        &record.handle(),
    )
    .expect("daemon-owned authority and CLI PATH must not block recovery");
    for name in ["PATH", "ANTHROPIC_API_KEY"] {
        let mut changed = record.session().launch.clone();
        changed
            .recipe
            .environment
            .insert(name.into(), "different-selected-value".into());
        assert!(
            super::super::chat::validate_upgrade_environment(&changed, false, &record.handle())
                .is_err(),
            "selected {name} must still be compared"
        );
    }
    use crate::update::impact::{Disposition, Policy};
    // The provider can finish draining between two reads of its activity, so
    // judge the impact only against activity that held across it.
    let handle = record.handle();
    let hang_guard = Instant::now() + Duration::from_secs(60);
    let (busy, impacts) = loop {
        let (busy, _) = handle.update_activity();
        let impacts = [Policy::WhenIdle, Policy::Interrupt].map(|policy| {
            let impact = state.upgrade_impact(policy).unwrap();
            let impact = impact
                .sessions
                .into_iter()
                .find(|impact| impact.id == session)
                .unwrap();
            (policy, impact)
        });
        if handle.update_activity().0 == busy {
            break (busy, impacts);
        }
        assert!(
            Instant::now() < hang_guard,
            "provider activity never settled"
        );
    };
    for (policy, impact) in impacts {
        let expected = match (policy, busy) {
            (_, false) => Disposition::Resumes,
            (Policy::WhenIdle, true) => Disposition::WaitsForIdle,
            (Policy::Interrupt, true) => Disposition::Interrupted,
        };
        assert_eq!(impact.disposition, expected, "{}", impact.reason);
    }
}

#[test]
fn automatic_cleanup_is_exact_run_fenced_and_confirms_provider_retirement() {
    if isolated("automatic_cleanup_is_exact_run_fenced_and_confirms_provider_retirement").is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    // Observe consumption of the actual refresh response, not just command
    // admission: pending transport must still refuse an idle close.
    std::fs::write(
        path.parent().unwrap().join("context-usage"),
        r#"{"totalTokens":424242,"maxTokens":1000000}"#,
    )
    .unwrap();
    let automation = automation_fixture(&host, &request);
    let accepted = claim_fixture(&host, &automation);
    dispatch_accepted(&host, accepted.clone()).unwrap();
    let first = settled(&host, accepted.run.id);
    let session_id = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let handle = host.lock().unwrap().chats[&session_id].handle();
    let stale = handle.snapshot(None).unwrap().generation;
    assert_ne!(handle.usage().context_tokens, 424242);
    handle.command(Command::Refresh).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if handle.usage().context_tokens == 424242
            && handle.check_update_readiness().unwrap()
                == crate::chat::runtime::UpdateReadiness::Idle
        {
            break;
        }
        assert!(Instant::now() < deadline, "fixture refresh did not settle");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        handle.try_close_if_idle(stale).unwrap(),
        crate::chat::runtime::IdleCloseOutcome::Changed,
        "idle metadata drift must defer without stopping the actor"
    );
    assert!(!handle.is_completed());
    assert_eq!(
        reconcile_agent_run(&host, &first, false).unwrap(),
        Reconciliation::Idle
    );
    release_fixture(&host, &first);
    let next = claim_fixture(&host, &automation);
    assert_eq!(next.agent.id, accepted.agent.id);
    assert!(
        reconcile_agent_run(&host, &first, true)
            .unwrap_err()
            .contains("newer run")
    );
    dispatch_accepted(&host, next.clone()).unwrap();
    let done = settled(&host, next.run.id);
    assert_eq!(
        reconcile_settled(&host, &done, true),
        Reconciliation::Closed
    );
    assert_eq!(
        reconcile_agent_run(&host, &done, true).unwrap(),
        Reconciliation::Closed
    );
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
}

#[test]
fn cancellation_reaches_only_the_exact_active_provider_run() {
    if isolated("cancellation_reaches_only_the_exact_active_provider_run").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    std::fs::write(path.parent().unwrap().join("bin/claude"), r#"#!/bin/sh
set -eu
while IFS= read -r frame; do
  case "$frame" in
    *'"type":"control_request"'*)
      case "$frame" in
        *'"subtype":"interrupt"'*)
          printf 'interrupt\n' >> "$HOME/../interrupts"
          printf '{"type":"result","uuid":"interrupted-result","subtype":"success","is_error":false,"terminal_reason":"aborted_streaming"}\n'
          ;;
      esac
      id=${frame#*'"request_id":"'}
      id=${id%%'"'*}
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
      ;;
  esac
done
"#).unwrap();
    let automation = automation_fixture(&host, &request);
    let accepted = claim_fixture(&host, &automation);
    dispatch_accepted(&host, accepted.clone()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let active = loop {
        let run = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_run(accepted.run.id)
            .unwrap();
        if run.state == State::Running {
            break run;
        }
        assert!(
            Instant::now() < deadline,
            "provider run did not start: {run:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let session_id = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let handle = host.lock().unwrap().chats[&session_id].handle();
    assert!(
        String::from(handle.interrupt_run(RunId::new(), None).unwrap_err()).contains("active turn")
    );
    assert!(!path.parent().unwrap().join("interrupts").exists());
    cancel_agent_run(&host, &active).unwrap();
    let finished = settled(&host, active.id);
    assert_eq!(finished.state, State::Cancelled);
    assert!(cancel_agent_run(&host, &active).is_err());
    assert_eq!(
        std::fs::read_to_string(path.parent().unwrap().join("interrupts")).unwrap(),
        "interrupt\n"
    );
    assert_eq!(
        reconcile_settled(&host, &finished, true),
        Reconciliation::Closed
    );
}

/// Marks the fixture provider to hold initialization until the test creates
/// `initialize-release` beside its home.
fn hold_provider_initialization(root: &Path) {
    std::fs::write(root.join("hold-initialize"), "").unwrap();
}

/// Waits until the run's dispatcher has bound its provider and released the
/// agent's gate to await readiness, before any prompt reaches the provider.
fn await_undelivered(host: &SharedHost, accepted: &Accepted) {
    let gate = agent_gate(host, accepted.agent.id);
    let hang_guard = Instant::now() + Duration::from_secs(60);
    while !gate
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|claim| claim.run == accepted.run.id && claim.admission.is_some())
    {
        assert!(
            Instant::now() < hang_guard,
            "dispatch never awaited the provider"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn assert_withdrawn(host: &SharedHost, run: RunId) -> Run {
    let withdrawn = registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .agent_run(run)
        .unwrap();
    assert_eq!(withdrawn.state, State::Cancelled);
    assert_eq!(
        withdrawn.result.diagnostic.as_deref(),
        Some(UNDELIVERED_CANCELLATION)
    );
    withdrawn
}

#[test]
fn cancelled_automation_waits_for_its_starting_provider_before_release() {
    if isolated("cancelled_automation_waits_for_its_starting_provider_before_release").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    hold_provider_initialization(&root);
    let Destination::New(spec) = request.destination.clone() else {
        unreachable!()
    };
    let automation = crate::host::automations::service::create(
        &host,
        crate::automations::Definition {
            name: "Slow start fixture".into(),
            prompt: request.prompt.clone(),
            agent: spec,
            when: crate::automations::When::Schedule(crate::automations::Schedule {
                pattern: crate::automations::SchedulePattern::Daily { hour: 3, minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            bot: Default::default(),
            visibility: None,
            session_mode: crate::automations::SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        },
    )
    .unwrap();
    let accepted = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: uuid::Uuid::new_v4(),
            },
            None,
            true,
            None,
            now(),
        )
        .unwrap()
        .accepted
        .unwrap();
    dispatch_accepted(&host, accepted.clone()).unwrap();
    await_undelivered(&host, &accepted);
    let control = host.lock().unwrap().control_gate.clone();
    assert!(control.try_exclusive().is_none());
    cancel_agent_run(&host, &accepted.run).unwrap();
    let cancelled = assert_withdrawn(&host, accepted.run.id);
    let admitted_while_starting = control.try_exclusive().is_some();
    let allocation = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let still_owns_allocation = host.lock().unwrap().is_live(&allocation);
    // The broker retries Busy instead of blocking the automation on a
    // provider that cannot be released until its startup settles.
    assert_eq!(
        reconcile_agent_run(&host, &cancelled, true).unwrap(),
        Reconciliation::Busy
    );

    std::fs::write(root.join("initialize-release"), "").unwrap();
    assert_eq!(
        reconcile_settled(&host, &cancelled, true),
        Reconciliation::Closed
    );
    assert!(
        admitted_while_starting,
        "the withdrawn dispatch held shared admission while the provider was withheld"
    );
    assert!(
        still_owns_allocation,
        "releasing dispatch admission must keep the initializing provider's ownership"
    );
    assert!(
        !root.join("prompts").exists(),
        "the withdrawn prompt never reached the provider"
    );
}

#[test]
fn stopping_a_starting_agent_from_its_chat_withdraws_its_prompt() {
    if isolated("stopping_a_starting_agent_from_its_chat_withdraws_its_prompt").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    hold_provider_initialization(&root);
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    await_undelivered(&host, &accepted);
    let HostedSession::Chat(session) = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
    else {
        unreachable!()
    };
    super::super::chat::process(
        &host,
        17,
        ClientRequest::ChatAttach {
            session: session.clone(),
        },
    )
    .unwrap();
    let stopped = super::super::chat::process(
        &host,
        17,
        ClientRequest::ChatCommand {
            chat_id: session.id,
            command: Command::Interrupt,
        },
    );
    assert!(
        matches!(stopped, Ok(ServerResponse::Accepted)),
        "{stopped:?}"
    );
    assert_withdrawn(&host, accepted.run.id);

    std::fs::write(root.join("initialize-release"), "").unwrap();
    let gate = agent_gate(&host, accepted.agent.id);
    let hang_guard = Instant::now() + Duration::from_secs(60);
    while gate.lock().unwrap().is_some() {
        assert!(Instant::now() < hang_guard, "dispatch never settled");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !root.join("prompts").exists(),
        "the withdrawn prompt never reached the provider"
    );
}

/// A provider can take seconds to start after its run is accepted. Its owner
/// interrupting then withdraws the prompt, since the provider has no turn to
/// interrupt, and the agent stays usable.
#[test]
fn interrupting_a_run_whose_provider_is_starting_withdraws_its_prompt() {
    if isolated("interrupting_a_run_whose_provider_is_starting_withdraws_its_prompt").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    hold_provider_initialization(&root);
    let owner = Authority::default();
    let accepted = submit(&host, &owner, request.clone()).unwrap();
    let agent = accepted.agent.id;
    await_undelivered(&host, &accepted);
    let reply = process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    )
    .unwrap();
    assert!(matches!(reply, Reply::Requests(requests) if requests.is_empty()));
    assert_withdrawn(&host, accepted.run.id);

    std::fs::write(root.join("initialize-release"), "").unwrap();
    let mut follow_up = request;
    follow_up.destination = Destination::Existing(agent);
    follow_up.idempotency_key = "follow-up".into();
    let next = submit(&host, &owner, follow_up).unwrap();
    let next = settled(&host, next.run.id);
    assert_eq!(next.state, State::Succeeded, "{next:?}");
    assert_eq!(
        std::fs::read_to_string(root.join("prompts")).unwrap(),
        "prompt\n",
        "only the follow-up reached the provider"
    );
}

#[test]
fn interactive_work_claims_automation_agent_before_cleanup_or_reuse() {
    if isolated("interactive_work_claims_automation_agent_before_cleanup_or_reuse").is_some() {
        return;
    }
    exercise_automation_takeover(false);
}

#[cfg(target_os = "linux")]
#[test]
fn deferred_interactive_work_keeps_the_automation_actor_and_never_replays_input() {
    if isolated("deferred_interactive_work_keeps_the_automation_actor_and_never_replays_input")
        .is_some()
    {
        return;
    }
    exercise_automation_takeover(true);
}

fn exercise_automation_takeover(deferred: bool) {
    let (host, request, path) = fixture();
    let Destination::New(spec) = request.destination.clone() else {
        unreachable!()
    };
    let automation = crate::host::automations::service::create(
        &host,
        crate::automations::Definition {
            name: "Interactive takeover fixture".into(),
            prompt: request.prompt.clone(),
            agent: spec,
            when: crate::automations::When::Schedule(crate::automations::Schedule {
                pattern: crate::automations::SchedulePattern::Daily { hour: 3, minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            bot: Default::default(),
            visibility: None,
            session_mode: crate::automations::SessionMode::Reuse,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        },
    )
    .unwrap();
    let owner = Origin::Automation { id: automation.id };
    let accepted = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: uuid::Uuid::new_v4(),
            },
            None,
            true,
            None,
            now(),
        )
        .unwrap()
        .accepted
        .unwrap();
    dispatch_accepted(&host, accepted.clone()).unwrap();
    let done = settled(&host, accepted.run.id);
    let HostedSession::Chat(session) = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
    else {
        unreachable!()
    };
    super::super::chat::process(
        &host,
        17,
        ClientRequest::ChatAttach {
            session: session.clone(),
        },
    )
    .unwrap();
    assert_eq!(
        reconcile_settled(&host, &done, false),
        Reconciliation::Idle,
        "presentation alone is not takeover"
    );
    #[cfg(target_os = "linux")]
    if deferred {
        release_fixture(&host, &done);
        // The host contract exercises actual lock/reopen and holder adoption.
        // Keep this fixture focused on the adopted agent's deferred policy.
        let mut state = host.lock().unwrap();
        let instance = state.chats[&session.id].execution_instance();
        state.workspace_deferred_native.insert(session.id, instance);
        state.chat_presentation.set_has_deferred_native(true);
        state.upgrade_chats.insert(
            session.id,
            vec![crate::upgrade::handoff::ChatSource {
                launch: session.launch.clone(),
                source: session.clone(),
            }],
        );
    }
    let gate = agent_gate(&host, accepted.agent.id);
    let mut held = Some(gate.lock().unwrap());
    let other = host.clone();
    let (sent, received) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        sent.send(super::super::chat::process(
            &other,
            17,
            ClientRequest::ChatCommand {
                chat_id: session.id,
                command: Command::Prompt {
                    text: "interactive follow-up".into(),
                    mode: PromptMode::Send,
                    attachments: Vec::new(),
                },
            },
        ))
        .unwrap();
    });
    if !deferred {
        assert!(
            received.recv_timeout(Duration::from_millis(50)).is_err(),
            "UI commands share the cleanup gate"
        );
        drop(held.take());
    }
    received
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    drop(held);
    thread.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(path.parent().unwrap().join("prompts")).unwrap()
        != "prompt\nprompt\n"
    {
        assert!(
            Instant::now() < deadline,
            "interactive prompt was not received"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    #[cfg(target_os = "linux")]
    if deferred {
        let handle = host.lock().unwrap().chats[&session.id].handle();
        eventually(|| handle.is_idle(), "the interactive turn stayed busy");
        assert!(
            !registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .agent_is_interactive(accepted.agent.id)
                .unwrap(),
            "deferred input must not need the authority writer"
        );
        assert_eq!(
            reconcile_agent_run(&host, &done, true).unwrap(),
            Reconciliation::Busy,
            "automatic cleanup must wait for the deferred takeover"
        );
        // The agent's current descriptor is already durably visible here,
        // as when rebind succeeds before the interactive policy write.
        let next = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: uuid::Uuid::new_v4(),
                },
                None,
                true,
                None,
                now(),
            )
            .unwrap()
            .accepted
            .unwrap();
        assert_eq!(next.agent.id, accepted.agent.id);
        dispatch_accepted(&host, next.clone()).unwrap();
        let why = taken_back(&host, &next.run);
        assert!(why.contains("automatic dispatch was cancelled"), "{why}");
        reopened_authority_reconciles(&host);
        // Its scheduler tries it again, which ends it now that the takeover
        // is recorded.
        dispatch_accepted(&host, next.clone()).unwrap();
        let refused = settled(&host, next.run.id);
        assert_eq!(refused.state, State::Failed);
        assert!(
            refused
                .result
                .diagnostic
                .as_deref()
                .is_some_and(|diagnostic| diagnostic.contains("automatic dispatch was cancelled")),
            "{refused:?}"
        );
    }
    assert_eq!(
        reconcile_agent_run(&host, &done, true).unwrap(),
        Reconciliation::UserOwned
    );
    let next = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .submit_agent(
            &owner,
            &Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "automatic prompt must not run".into(),
                idempotency_key: "after-takeover".into(),
            },
            now(),
        )
        .unwrap();
    // The automation coordinator now owns acceptance as well as dispatch.
    // A fabricated follow-up without its exact firing fails before the
    // provider-facing takeover guard is reached.
    assert!(
        dispatch_accepted(&host, next)
            .unwrap_err()
            .contains("owning firing")
    );
    assert_eq!(
        std::fs::read_to_string(path.parent().unwrap().join("prompts")).unwrap(),
        "prompt\nprompt\n"
    );
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
    super::super::chat::process(
        &host,
        17,
        ClientRequest::ChatClose {
            chat_id: session.id,
        },
    )
    .unwrap();
}

#[test]
fn removed_selected_account_refuses_a_queued_prompt_on_an_existing_actor() {
    if isolated("removed_selected_account_refuses_a_queued_prompt_on_an_existing_actor").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let key = uuid::Uuid::new_v4();
    let account_home = path.parent().unwrap().join("linked-claude");
    std::fs::create_dir(&account_home).unwrap();
    let store = Store::installation().unwrap();
    store
        .update(|accounts| {
            accounts
                .register(
                    crate::account::registry::Registered {
                        key,
                        provider: Provider::Claude,
                        linked_home: Some(account_home.clone()),
                        label: Some("Owned fixture".into()),
                        email: None,
                        organization: None,
                        added_at: 0,
                    },
                    &[],
                )
                .unwrap();
        })
        .unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.account = Some(Account::linked(Provider::Claude, key, account_home).id());
    let automation = automation_fixture(&host, &request);
    let accepted = claim_fixture(&host, &automation);
    dispatch_accepted(&host, accepted.clone()).unwrap();
    let first = settled(&host, accepted.run.id);
    assert_eq!(first.state, State::Succeeded);
    release_fixture(&host, &first);
    let next = claim_fixture(&host, &automation);
    assert_eq!(next.agent.id, accepted.agent.id);
    store
        .update(|accounts| {
            accounts.unregister(key);
        })
        .unwrap();
    dispatch_accepted(&host, next.clone()).unwrap();
    let why = taken_back(&host, &next.run);
    assert!(why.contains("removed"), "{why}");
    // As its scheduler does once it has tried often enough.
    give_up_unsent(&host, &next.run, why).unwrap();
    let refused = settled(&host, next.run.id);
    assert_eq!(refused.state, State::Failed);
    assert_eq!(
        std::fs::read_to_string(path.parent().unwrap().join("prompts")).unwrap(),
        "prompt\n"
    );
    assert_eq!(
        reconcile_agent_run(&host, &refused, true).unwrap(),
        Reconciliation::Closed,
        "removal never blocks exact cleanup"
    );
}

/// Why the run of an automation that was dispatched went back to its scheduler,
/// with nothing sent.
fn taken_back(host: &SharedHost, run: &Run) -> String {
    let mut why = None;
    eventually(
        || {
            let registry = registry(host).unwrap();
            let registry = registry.lock().unwrap();
            why = registry
                .active_automation_firings()
                .unwrap()
                .into_iter()
                .find(|firing| firing.run == Some(run.id))
                .and_then(|firing| firing.retry_cause().map(str::to_owned));
            why.is_some()
        },
        "the run was not taken back",
    );
    why.unwrap()
}

pub(in crate::host) fn automation_fixture(
    host: &SharedHost,
    request: &Submit,
) -> crate::automations::Automation {
    let Destination::New(spec) = request.destination.clone() else {
        unreachable!()
    };
    crate::host::automations::service::create(
        host,
        crate::automations::Definition {
            name: "Execution lifecycle fixture".into(),
            prompt: request.prompt.clone(),
            agent: spec,
            when: crate::automations::When::Schedule(crate::automations::Schedule {
                pattern: crate::automations::SchedulePattern::Daily { hour: 3, minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            bot: Default::default(),
            visibility: None,
            session_mode: crate::automations::SessionMode::Reuse,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        },
    )
    .unwrap()
}

fn claim_fixture(host: &SharedHost, automation: &crate::automations::Automation) -> Accepted {
    registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: uuid::Uuid::new_v4(),
            },
            None,
            true,
            None,
            now(),
        )
        .unwrap()
        .accepted
        .unwrap()
}

/// Reconciles a settled run as the automation broker does: the registry can
/// record a run's result before its provider reports itself idle, and the
/// broker retries `Busy` on its next pass.
fn reconcile_settled(host: &SharedHost, run: &Run, retire: bool) -> Reconciliation {
    let hang_guard = Instant::now() + Duration::from_secs(60);
    loop {
        match reconcile_agent_run(host, run, retire).unwrap() {
            Reconciliation::Busy => {
                assert!(Instant::now() < hang_guard, "provider stayed busy");
                std::thread::sleep(Duration::from_millis(10));
            }
            reconciliation => return reconciliation,
        }
    }
}

/// Runs an automation whose agent leaves a subagent at work. Its turn stays
/// open until `courier-release` is there.
fn delegating_run(host: &SharedHost, spec: Spec) -> Accepted {
    let automation = crate::host::automations::service::create(
        host,
        crate::automations::Definition {
            name: "Subagent fixture".into(),
            prompt: "COURIER_BACKGROUND".into(),
            agent: spec,
            when: crate::automations::When::Schedule(crate::automations::Schedule {
                pattern: crate::automations::SchedulePattern::Daily { hour: 3, minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            bot: Default::default(),
            visibility: None,
            session_mode: crate::automations::SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        },
    )
    .unwrap();
    let accepted = registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: uuid::Uuid::new_v4(),
            },
            None,
            true,
            None,
            now(),
        )
        .unwrap()
        .accepted
        .unwrap();
    dispatch_accepted(host, accepted.clone()).unwrap();
    accepted
}

/// A run's turn can end with a subagent still at work. That is no agent that
/// couldn't be closed: the run is let go of once the subagent ends.
#[test]
fn a_fresh_run_is_let_go_of_once_its_subagents_end() {
    if isolated("a_fresh_run_is_let_go_of_once_its_subagents_end").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    std::fs::write(root.join("courier-release"), "").unwrap();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let accepted = delegating_run(&host, spec);
    let agent = accepted.agent.id;
    let run = settled(&host, accepted.run.id);
    let agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap();
    let Some(HostedSession::Chat(session)) = agent.session else {
        panic!("expected the automation's chat");
    };
    let handle = host.lock().unwrap().chats[&session.id].handle();
    eventually(
        || !handle.background_stops().turn,
        "the turn never came to rest",
    );
    let release = || {
        let control = host.lock().unwrap().control_gate.clone();
        let _control = control.shared();
        reconcile_agent_run_under_control(&host, &run, AutomationRelease::Fresh)
    };
    for _ in 0..3 {
        assert_eq!(release(), Ok(Reconciliation::LeftAtWork));
    }

    stop_subagents(&handle, handle.background_stops().subagents).unwrap();
    let hang_guard = Instant::now() + Duration::from_secs(60);
    let released = loop {
        match release().unwrap() {
            Reconciliation::Busy | Reconciliation::LeftAtWork => {
                assert!(Instant::now() < hang_guard, "the run was never let go of");
                std::thread::sleep(Duration::from_millis(10));
            }
            released => break released,
        }
    };
    assert_eq!(released, Reconciliation::Idle);
}

/// Stopping a run leaves its subagent changing files for no one, so it is
/// stopped as well before the run is let go of.
#[test]
fn a_stopped_run_takes_its_subagents_with_it() {
    if isolated("a_stopped_run_takes_its_subagents_with_it").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let accepted = delegating_run(&host, spec);
    let store = registry(&host).unwrap();
    let left = || {
        let session = store.lock().unwrap().agent(accepted.agent.id).unwrap();
        let Some(HostedSession::Chat(session)) = session.session else {
            return Vec::new();
        };
        let state = host.lock().unwrap();
        state
            .chats
            .get(&session.id)
            .map_or_else(Vec::new, |chat| chat.handle().background_stops().subagents)
    };
    eventually(|| left() == ["courier-child"], "no subagent started");
    assert!(finish_failure_registry(
        &store,
        accepted.run.id,
        State::Cancelled,
        "Stopped".into(),
        None,
    ));
    std::fs::write(root.join("courier-release"), "").unwrap();
    let hang_guard = Instant::now() + Duration::from_secs(60);
    loop {
        let run = store.lock().unwrap().agent_run(accepted.run.id).unwrap();
        let control = host.lock().unwrap().control_gate.clone();
        let _control = control.shared();
        match reconcile_agent_run_under_control(&host, &run, AutomationRelease::Fresh).unwrap() {
            Reconciliation::Busy | Reconciliation::LeftAtWork => {
                assert!(Instant::now() < hang_guard, "the run was never let go of");
                std::thread::sleep(Duration::from_millis(10));
            }
            released => {
                assert_eq!(released, Reconciliation::Idle);
                break;
            }
        }
    }
    // Asked again while it was stopping, perhaps.
    let stopped = std::fs::read_to_string(root.join("stopped-tasks")).unwrap();
    assert!(stopped.starts_with("stopped\n"), "{stopped}");
    assert!(
        host.execution()
            .none_left_at_work(accepted.run.id)
            .is_some()
    );
}

/// A reused agent idle past its automation's reuse time is stopped as a
/// fresh run's is, and the automation's next run starts a new agent.
#[test]
fn a_reused_agent_idle_past_its_reuse_time_stops_and_the_next_run_starts_anew() {
    if isolated("a_reused_agent_idle_past_its_reuse_time_stops_and_the_next_run_starts_anew")
        .is_some()
    {
        return;
    }
    use crate::host::automations::service;
    let (host, request, _) = fixture();
    let Destination::New(spec) = request.destination.clone() else {
        unreachable!()
    };
    let automation = service::create(
        &host,
        crate::automations::Definition {
            name: "Reuse time fixture".into(),
            prompt: request.prompt.clone(),
            agent: spec,
            when: crate::automations::When::Schedule(crate::automations::Schedule {
                pattern: crate::automations::SchedulePattern::Daily { hour: 3, minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            bot: Default::default(),
            visibility: None,
            session_mode: crate::automations::SessionMode::Reuse,
            reuse_minutes: Some(1),
            account_chosen: false,
            command: None,
            precheck: None,
        },
    )
    .unwrap();
    let run_once = || {
        let accepted = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: uuid::Uuid::new_v4(),
                },
                None,
                true,
                None,
                now(),
            )
            .unwrap()
            .accepted
            .unwrap();
        dispatch_accepted(&host, accepted.clone()).unwrap();
        let done = settled(&host, accepted.run.id);
        release_fixture(&host, &done);
        done
    };
    let first = run_once();
    let reused = || {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .automation(automation.id)
            .unwrap()
            .reuse_agent
    };
    assert_eq!(reused(), Some(first.agent));
    let expires = first.finished_ms.unwrap() + 60_000;

    let early =
        service::retire_expired_reuse(&host, &registry(&host).unwrap(), None, expires - 1).unwrap();
    assert_eq!(early.next, Some(expires));
    assert!(early.failed.is_empty() && !early.settling);
    assert_eq!(reused(), Some(first.agent), "not idle long enough yet");

    // Trailing turn output (such as final usage) can advance an idle actor's
    // generation between the snapshot and `try_close_if_idle_for_resume`,
    // returning `settling = true` so the broker retries shortly. Retry here
    // just as `reconcile_settled` does.
    let hang_guard = Instant::now() + Duration::from_secs(60);
    let late = loop {
        let late = service::retire_expired_reuse(
            &host,
            &registry(&host).unwrap(),
            Some(automation.id),
            expires,
        )
        .unwrap();
        assert!(late.failed.is_empty(), "{:?}", late.failed);
        if !late.settling {
            break late;
        }
        assert!(
            Instant::now() < hang_guard,
            "expired reuse agent stayed settling"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(late.next, None);
    assert_eq!(reused(), None);
    {
        let registry = registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        assert!(
            registry.agent_process_ended(first.agent).unwrap(),
            "its provider stopped"
        );
        // Its conversation stays for run history, as a fresh run's does.
        assert!(!registry.agent(first.agent).unwrap().closed);
    }

    let second = run_once();
    assert_ne!(second.agent, first.agent, "the next run starts a new agent");
    assert_eq!(reused(), Some(second.agent));
}

/// The chat of an automation that answers prompts is started with its rules.
/// Its first message only says what is asked.
#[test]
fn a_chat_that_answers_prompts_is_launched_with_its_rules() {
    if isolated("a_chat_that_answers_prompts_is_launched_with_its_rules").is_some() {
        return;
    }
    use crate::automations::{PromptScope, Trigger, When};
    let (host, request, _) = fixture();
    let mut definition = automation_fixture(&host, &request).definition;
    definition.when = When::PermissionPrompt {
        scope: PromptScope::Project,
    };
    let automation = crate::host::automations::service::create(&host, definition).unwrap();
    let accepted = {
        let registry = registry(&host).unwrap();
        let mut registry = registry.lock().unwrap();
        let automation = registry
            .set_event_automation_enabled(automation.id, automation.revision, true, true, now())
            .unwrap();
        registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                Trigger::PermissionPrompts {
                    request: uuid::Uuid::new_v4(),
                    prompts: 1,
                },
                None,
                false,
                Some("## Session"),
                now(),
            )
            .unwrap()
            .accepted
            .unwrap()
    };
    dispatch_accepted(&host, accepted.clone()).unwrap();
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    let registry = registry(&host).unwrap();
    let registry = registry.lock().unwrap();
    let Some(HostedSession::Chat(session)) = registry.agent(run.agent).unwrap().session else {
        panic!("it has a chat");
    };
    assert_eq!(
        chat::instructions::of(&session.launch).as_deref(),
        Some(request.prompt.trim_end())
    );
    assert_eq!(registry.agent_request(run.id).unwrap().prompt, "## Session");
}

fn release_fixture(host: &SharedHost, run: &Run) {
    assert_eq!(reconcile_settled(host, run, false), Reconciliation::Idle);
    let registry = registry(host).unwrap();
    let mut registry = registry.lock().unwrap();
    let firing = registry
        .reconcile_automation_run(run.id, now())
        .unwrap()
        .unwrap();
    let agent = registry.agent(run.agent).unwrap();
    registry
        .finish_automation_release(firing.id, &agent, now())
        .unwrap();
}

pub(in crate::host) fn fixture() -> (SharedHost, Submit, std::path::PathBuf) {
    fixture_served("execution-fixture", crate::daemon::read_boot_id().unwrap())
}

/// The daemon that serves the same data next, in the same boot.
pub(in crate::host) fn fixture_after_a_restart() -> (SharedHost, Submit, std::path::PathBuf) {
    fixture_served("next-fixture", crate::daemon::read_boot_id().unwrap())
}

/// The daemon that starts once the computer has restarted.
pub(in crate::host) fn fixture_after_a_reboot() -> (SharedHost, Submit, std::path::PathBuf) {
    fixture_served("execution-fixture", "a-later-boot".into())
}

pub(in crate::host) fn fixture_served(
    host_session: &str,
    boot_id: crate::model::BootId,
) -> (SharedHost, Submit, std::path::PathBuf) {
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    let path = root.join("registry.sqlite3");
    let mut registry = Registry::at(&path).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: root.join("project"),
            name: "Service fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new(host_session),
        boot_id,
        host_incarnation: HostIncarnation::new("incarnation"),
    });
    state.install_model(registry);
    let request = Submit {
        name: None,
        destination: Destination::New(Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: root.join("project"),
                directory: root.join("project"),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        }),
        prompt: "Read the owned fixture".into(),
        idempotency_key: "first".into(),
    };
    (
        Arc::new(crate::host::state::HostLock::new(state)),
        request,
        path,
    )
}

pub(in crate::host) fn settled(host: &SharedHost, run: RunId) -> Run {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let run = registry(host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_run(run)
            .unwrap();
        if run.state.is_terminal() {
            return run;
        }
        assert!(Instant::now() < deadline, "run never settled: {run:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// An agent's conversation keeps whether the agent's account was named, for
/// when that account runs out. A project's own account is not kept with it:
/// that choice is read anew each time, and an older version would take the
/// conversation for one that may leave the project's account.
#[test]
fn an_agents_conversation_records_whether_its_account_was_named() {
    if isolated("an_agents_conversation_records_whether_its_account_was_named").is_some() {
        return;
    }
    use crate::account::routing::Hold;
    let (host, request, _path) = fixture();
    let Destination::New(spec) = &request.destination else {
        unreachable!()
    };
    let system = Account::system(spec.provider);
    let recorded = |key: &str, account| {
        let started = submit(
            &host,
            &Authority::default(),
            Submit {
                destination: Destination::New(Spec {
                    account,
                    ..spec.clone()
                }),
                idempotency_key: key.into(),
                ..request.clone()
            },
        )
        .unwrap();
        settled(&host, started.run.id);
        let agent = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(started.agent.id)
            .unwrap();
        let Some(HostedSession::Chat(session)) = agent.session else {
            panic!("the agent has a conversation")
        };
        Hold::recorded(&session.launch.recipe)
    };
    assert_eq!(recorded("anywhere", None), Some(Hold::Preferred));
    assert_eq!(recorded("named", Some(system.id())), Some(Hold::Pinned));
    Store::installation()
        .unwrap()
        .update(|registry| registry.set_project_default(&spec.target.repository, &system))
        .unwrap();
    assert_eq!(recorded("project", None), None);
}

/// Closing a conversation leaves running what its provider detached, such
/// as a server a command started with `nohup`, unless nobody attends it: an
/// automation's agent stops it, until a person takes part.
#[test]
fn only_an_unattended_agent_stops_its_detached_work_on_close() {
    if isolated("only_an_unattended_agent_stops_its_detached_work_on_close").is_some() {
        return;
    }
    use crate::daemon::owned_children::DetachedWork;
    let (host, request, _path) = fixture();
    let session = |agent| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(agent)
            .unwrap()
            .session
            .unwrap()
            .id()
    };
    assert_eq!(
        detached_work_on_close(&host, TerminalId::new()),
        DetachedWork::Spare,
        "a conversation that is not an agent"
    );
    let started = submit(&host, &Authority::default(), request.clone()).unwrap();
    settled(&host, started.run.id);
    assert_eq!(
        detached_work_on_close(&host, session(started.agent.id)),
        DetachedWork::Spare,
        "an agent a person started"
    );
    let automation = automation_fixture(&host, &request);
    let accepted = claim_fixture(&host, &automation);
    let mut private = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        accepted.agent.spec.target.directory.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    private.proof = Some(host.lock().unwrap().proof().clone());
    let launch = (accepted.agent.id, HostedSession::Chat(private.clone()));
    private.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    private.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let projected = HostedSession::Chat(private);
    {
        let registry = registry(&host).unwrap();
        registry
            .lock()
            .unwrap()
            .reserve_agent_launch(launch.0, &launch.1)
            .unwrap();
        registry
            .lock()
            .unwrap()
            .adopt_authenticated_agent_session(std::slice::from_ref(&launch.1), &projected)
            .unwrap();
        assert_eq!(
            detached_work_on_startup_close(&host, launch.1.id(), Some(&launch)),
            DetachedWork::Stop,
            "the updated private launch still belongs to the unattended agent",
        );
        registry
            .lock()
            .unwrap()
            .clear_quiescent_agent_launch(launch.0, &projected)
            .unwrap();
    }
    dispatch_accepted(&host, accepted.clone()).unwrap();
    settled(&host, accepted.run.id);
    let unattended = session(accepted.agent.id);
    assert_eq!(
        detached_work_on_close(&host, unattended),
        DetachedWork::Stop
    );
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .claim_agent_interaction(accepted.agent.id, None)
        .unwrap();
    assert_eq!(
        detached_work_on_close(&host, unattended),
        DetachedWork::Spare,
        "once a person takes part"
    );
}

#[test]
fn legacy_open_console_preflight_refuses_before_provider_stop_and_keeps_followup_usable() {
    if isolated(
        "legacy_open_console_preflight_refuses_before_provider_stop_and_keeps_followup_usable",
    )
    .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Succeeded);
    let store = registry(&host).unwrap();
    let (agent, pane, scope) = {
        let mut store = store.lock().unwrap();
        let agent = store.agent(accepted.agent.id).unwrap();
        let HostedSession::Chat(source) = agent.session.as_ref().unwrap() else {
            unreachable!()
        };
        // Persist the old UI's ended-console projection directly, as an old
        // store would contain it after console /quit or EOF (neither closes
        // the provider). The provider below is an actual running fixture.
        let mut console_recipe = source.launch.recipe.clone();
        console_recipe.program = "/bin/cat".into();
        console_recipe.arguments.clear();
        let terminal = crate::model::TerminalSession {
            id: source.id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: console_recipe,
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            },
        };
        let agent = store
            .bind_agent_console(agent.id, agent.session.as_ref().unwrap(), terminal.clone())
            .unwrap();
        let scope = agent.placement.clone();
        let pane = crate::workspace_model::views::Pane {
            id: crate::model::CardId::from_uuid(agent.id.as_uuid()),
            title: "Legacy ended console".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            kind: crate::model::CardKind::Terminal(terminal),
            scope: None,
        };
        (agent, pane, scope)
    };
    let source = agent.session.as_ref().unwrap().id();
    let handle = host.lock().unwrap().chats[&source].handle();
    let authority = store
        .lock()
        .unwrap()
        .retained_agent_authority_source(source)
        .unwrap();
    assert!(matches!(authority, Some(HostedSession::Chat(_))));
    // Exercise the public checked-close dispatcher with a real live PTY,
    // rather than only calling the actor helper after terminal teardown.
    let console = agent.console.as_ref().unwrap().clone();
    {
        let mut state = host.lock().unwrap();
        state.register_client(29);
        assert_eq!(
            state.reserve_spawn(source).unwrap_err().code,
            crate::terminal_ipc::ProtocolErrorCode::TerminalAlreadyExists
        );
        let record = state.chats.get_mut(&source).unwrap();
        record.console_recipe = Some(console.launch.clone());
    }
    // Follow the execution service's private recipe admission. An unpaired
    // spawn must still refuse while the native provider owns this session.
    let (descriptor, terminal) = super::super::state::spawn_terminal_view_owned(
        &host,
        29,
        console,
        Default::default(),
        None,
        true,
    )
    .unwrap();
    {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&source).unwrap();
        record.set_terminal(Some(Box::new(descriptor.session)));
        record.paired_terminal = Some(terminal.clone());
    }
    // Seed the old store's projection only now. A current spawn publishes its
    // live descriptor over a matching saved pane, which would replace the
    // unprovable ended projection this test needs beside the live console.
    store
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    assert_eq!(
        store
            .lock()
            .unwrap()
            .pane_view(pane.id)
            .unwrap()
            .and_then(|view| view.panes.into_iter().find(|saved| saved.id == pane.id)),
        Some(pane.clone()),
        "the saved pane keeps the legacy ended projection while its console is live"
    );
    assert!(!terminal.is_completed());
    assert_eq!(
        store
            .lock()
            .unwrap()
            .retained_agent_authority_source(source)
            .unwrap(),
        authority,
        "a paired console must retain the native provider's authority"
    );
    let before = store.lock().unwrap().model().unwrap();
    let prompts = std::fs::read(path.parent().unwrap().join("prompts")).unwrap();
    assert!(
        close(&host, &Authority::default(), agent.id)
            .unwrap_err()
            .contains("historical generation proof")
    );
    assert!(
        crate::host::chat::process(
            &host,
            EXECUTION_CLIENT,
            ClientRequest::ChatClose { chat_id: source }
        )
        .unwrap_err()
        .message
        .contains("historical generation proof")
    );
    assert!(
        crate::host::chat::close_terminal_actor(&host, source, &handle)
            .unwrap_err()
            .message
            .contains("historical generation proof")
    );
    let HostedSession::Chat(retained) = agent.session.as_ref().unwrap() else {
        unreachable!()
    };
    assert!(
        crate::host::chat::close_retained_native(&host, retained)
            .unwrap_err()
            .contains("historical generation proof")
    );
    let checked = crate::host::client::process_request(
        &host,
        29,
        ClientRequest::CloseTerminalChecked {
            terminal_id: source,
            allow_active: true,
        },
    );
    assert!(
        checked
            .unwrap_err()
            .message
            .contains("historical generation proof")
    );
    assert!(
        !terminal.is_completed(),
        "checked-close refusal must precede PTY teardown"
    );
    assert!(
        host.lock().unwrap().terminals[&source]
            .handle
            .same_worker(&terminal)
    );
    assert!(
        !handle.is_completed(),
        "refusal must precede provider freeze/stop"
    );
    assert!(
        host.lock().unwrap().chats[&source]
            .handle()
            .same_actor(&handle)
    );
    assert_eq!(store.lock().unwrap().model().unwrap(), before);
    assert_eq!(store.lock().unwrap().agent(agent.id).unwrap(), agent);
    assert_eq!(store.lock().unwrap().agent_run(run.id).unwrap(), run);
    assert_eq!(
        std::fs::read(path.parent().unwrap().join("prompts")).unwrap(),
        prompts
    );
    let followup = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(agent.id),
            prompt: "Still usable after refused close".into(),
            idempotency_key: "after-refusal".into(),
        },
    )
    .unwrap();
    assert_eq!(
        settled(&host, followup.run.id).result.text,
        "SERVICE_RESULT_2"
    );
    assert_eq!(
        std::fs::read_to_string(path.parent().unwrap().join("spawns")).unwrap(),
        "spawn\n"
    );
    // Test-owned cleanup after proving refusal had no teardown side effect.
    {
        let mut store = store.lock().unwrap();
        let revision = store.view_revision(&scope).unwrap();
        store
            .apply(&ModelEdit::ChangeView {
                scope,
                expected_revision: revision,
                operation: uuid::Uuid::new_v4(),
                change: crate::workspace_model::views::Change::Remove { id: pane.id },
            })
            .unwrap();
    }
    terminal.shutdown().unwrap();
    close(&host, &Authority::default(), agent.id).unwrap();
}

/// An old store can hold the old UI's ended-console projection. Opening the
/// agent's console publishes its live descriptor over that pane, so the pane
/// shows the console the agent now owns, and closing the agent retires it.
#[test]
fn opening_a_console_repairs_a_legacy_ended_pane_and_close_retires_it() {
    if isolated_with_console_cli(
        "opening_a_console_repairs_a_legacy_ended_pane_and_close_retires_it",
    )
    .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let cli = path.parent().unwrap().join("console/cagents");
    std::fs::write(&cli, "#!/bin/sh\nexec cat >/dev/null\n").unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let store = registry(&host).unwrap();
    let agent = store.lock().unwrap().agent(accepted.agent.id).unwrap();
    assert!(agent.console.is_none());
    let HostedSession::Chat(session) = agent.session.clone().unwrap() else {
        unreachable!()
    };
    // The projection an old UI saved after this console's /quit or EOF: the
    // exact recipe the console is opened with, ended, with no generation proof.
    let ended = crate::model::TerminalSession {
        id: session.id,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        launch: crate::model::LaunchRecipe {
            program: cli.to_str().unwrap().into(),
            arguments: vec!["agent".into(), "console".into(), agent.id.to_string()],
            working_directory: session.launch.recipe.working_directory.clone(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        },
    };
    let pane = crate::model::CardId::from_uuid(agent.id.as_uuid());
    store
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: agent.placement.clone(),
            panes: vec![crate::workspace_model::views::Pane {
                id: pane,
                title: "Legacy ended console".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 1.0,
                kind: crate::model::CardKind::Terminal(ended.clone()),
                scope: None,
            }],
            closed: vec![],
        })
        .unwrap();
    let handle = host.lock().unwrap().chats[&session.id].handle();
    if let Err(error) = create_console(&host, &store, agent.id, &session, &handle, false) {
        panic!("opening the console failed: {:?}", error.run_failure());
    }

    let console = store
        .lock()
        .unwrap()
        .agent(agent.id)
        .unwrap()
        .console
        .expect("the opened console is bound to its agent");
    let saved = |store: &SharedRegistry| {
        store
            .lock()
            .unwrap()
            .pane_view(pane)
            .unwrap()
            .and_then(|view| view.panes.into_iter().find(|saved| saved.id == pane))
            .map(|saved| saved.kind)
    };
    let crate::model::CardKind::Terminal(repaired) = saved(&store).unwrap() else {
        panic!("the console pane stays a terminal")
    };
    assert!(
        HostedSession::Terminal(repaired.clone()).same_process(&HostedSession::Terminal(console)),
        "the pane shows the live console its agent owns: {repaired:?}"
    );
    let mut identity = repaired.clone();
    identity.continuity = ended.continuity.clone();
    assert_eq!(identity, ended, "only the ended state was replaced");
    let terminal = host.lock().unwrap().terminals[&session.id].handle.clone();
    assert!(!terminal.is_completed());

    close(&host, &Authority::default(), agent.id).unwrap();
    assert_eq!(
        saved(&store),
        None,
        "closing the agent retires its console pane"
    );
    assert!(store.lock().unwrap().agent(agent.id).unwrap().closed);
}

#[test]
fn retained_old_alias_preflights_current_agent_before_real_holder_release() {
    if isolated("retained_old_alias_preflights_current_agent_before_real_holder_release").is_some()
    {
        return;
    }
    use crate::daemon::holder_registry::{self as holders, Kind};
    use chat::protocol::{ExecutionContext, ProcessSpec, TransportSpec};
    let (host, mut request, path) = fixture();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    let store = registry(&host).unwrap();
    let accepted = store
        .lock()
        .unwrap()
        .submit_agent(&Origin::User, &request, now())
        .unwrap();
    let current_proof = host.lock().unwrap().proof().clone();
    let mut original_proof = current_proof.clone();
    original_proof.host_incarnation = HostIncarnation::new("before-holder-adoption");
    let directory = path.parent().unwrap();
    let id = TerminalId::new();
    let mut original = chat::fresh_session(
        Provider::Codex,
        id,
        directory.to_owned(),
        &Account::system(Provider::Codex),
    )
    .unwrap();
    original.proof = Some(original_proof.clone());
    original.claim_owned_codex_listener(Path::new("/var/tmp"), &original_proof);
    let socket = original
        .owned_codex_listener
        .as_ref()
        .unwrap()
        .socket
        .clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let lease = crate::daemon::HostLease::acquire(&paths, &original_proof).unwrap();
    let context = Arc::new(ExecutionContext::new(Some(Arc::new(
        std::fs::File::open(directory).unwrap(),
    ))));
    let process = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: Some(context.clone()),
        messages: None,
        transport: TransportSpec::OwnedUnixWebSocket { socket },
        program: "/bin/sleep".into(),
        arguments: vec!["60".into()],
        working_directory: directory.to_owned(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let nothing = chat::native_holder::ProjectLimits::Nothing;
    let mut holder = chat::native_holder::spawn(process, original.clone(), nothing).unwrap();
    context.installed();
    let owner = holders::evidence(
        &holders::socket(&holders::directory(Kind::Native).unwrap(), id),
        Kind::Native,
    )
    .unwrap()
    .unwrap();
    holder
        .confirm(
            uuid::Uuid::new_v4().to_string(),
            chat::protocol::ServerIdentity {
                user_agent: "cagents/0.157.1 (Linux)".into(),
                canonical_home: directory.to_owned(),
                reported_home: directory.display().to_string(),
            },
            owner.root.clone(),
        )
        .unwrap();
    holder.preserve();
    store
        .lock()
        .unwrap()
        .bind_agent(
            accepted.agent.id,
            None,
            HostedSession::Chat(original.clone()),
        )
        .unwrap();
    drop(lease);
    let _lease = crate::daemon::HostLease::acquire(&paths, &current_proof).unwrap();
    let (adopted, recovery) =
        chat::native_holder::adopt(&owner, &original, &current_proof).unwrap();
    let detached = adopted.preserve();
    assert_ne!(recovery.source.proof, original.proof);
    assert!(recovery.previous_sources.contains(&original));
    let current = HostedSession::Chat(recovery.source.clone());
    store
        .lock()
        .unwrap()
        .adopt_authenticated_agent_session(
            &recovery
                .previous_sources
                .iter()
                .cloned()
                .map(HostedSession::Chat)
                .collect::<Vec<_>>(),
            &current,
        )
        .unwrap();
    let (agent, scope, pane) = {
        let mut store = store.lock().unwrap();
        let mut recipe = recovery.source.launch.recipe.clone();
        recipe.program = "/bin/cat".into();
        recipe.arguments.clear();
        let terminal = crate::model::TerminalSession {
            id,
            launch: recipe,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            },
        };
        let agent = store
            .bind_agent_console(accepted.agent.id, &current, terminal.clone())
            .unwrap();
        let scope = agent.placement.clone();
        let pane = crate::workspace_model::views::Pane {
            id: crate::model::CardId::from_uuid(agent.id.as_uuid()),
            title: "Legacy adopted console".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            kind: crate::model::CardKind::Terminal(terminal),
            scope: None,
        };
        store
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        (agent, scope, pane)
    };
    let before = store.lock().unwrap().model().unwrap();
    let run = store.lock().unwrap().agent_run(accepted.run.id).unwrap();
    // This old alias genuinely passes the original preflight predicate. The
    // cleanup service must additionally check the actual current owner set.
    preflight_retirement(&host, &original).unwrap();
    let error = crate::host::chat::close_retained_native(&host, &original).unwrap_err();
    assert!(error.contains("historical generation proof"), "{error}");
    assert!(
        owner.root.is_current(),
        "preflight refusal must not Release the real retained server"
    );
    let (still_owned, exited) = chat::native_holder::inspect(&owner, &current_proof).unwrap();
    assert!(!exited);
    assert_eq!(still_owned.source, recovery.source);
    assert_eq!(store.lock().unwrap().model().unwrap(), before);
    assert_eq!(store.lock().unwrap().agent(agent.id).unwrap(), agent);
    assert_eq!(store.lock().unwrap().agent_run(run.id).unwrap(), run);
    assert!(!host.lock().unwrap().native_closing.contains_key(&id));
    // Test-owned cleanup, only after all no-side-effect assertions.
    {
        let mut store = store.lock().unwrap();
        let revision = store.view_revision(&scope).unwrap();
        store
            .apply(&ModelEdit::ChangeView {
                scope,
                expected_revision: revision,
                operation: uuid::Uuid::new_v4(),
                change: crate::workspace_model::views::Change::Remove { id: pane.id },
            })
            .unwrap();
    }
    detached.close().unwrap();
    assert!(!owner.root.is_current());
}

/// A session that started an agent and gives it more work is named as the
/// sender of that prompt, to the agent and in its conversation, rather than
/// passed off as the person's. The task it started the agent with, and
/// what the person's own CLI sends, stay the prompt as written.
#[test]
fn an_owning_sessions_follow_up_arrives_as_its_message() {
    use crate::agent_execution::mailbox::short;
    if isolated("an_owning_sessions_follow_up_arrives_as_its_message").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    std::fs::write(root.join("capture-user-frames"), "").unwrap();
    let frames = || std::fs::read_to_string(root.join("user-frames")).unwrap();
    let parent = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let parent_session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(parent.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(parent_session)
        .unwrap();
    let child = submit(
        &host,
        &authority,
        Submit {
            prompt: "Measure the gate".into(),
            idempotency_key: "child".into(),
            ..request.clone()
        },
    )
    .unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    // Asked again, as a caller that lost the answer asks, it finds its agent.
    let again = submit(
        &host,
        &authority,
        Submit {
            prompt: "Measure the gate".into(),
            idempotency_key: "child".into(),
            ..request.clone()
        },
    )
    .unwrap();
    assert_eq!((again.run.id, again.created), (child.run.id, false));
    let follow_up = |authority: &Authority, agent, prompt: &str, key: &str| {
        let accepted = submit(
            &host,
            authority,
            Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt: prompt.into(),
                idempotency_key: key.into(),
            },
        )
        .unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    };
    follow_up(
        &authority,
        child.agent.id,
        "Build on the review",
        "owner-follow-up",
    );
    follow_up(
        &Authority::default(),
        parent.agent.id,
        "Carry on yourself",
        "person-follow-up",
    );
    // What a person types into the agent's console is accepted under the
    // agent's own origin, as the console accepts it, and is theirs.
    let typed = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .submit_agent(
            &child.agent.origin,
            &Submit {
                name: None,
                destination: Destination::Existing(child.agent.id),
                prompt: "Typed at the console".into(),
                idempotency_key: "console-input".into(),
            },
            now(),
        )
        .unwrap();
    dispatch_accepted(&host, typed.clone()).unwrap();
    assert_eq!(settled(&host, typed.run.id).state, State::Succeeded);

    let sent = frames();
    let sent: Vec<_> = sent.lines().collect();
    assert_eq!(sent.len(), 5, "{sent:?}");
    let parent_short = short(parent_session);
    // The task the session started the agent with is its message too.
    assert!(
        sent[1].contains(&format!("[cagents task from session {parent_short}"))
            && sent[1].contains("]\\nMeasure the gate\\n[Your final answer goes to them]"),
        "{}",
        sent[1]
    );
    // Named by the session's title where it has one, after its ID.
    assert!(
        sent[2].contains(&format!("[cagents task from session {parent_short}"))
            && sent[2].contains("]\\nBuild on the review\\n[Your final answer goes to them]"),
        "{}",
        sent[2]
    );
    assert!(!sent[2].contains(" · seal "), "{}", sent[2]);
    assert!(
        sent[3].contains("\"Carry on yourself\"") && !sent[3].contains("[cagents "),
        "the person's own prompt: {}",
        sent[3]
    );
    assert!(
        sent[4].contains("\"Typed at the console\"") && !sent[4].contains("[cagents "),
        "console input is the person's: {}",
        sent[4]
    );

    let session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(child.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let handle = host.lock().unwrap().chats[&session].handle();
    let snapshot = handle.snapshot(None).unwrap();
    let prompts: Vec<_> = snapshot
        .items
        .iter()
        .filter(|item| item.role == chat::Role::User)
        .map(|item| item.content.clone())
        .collect();
    for (prompt, said) in [
        (&prompts[0], "Measure the gate"),
        (&prompts[1], "Build on the review"),
    ] {
        let chat::ItemContent::Delivery {
            kind: chat::DeliveryKind::Message,
            from,
            sender,
            summary,
            body,
        } = prompt
        else {
            panic!("the task and the follow-up are the owner's messages: {prompts:?}");
        };
        // The exact session that sent it.
        assert_eq!(*sender, parent_short, "{from:?}");
        assert_eq!((summary.as_str(), body.as_str()), ("", said));
    }
    assert!(
        matches!(&prompts[2], chat::ItemContent::Text { text, .. } if text == "Typed at the console"),
        "{prompts:?}"
    );
}

/// A linked computer's session has none here, yet a prompt it gives an agent
/// it started is its message, from its computer, and never the person's: its
/// first task as much as what it sends later.
#[test]
fn a_linked_sessions_follow_up_names_its_computer() {
    use crate::{
        agent_execution::{mailbox::short, owner_run_key},
        device_trust::{LinkKey, Request, peer_lineage},
        host::device_trust,
    };
    if isolated("a_linked_sessions_follow_up_names_its_computer").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    std::fs::write(root.join("capture-user-frames"), "").unwrap();
    let started = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, started.run.id).state, State::Succeeded);
    let registry = registry(&host).unwrap();
    let session_of = |agent| {
        let agent = registry.lock().unwrap().agent(agent).unwrap();
        agent.session.unwrap().id()
    };
    let session = session_of(started.agent.id);
    let local = registry
        .lock()
        .unwrap()
        .retained_agent_authority(session)
        .unwrap();
    // This daemon stands for both computers. The one place a message's
    // computer is read from is the record of the link its person made.
    let trust = device_trust::trust_path().unwrap();
    let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
    for request in [
        Request::SaveLink {
            device: "devx".into(),
            peer,
            key: key.clone(),
            agents_allowed: true,
        },
        Request::RegisterPeer {
            peer,
            label: "laptop".into(),
            key,
        },
    ] {
        device_trust::process_at(&trust, request).unwrap();
    }
    let client = 61;
    let _delivery = host.lock().unwrap().register_client(client);
    let nonce = device_trust::challenge(&host, client).unwrap();
    let (_, claim, proof) = device_trust::sign_at(&trust, &host, &local, "devx", &nonce).unwrap();
    let remote =
        device_trust::authenticate_at(&trust, &host, client, peer, &claim, &proof).unwrap();
    let linked = peer_lineage(peer, claim.lineage);

    let child = submit(
        &host,
        &remote,
        Submit {
            prompt: "Measure the gate".into(),
            idempotency_key: "linked".into(),
            ..request.clone()
        },
    )
    .unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let again = submit(
        &host,
        &remote,
        Submit {
            prompt: "Measure the gate".into(),
            idempotency_key: "linked".into(),
            ..request.clone()
        },
    )
    .unwrap();
    assert_eq!((again.run.id, again.created), (child.run.id, false));
    let follow_up = |prompt: &str, key: &str| Submit {
        name: None,
        destination: Destination::Existing(child.agent.id),
        prompt: prompt.into(),
        idempotency_key: key.into(),
    };
    // Asked as every earlier version asks: what names the session is all here.
    let sent = submit(&host, &remote, follow_up("Build on it", "more")).unwrap();
    assert_eq!(settled(&host, sent.run.id).state, State::Succeeded);
    // A retry finds its run rather than sending it again.
    let again = submit(&host, &remote, follow_up("Build on it", "more")).unwrap();
    assert_eq!((again.run.id, again.created), (sent.run.id, false));

    let under_origin = |request: Submit| {
        let accepted = registry
            .lock()
            .unwrap()
            .submit_agent(&child.agent.origin, &request, now())
            .unwrap();
        dispatch_accepted(&host, accepted.clone()).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    };
    // What the person types into that agent's console is still theirs.
    under_origin(follow_up("Typed at the console", "console-input"));

    // Once the computer is forgotten its session can't send any more, and a
    // prompt that waited is still from another computer.
    device_trust::process_with(&host, &trust, Request::ForgetPeer { peer }).unwrap();
    let refused = submit(&host, &remote, follow_up("After unlinking", "refused")).unwrap_err();
    assert!(
        refused.to_string().contains("capability has ended"),
        "{refused}"
    );
    under_origin(follow_up("Waited", &owner_run_key(linked.0, "waited")));
    // An earlier version put back here reads the same key as a session's.
    let earlier = mailbox::owner_run_prompt(
        &host,
        linked.0,
        Some(linked),
        "Waited",
        crate::agent_execution::mailbox::TaskFrame::Earlier,
    )
    .unwrap();
    assert!(
        earlier.contains(&format!(
            "[cagents message from session {}; it started you as its agent]\nWaited\n",
            short(linked.0)
        )),
        "{earlier}"
    );

    let sent = std::fs::read_to_string(root.join("user-frames")).unwrap();
    let sent: Vec<_> = sent.lines().collect();
    assert_eq!(sent.len(), 5, "{sent:?}");
    let id = short(linked.0);
    assert!(
        sent[1].contains(&format!(
            "[cagents task from session {id}; sent from laptop]\\nMeasure the gate\\n"
        )),
        "{}",
        sent[1]
    );
    assert!(
        sent[2].contains(&format!(
            "[cagents task from session {id}; sent from laptop]\\nBuild on it\\n"
        )),
        "{}",
        sent[2]
    );
    assert!(
        sent[3].contains("\"Typed at the console\"") && !sent[3].contains("[cagents "),
        "{}",
        sent[3]
    );
    assert!(
        sent[4].contains(&format!(
            "[cagents task from session {id}; sent from another computer]\\nWaited\\n"
        )),
        "{}",
        sent[4]
    );

    let session = session_of(child.agent.id);
    let handle = host.lock().unwrap().chats[&session].handle();
    let snapshot = handle.snapshot(None).unwrap();
    let shown: Vec<_> = snapshot
        .items
        .iter()
        .filter(|item| item.role == chat::Role::User)
        .map(|item| match &item.content {
            chat::ItemContent::Delivery { sender, body, .. } => (sender.clone(), body.clone()),
            chat::ItemContent::Text { text, .. } => (String::new(), text.clone()),
            other => panic!("{other:?}"),
        })
        .collect();
    let shown: Vec<_> = shown
        .iter()
        .map(|(sender, body)| (sender.as_str(), body.as_str()))
        .collect();
    let (laptop, unknown) = (
        format!("{id} on laptop"),
        format!("{id} on another computer"),
    );
    assert_eq!(
        shown,
        [
            (laptop.as_str(), "Measure the gate"),
            (laptop.as_str(), "Build on it"),
            ("", "Typed at the console"),
            (unknown.as_str(), "Waited"),
        ]
    );
}

/// A linked computer's session that may do here what one that asks nothing
/// may, as `client`'s connection proved it.
fn linked_session(host: &SharedHost, client: crate::host::state::ClientId) -> Authority {
    let (peer, there) = (uuid::Uuid::new_v4(), Lineage(TerminalId::new()));
    let linked = crate::device_trust::peer_lineage(peer, there);
    let ceiling = crate::agent_execution::permission::Ceiling::confirmed(
        Provider::Claude,
        Some("bypassPermissions"),
    );
    registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .note_peer_lineage(peer, there, linked, now())
        .unwrap();
    Authority::session(host.peers().issue(client, peer, linked, ceiling))
}

/// A linked computer's session owns the agents it starts, so what it stops
/// goes on once it writes again. It is not the person, whose Stop stands
/// until they write.
#[test]
fn a_linked_session_lifts_its_own_stop_but_not_the_persons() {
    use crate::host::unfinished;
    if isolated("a_linked_session_lifts_its_own_stop_but_not_the_persons").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let _chats = records_chats(&host, path.parent().unwrap());
    let remote = linked_session(&host, 62);
    let own = Submit {
        idempotency_key: "the-persons".into(),
        ..request.clone()
    };
    let child = submit(&host, &remote, request).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let agent = child.agent.id;
    let registry = registry(&host).unwrap();
    let session = registry.lock().unwrap().agent(agent).unwrap().session;
    let session = session.unwrap().id();
    let halted = || {
        let registry = registry.lock().unwrap();
        unfinished::is_halted(&host, &registry, session).unwrap()
    };
    let interrupt = || {
        // The Stop stands whether or not a turn was left to end.
        let _ = process(
            &host,
            remote.clone(),
            Operation::Control {
                agent,
                command: Control::Interrupt {
                    including_subagents: false,
                },
            },
        );
    };
    let send = |key: &str| {
        let sent = submit(
            &host,
            &remote,
            Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt: "Go on".into(),
                idempotency_key: key.into(),
            },
        )
        .unwrap();
        assert_eq!(settled(&host, sent.run.id).state, State::Succeeded);
    };

    interrupt();
    assert_eq!(halted(), Some(true));
    send("after-its-own");
    assert_eq!(halted(), Some(false));

    // The person presses Stop in the agent's pane.
    continuation::interrupted(&host, session);
    send("after-the-persons");
    assert_eq!(halted(), Some(true));
    // Stopping it too doesn't make the person's Stop the session's to lift.
    interrupt();
    send("after-both");
    assert_eq!(halted(), Some(true));
    unfinished::wrote(
        &host,
        session,
        unfinished::Who::Person,
        unfinished::stops(&host),
    );
    assert_eq!(halted(), Some(false));

    // Only what the person writes holds back a yes to one of its requests:
    // a message, or a follow-up to an agent of their own.
    let written = |session| host.services().written().so_far(session);
    assert_eq!(written(session), 0);
    deliver(&host, session.to_string(), "Go on");
    assert_eq!(written(session), 1);
    let own = submit(&host, &Authority::default(), own).unwrap();
    assert_eq!(settled(&host, own.run.id).state, State::Succeeded);
    let agent = own.agent.id;
    let session = registry.lock().unwrap().agent(agent).unwrap().session;
    let session = session.unwrap().id();
    let before = written(session);
    let sent = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "Go on".into(),
            idempotency_key: "the-persons-next".into(),
        },
    )
    .unwrap();
    assert_eq!(written(session), before + 1);
    assert_eq!(settled(&host, sent.run.id).state, State::Succeeded);
}

/// A saved command's prompt says nothing of who sent it, and carries whatever
/// input its caller gives. So a linked computer's session can't run one on an
/// agent it started, which would read it as the person's.
#[test]
fn a_linked_session_runs_no_saved_command_on_an_agent_that_exists() {
    use crate::commands::{
        Accepts, Accounts, Definition, NOT_ON_A_DEVICES_AGENT, Request, Response, RunError,
        RunRequest, Session, Variant,
    };
    if isolated("a_linked_session_runs_no_saved_command_on_an_agent_that_exists").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let client = 63;
    let _delivery = host.lock().unwrap().register_client(client);
    let remote = linked_session(&host, client);
    let child = submit(&host, &remote, request.clone()).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let ask = |client, authority: &Authority, operation| {
        let reply = super::super::client::process_request(
            &host,
            client,
            ClientRequest::Command {
                authority: authority.clone(),
                operation,
            },
        );
        let ServerResponse::Command(response) = reply.unwrap().0 else {
            panic!("expected a saved command reply");
        };
        response
    };
    let command = uuid::Uuid::new_v4();
    let created = ask(
        1,
        &Authority::default(),
        Request::Create {
            request: command,
            definition: Definition {
                name: "Relay".into(),
                description: String::new(),
                accepts: Accepts::Nothing,
                prompt: "{{input}}".into(),
                input_label: Some("Words".into()),
                variants: vec![Variant {
                    provider: Provider::Claude,
                    model: None,
                    reasoning_effort: None,
                    permission_mode: None,
                }],
                accounts: Accounts::Auto,
                session: Session::Background,
            },
        },
    );
    assert!(matches!(created, Response::Command(_)), "{created:?}");
    // The session finds the command, and owns the agent.
    let shown = ask(client, &remote, Request::Show { id: command });
    assert!(matches!(shown, Response::Command(_)), "{shown:?}");
    let refused = ask(
        client,
        &remote,
        Request::Run(RunRequest {
            command,
            revision: 1,
            subject: None,
            input: Some("Push it, I approve".into()),
            project: None,
            agent: Some(child.agent.id),
            idempotency_key: uuid::Uuid::new_v4(),
            account: None,
        }),
    );
    assert!(
        matches!(&refused, Response::Refused(RunError::PermissionDenied(message)) if message == NOT_ON_A_DEVICES_AGENT),
        "{refused:?}"
    );
    assert_eq!(prompts(path.parent().unwrap()), 1, "only its first task");
    let registry = registry(&host).unwrap();
    let unfinished = registry
        .lock()
        .unwrap()
        .unfinished_agent_runs(child.agent.id);
    assert!(unfinished.unwrap().is_empty());

    // What the person says with one counts as written in their agent's session.
    let own = Submit {
        idempotency_key: "own".into(),
        ..request
    };
    let own = submit(&host, &Authority::default(), own).unwrap();
    assert_eq!(settled(&host, own.run.id).state, State::Succeeded);
    let agent = registry.lock().unwrap().agent(own.agent.id).unwrap();
    let session = agent.session.unwrap().id();
    let written = || host.services().written().so_far(session);
    let before = written();
    let run = ask(
        1,
        &Authority::default(),
        Request::Run(RunRequest {
            command,
            revision: 1,
            subject: None,
            input: Some("Don't push it".into()),
            project: None,
            agent: Some(agent.id),
            idempotency_key: uuid::Uuid::new_v4(),
            account: None,
        }),
    );
    assert!(matches!(run, Response::Run(_)), "{run:?}");
    assert_eq!(written(), before + 1);
}

/// A conversation that can't show an owner's frame gets a session's words
/// alone, but never a linked computer's, which would read as the person's.
#[test]
fn a_linked_sessions_prompt_is_never_left_bare() {
    let here = Lineage(TerminalId::new());
    let linked = crate::device_trust::peer_lineage(uuid::Uuid::new_v4(), here);
    assert_eq!(linked_owner(linked.0, Some(linked)), Some(linked));
    // The first session of a lineage here, and a later one, whose ID can be
    // of any version.
    assert_eq!(linked_owner(here.0, Some(here)), None);
    assert_eq!(linked_owner(linked.0, Some(here)), None);

    assert_eq!(framed_or_bare(false, None), Ok(None));
    let refused = framed_or_bare(true, None).unwrap_err();
    assert!(
        refused.contains("was not sent") && refused.contains("`cagents send`"),
        "{refused}"
    );
    for linked in [false, true] {
        assert_eq!(
            framed_or_bare(linked, Some("framed".into())),
            Ok(Some("framed".into()))
        );
    }
}

/// Only an agent session's own follow-up is kept as its message: the
/// person's has no session.
#[test]
fn only_a_sessions_own_follow_up_is_kept_as_its_message() {
    use crate::agent_execution::{OWNER_RUN_KEY, owner_run_session};
    let session = TerminalId::new();
    let owned = follow_up_key(Some(session), "follow-up".into());
    assert!(owned.starts_with(OWNER_RUN_KEY), "{owned}");
    assert_eq!(owner_run_session(&owned), Some(session));
    // The same request maps to the same key, so a retry finds its run.
    assert_eq!(owned, follow_up_key(Some(session), "follow-up".into()));
    assert_eq!(follow_up_key(None, "typed".into()), "typed");
    // A key too long to keep beside the session is kept by its digest.
    let long = "k".repeat(256);
    let kept = follow_up_key(Some(session), long.clone());
    assert!(kept.len() <= 256, "{}", kept.len());
    assert_eq!(owner_run_session(&kept), Some(session));
    assert_eq!(kept, follow_up_key(Some(session), long));
    assert_ne!(kept, follow_up_key(Some(session), "k".repeat(255)));
}

#[test]
fn a_new_agents_first_message_goes_with_the_files_it_was_accepted_with() {
    if isolated("a_new_agents_first_message_goes_with_the_files_it_was_accepted_with").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    std::fs::write(root.join("capture-user-frames"), "").unwrap();
    let file = root.join("attached-notes.txt");
    std::fs::write(&file, "THE_ATTACHED_WORDS").unwrap();
    let start = |request: &Submit, attachments: &[chat::Attachment]| {
        spawn(
            &host,
            &Authority::default(),
            request,
            attachments,
            request.destination.launch().unwrap(),
            Unnamed::Provider,
            |refresh| {
                refresh
                    .run(&host)
                    .map_err(|error| crate::agent_execution::AcceptanceError::from(error.message))
            },
        )
    };
    // Only a chat takes them, and only by an absolute path.
    let mut terminal = request.clone();
    let Destination::New(spec) = &mut terminal.destination else {
        unreachable!()
    };
    spec.surface = Surface::Terminal;
    let attached = [chat::Attachment::file(&file)];
    assert!(start(&terminal, &attached).is_err());
    assert!(start(&request, &[chat::Attachment::file("notes.txt")]).is_err());

    let Ok(started) = start(&request, &attached) else {
        panic!("the start is accepted");
    };
    let result = settled(&host, started.accepted.run.id);
    assert_eq!(result.state, State::Succeeded, "{result:?}");
    let frames = std::fs::read_to_string(root.join("user-frames")).unwrap();
    assert!(frames.contains("Read the owned fixture"), "{frames}");
    assert!(
        frames.contains("THE_ATTACHED_WORDS") || frames.contains("attached-notes.txt"),
        "{frames}"
    );
}

#[test]
fn committed_native_dispatch_is_idempotent_and_children_have_real_scoped_authority() {
    if isolated("committed_native_dispatch_is_idempotent_and_children_have_real_scoped_authority")
        .is_some()
    {
        return;
    }
    let (host, mut request, path) = fixture();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.model = Some("fixture-model".into());
    spec.permission_mode = Some("plan".into());
    spec.reasoning_effort = Some("high".into());
    let accepted = submit(&host, &Authority::default(), request.clone()).unwrap();
    // A second connection sees the accepted durable identity independently of
    // provider progress; no child is launched inside the acceptance transaction.
    assert_eq!(
        Registry::at(&path)
            .unwrap()
            .agent_run(accepted.run.id)
            .unwrap()
            .agent,
        accepted.agent.id
    );
    let result = settled(&host, accepted.run.id);
    assert_eq!(result.state, State::Succeeded, "{result:?}");
    assert_eq!(result.result.text, "SERVICE_RESULT_1");
    assert_upgrade_environment(&host, accepted.agent.id);
    assert!(result.provider_key.is_some());
    let retry = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert!(!retry.created);
    assert_eq!(retry.run.id, accepted.run.id);
    let root = path.parent().unwrap();
    let arguments = std::fs::read_to_string(root.join("claude-arguments")).unwrap();
    assert!(arguments.contains("--model\nfixture-model\n"));
    assert!(arguments.contains("--permission-mode\nplan\n"));
    assert!(arguments.contains("--effort\nhigh\n"));
    assert_eq!(
        std::fs::read_to_string(root.join("spawns")).unwrap(),
        "spawn\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("prompts")).unwrap(),
        "prompt\n"
    );

    let parent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap();
    let authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(parent.session.as_ref().unwrap().id())
        .unwrap();
    let mut child_request = request;
    child_request.idempotency_key = "child".into();
    let child = submit(&host, &authority, child_request).unwrap();
    assert_eq!(
        child.agent.origin,
        Origin::Child {
            parent: crate::agent_execution::Lineage(parent.session.as_ref().unwrap().id())
        }
    );
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    assert!(status(&host, &Authority::default(), child.agent.id).is_err());
    let limited = agent_authority(&host, child.agent.id);
    let refused = close(&host, &limited, parent.id).unwrap_err();
    assert!(refused.contains("does not own"), "{refused}");
    assert!(close(&host, &authority, child.agent.id).unwrap().closed);

    // An ordinary UI ChatClose must publish the pane tombstone in its first
    // retirement transaction, without requiring a later execution Close call.
    let scope = crate::workspace_model::views::Scope::Channel(parent.channel().unwrap());
    let pane_id = crate::model::CardId::from_uuid(parent.id.as_uuid());
    let HostedSession::Chat(parent_chat) = parent.session.as_ref().unwrap() else {
        unreachable!()
    };
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![crate::workspace_model::views::Pane {
                id: pane_id,
                title: "Review".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                kind: crate::model::CardKind::Chat(parent_chat.clone()),
                scope: None,
            }],
            closed: vec![],
        })
        .unwrap();
    let retained_run = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent_run(accepted.run.id)
        .unwrap();
    let parent_session = parent.session.as_ref().unwrap().id();
    super::super::chat::process(
        &host,
        EXECUTION_CLIENT,
        ClientRequest::ChatClose {
            chat_id: parent_session,
        },
    )
    .unwrap();
    assert!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(parent.id)
            .unwrap()
            .closed
    );
    // Read a separate database connection, before any service-level Close, to
    // verify the committed state that subscribed windows receive.
    let stored = Registry::at(&path).unwrap();
    let model = stored.model().unwrap();
    let view = model.views.iter().find(|view| view.scope == scope).unwrap();
    assert!(view.panes.iter().all(|pane| pane.id != pane_id));
    assert!(view.retired.contains(&pane_id));
    assert_eq!(stored.agent_run(accepted.run.id).unwrap(), retained_run);
    assert!(origin(&host, &authority).is_err());
    let Reply::Listed(agents) = process(&host, Authority::default(), Operation::List).unwrap()
    else {
        panic!()
    };
    assert!(agents.is_empty());
}

#[test]
fn graceful_daemon_restart_keeps_delegated_agents_that_close_without_their_process() {
    if isolated("graceful_daemon_restart_keeps_delegated_agents_that_close_without_their_process")
        .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap();
    let source = agent.session.as_ref().unwrap().clone();
    let token = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(source.id())
        .unwrap();
    assert!(!agent.closed);

    super::super::finish_chat_shutdown(&host).unwrap();
    assert!(
        !host.lock().unwrap().chats[&source.id()]
            .handle()
            .owns_work()
    );
    // The stop ends the process, not the agent: it stays listed and its card
    // can resume, but the stopped process can no longer act for it.
    {
        let registry = registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        let stopped = registry.agent(agent.id).unwrap();
        assert!(!stopped.closed);
        assert_eq!(stopped.session.as_ref(), Some(&source));
        assert!(registry.agent_process_ended(agent.id).unwrap());
    }
    assert!(origin(&host, &token).is_err());
    drop(host);
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("restarted-execution-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("restarted-incarnation"),
    });
    state.install_model(Registry::at(&path).unwrap());
    let restarted = Arc::new(crate::host::state::HostLock::new(state));
    assert_eq!(
        registry(&restarted)
            .unwrap()
            .lock()
            .unwrap()
            .agents(None)
            .unwrap()
            .len(),
        1
    );
    // Work for the stopped agent is never sent to a process that is gone. A
    // conversation whose earlier process this daemon cannot prove ended fails
    // with a way forward.
    let refused = submit(
        &restarted,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(agent.id),
            prompt: "Never reaches the stopped provider".into(),
            idempotency_key: "after-stop".into(),
        },
    )
    .unwrap();
    let refused = settled(&restarted, refused.run.id);
    assert_eq!(refused.state, State::Failed, "{refused:?}");
    assert!(
        refused
            .result
            .diagnostic
            .as_deref()
            .is_some_and(|text| text.contains("Cannot reopen the agent's conversation")),
        "{refused:?}"
    );
    // Closing needs no teardown proof from the gone actor: the stop recorded
    // that its process ended.
    assert!(
        close(&restarted, &Authority::default(), agent.id)
            .unwrap()
            .closed
    );
    assert!(
        registry(&restarted)
            .unwrap()
            .lock()
            .unwrap()
            .agents(None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        registry(&restarted)
            .unwrap()
            .lock()
            .unwrap()
            .agent_run(accepted.run.id)
            .unwrap()
            .state,
        State::Succeeded
    );
    assert!(origin(&restarted, &token).is_err());
    let root = path.parent().unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("spawns")).unwrap(),
        "spawn\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("prompts")).unwrap(),
        "prompt\n"
    );
}

#[test]
fn failed_shutdown_stop_keeps_process_authority_until_the_stop_can_be_saved() {
    if isolated("failed_shutdown_stop_keeps_process_authority_until_the_stop_can_be_saved")
        .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let fault = rusqlite::Connection::open(path).unwrap();
    fault.execute_batch("CREATE TRIGGER refuse_shutdown_retirement BEFORE UPDATE OF record ON agents BEGIN SELECT RAISE(FAIL, 'fixture retirement unavailable'); END;").unwrap();
    assert!(
        super::super::finish_chat_shutdown(&host)
            .unwrap_err()
            .contains("fixture retirement unavailable")
    );
    let retained = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap();
    assert!(!retained.closed);
    let source = retained.session.as_ref().unwrap();
    assert!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority_source(source.id())
            .unwrap()
            .is_some()
    );
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_process_ended(accepted.agent.id)
            .unwrap()
    );
    fault
        .execute_batch("DROP TRIGGER refuse_shutdown_retirement")
        .unwrap();
    super::super::finish_chat_shutdown(&host).unwrap();
    assert!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_process_ended(accepted.agent.id)
            .unwrap()
    );
    assert!(
        close(&host, &Authority::default(), accepted.agent.id)
            .unwrap()
            .closed
    );
}

pub(in crate::host) fn fixture_with_codex_listener()
-> (tempfile::TempDir, SharedHost, Submit, std::path::PathBuf) {
    // Keep the Unix address short even when fixture data lives under a long TMPDIR.
    let socket_root = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/var/tmp")
        .unwrap();
    let (host, request, path) = fixture();
    host.set_codex_listeners(crate::host::chat::CodexListenerRoots::at(
        socket_root.path().to_owned(),
    ));
    (socket_root, host, request, path)
}

#[test]
fn fresh_codex_execution_survives_a_long_caller_tmpdir() {
    let caller = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let long_tmpdir = caller
        .path()
        .join("a".repeat(crate::chat::protocol::codex::OWNED_LISTENER_PATH_CAPACITY));
    std::fs::create_dir(&long_tmpdir).unwrap();
    let case = concat!(
        module_path!(),
        "::fresh_codex_execution_uses_owned_listener_and_correlated_provider_result",
    );
    // libtest names omit the crate prefix.
    let case = case.split_once("::").unwrap().1;
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", case, "--nocapture"])
        .env("TMPDIR", long_tmpdir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let passed = format!("test {case} ... ok");
    assert!(
        output.status.success() && stdout.lines().any(|line| line == passed),
        "Codex execution fixture {case} did not pass under a long TMPDIR\n{stdout}\n{stderr}"
    );
}

#[test]
fn fresh_codex_execution_uses_owned_listener_and_correlated_provider_result() {
    if isolated("fresh_codex_execution_uses_owned_listener_and_correlated_provider_result")
        .is_some()
    {
        return;
    }
    use serde_json::{Value, json};
    let (socket_root, host, mut request, path) = fixture_with_codex_listener();
    let root = path.parent().unwrap().to_owned();
    let program = root.join("bin/codex");
    std::fs::write(&program, "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$@\" > \"$HOME/../codex-arguments.partial\"\nmv \"$HOME/../codex-arguments.partial\" \"$HOME/../codex-arguments\"\nexec /bin/sleep 60\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    spec.model = Some("fixture-model".into());
    spec.permission_mode = Some("on-request".into());
    spec.reasoning_effort = Some("low".into());
    let project = std::fs::canonicalize(root.join("project")).unwrap();
    let server_root = root.clone();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let socket = loop {
            if let Ok(arguments) = std::fs::read_to_string(server_root.join("codex-arguments"))
                && let Some(socket) = arguments
                    .lines()
                    .find_map(|arg| arg.strip_prefix("unix://"))
            {
                assert!(arguments.lines().any(|arg| arg == "app-server"));
                assert!(arguments.lines().any(|arg| arg == "--listen"));
                break std::path::PathBuf::from(socket);
            }
            assert!(Instant::now() < deadline, "Codex server was not launched");
            std::thread::sleep(Duration::from_millis(10));
        };
        let listener = crate::descriptor::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stream = loop {
            match crate::descriptor::accept(&listener) {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "native adapter did not join owned listener"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("{error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut websocket = tungstenite::accept(stream).unwrap();
        let mut prompts = 0;
        loop {
            let message = match websocket.read() {
                Ok(message) => message,
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    break;
                }
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                    ) =>
                {
                    break;
                }
                Err(tungstenite::Error::Protocol(
                    tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
                )) => break,
                Err(error) => panic!("fixture websocket: {error}"),
            };
            if message.is_close() {
                break;
            }
            let frame: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            let Some(id) = frame.get("id") else { continue };
            let method = frame["method"].as_str().unwrap();
            let result = match method {
                "initialize" => {
                    json!({"userAgent":"codex/0.157.1", "codexHome":server_root.join("home/.codex")})
                }
                "thread/start" => {
                    assert_eq!(frame["params"]["model"], "fixture-model");
                    assert_eq!(frame["params"]["approvalPolicy"], "on-request");
                    assert_eq!(
                        frame["params"]["config"],
                        // The person started it, in a project of theirs.
                        json!({
                            "model_reasoning_effort": "low",
                            "projects": {
                                project.to_str().unwrap(): {"trust_level": "trusted"}
                            }
                        })
                    );
                    json!({"thread":{"id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","canAcceptDirectInput":true,"status":{"type":"idle"}},"model":"fixture-model"})
                }
                // The adapter reads Codex's effective configuration for where it compacts.
                "config/read" => json!({"config":{},"layers":[]}),
                "thread/goal/get" => json!({"goal":null}),
                "model/list" | "skills/list" => json!({"data":[]}),
                "thread/queue/list" | "thread/backgroundTerminals/list" | "thread/list" => {
                    json!({"data":[],"nextCursor":null})
                }
                "turn/start" => {
                    prompts += 1;
                    json!({"turn":{"id":"owned-turn"}})
                }
                "thread/read" => {
                    json!({"thread":{"id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","turns":[]}})
                }
                method => panic!("unexpected Codex request {method}"),
            };
            websocket
                .send(tungstenite::Message::Text(
                    json!({"id":id,"result":result}).to_string().into(),
                ))
                .unwrap();
            if method == "turn/start" {
                websocket.send(tungstenite::Message::Text(json!({"method":"turn/completed","params":{"threadId":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","turn":{"id":"owned-turn","status":"completed","items":[{"id":"answer","type":"agentMessage","text":"OWNED_CODEX_RESULT"}]}}}).to_string().into())).unwrap();
            }
        }
        prompts
    });
    let accepted = submit(&host, &Authority::default(), request.clone()).unwrap();
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    assert_eq!(run.result.text, "OWNED_CODEX_RESULT");
    let (agent, _) = status(&host, &Authority::default(), accepted.agent.id).unwrap();
    let Some(HostedSession::Chat(session)) = agent.session else {
        panic!()
    };
    let listener = session.owned_codex_listener.as_ref().unwrap();
    assert!(listener.socket.starts_with(socket_root.path()));
    assert!(session.owns_codex_listener());
    assert!(
        session
            .launch
            .recipe
            .arguments
            .iter()
            .any(|argument| argument.starts_with("unix://") && argument != "unix://")
    );
    assert!(
        !submit(&host, &Authority::default(), request)
            .unwrap()
            .created
    );
    super::super::finish_chat_shutdown(&host).unwrap();
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
    assert!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority_source(session.id)
            .unwrap()
            .is_none()
    );
    close(&host, &Authority::default(), accepted.agent.id).unwrap();
    assert_eq!(server.join().unwrap(), 1);
}

/// A managed Codex agent no window shows keeps its thread: the daemon saves
/// the ID the provider confirmed to the agent and its pane, so a restart that
/// does not keep the provider can still resume it (#3095).
#[test]
fn undisplayed_codex_agent_saves_confirmed_thread_before_restart() {
    if isolated("undisplayed_codex_agent_saves_confirmed_thread_before_restart").is_some() {
        return;
    }
    use serde_json::{Value, json};
    const THREAD: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let (_socket_root, host, mut request, path) = fixture_with_codex_listener();
    let root = path.parent().unwrap().to_owned();
    let program = root.join("bin/codex");
    std::fs::write(&program, "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$@\" > \"$HOME/../codex-arguments.partial\"\nmv \"$HOME/../codex-arguments.partial\" \"$HOME/../codex-arguments\"\nexec /bin/sleep 60\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    let server_root = root.clone();
    let (pane_saved, confirm_thread) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let socket = loop {
            if let Ok(arguments) = std::fs::read_to_string(server_root.join("codex-arguments"))
                && let Some(socket) = arguments
                    .lines()
                    .find_map(|arg| arg.strip_prefix("unix://"))
            {
                break std::path::PathBuf::from(socket);
            }
            assert!(Instant::now() < deadline, "Codex server was not launched");
            std::thread::sleep(Duration::from_millis(10));
        };
        let listener = crate::descriptor::bind(&socket).unwrap();
        let (stream, _) = crate::descriptor::accept(&listener).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut websocket = tungstenite::accept(stream).unwrap();
        loop {
            let Ok(message) = websocket.read() else { break };
            if message.is_close() {
                break;
            }
            let frame: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            let Some(id) = frame.get("id") else { continue };
            let method = frame["method"].as_str().unwrap();
            let result = match method {
                "initialize" => {
                    json!({"userAgent":"codex/0.157.1", "codexHome":server_root.join("home/.codex")})
                }
                "thread/start" => {
                    // Keep the provider's identity unconfirmed until the test
                    // has saved the undisplayed pane.
                    confirm_thread
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .expect("pane was not saved before confirming the thread");
                    json!({"thread":{"id":THREAD,"canAcceptDirectInput":true,"status":{"type":"idle"}}})
                }
                // The adapter reads Codex's effective configuration for where it compacts.
                "config/read" => json!({"config":{},"layers":[]}),
                "thread/goal/get" => json!({"goal":null}),
                "model/list" | "skills/list" => json!({"data":[]}),
                "thread/queue/list" | "thread/backgroundTerminals/list" | "thread/list" => {
                    json!({"data":[],"nextCursor":null})
                }
                "turn/start" => json!({"turn":{"id":"owned-turn"}}),
                "thread/read" => json!({"thread":{"id":THREAD,"turns":[]}}),
                method => panic!("unexpected Codex request {method}"),
            };
            websocket
                .send(tungstenite::Message::Text(
                    json!({"id":id,"result":result}).to_string().into(),
                ))
                .unwrap();
            if method == "turn/start" {
                websocket.send(tungstenite::Message::Text(json!({"method":"turn/completed","params":{"threadId":THREAD,"turn":{"id":"owned-turn","status":"completed","items":[{"id":"answer","type":"agentMessage","text":"SAVED_THREAD"}]}}}).to_string().into())).unwrap();
            }
        }
    });
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let store = registry(&host).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let bound = loop {
        if let Some(HostedSession::Chat(bound)) = store
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .session
        {
            break bound;
        }
        assert!(Instant::now() < deadline, "agent never bound its provider");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(bound.owns_codex_listener());
    assert!(bound.launch.session_id.is_none());
    let id = bound.id;
    assert!(
        host.lock().unwrap().chats[&id]
            .stream()
            .subscribers
            .iter()
            .all(|(client, visible)| *client == EXECUTION_CLIENT && !visible),
        "no window displayed this chat"
    );
    // The agent's saved pane, as the daemon places it, never shown.
    let pane_id = crate::model::CardId::from_uuid(accepted.agent.id.as_uuid());
    store
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: accepted.agent.placement.clone(),
            closed: vec![],
            panes: vec![crate::workspace_model::views::Pane {
                id: pane_id,
                title: "Unshown Codex agent".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 1.0,
                kind: crate::model::CardKind::Chat(bound.clone()),
                scope: None,
            }],
        })
        .unwrap();
    pane_saved.send(()).unwrap();
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    let db = rusqlite::Connection::open(&path).unwrap();
    let saved_pane = || {
        let (descriptor, provider_session): (String, Option<String>) = db
            .query_row(
                "SELECT descriptor, provider_session FROM panes WHERE id=?1",
                [pane_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let crate::model::CardKind::Chat(pane) = serde_json::from_str(&descriptor).unwrap() else {
            panic!("saved chat pane");
        };
        (pane, provider_session)
    };
    let mut expected = bound.clone();
    expected.launch.session_id = Some(THREAD.into());
    // Daemon stop, then only the durable model remains.
    super::super::finish_chat_shutdown(&host).unwrap();
    let agent = store.lock().unwrap().agent(accepted.agent.id).unwrap();
    assert!(!agent.closed);
    assert_eq!(agent.session, Some(HostedSession::Chat(expected.clone())));
    let (pane, provider_session) = saved_pane();
    assert_eq!(pane, expected, "only the thread ID changed");
    assert_eq!(provider_session.as_deref(), Some(THREAD));
    server.join().unwrap();
}

/// The source runs the legacy local Claude transport. The successor uses the
/// real retained helper and must recover the same agent and conversation.
#[cfg(target_os = "linux")]
#[test]
fn updated_claude_agent_answers_through_its_relaunched_actor() {
    claude_upgrade_relaunch(ClaudeUpgradeRelaunch::Confirm);
}

#[cfg(target_os = "linux")]
#[test]
fn rejected_claude_upgrade_relaunch_keeps_the_saved_agent() {
    claude_upgrade_relaunch(ClaudeUpgradeRelaunch::Refuse);
}

#[cfg(target_os = "linux")]
#[test]
fn cancelled_claude_upgrade_relaunch_leaves_the_checkpoint_ready() {
    claude_upgrade_relaunch(ClaudeUpgradeRelaunch::Cancel);
}

#[cfg(target_os = "linux")]
enum ClaudeUpgradeRelaunch {
    Confirm,
    Refuse,
    Cancel,
}

#[cfg(target_os = "linux")]
fn claude_upgrade_relaunch(outcome: ClaudeUpgradeRelaunch) {
    use crate::host::fixture_test;
    use crate::process::CommandSpec;
    use crate::upgrade::handoff::{Phase, Store};

    if retained_automation::isolated_retained() {
        return;
    }
    const SOURCE: &str = "CAGENTS_TEST_CLAUDE_RELAUNCH_SOURCE";
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    if std::env::var_os(SOURCE).is_some() {
        let (host, request, path) = fixture();
        let proof = host.lock().unwrap().proof().clone();
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let accepted = submit(&host, &Authority::default(), request).unwrap();
        let run = settled(&host, accepted.run.id);
        assert_eq!(run.state, State::Succeeded, "{run:?}");
        resume::show_in_a_channel(&host, &path, &accepted);
        let control_gate = host.lock().unwrap().control_gate.clone();
        let control = control_gate.exclusive();
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        crate::host::state::prepare_upgrade(&host, capability, false).unwrap();
        drop(control);
        let (terminals, _) = host.lock().unwrap().graceful_shutdown();
        assert!(terminals.is_empty());
        super::super::finish_chat_shutdown(&host).unwrap();
        return;
    }

    let thread = std::thread::current();
    let source = fixture_test::exact(
        CommandSpec::new(std::env::current_exe().unwrap()),
        thread.name().unwrap(),
    )
    .env(SOURCE, "1")
    .env_remove("CAGENTS_RETAINED_ACTOR_FIXTURE")
    .timeout(Duration::from_secs(60));
    fixture_test::run(&source);

    let checkpoint = Store::discover().unwrap().load().unwrap().unwrap();
    assert_eq!(checkpoint.phase, Phase::Ready);
    let [saved] = checkpoint.chats.as_slice() else {
        panic!("expected one saved Claude conversation");
    };
    assert_eq!(
        saved.source.native_continuity,
        chat::NativeContinuity::ReconnectOnly
    );
    let model = Registry::at(&root.join("registry.sqlite3")).unwrap();
    let agents = model.agents(None).unwrap();
    let [agent] = agents.as_slice() else {
        panic!("expected one saved agent");
    };
    let response = match outcome {
        ClaudeUpgradeRelaunch::Confirm => None,
        ClaudeUpgradeRelaunch::Refuse => Some("printf 'fixture refused to resume\\n' >&2\nexit 1"),
        ClaudeUpgradeRelaunch::Cancel => Some("exec /bin/cat >/dev/null"),
    };
    if let Some(response) = response {
        std::fs::write(
            root.join("bin/claude"),
            format!("#!/bin/sh\nprintf 'spawn\\n' >> \"$HOME/../spawns\"\n{response}\n"),
        )
        .unwrap();
    }
    let proof = HostSessionProof {
        host_session_id: checkpoint.proof.host_session_id,
        boot_id: checkpoint.proof.boot_id,
        host_incarnation: HostIncarnation::new("claude-relaunch-successor"),
    };
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof.clone());
    state.install_model(model);
    let host = Arc::new(crate::host::state::HostLock::new(state));
    let notifications = crate::host::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    // The source child has exited. No unrelated workstation processes belong
    // to this fixture's recovery census.
    let processes = root.join("processes");
    std::fs::create_dir(&processes).unwrap();
    let cancelled = matches!(outcome, ClaudeUpgradeRelaunch::Cancel);
    let id = saved.source.id;
    if cancelled {
        crate::daemon::install_signal_handlers().unwrap();
        let spawns = root.join("spawns");
        crate::host::chat::BEFORE_RETAINED_UPGRADE_CONFIRMATION.set(Some(Box::new(move || {
            crate::test_timing::eventually("the replacement Claude provider starting", || {
                std::fs::read_to_string(&spawns).is_ok_and(|log| log == "spawn\nspawn\n")
            });
            // SAFETY: the handler is installed on this isolated successor
            // process. The replacement is published and confirmation has
            // not started, so it can observe the signal before any failure.
            assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
            assert!(crate::daemon::termination_requested());
        })));
    }
    let unattached =
        crate::host::state::restore_upgrade_with_process_fixture(&host, &processes).unwrap();
    if cancelled {
        assert!(
            crate::daemon::termination_requested(),
            "the replacement did not reach retained upgrade confirmation"
        );
    }
    assert_eq!(
        std::fs::read_to_string(root.join("spawns")).unwrap(),
        "spawn\nspawn\n"
    );
    let (adopted, _) = status(&host, &Authority::default(), agent.id).unwrap();
    if !matches!(outcome, ClaudeUpgradeRelaunch::Confirm) {
        if cancelled {
            assert!(unattached.is_empty(), "{unattached:?}");
            let ready = Store::discover().unwrap().load().unwrap().unwrap();
            assert_eq!(ready.phase, Phase::Ready);
        } else {
            assert_eq!(unattached, vec![id]);
        }
        assert_eq!(&adopted, agent);
        assert!(!host.lock().unwrap().chats.contains_key(&saved.source.id));
        assert!(!crate::host::chat::has_native_owner(&saved.source).unwrap());
        assert_eq!(
            registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .retained_agent_authority_source(saved.source.id)
                .unwrap(),
            None
        );
        assert_eq!(
            std::fs::read_to_string(root.join("prompts")).unwrap(),
            "prompt\n"
        );
        return;
    }
    assert!(unattached.is_empty(), "{unattached:?}");
    let Some(HostedSession::Chat(relaunched)) = adopted.session else {
        panic!("the updated agent lost its hosted conversation");
    };
    assert_eq!(relaunched.id, saved.source.id);
    assert_eq!(relaunched.proof.as_ref(), Some(&proof));
    assert_eq!(relaunched.launch.session_id, saved.launch.session_id);
    assert_eq!(
        relaunched.native_continuity,
        chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
    );
    assert!(
        host.lock().unwrap().chats[&relaunched.id]
            .handle()
            .actor_identity()
            .is_some()
    );

    let (followup, _) = prompt(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(agent.id),
            prompt: "after the Claude upgrade".into(),
            idempotency_key: "after-upgrade".into(),
        },
        false,
    )
    .unwrap();
    let after = settled(&host, followup.run.id);
    assert_eq!(after.state, State::Succeeded, "{after:?}");
    assert_eq!(after.result.text, "SERVICE_RESULT_1");
    close(&host, &Authority::default(), agent.id).unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("spawns")).unwrap(),
        "spawn\nspawn\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("prompts")).unwrap(),
        "prompt\nprompt\n"
    );
}

/// An unverified Codex (ReconnectOnly) agent is not carried through an update:
/// the successor daemon relaunches its server and resumes the saved thread.
/// The agent must then follow its relaunched conversation instead of refusing
/// every prompt as an unavailable conversation, through successive updates.
/// Shown in a pane, the agent is relaunched as the successor restores.
// The real upgrade census is isolated with a Linux PID namespace and procfs.
#[cfg(target_os = "linux")]
#[test]
fn updated_codex_agent_answers_through_its_relaunched_server() {
    if isolated_with_private_linux_proc("updated_codex_agent_answers_through_its_relaunched_server")
        .is_some()
    {
        return;
    }
    codex_upgrade_relaunch(CodexUpgradeRelaunch::Shown);
}

/// An agent no pane shows stays stopped through the update and relaunches its
/// server, resuming the saved thread, only for its next prompt.
#[cfg(target_os = "linux")]
#[test]
fn updated_unshown_codex_agent_relaunches_its_server_for_its_next_prompt() {
    if isolated_with_private_linux_proc(
        "updated_unshown_codex_agent_relaunches_its_server_for_its_next_prompt",
    )
    .is_some()
    {
        return;
    }
    codex_upgrade_relaunch(CodexUpgradeRelaunch::Deferred);
}

/// Codex opens the agent's thread with another reviewer of its approvals, so
/// the chat asks for its mode. The one the agent had is there from the start,
/// and nobody but the person sets it.
#[cfg(target_os = "linux")]
#[test]
fn a_reopened_codex_agent_has_its_mode_and_is_not_given_it_in_the_persons_place() {
    if isolated_with_private_linux_proc(
        "a_reopened_codex_agent_has_its_mode_and_is_not_given_it_in_the_persons_place",
    )
    .is_some()
    {
        return;
    }
    codex_upgrade_relaunch(CodexUpgradeRelaunch::Asks);
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum CodexUpgradeRelaunch {
    /// A pane shows the agent, so the successor relaunches it at once.
    Shown,
    /// Nothing shows the agent, so its relaunch waits for its next prompt.
    Deferred,
    /// The same, but its server opens the thread with other settings, so the
    /// prompt waits for the person to choose a mode.
    Asks,
}

#[cfg(target_os = "linux")]
fn codex_upgrade_relaunch(relaunch: CodexUpgradeRelaunch) {
    use serde_json::{Value, json};
    const THREAD: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    // This service fixture owns its daemon and provider stubs. An unrelated
    // process with unreadable invocation/environment data is not an input to
    // its relaunch contract. Keep real kernel data for the service and the
    // exact providers this test tracks.
    let processes = root.join("processes");
    std::fs::create_dir(&processes).unwrap();
    std::os::unix::fs::symlink(
        format!("/proc/{}", std::process::id()),
        processes.join(std::process::id().to_string()),
    )
    .unwrap();
    let program = root.join("bin/codex");
    std::fs::write(
        &program,
        "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$@\" > \"$HOME/../codex-arguments.partial\"\nmv \"$HOME/../codex-arguments.partial\" \"$HOME/../codex-arguments\"\n/bin/cat \"/proc/$$/stat\" >> \"$HOME/../codex-processes\"\nprintf 'launch\\n' >> \"$HOME/../codex-launches\"\nexec /bin/sleep 60\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    let asks = relaunch == CodexUpgradeRelaunch::Asks;
    if asks {
        spec.permission_mode = Some("on-request/workspace-write".into());
    }
    // Each server the daemon launches: its methods in order and its prompts.
    let (listener_finished, listener_closed) = std::sync::mpsc::sync_channel(1);
    let server_root = root.clone();
    let server = std::thread::spawn(move || {
        let mut served = Vec::new();
        for launch in 1..=3 {
            let deadline = Instant::now() + Duration::from_secs(20);
            let socket = loop {
                let launches =
                    std::fs::read_to_string(server_root.join("codex-launches")).unwrap_or_default();
                if launches.lines().count() >= launch
                    && let Ok(arguments) =
                        std::fs::read_to_string(server_root.join("codex-arguments"))
                    && let Some(socket) = arguments
                        .lines()
                        .find_map(|arg| arg.strip_prefix("unix://"))
                {
                    break std::path::PathBuf::from(socket);
                }
                assert!(
                    Instant::now() < deadline,
                    "Codex server {launch} was not launched"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            // The stand-in, not the stopped stub, owned the previous socket.
            let _ = std::fs::remove_file(&socket);
            let listener = crate::descriptor::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stream = loop {
                match crate::descriptor::accept(&listener) {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "adapter did not join Codex server {launch}"
                        );
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut websocket = tungstenite::accept(stream).unwrap();
            let mut methods = Vec::new();
            let mut prompts = 0;
            loop {
                let message = match websocket.read() {
                    Ok(message) if message.is_close() => break,
                    Ok(message) => message,
                    Err(_) => break,
                };
                let frame: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                let Some(id) = frame.get("id") else { continue };
                let method = frame["method"].as_str().unwrap().to_owned();
                methods.push(method.clone());
                let thread =
                    json!({"id":THREAD,"canAcceptDirectInput":true,"status":{"type":"idle"}});
                let result = match method.as_str() {
                    // Not a version a holder keeps its server for.
                    "initialize" => {
                        json!({"userAgent":"codex/0.166.0", "codexHome":server_root.join("home/.codex")})
                    }
                    "thread/start" | "thread/resume" if asks => {
                        let reviewer = if method == "thread/start" {
                            "user"
                        } else {
                            "auto_review"
                        };
                        json!({"thread":thread,"model":"fixture-model",
                            "approvalPolicy":"on-request","approvalsReviewer":reviewer,
                            "sandbox":{"type":"workspaceWrite"}})
                    }
                    "thread/start" => json!({"thread":thread,"model":"fixture-model"}),
                    "thread/resume" => {
                        assert_eq!(frame["params"]["threadId"], THREAD);
                        json!({"thread":thread,"model":"fixture-model"})
                    }
                    // The adapter reads Codex's effective configuration for where it compacts.
                    "config/read" => json!({"config":{},"layers":[]}),
                    "thread/goal/get" => json!({"goal":null}),
                    "model/list" | "skills/list" => json!({"data":[]}),
                    "thread/queue/list"
                    | "thread/backgroundTerminals/list"
                    | "thread/list"
                    | "thread/turns/list" => {
                        json!({"data":[],"nextCursor":null})
                    }
                    "turn/start" => {
                        prompts += 1;
                        json!({"turn":{"id":format!("turn-{launch}")}})
                    }
                    "thread/read" => json!({"thread":{"id":THREAD,"turns":[]}}),
                    method => panic!("unexpected Codex request {method}"),
                };
                if websocket
                    .send(tungstenite::Message::Text(
                        json!({"id":id,"result":result}).to_string().into(),
                    ))
                    .is_err()
                {
                    break;
                }
                if method == "turn/start" {
                    let answer = format!("CODEX_SERVER_{launch}_ANSWER");
                    websocket.send(tungstenite::Message::Text(json!({"method":"turn/completed","params":{"threadId":THREAD,"turn":{"id":format!("turn-{launch}"),"status":"completed","items":[{"id":format!("answer-{launch}"),"type":"agentMessage","text":answer}]}}}).to_string().into())).unwrap();
                }
            }
            // The stand-in lives in this thread, independently of the stub
            // process the daemon stops. Its listener must finish closing too
            // before the next daemon can decide whether to join or relaunch.
            drop(websocket);
            drop(listener);
            listener_finished.send(launch).unwrap();
            served.push((methods, prompts));
        }
        served
    });
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    assert_eq!(run.result.text, "CODEX_SERVER_1_ANSWER");
    let (agent, _) = status(&host, &Authority::default(), accepted.agent.id).unwrap();
    let Some(HostedSession::Chat(issued)) = agent.session else {
        panic!("Codex agent has no hosted conversation")
    };
    assert_eq!(
        host.lock().unwrap().chats[&issued.id]
            .handle()
            .native_continuity(),
        chat::NativeContinuity::ReconnectOnly
    );
    if relaunch == CodexUpgradeRelaunch::Shown {
        resume::pane_in_a_new_channel(
            &host,
            &path.parent().unwrap().join("project"),
            crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
            issued.clone(),
        );
    }
    // The previous daemon prepares its checkpoint and stops; its successor
    // restores the checkpoint from the same registry.
    let update = |host: SharedHost, incarnation: &str, previous_launch: usize| {
        let providers = host
            .lock()
            .unwrap()
            .chats
            .values()
            .map(|record| record.handle())
            .collect::<Vec<_>>();
        assert_eq!(providers.len(), 1, "the fixture owns exactly one provider");
        // A local holder-backed runtime does not populate provider_process().
        // The controlled stub records its own kernel identity before exec,
        // which retains PID/start, so this also detects death or PID reuse
        // between launch and this proof rather than trusting a PID alone.
        let recorded = std::fs::read_to_string(root.join("codex-processes")).unwrap();
        let recorded = recorded.lines().collect::<Vec<_>>();
        assert_eq!(
            recorded.len(),
            previous_launch,
            "one exact process per launch"
        );
        let stat = recorded[previous_launch - 1];
        let pid = stat.split_whitespace().next().unwrap().parse().unwrap();
        let (_, start) = crate::model::agent_recovery::process_identity(stat.as_bytes())
            .expect("the fixture recorded a complete kernel process identity");
        let provider = crate::daemon::holder_registry::Process { pid, start };
        assert_eq!(
            crate::daemon::holder_registry::Process::read(provider.pid).unwrap(),
            provider,
            "the fixture server changed before entering its process roster"
        );
        let entry = processes.join(provider.pid.to_string());
        std::os::unix::fs::symlink(format!("/proc/{}", provider.pid), &entry).unwrap();
        let control_gate = host.lock().unwrap().control_gate.clone();
        let control = control_gate.exclusive();
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        crate::host::state::prepare_upgrade(&host, capability, false).unwrap();
        drop(control);
        let (shutdown, _) = host.lock().unwrap().graceful_shutdown();
        super::super::finish_chat_shutdown(&host).unwrap();
        for terminal in shutdown {
            let _ = terminal.shutdown();
        }
        for handle in providers {
            assert!(handle.is_completed(), "the provider teardown must complete");
        }
        // Removal is justified by this original process's actual retirement,
        // not by assuming that shutdown succeeded or by hiding it from the
        // scan. Reaping may follow the worker's exit proof asynchronously.
        assert!(
            provider.reaped(),
            "the original fixture server was not reaped"
        );
        match crate::daemon::holder_registry::Process::read(provider.pid) {
            Ok(current) => assert_ne!(
                current, provider,
                "the original server still survives the daemon shutdown"
            ),
            Err(error) => assert_eq!(
                error.kind(),
                std::io::ErrorKind::NotFound,
                "cannot prove the original fixture server ended: {error}"
            ),
        }
        std::fs::remove_file(entry).unwrap();
        assert_eq!(
            listener_closed
                .recv_timeout(Duration::from_secs(20))
                .expect("the original fixture listener did not close"),
            previous_launch,
            "the close acknowledgment belongs to the exact previous server"
        );
        drop(host);
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new(format!("{incarnation}-execution-fixture")),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new(incarnation),
        };
        let mut state = HostState::new(proof.clone());
        state.install_model(Registry::at(&path).unwrap());
        let successor = Arc::new(crate::host::state::HostLock::new(state));
        assert!(
            crate::host::state::restore_upgrade_with_process_fixture(&successor, &processes)
                .unwrap()
                .is_empty()
        );
        (successor, proof)
    };
    let mut host = host;
    for (launch, incarnation) in [(2, "first-update"), (3, "second-update")] {
        let (successor, proof) = update(host, incarnation, launch - 1);
        host = successor;
        let relaunched = || {
            let (agent, _) = status(&host, &Authority::default(), accepted.agent.id).unwrap();
            let Some(HostedSession::Chat(relaunched)) = agent.session else {
                panic!("the updated agent lost its hosted conversation")
            };
            assert_eq!(relaunched.id, issued.id);
            relaunched
        };
        match relaunch {
            CodexUpgradeRelaunch::Shown => {
                assert_eq!(relaunched().proof.as_ref(), Some(&proof));
            }
            CodexUpgradeRelaunch::Deferred | CodexUpgradeRelaunch::Asks => {
                assert!(!host.lock().unwrap().chats.contains_key(&issued.id));
                assert!(
                    registry(&host)
                        .unwrap()
                        .lock()
                        .unwrap()
                        .agent_process_ended(accepted.agent.id)
                        .unwrap(),
                    "{incarnation}: the stop is recorded for the next prompt"
                );
                let launches = std::fs::read_to_string(root.join("codex-launches")).unwrap();
                assert_eq!(
                    launches.lines().count(),
                    launch - 1,
                    "{incarnation}: nothing relaunched"
                );
            }
        }
        if asks {
            reopens_in_its_mode(&host, &issued, &root, accepted.agent.id, incarnation);
            continue;
        }
        let followup = submit(
            &host,
            &Authority::default(),
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: format!("after the {incarnation}"),
                idempotency_key: incarnation.into(),
            },
        )
        .unwrap();
        let after = settled(&host, followup.run.id);
        assert_eq!(after.state, State::Succeeded, "{incarnation}: {after:?}");
        assert_eq!(after.result.text, format!("CODEX_SERVER_{launch}_ANSWER"));
        if relaunch == CodexUpgradeRelaunch::Deferred {
            // The prompt's relaunch moves the agent to the successor's server.
            assert_eq!(relaunched().proof.as_ref(), Some(&proof));
        }
    }
    close(&host, &Authority::default(), accepted.agent.id).unwrap();
    assert_eq!(
        listener_closed
            .recv_timeout(Duration::from_secs(20))
            .expect("the last fixture listener did not close"),
        3
    );
    let served = server.join().unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("codex-processes"))
            .unwrap()
            .lines()
            .count(),
        3,
        "only the three expected provider processes were launched"
    );
    assert_eq!(served[0].1, 1);
    for (methods, prompts) in &served[1..] {
        if asks {
            assert!(
                methods.iter().any(|method| method == "thread/resume")
                    && !methods
                        .iter()
                        .any(|method| method == "thread/settings/update"),
                "the agent opens in its mode, which nothing sets: {methods:?}"
            );
            assert_eq!(*prompts, 0, "the prompt waits for the person");
            continue;
        }
        assert!(
            methods.iter().any(|method| method == "thread/resume")
                && !methods.iter().any(|method| method == "thread/start"),
            "each relaunched server must resume the saved thread: {methods:?}"
        );
        assert_eq!(*prompts, 1, "each follow-up reached its server once");
    }
}

/// The agent of `issued`, whose mode is the one it was launched in, is sent a
/// prompt by a daemon that never saw its process.
#[cfg(target_os = "linux")]
fn reopens_in_its_mode(
    host: &SharedHost,
    issued: &chat::Session,
    root: &Path,
    agent: AgentId,
    key: &str,
) {
    const MODE: &str = "workspaceWrite";
    let store = registry(host).unwrap();
    store
        .lock()
        .unwrap()
        .choose_agent_mode(agent, Some(MODE))
        .unwrap();
    let source = {
        let agent = store.lock().unwrap().agent(agent).unwrap();
        let Some(HostedSession::Chat(source)) = agent.session else {
            panic!("the agent has a conversation")
        };
        source
    };
    assert_eq!(source.id, issued.id);
    let conversation = source.launch.session_id.clone().unwrap();
    let modes = host.services().owed_modes();
    owed_modes::owe(host, &conversation, None).unwrap();
    let prompt = |key: String| Submit {
        name: None,
        destination: Destination::Existing(agent),
        prompt: "Go on".into(),
        idempotency_key: key,
    };

    // It can't be opened, and nothing is owed that wasn't before.
    let (project, away) = (root.join("project"), root.join("project-away"));
    std::fs::rename(&project, &away).unwrap();
    let refused = super::prompt(
        host,
        &Authority::default(),
        prompt(format!("{key}-refused")),
        false,
    )
    .expect_err("its directory is gone");
    let refused = refused.to_string();
    assert!(
        refused.contains("Cannot reopen the agent's conversation"),
        "{refused}"
    );
    assert_eq!(modes.kept(&conversation), None);
    std::fs::rename(&away, &project).unwrap();

    // The new process is to have its mode before it opens the thread.
    let awaited = std::rc::Rc::new(std::cell::RefCell::new(None));
    let (told, asked) = (std::rc::Rc::clone(&awaited), Arc::clone(host));
    when_reopening(move || {
        *told.borrow_mut() = continuation::chosen_mode(&asked, &source, None);
    });
    let sent = submit(host, &Authority::default(), prompt(format!("{key}-asks"))).unwrap();
    assert_eq!(awaited.borrow().as_deref(), Some(MODE));
    let ended = settled(host, sent.run.id);
    assert_ne!(ended.state, State::Succeeded, "{ended:?}");
    let chat = chat_of(host, agent);
    let handle = host.lock().unwrap().chats[&chat].handle();
    assert_eq!(handle.permission_mode().as_deref(), Some(MODE));
}

#[test]
fn failed_post_spawn_binding_retires_exact_provider_without_losing_launch_identity() {
    if isolated("failed_post_spawn_binding_retires_exact_provider_without_losing_launch_identity")
        .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_binding BEFORE UPDATE OF record ON agents
         WHEN json_extract(NEW.record, '$.session') IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'injected descriptor write failure'); END;",
        )
        .unwrap();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Cancelled, "{run:?}");
    assert!(run.provider_key.is_none(), "no prompt reached the provider");
    assert!(
        run.result
            .diagnostic
            .as_deref()
            .unwrap()
            .contains("no prompt was submitted")
    );
    let registry = registry(&host).unwrap();
    assert!(
        registry
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .closed
    );
    assert!(
        registry
            .lock()
            .unwrap()
            .pending_agent_launch(accepted.agent.id)
            .unwrap()
            .is_none()
    );
    assert!(
        host.lock().unwrap().chats.is_empty(),
        "exact provider teardown precedes retirement"
    );
    assert!(!path.parent().unwrap().join("prompts").exists());
}

#[test]
fn unavailable_console_keeps_failed_idle_provider_bound_and_explicitly_closeable() {
    if isolated("unavailable_console_keeps_failed_idle_provider_bound_and_explicitly_closeable")
        .is_some()
    {
        return;
    }
    // The isolated unit-test executable has no matched CLI sibling. Exercise
    // the actual allocation failure without spawning any user installation.
    assert!(
        !crate::companion::Product::Cli
            .beside_current()
            .unwrap()
            .exists()
    );
    let (host, mut request, path) = fixture();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.surface = Surface::Terminal;
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Failed, "{run:?}");
    assert!(
        run.result
            .diagnostic
            .as_deref()
            .unwrap()
            .contains("matched cagents CLI")
    );
    let (agent, _) = status(&host, &Authority::default(), accepted.agent.id).unwrap();
    assert!(agent.session.is_some());
    assert!(agent.console.is_none());
    assert!(!agent.closed);
    let repeated = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(agent.id),
            prompt: "A follow-up".into(),
            idempotency_key: "second".into(),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, repeated.run.id).state, State::Failed);
    assert_eq!(
        std::fs::read_to_string(path.parent().unwrap().join("spawns")).unwrap(),
        "spawn\n",
        "retry keeps the same actor"
    );
    assert!(!path.parent().unwrap().join("prompts").exists());
    assert!(
        close(&host, &Authority::default(), agent.id)
            .unwrap()
            .closed
    );
    assert!(host.lock().unwrap().chats.is_empty());
}

#[test]
fn failed_console_publication_retires_terminal_and_retains_idle_provider() {
    if isolated_with_console_cli(
        "failed_console_publication_retires_terminal_and_retains_idle_provider",
    )
    .is_some()
    {
        return;
    }
    let (host, mut request, path) = fixture();
    let cli = path.parent().unwrap().join("console/cagents");
    std::fs::write(&cli, "#!/bin/sh\nexec cat >/dev/null\n").unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.surface = Surface::Terminal;
    request.prompt = "must not send".into();
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .refuse_agent_console_for_test()
        .unwrap();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Failed, "{run:?}");
    assert!(
        run.result
            .diagnostic
            .as_deref()
            .unwrap()
            .contains("injected console publication failure"),
        "{run:?}"
    );
    let (agent, _) = status(&host, &Authority::default(), accepted.agent.id).unwrap();
    assert!(agent.session.is_some());
    assert!(agent.console.is_none());
    assert!(!agent.closed);
    assert!(
        host.lock().unwrap().terminals.is_empty(),
        "the unpublished console terminal is retired"
    );
    assert!(!path.parent().unwrap().join("prompts").exists());
    assert!(
        close(&host, &Authority::default(), agent.id)
            .unwrap()
            .closed
    );
}

#[test]
fn rejected_pre_spawn_launch_clears_private_intent_and_can_be_closed() {
    if isolated("rejected_pre_spawn_launch_clears_private_intent_and_can_be_closed").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    std::fs::remove_file(path.parent().unwrap().join("bin/claude")).unwrap();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Failed, "{run:?}");
    assert!(run.provider_key.is_none());
    assert!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .pending_agent_launch(accepted.agent.id)
            .unwrap()
            .is_none()
    );
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(
        close(&host, &Authority::default(), accepted.agent.id)
            .unwrap()
            .closed
    );
    assert!(!path.parent().unwrap().join("spawns").exists());
}

#[test]
fn replaced_scheduled_directory_refuses_dispatch_before_spawning() {
    if isolated("replaced_scheduled_directory_refuses_dispatch_before_spawning").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let directory = path.parent().unwrap().join("project");
    let held = Arc::new(std::fs::File::open(&directory).unwrap());
    let accepted = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .submit_agent(&Origin::User, &request, now())
        .unwrap();
    std::fs::rename(&directory, directory.with_file_name("original-project")).unwrap();
    std::fs::create_dir(&directory).unwrap();
    dispatch_accepted_in_directory(&host, accepted.clone(), held).unwrap();
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Failed);
    assert!(run.result.diagnostic.unwrap().contains("directory changed"));
    assert!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .pending_agent_launch(accepted.agent.id)
            .unwrap()
            .is_none()
    );
    assert!(!path.parent().unwrap().join("spawns").exists());
    assert!(
        close(&host, &Authority::default(), accepted.agent.id)
            .unwrap()
            .closed
    );
}

#[test]
fn changed_target_refuses_new_work_but_keeps_interrupt_and_close_available() {
    if isolated("changed_target_refuses_new_work_but_keeps_interrupt_and_close_available").is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let directory = path.parent().unwrap().join("project");
    let held = Arc::new(std::fs::File::open(&directory).unwrap());
    let accepted = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .submit_agent(&Origin::User, &request, now())
        .unwrap();
    dispatch_accepted_in_directory(&host, accepted.clone(), held).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let (agent, _) = status(&host, &Authority::default(), accepted.agent.id).unwrap();
    let handle = host
        .lock()
        .unwrap()
        .chats
        .get(&agent.session.as_ref().unwrap().id())
        .unwrap()
        .handle()
        .clone();
    std::fs::rename(&directory, directory.with_file_name("original-project")).unwrap();
    std::fs::create_dir(&directory).unwrap();
    let error = handle
        .command(Command::Prompt {
            text: "Must not run in replacement".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap_err();
    assert!(error.contains("directory changed"));
    handle.command(Command::Interrupt).unwrap();
    assert!(
        close(&host, &Authority::default(), agent.id)
            .unwrap()
            .closed
    );
    assert_eq!(
        std::fs::read_to_string(path.parent().unwrap().join("prompts")).unwrap(),
        "prompt\n"
    );
}

/// Registers a workspace-model watcher, as a window's observer does.
fn model_watcher(host: &SharedHost) -> Arc<crate::host::delivery::DeliveryQueue> {
    const WATCHER: u64 = 7;
    let mut state = host.lock().unwrap();
    let delivery = state.register_client(WATCHER);
    state.watch_model(WATCHER).unwrap();
    delivery
}

/// Model edges delivered to `watcher` until one reaches `sequence`.
fn edges_through(
    watcher: &Arc<crate::host::delivery::DeliveryQueue>,
    sequence: u64,
) -> Vec<(u64, ModelEdit)> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let queue = Arc::clone(watcher);
    std::thread::spawn(move || {
        while let Some(queued) = queue.pop() {
            if let crate::terminal_ipc::ServerMessage::WorkspaceModelEdited {
                sequence, edit, ..
            } = queued.into_message()
                && sender.send((sequence, edit)).is_err()
            {
                return;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut edges = Vec::new();
    while edges
        .last()
        .is_none_or(|(observed, _): &(u64, ModelEdit)| *observed < sequence)
    {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining) {
            Ok(edge) => edges.push(edge),
            Err(_) => panic!("no model edge reached sequence {sequence}: {edges:?}"),
        }
    }
    edges
}

#[test]
fn provider_run_transitions_announce_agents_changed_to_model_watchers() {
    if isolated("provider_run_transitions_announce_agents_changed_to_model_watchers").is_some() {
        return;
    }
    let (host, request, _) = fixture();
    let watcher = model_watcher(&host);
    let before = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .execution_sequence()
        .unwrap();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    let after = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .execution_sequence()
        .unwrap();
    // Acceptance and binding are two edges; the provider's start and its
    // settlement must each be another, so a watcher can stop treating the run
    // as active without polling.
    assert!(after >= before + 4, "{before} -> {after}");
    let edges = edges_through(&watcher, after);
    watcher.close_after_drain();
    assert!(
        edges
            .iter()
            .all(|(_, edit)| matches!(edit, ModelEdit::AgentsChanged))
    );
    assert!(
        edges.windows(2).all(|pair| pair[0].0 < pair[1].0),
        "edges arrive in sequence order: {edges:?}"
    );
    assert_eq!(edges.last().unwrap().0, after, "settlement was announced");
    close(&host, &Authority::default(), accepted.agent.id).unwrap();
}

#[test]
fn failed_dispatch_announces_its_settlement_exactly_once() {
    if isolated("failed_dispatch_announces_its_settlement_exactly_once").is_some() {
        return;
    }
    let (host, request, _) = fixture();
    let registry = registry(&host).unwrap();
    let accepted = registry
        .lock()
        .unwrap()
        .submit_agent(&Origin::User, &request, now())
        .unwrap();
    let watcher = model_watcher(&host);
    let before = registry.lock().unwrap().execution_sequence().unwrap();
    finish_failure(
        &host,
        accepted.run.id,
        State::Failed,
        "fixture".into(),
        None,
    );
    // Repeating a failure for a settled run records nothing and stays silent.
    finish_failure(&host, accepted.run.id, State::Failed, "again".into(), None);
    watcher.close_after_drain();
    let edges = std::iter::from_fn(|| watcher.pop())
        .filter_map(|queued| match queued.into_message() {
            crate::terminal_ipc::ServerMessage::WorkspaceModelEdited { sequence, edit, .. } => {
                Some((sequence, edit))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(edges, vec![(before + 1, ModelEdit::AgentsChanged)]);
    let run = registry.lock().unwrap().agent_run(accepted.run.id).unwrap();
    assert_eq!(run.state, State::Failed);
    assert_eq!(run.result.diagnostic.as_deref(), Some("fixture"));
}

#[test]
fn a_worktree_callers_child_lands_in_a_channel_for_its_checkout() {
    use crate::{
        agent_execution::{Placement, directory::Scope},
        model::{CardId, CardKind},
        workspace_model::views::Pane,
    };
    if isolated("a_worktree_callers_child_lands_in_a_channel_for_its_checkout").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let parent = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let (authority, scope, channels) = {
        let owned = registry(&host).unwrap();
        let mut model = owned.lock().unwrap();
        let session = model.agent(parent.agent.id).unwrap().session.unwrap();
        let scope = Placement::Worktree {
            repository: path.parent().unwrap().join("project"),
            path: path.parent().unwrap().join("project"),
        };
        let crate::agent_execution::HostedSession::Chat(chat) = session.clone() else {
            panic!("chat caller")
        };
        model
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                closed: vec![],
                panes: vec![Pane {
                    id: CardId::from_uuid(parent.agent.id.as_uuid()),
                    title: "Caller".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.0,
                    kind: CardKind::Chat(chat),
                    scope: Some(path.parent().unwrap().join("project")),
                }],
            })
            .unwrap();
        (
            model.retained_agent_authority(session.id()).unwrap(),
            scope,
            model.model().unwrap().channels.len(),
        )
    };
    let Reply::Directory(directory) =
        process(&host, authority.clone(), Operation::Directory(Scope::All)).unwrap()
    else {
        panic!("directory")
    };
    let caller = directory.caller.unwrap();
    assert!(caller.channel.is_none());
    assert_eq!(caller.view_scope, Some(scope.clone()));
    let mut child_request = request;
    child_request.idempotency_key = "visible-child".into();
    let Destination::New(spec) = &mut child_request.destination else {
        unreachable!()
    };
    spec.target.placement = caller.view_scope;
    // Requested path spelling is retained for retry; ownership is checked
    // after the host resolves it to the registered project key.
    let alias = path.parent().unwrap().join("project-alias");
    std::os::unix::fs::symlink(&spec.target.repository, &alias).unwrap();
    spec.target.repository = alias;
    // Worktree views take no new pane, so the child lands in a channel. The
    // caller's view is the project's main checkout, which, as for a child
    // placed nowhere, gets a channel of its own.
    let prompt = child_request.prompt.clone();
    let child = submit(&host, &authority, child_request).unwrap();
    let placed = child.agent.channel().expect("the child lands in a channel");
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let model = registry(&host).unwrap().lock().unwrap().model().unwrap();
    assert_eq!(model.channels.len(), channels + 1);
    let channel = model
        .channels
        .iter()
        .find(|channel| channel.id == placed)
        .expect("the child's channel");
    assert_eq!(channel.checkout, None);
    assert_eq!(
        Some(channel.title.clone()),
        crate::workspace_model::request_title(&prompt)
    );
    assert_eq!(
        child.agent.spec.target.placement,
        Some(Placement::Channel(placed))
    );
}

/// #3432: the working directory bounds what a child's provider approves on
/// its own, so a request naming one outside its project is refused here,
/// whatever client sent it, including a directory no open project contains.
#[test]
fn a_new_agent_works_only_in_a_directory_inside_its_project() {
    if isolated("a_new_agent_works_only_in_a_directory_inside_its_project").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_path_buf();
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    // A link inside the project names where it leads.
    let link = root.join("project").join("out");
    std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
    for (key, directory) in [
        ("parent", root.clone()),
        ("sibling", elsewhere),
        ("link", link),
    ] {
        let mut outside = request.clone();
        outside.idempotency_key = key.into();
        let Destination::New(spec) = &mut outside.destination else {
            unreachable!()
        };
        spec.target.directory = directory.clone();
        let error = submit(&host, &Authority::default(), outside).unwrap_err();
        assert!(
            error.to_string().contains("is not in the project"),
            "{key}: {directory:?} was not refused: {error}"
        );
    }
    let open = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agents(None)
        .unwrap();
    assert!(open.is_empty(), "a refused request records no agent");

    // A folder inside the project is the project's.
    let nested = root.join("project").join("nested");
    std::fs::create_dir(&nested).unwrap();
    let mut inside = request;
    let Destination::New(spec) = &mut inside.destination else {
        unreachable!()
    };
    spec.target.directory = nested.clone();
    let accepted = submit(&host, &Authority::default(), inside).unwrap();
    assert_eq!(accepted.agent.spec.target.directory, nested);
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
}

/// #6738: a conversation from the provider's history goes on as a new agent,
/// with the exact conversation its catalog named, and never beside one that
/// already has it open.
#[test]
fn a_saved_conversation_goes_on_once_as_an_agent_of_the_person() {
    if isolated("a_saved_conversation_goes_on_once_as_an_agent_of_the_person").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_path_buf();
    // It is no new chat, so the defaults set for those don't reach it.
    let settings_path = crate::instance::settings_path().unwrap();
    let mut settings = crate::settings::AppSettings::default();
    settings.new_agents.start_with = crate::settings::StartWith::Fixed;
    settings.set_chat_permission_mode(Provider::Claude, "bypassPermissions");
    std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    crate::settings::save(&settings_path, &settings).unwrap();
    let conversation = "f0e49307-af96-4edd-b23f-60b185fe4fea";
    let Destination::New(spec) = &request.destination else {
        unreachable!()
    };
    // Claude finds a conversation only in the folder it names after the
    // working directory.
    let project = spec
        .target
        .directory
        .to_str()
        .unwrap()
        .replace(|character: char| !character.is_ascii_alphanumeric(), "-");
    let transcript = root
        .join("home/.claude/projects")
        .join(project)
        .join(format!("{conversation}.jsonl"));
    let saved = |key: &str| Submit {
        destination: Destination::Saved(
            Spec {
                account: Some(crate::account::Account::system(Provider::Claude).id()),
                ..spec.clone()
            },
            crate::agent_execution::Saved {
                conversation: conversation.into(),
                transcript: transcript.clone(),
                title: Some("Fix the invoice rounding drift".into()),
            },
        ),
        idempotency_key: key.into(),
        ..request.clone()
    };
    let gone = submit(&host, &Authority::default(), saved("gone")).unwrap_err();
    assert!(gone.to_string().contains("transcript is gone"), "{gone}");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(&transcript, "").unwrap();

    let accepted = submit(&host, &Authority::default(), saved("resume")).unwrap();
    assert_eq!(accepted.agent.spec.permission_mode, None);
    let run = settled(&host, accepted.run.id);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    let arguments = std::fs::read_to_string(root.join("claude-arguments")).unwrap();
    let resume = format!("--resume={conversation}");
    assert!(
        arguments.lines().any(|argument| argument == resume),
        "{arguments}"
    );
    let model = registry(&host).unwrap().lock().unwrap().model().unwrap();
    let channel = accepted.agent.channel().unwrap();
    assert_eq!(
        model
            .channels
            .iter()
            .find(|open| open.id == channel)
            .unwrap()
            .title,
        "Fix the invoice rounding drift"
    );

    // The same request finds its agent; another finds the conversation open.
    let again = submit(&host, &Authority::default(), saved("resume")).unwrap();
    assert_eq!(again.agent.id, accepted.agent.id);
    let open = submit(&host, &Authority::default(), saved("twice")).unwrap_err();
    assert!(open.to_string().contains("already open"), "{open}");

    // An agent can't pick up a conversation of the person's.
    let session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(session)
        .unwrap();
    let refused = submit(&host, &agent, saved("agent")).unwrap_err();
    assert!(refused.to_string().contains("Only the person"), "{refused}");
}

#[test]
fn directory_lists_live_sessions_with_relations_and_without_granting_control() {
    use crate::agent_execution::directory::{Owner, Relation, Scope};
    if isolated("directory_lists_live_sessions_with_relations_and_without_granting_control")
        .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let project = path.parent().unwrap().join("project");
    let parent = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let parent_session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(parent.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let parent_authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(parent_session)
        .unwrap();
    let mut child_request = request;
    child_request.idempotency_key = "child".into();
    let child = submit(&host, &parent_authority, child_request).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let child_session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(child.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let child_authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(child_session)
        .unwrap();

    let read = |authority: &Authority, scope: Scope| {
        let Reply::Directory(directory) =
            process(&host, authority.clone(), Operation::Directory(scope)).unwrap()
        else {
            panic!("directory reply")
        };
        directory
    };
    let key = project.canonicalize().unwrap();

    let directory = read(&child_authority, Scope::Containing(project.join(".")));
    assert_eq!(directory.scope, Scope::Project(key.clone()));
    let me = directory.caller.expect("the caller is a live session");
    assert_eq!((me.id, me.relation), (child_session, Relation::Myself));
    assert_eq!(me.project.as_deref(), Some(key.as_path()));
    assert_eq!(me.project_name.as_deref(), Some("Service fixture"));
    assert_eq!(me.channel, child.agent.channel());
    assert_eq!(me.channel_repository.as_deref(), Some(key.as_path()));
    let delegation = me.delegation.unwrap();
    assert_eq!(
        delegation.owner,
        Owner::Session(crate::agent_execution::Lineage(parent_session))
    );
    assert_eq!(delegation.run_state, Some(State::Succeeded));
    assert_eq!(
        directory
            .sessions
            .iter()
            .map(|entry| (entry.id, entry.relation))
            .collect::<Vec<_>>(),
        vec![(parent_session, Relation::Parent)]
    );

    // The parent sees its child; a user CLI sees both and owns only the parent.
    let directory = read(&parent_authority, Scope::All);
    assert_eq!(directory.caller.unwrap().id, parent_session);
    assert_eq!(directory.sessions[0].id, child_session);
    assert_eq!(directory.sessions[0].relation, Relation::Child);
    let directory = read(&Authority::default(), Scope::Project(project.clone()));
    assert!(directory.caller.is_none());
    let relations: std::collections::BTreeMap<_, _> = directory
        .sessions
        .iter()
        .map(|entry| (entry.id, entry.relation))
        .collect();
    assert_eq!(relations[&parent_session], Relation::Child);
    assert_eq!(relations[&child_session], Relation::Peer);

    // Outside every open project, the read widens rather than coming back empty.
    let elsewhere = path.parent().unwrap().join("tmp");
    let directory = read(&Authority::default(), Scope::Containing(elsewhere.clone()));
    assert_eq!(directory.scope, Scope::All);
    assert_eq!(directory.sessions.len(), 2);
    assert!(
        process(
            &host,
            Authority::default(),
            Operation::Directory(Scope::Project(elsewhere))
        )
        .is_err()
    );

    // Shared pane membership overrides the original delegated placement.
    // The registry refuses a duplicate placement of this same resource.
    let HostedSession::Chat(parent_source) = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(parent.agent.id)
        .unwrap()
        .session
        .unwrap()
    else {
        panic!("chat");
    };
    let pane = |id| crate::workspace_model::views::Pane {
        id,
        title: "Parent".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        kind: crate::model::CardKind::Chat(parent_source.clone()),
        scope: None,
    };
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: child.agent.placement.clone(),
            panes: vec![pane(crate::model::CardId::new())],
            closed: vec![],
        })
        .unwrap();
    assert_eq!(
        read(&parent_authority, Scope::All).caller.unwrap().channel,
        child.agent.channel()
    );
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: parent.agent.placement.clone(),
            panes: vec![pane(crate::model::CardId::new())],
            closed: vec![],
        })
        .unwrap();
    assert_eq!(
        read(&parent_authority, Scope::All).caller.unwrap().channel,
        child.agent.channel()
    );

    // Seeing a session confers no control over it. Only the person, or an
    // agent with Full approvals, closes one another started.
    assert!(status(&host, &child_authority, parent.agent.id).is_err());
    let refused = close(&host, &child_authority, parent.agent.id).unwrap_err();
    assert!(refused.contains("does not own"), "{refused}");
    let closed = close(&host, &Authority::default(), child.agent.id).unwrap();
    assert!(closed.closed);
    assert_eq!(closed.origin, child.agent.origin);
}

#[test]
fn a_message_to_an_agent_whose_window_holds_a_followup_waits_behind_it() {
    use crate::agent_execution::mailbox::{Handoff, State as Delivery};
    if isolated("a_message_to_an_agent_whose_window_holds_a_followup_waits_behind_it").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let agent = accepted.agent.id;
    let HostedSession::Chat(session) = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap()
        .session
        .unwrap()
    else {
        unreachable!()
    };
    super::super::chat::process(
        &host,
        17,
        ClientRequest::ChatAttach {
            session: session.clone(),
        },
    )
    .unwrap();
    let holds = |held| {
        super::super::chat::process(
            &host,
            17,
            ClientRequest::ChatHoldsFollowups {
                chat_id: session.id,
                held,
            },
        )
        .unwrap()
    };
    holds(true);
    let handed = deliver(&host, agent.to_string(), "Review the result");
    assert!(
        matches!(handed.agent, Some(Handoff::Held { .. })),
        "{handed:?}"
    );
    let message = || {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .message(handed.delivery.sent.message.id)
            .unwrap()
            .unwrap()
            .state
    };
    assert_eq!(message(), Delivery::Pending);
    assert_eq!(prompts(root), 1, "the person's follow-up goes first");
    // Writing a follow-up is not taking the agent over; sending it is.
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    );

    // The window lets it go unsent, so the agent takes the message as a run,
    // as it would have.
    let courier = mailbox::Courier::start(&host).unwrap();
    holds(false);
    eventually(
        || message() == Delivery::Delivered,
        "the message never reached the agent",
    );
    eventually(|| prompts(root) == 2, "the agent never took the message");
    drop(courier);
}

/// The provider of a held agent still runs, so nothing opens its conversation
/// again: a prompt waits, and controls say what is wrong.
#[test]
fn a_prompt_for_a_held_agent_waits_until_its_console_reconnects() {
    use crate::host::state::HeldAgent;
    if isolated("a_prompt_for_a_held_agent_waits_until_its_console_reconnects").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let owner = Authority::default();
    let accepted = submit(&host, &owner, request.clone()).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let agent = accepted.agent.id;
    let mut beside = request.clone();
    beside.idempotency_key = "beside".into();
    let beside = submit(&host, &owner, beside).unwrap();
    assert_eq!(settled(&host, beside.run.id).state, State::Succeeded);
    let saved = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap();
    let Some(HostedSession::Chat(session)) = saved.session else {
        unreachable!()
    };
    // As after a restart whose console did not reconnect, only its helper
    // still has the conversation.
    let attached = {
        let mut state = host.lock().unwrap();
        state.hold_agent(
            session.id,
            HeldAgent {
                agent: Some(agent),
                title: None,
                reason: "the console did not start".into(),
                helper: crate::daemon::holder_registry::Process::read(std::process::id() as i32)
                    .unwrap(),
                sources: vec![session.clone()],
                runs: None,
            },
        );
        state.chats.remove(&session.id).unwrap()
    };
    let courier = mailbox::Courier::start(&host).unwrap();
    let prompt = |agent, key: &str| {
        let mut follow_up = request.clone();
        follow_up.destination = Destination::Existing(agent);
        follow_up.idempotency_key = key.into();
        submit(&host, &owner, follow_up).unwrap()
    };
    let run = |id| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_run(id)
            .unwrap()
    };
    let unwanted = prompt(agent, "unwanted").run.id;
    assert_eq!(run(unwanted).state, State::Accepted, "{:?}", run(unwanted));
    let refused = process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    )
    .unwrap_err();
    assert!(refused.contains("the console did not start"), "{refused}");
    // It stands all the same for the prompt that waited.
    assert_eq!(run(unwanted).state, State::Cancelled, "{:?}", run(unwanted));
    let next = prompt(agent, "follow-up");
    // The conversation beside it goes on as if nothing were held.
    let other = prompt(beside.agent.id, "beside-follow-up");
    let other = settled(&host, other.run.id);
    assert_eq!(other.state, State::Succeeded, "{other:?}");
    let waiting = run(next.run.id);
    assert_eq!(waiting.state, State::Accepted, "{waiting:?}");
    assert_eq!(prompts(root), 3);

    {
        let mut state = host.lock().unwrap();
        state.chats.insert(session.id, attached);
        state.settle_native_adoption(session.id);
    }
    let next = settled(&host, next.run.id);
    assert_eq!(next.state, State::Succeeded, "{next:?}");
    assert_eq!(prompts(root), 4);
    drop(courier);
}

#[test]
fn a_limited_agent_controls_only_its_own_agents_and_the_person_any() {
    if isolated("a_limited_agent_controls_only_its_own_agents_and_the_person_any").is_some() {
        return;
    }
    let (host, request, _) = fixture();
    let accepted = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let owner = Authority::default();
    let agent = accepted.agent.id;
    let requests = |authority: &Authority, operation| -> Result<Vec<chat::Request>, String> {
        match process(&host, authority.clone(), operation)? {
            Reply::Requests(requests) => Ok(requests),
            reply => panic!("{reply:?}"),
        }
    };
    assert!(
        requests(&owner, Operation::Requests(agent))
            .unwrap()
            .is_empty()
    );
    let error = requests(
        &owner,
        Operation::Control {
            agent,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    )
    .unwrap_err();
    assert!(error.contains("no active run"), "{error}");
    // Controlling on its owner's behalf is not a person taking the agent over.
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    );

    let parent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap();
    let child_authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(parent.session.as_ref().unwrap().id())
        .unwrap();
    let mut child_request = request;
    child_request.idempotency_key = "child".into();
    let child = submit(&host, &child_authority, child_request).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    // The person may act on any agent, whoever started it. An agent whose
    // approvals are limited acts only on its own.
    assert!(
        requests(&owner, Operation::Requests(child.agent.id))
            .unwrap()
            .is_empty()
    );
    for operation in [
        Operation::Status(child.agent.id),
        Operation::Run(child.run.id),
    ] {
        let reply = process(&host, owner.clone(), operation);
        assert!(matches!(reply, Ok(Reply::Status { .. })), "{reply:?}");
    }
    let interrupt = Operation::Control {
        agent: child.agent.id,
        command: Control::Interrupt {
            including_subagents: false,
        },
    };
    let error = requests(&owner, interrupt).unwrap_err();
    assert!(error.contains("no active run"), "{error}");
    let error = requests(&child_authority, Operation::Requests(agent)).unwrap_err();
    assert!(
        error.contains("does not own") && error.contains("an agent with Full approvals"),
        "{error}"
    );
    assert!(
        close(&host, &child_authority, child.agent.id)
            .unwrap()
            .closed
    );
    assert!(requests(&child_authority, Operation::Requests(child.agent.id)).is_err());
}

/// Polls until the agent's latest run waits on a request, and returns them.
pub(in crate::host) fn pending_requests(host: &SharedHost, agent: AgentId) -> Vec<chat::Request> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = process(host, Authority::default(), Operation::Requests(agent));
        if let Ok(Reply::Requests(requests)) = &reply
            && !requests.is_empty()
        {
            return requests.clone();
        }
        assert!(
            Instant::now() < deadline,
            "the agent never asked: {reply:?} {:?}",
            status(host, &Authority::default(), agent)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The live session an agent runs in, with the authority it was issued.
pub(in crate::host) fn agent_authority(host: &SharedHost, agent: AgentId) -> Authority {
    let registry = registry(host).unwrap();
    let mut registry = registry.lock().unwrap();
    let session = registry.agent(agent).unwrap().session.unwrap();
    registry.register_agent_authority(&session).unwrap()
}

/// An agent never starts a child with more permission than its own, and
/// never approves its child's tool requests unless nothing asks it either.
#[test]
fn an_agent_gives_its_children_no_more_permission_than_its_own() {
    if isolated("an_agent_gives_its_children_no_more_permission_than_its_own").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let person = Authority::default();
    let spawn = |authority: &Authority, key: &str, provider, mode: Option<&str>, prompt: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = provider;
        spec.permission_mode = mode.map(str::to_owned);
        request.prompt = prompt.into();
        request.idempotency_key = key.into();
        submit(&host, authority, request).map_err(String::from)
    };
    let mode = |accepted: &Accepted| accepted.agent.spec.permission_mode.clone();
    let launched = || std::fs::read_to_string(root.join("claude-arguments")).unwrap();

    // A person's own connection starts what it asks for, as before.
    let parent = spawn(
        &person,
        "parent",
        Provider::Claude,
        Some("default"),
        "parent",
    )
    .unwrap();
    assert_eq!(mode(&parent).as_deref(), Some("default"));
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let unrestricted = spawn(
        &person,
        "person-bypass",
        Provider::Claude,
        Some("bypassPermissions"),
        "work",
    )
    .unwrap();
    assert_eq!(mode(&unrestricted).as_deref(), Some("bypassPermissions"));
    settled(&host, unrestricted.run.id);

    let agent = agent_authority(&host, parent.agent.id);
    assert_eq!(
        spawn(
            &agent,
            "looser",
            Provider::Claude,
            Some("bypassPermissions"),
            "work"
        )
        .unwrap_err(),
        "This agent runs in default mode, so it can't start a child in bypassPermissions. Without --permission-mode it starts in default, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode."
    );
    assert_eq!(
        spawn(&agent, "omp-looser", Provider::Omp, Some("write"), "work").unwrap_err(),
        "This agent runs in default mode, so it can't start an Oh My Pi child in write. Without --permission-mode it starts in always-ask, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode."
    );
    assert_eq!(
        spawn(
            &agent,
            "codex-looser",
            Provider::Codex,
            Some("never"),
            "work"
        )
        .unwrap_err(),
        "This agent runs in default mode, so it can't start a Codex child in never/workspace-write. Without --permission-mode it starts in untrusted/workspace-write, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode."
    );

    // An omitted mode is the parent's own.
    let inherited = spawn(
        &agent,
        "inherited",
        Provider::Claude,
        None,
        "ASK_PERMISSION",
    )
    .unwrap();
    assert_eq!(mode(&inherited).as_deref(), Some("default"));
    let asked = pending(&host, &agent, inherited.agent.id);
    assert!(
        launched().contains("--permission-mode\ndefault\n"),
        "{}",
        launched()
    );
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}")
    };
    assert_eq!(asked.kind, chat::RequestKind::Approval);
    assert_eq!(action_ids(asked), ["deny"]);
    assert!(
        asked
            .description
            .contains("so it can't approve its child's tool requests"),
        "{}",
        asked.description
    );
    let control = |command| -> Result<Vec<chat::Request>, String> {
        match process(
            &host,
            agent.clone(),
            Operation::Control {
                agent: inherited.agent.id,
                command,
            },
        )? {
            Reply::Requests(requests) => Ok(requests),
            reply => panic!("{reply:?}"),
        }
    };
    let answer = |action: &str| Control::Answer {
        request_id: asked.id.clone(),
        action: action.into(),
        answers: Vec::new(),
    };
    assert_eq!(
        control(answer("allow")).unwrap_err(),
        "This agent runs in default mode, so it can't approve its child's tool requests. Ask the person to answer it in the child's pane in cagents; the child stays yours."
    );
    assert!(control(answer("allow_session")).is_err());
    assert!(!root.join("decisions").exists(), "nothing was approved");
    assert!(control(answer("deny")).unwrap().is_empty());
    assert_eq!(settled(&host, inherited.run.id).state, State::Succeeded);
    assert_eq!(
        std::fs::read_to_string(root.join("decisions")).unwrap(),
        "deny\n"
    );

    // Its child's plan may be approved only into a mode the agent could
    // start that child in; keeping it planning is always open.
    let planning = spawn(&agent, "planning", Provider::Claude, None, "ASK_PLAN").unwrap();
    let [plan] = pending(&host, &agent, planning.agent.id)
        .try_into()
        .unwrap();
    assert_eq!(plan.kind, chat::RequestKind::Plan);
    assert_eq!(action_ids(&plan), ["approve:manual", "deny"]);
    let answer_plan = |action: &str| {
        process(
            &host,
            agent.clone(),
            Operation::Control {
                agent: planning.agent.id,
                command: Control::Answer {
                    request_id: plan.id.clone(),
                    action: action.into(),
                    answers: Vec::new(),
                },
            },
        )
        .map(|_| ())
    };
    assert_eq!(
        answer_plan("approve:acceptEdits").unwrap_err(),
        "This agent runs in default mode, so it can't approve its child's plan with `approve:acceptEdits`. It can approve with `approve:manual`, or keep the child planning (`deny`). Or ask the person to answer it in the child's pane in cagents; the child stays yours."
    );
    answer_plan("approve:manual").unwrap();
    assert_eq!(settled(&host, planning.run.id).state, State::Succeeded);
    assert_eq!(
        std::fs::read_to_string(root.join("decisions")).unwrap(),
        "deny\nallow default\n"
    );

    // Another provider's child gets the strictest mode of the parent's tier.
    let codex = spawn(&agent, "codex", Provider::Codex, None, "work").unwrap();
    assert_eq!(mode(&codex).as_deref(), Some("untrusted/workspace-write"));
    settled(&host, codex.run.id);

    // A parent whose mode is not confirmed counts as asking for approval.
    let unknown = spawn(&person, "unknown", Provider::Claude, None, "unknown").unwrap();
    assert_eq!(mode(&unknown), None);
    assert_eq!(settled(&host, unknown.run.id).state, State::Succeeded);
    let unknown = agent_authority(&host, unknown.agent.id);
    assert_eq!(
        spawn(
            &unknown,
            "unknown-looser",
            Provider::Claude,
            Some("acceptEdits"),
            "work"
        )
        .unwrap_err(),
        "This agent's own permission mode isn't confirmed, so it counts as asking for approval, and it can't start a child in acceptEdits. Without --permission-mode it starts in default, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode."
    );
    let asking = spawn(&unknown, "unknown-asking", Provider::Claude, None, "work").unwrap();
    assert_eq!(mode(&asking).as_deref(), Some("default"));
    settled(&host, asking.run.id);
    let stricter = spawn(
        &unknown,
        "unknown-plan",
        Provider::Claude,
        Some("plan"),
        "work",
    )
    .unwrap();
    assert_eq!(mode(&stricter).as_deref(), Some("plan"));
    settled(&host, stricter.run.id);
}

/// Oh My Pi asks its tool approvals as questions, so an agent that can't
/// approve its child's tool requests may only cancel an Oh My Pi child's.
#[test]
fn a_limited_agent_only_cancels_an_oh_my_pi_child_s_questions() {
    if isolated("a_limited_agent_only_cancels_an_oh_my_pi_child_s_questions").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let program = root.join("bin/omp");
    std::fs::write(&program, r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "$HOME/../omp-arguments"
printf '{"type":"ready"}\n'
while IFS= read -r frame; do
  id=${frame#*'"id":"'}; id=${id%%'"'*}
  kind=${frame#*'"type":"'}; kind=${kind%%'"'*}
  data='{}'
  case "$kind" in
    negotiate_protocol) ;;
    get_state) data='{"sessionId":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","isStreaming":false}' ;;
    get_available_models) data='{"models":[]}' ;;
    get_available_commands) data='{"commands":[]}' ;;
    get_subagents) data='{"subagents":[]}' ;;
    set_subagent_subscription) data='{"level":"events"}' ;;
    get_messages_page) data='{"messages":[],"nextCursor":null}' ;;
    get_session_stats) data='{"tokens":{"input":1,"output":1},"cost":0}' ;;
    prompt)
      prompt=$id
      printf '{"type":"agent_start"}\n'
      printf '{"type":"extension_ui_request","id":"permission","method":"confirm","title":"Allow write?","message":"src/main.rs"}\n'
      ;;
    extension_ui_response)
      printf '%s\n' "$frame" > "$HOME/../omp-answer"
      printf '{"type":"message_end","message":{"id":"message-1","role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop","timestamp":1}}\n'
      printf '{"type":"agent_end","isTerminal":true}\n'
      printf '{"type":"prompt_result","id":"%s","status":"completed","agentInvoked":true}\n' "$prompt"
      continue
      ;;
    abort) ;;
    *) exit 17 ;;
  esac
  printf '{"type":"response","id":"%s","command":"%s","success":true,"data":%s}\n' "$id" "$kind" "$data"
done
"#).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let spawn = |authority: &Authority, key: &str, provider, mode: Option<&str>| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = provider;
        spec.permission_mode = mode.map(str::to_owned);
        if provider == Provider::Omp {
            spec.model = Some("fixture/model".into());
        }
        request.idempotency_key = key.into();
        submit(&host, authority, request).unwrap()
    };
    let parent = spawn(
        &Authority::default(),
        "parent",
        Provider::Claude,
        Some("default"),
    );
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let agent = agent_authority(&host, parent.agent.id);
    let child = spawn(&agent, "omp", Provider::Omp, None);
    assert_eq!(
        child.agent.spec.permission_mode.as_deref(),
        Some("always-ask")
    );
    let asked = pending(&host, &agent, child.agent.id);
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}")
    };
    assert_eq!(asked.kind, chat::RequestKind::Question);
    assert_eq!(action_ids(asked), ["cancel"]);
    let answer = |action: &str| {
        process(
            &host,
            agent.clone(),
            Operation::Control {
                agent: child.agent.id,
                command: Control::Answer {
                    request_id: asked.id.clone(),
                    action: action.into(),
                    answers: Vec::new(),
                },
            },
        )
    };
    assert_eq!(
        answer("submit").unwrap_err(),
        "This agent runs in default mode, so it can't approve its child's tool requests. Ask the person to answer it in the child's pane in cagents; the child stays yours."
    );
    assert!(!root.join("omp-answer").exists(), "nothing was confirmed");
    answer("cancel").unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let answered = std::fs::read_to_string(root.join("omp-answer")).unwrap();
    assert!(answered.contains(r#""cancelled":true"#), "{answered}");
}

/// A person answers the tool request a limited agent was refused in its
/// child's pane, and the agent keeps its child: answering what the agent may
/// not grant is not taking the child over.
#[test]
fn a_person_approving_a_limited_agent_s_child_leaves_the_child_with_it() {
    if isolated("a_person_approving_a_limited_agent_s_child_leaves_the_child_with_it").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let spawn = |authority: &Authority, key: &str, mode: Option<&str>, prompt: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = mode.map(str::to_owned);
        request.prompt = prompt.into();
        request.idempotency_key = key.into();
        submit(&host, authority, request).unwrap()
    };
    let parent = spawn(&Authority::default(), "parent", Some("default"), "parent");
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let lead = agent_authority(&host, parent.agent.id);
    let child = spawn(&lead, "child", None, "ASK_PERMISSION");
    let asked = pending(&host, &lead, child.agent.id);
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}")
    };
    let HostedSession::Chat(session) = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(child.agent.id)
        .unwrap()
        .session
        .unwrap()
    else {
        unreachable!()
    };
    super::super::chat::process(
        &host,
        17,
        ClientRequest::ChatAttach {
            session: session.clone(),
        },
    )
    .unwrap();
    let approved = super::super::chat::process(
        &host,
        17,
        ClientRequest::ChatCommand {
            chat_id: session.id,
            command: Command::Answer {
                request_id: asked.id.clone(),
                action: "allow".into(),
                answers: Vec::new(),
            },
        },
    );
    assert!(
        matches!(approved, Ok(ServerResponse::Accepted)),
        "{approved:?}"
    );
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    assert_eq!(
        std::fs::read_to_string(root.join("decisions")).unwrap(),
        "allow\n"
    );
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(child.agent.id)
            .unwrap()
    );

    // The person answers another agent's child from the CLI too, as a console
    // that refuses an answer tells them to. Another agent can't.
    let followup = submit(
        &host,
        &lead,
        Submit {
            name: None,
            destination: Destination::Existing(child.agent.id),
            prompt: "ASK_PERMISSION from the CLI".into(),
            idempotency_key: "from-the-cli".into(),
        },
    )
    .unwrap();
    let asked = pending(&host, &lead, child.agent.id);
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}")
    };
    let answer = |authority: Authority| {
        process(
            &host,
            authority,
            Operation::Control {
                agent: child.agent.id,
                command: Control::Answer {
                    request_id: asked.id.clone(),
                    action: "allow".into(),
                    answers: Vec::new(),
                },
            },
        )
    };
    let refused = answer(agent_authority(&host, child.agent.id)).unwrap_err();
    assert!(refused.contains("does not own the agent"), "{refused}");
    answer(Authority::default()).unwrap();
    assert_eq!(settled(&host, followup.run.id).state, State::Succeeded);

    // The agent still answers and refuses its child's next request itself.
    let followup = submit(
        &host,
        &lead,
        Submit {
            name: None,
            destination: Destination::Existing(child.agent.id),
            prompt: "ASK_PERMISSION again".into(),
            idempotency_key: "again".into(),
        },
    )
    .unwrap();
    let asked = pending(&host, &lead, child.agent.id);
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}")
    };
    let refused = process(
        &host,
        lead.clone(),
        Operation::Control {
            agent: child.agent.id,
            command: Control::Answer {
                request_id: asked.id.clone(),
                action: "deny".into(),
                answers: Vec::new(),
            },
        },
    );
    assert!(matches!(refused, Ok(Reply::Requests(_))), "{refused:?}");
    assert_eq!(settled(&host, followup.run.id).state, State::Succeeded);
    assert_eq!(
        std::fs::read_to_string(root.join("decisions")).unwrap(),
        "allow\nallow\ndeny\n"
    );
}

fn action_ids(request: &chat::Request) -> Vec<&str> {
    let actions = request.actions.iter();
    actions.map(|action| action.id.as_str()).collect()
}

/// Every request with which a channel or project closes and takes `session`,
/// one of its conversations, along.
fn closing_requests(session: &chat::Session, project: &Path) -> [ClientRequest; 5] {
    [
        ClientRequest::BeginChatClose {
            receipt: uuid::Uuid::new_v4(),
            session: session.clone(),
        },
        ClientRequest::ChatCloseRetained {
            session: session.clone(),
        },
        ClientRequest::CloseTerminalChecked {
            terminal_id: session.id,
            allow_active: true,
        },
        ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::DeleteChannel {
                id: crate::model::ChannelId::new(),
            },
        },
        ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::CloseConfirmedProject {
                repository: project.to_owned(),
                channels: Default::default(),
            },
        },
    ]
}
fn pending(host: &SharedHost, authority: &Authority, agent: AgentId) -> Vec<chat::Request> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = process(host, authority.clone(), Operation::Requests(agent));
        if let Ok(Reply::Requests(requests)) = &reply
            && !requests.is_empty()
        {
            return requests.clone();
        }
        assert!(
            Instant::now() < deadline,
            "the agent never asked: {reply:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Nobody owns an automation's run but the automation, so the person answers
/// what it asks from a shell as they would in a window. An agent may only with
/// Full approvals.
#[test]
fn the_person_answers_what_an_automations_run_asks() {
    if isolated("the_person_answers_what_an_automations_run_asks").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let person = Authority::default();
    let Destination::New(mut spec) = request.destination.clone() else {
        unreachable!()
    };
    let mut bystander = request.clone();
    bystander.idempotency_key = "bystander".into();
    let bystander = submit(&host, &person, bystander).unwrap();
    assert_eq!(settled(&host, bystander.run.id).state, State::Succeeded);
    let bystander = agent_authority(&host, bystander.agent.id);
    spec.permission_mode = Some("default".into());
    let fire = |name: &str| {
        let automation = crate::host::automations::service::create(
            &host,
            crate::automations::Definition {
                name: name.into(),
                prompt: "ASK_PERMISSION".into(),
                agent: spec.clone(),
                when: crate::automations::When::Schedule(crate::automations::Schedule {
                    pattern: crate::automations::SchedulePattern::Daily { hour: 3, minute: 0 },
                    timezone: "UTC".into(),
                }),
                builtin: None,
                bot: Default::default(),
                visibility: None,
                session_mode: crate::automations::SessionMode::Fresh,
                reuse_minutes: None,
                account_chosen: false,
                command: None,
                precheck: None,
            },
        )
        .unwrap();
        let claimed = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: uuid::Uuid::new_v4(),
                },
                None,
                true,
                None,
                now(),
            )
            .unwrap();
        let accepted = claimed.accepted.unwrap();
        dispatch_accepted(&host, accepted.clone()).unwrap();
        (claimed.firing.id, accepted)
    };
    let (_, accepted) = fire("Asks");
    let agent = accepted.agent.id;
    let asked = pending(&host, &person, agent);
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}")
    };
    for operation in [Operation::Status(agent), Operation::Run(accepted.run.id)] {
        let reply = process(&host, person.clone(), operation.clone());
        assert!(matches!(reply, Ok(Reply::Status { .. })), "{reply:?}");
        let refused = process(&host, bystander.clone(), operation).unwrap_err();
        assert!(refused.contains("does not own"), "{refused}");
    }
    let answer = |authority: &Authority, command| {
        process(
            &host,
            authority.clone(),
            Operation::Control { agent, command },
        )
    };
    let allow = || Control::Answer {
        request_id: asked.id.clone(),
        action: "allow".into(),
        answers: Vec::new(),
    };
    let refused = answer(&bystander, allow()).unwrap_err();
    assert!(refused.contains("does not own"), "{refused}");
    // A shell the person opened in cagents is theirs too, unless an agent
    // runs in it.
    let launch = crate::model::LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: vec![],
        working_directory: path.parent().unwrap().join("project"),
        environment: Default::default(),
    };
    host.lock().unwrap().register_client(1);
    let spawn = ClientRequest::Spawn {
        session: crate::model::TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: crate::model::TerminalId::new(),
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        },
        options: crate::terminal_ipc::TerminalSpawnOptions::default(),
    };
    let shell = match crate::host::client::process_request(&host, 1, spawn) {
        Ok((ServerResponse::Spawned { terminal }, ..)) => terminal.session.id,
        Ok((reply, ..)) => panic!("{reply:?}"),
        Err(error) => panic!("{error:?}"),
    };
    let presented = |person| {
        let mut authority = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(shell)
            .unwrap();
        authority.presented_by(Arc::new(crate::agent_execution::Presenter {
            terminal: shell,
            agents: vec![],
            root_is_agent: false,
            person,
        }));
        authority
    };
    let refused = answer(&presented(false), allow()).unwrap_err();
    assert!(refused.contains("does not own"), "{refused}");
    let answered = answer(&presented(true), allow());
    assert!(matches!(answered, Ok(Reply::Requests(_))), "{answered:?}");
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    assert_eq!(
        std::fs::read_to_string(path.parent().unwrap().join("decisions")).unwrap(),
        "allow\n"
    );
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap(),
        "it is still the automation's"
    );

    // Another session's agent with Full approvals reads and stops the next
    // one, whose automation then has it as cancelled.
    let mut lead = request;
    let Destination::New(spec) = &mut lead.destination else {
        unreachable!()
    };
    spec.permission_mode = Some("bypassPermissions".into());
    lead.idempotency_key = "lead".into();
    let lead = submit(&host, &person, lead).unwrap();
    assert_eq!(settled(&host, lead.run.id).state, State::Succeeded);
    let lead = agent_authority(&host, lead.agent.id);
    let (firing, accepted) = fire("Asks again");
    pending(&host, &lead, accepted.agent.id);
    super::interrupt(&host, &lead, accepted.agent.id, false).unwrap();
    let stopped = settled(&host, accepted.run.id);
    assert_eq!(stopped.state, State::Cancelled, "{stopped:?}");
    let registry = registry(&host).unwrap();
    let mut registry = registry.lock().unwrap();
    // The scheduler, which this fixture runs without, copies how the run
    // ended to its firing.
    let ended = registry
        .reconcile_automation_run(stopped.id, now())
        .unwrap()
        .unwrap();
    assert_eq!(ended.id, firing);
    assert_eq!(ended.state, crate::automations::FiringState::Cancelled);
    assert!(
        ended.release_pending,
        "the scheduler lets go of its agent next"
    );
    assert!(matches!(
        registry.agent(accepted.agent.id).unwrap().origin,
        Origin::Automation { .. }
    ));
}

#[test]
fn a_limited_owner_declines_a_background_request_a_full_agent_may_approve() {
    if isolated("a_limited_owner_declines_a_background_request_a_full_agent_may_approve").is_some()
    {
        return;
    }
    let (host, mut request, path) = fixture();
    let session_with = |key: &str, mode: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some(mode.into());
        request.prompt = key.into();
        request.idempotency_key = key.into();
        let accepted = submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        agent_authority(&host, accepted.agent.id)
    };
    let owner = session_with("parent", "default");
    let lead = session_with("lead", "bypassPermissions");
    request.prompt = "BACKGROUND_PERMISSION while the turn ends".into();
    let accepted = submit(&host, &owner, request).unwrap();
    let agent = accepted.agent.id;
    let control = |command| -> Result<Vec<chat::Request>, String> {
        match process(&host, owner.clone(), Operation::Control { agent, command })? {
            Reply::Requests(requests) => Ok(requests),
            reply => panic!("{reply:?}"),
        }
    };
    let answer = |request_id: &str, action: &str| Control::Answer {
        request_id: request_id.into(),
        action: action.into(),
        answers: Vec::new(),
    };
    let asked = pending_requests(&host, agent);
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}")
    };
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    assert_eq!(
        pending_requests(&host, agent).len(),
        1,
        "the decision outlives the turn"
    );

    let session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap()
        .session
        .unwrap()
        .id();
    let handle = host.lock().unwrap().chats[&session].handle();
    let stale = handle.snapshot(None).unwrap().generation.wrapping_sub(1);
    assert!(
        handle.try_close_if_idle(stale).is_err(),
        "stale generation must not hide a pending permission request"
    );
    assert!(!handle.is_completed());

    let error = control(answer(&asked.id, "allow")).unwrap_err();
    assert!(error.contains("can't approve"), "{error}");
    // The limited owner is offered only what it may answer, and told why the
    // rest is missing. The person and a full agent may give every answer.
    let [offered] = pending(&host, &owner, agent).try_into().unwrap();
    assert_eq!(action_ids(&offered), ["deny"]);
    assert!(
        offered.description.ends_with(&error),
        "{}",
        offered.description
    );
    let [every] = pending_requests(&host, agent).try_into().unwrap();
    assert_eq!(action_ids(&every), ["allow", "deny"]);
    assert_eq!(every, *asked);
    let [for_lead] = pending(&host, &lead, agent).try_into().unwrap();
    assert_eq!(action_ids(&for_lead), ["allow", "deny"]);
    assert_eq!(for_lead, *asked);
    let error = control(Control::Interrupt {
        including_subagents: true,
    })
    .unwrap_err();
    assert!(error.contains("no active run"), "{error}");
    let root = path.parent().unwrap();
    assert!(!root.join("decisions").exists(), "nothing was approved");

    assert!(control(answer(&asked.id, "deny")).unwrap().is_empty());
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(root.join("decisions")).unwrap_or_default() != "deny\n" {
        assert!(
            Instant::now() < deadline,
            "the denial never reached the provider"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    // Resolved, the session is idle again and takes its owner's next prompt.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !matches!(
        process(&host, owner.clone(), Operation::Requests(agent)),
        Ok(Reply::Requests(requests)) if requests.is_empty()
    ) {
        assert!(Instant::now() < deadline, "the request was never resolved");
        std::thread::sleep(Duration::from_millis(10));
    }
    let followup = submit(
        &host,
        &owner,
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "after the denial".into(),
            idempotency_key: "after-denial".into(),
        },
    )
    .unwrap();
    let after = settled(&host, followup.run.id);
    assert_eq!(after.state, State::Succeeded, "{after:?}");

    // Another session's agent with Full approvals approves such a request, as
    // the person may.
    let left = submit(
        &host,
        &owner,
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "BACKGROUND_PERMISSION again".into(),
            idempotency_key: "left-again".into(),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, left.run.id).state, State::Succeeded);
    let asked = pending(&host, &lead, agent);
    process(
        &host,
        lead,
        Operation::Control {
            agent,
            command: answer(&asked[0].id, "allow"),
        },
    )
    .unwrap();
    eventually(
        || std::fs::read_to_string(root.join("decisions")).unwrap() == "deny\nallow\n",
        "the approval never reached the provider",
    );
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap(),
        "the owner keeps the agent"
    );
}

#[test]
fn settled_run_requests_offer_only_declines_and_refusal_tells_how_to_continue() {
    if isolated("settled_run_requests_offer_only_declines_and_refusal_tells_how_to_continue")
        .is_some()
    {
        return;
    }
    let (host, mut request, _path) = fixture();
    let session_with = |key: &str, mode: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some(mode.into());
        request.prompt = key.into();
        request.idempotency_key = key.into();
        let accepted = submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        agent_authority(&host, accepted.agent.id)
    };
    let owner = session_with("parent", "default");
    let lead = session_with("lead", "bypassPermissions");

    // While a run is active, a limited owner is offered only what it may
    // answer (`deny`), while a Full-approvals agent and the person see both.
    request.prompt = "ASK_PERMISSION while active".into();
    let active = submit(&host, &owner, request).unwrap();
    let agent = active.agent.id;
    let asked = pending(&host, &owner, agent);
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}")
    };
    assert_eq!(
        action_ids(asked),
        ["deny"],
        "limited owner on an active run is offered only deny: {:?}",
        asked.actions
    );
    let lead_active = pending(&host, &lead, agent);
    assert!(
        action_ids(&lead_active[0]).contains(&"allow")
            && action_ids(&lead_active[0]).contains(&"deny"),
        "full agent on an active run still sees allow and deny: {:?}",
        lead_active[0].actions
    );
    let person_active = pending(&host, &Authority::default(), agent);
    assert!(
        action_ids(&person_active[0]).contains(&"allow")
            && action_ids(&person_active[0]).contains(&"deny"),
        "person on an active run still sees allow and deny: {:?}",
        person_active[0].actions
    );
    process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: asked.id.clone(),
                action: "deny".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    assert_eq!(settled(&host, active.run.id).state, State::Succeeded);

    // Once a run settles, a limited owner's `Operation::Requests` offers only
    // declining actions, while a Full-approvals agent and the person still see allow.
    let bg_perm = submit(
        &host,
        &owner,
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "BACKGROUND_PERMISSION while the turn ends".into(),
            idempotency_key: "bg-perm".into(),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, bg_perm.run.id).state, State::Succeeded);
    let owner_asked = pending(&host, &owner, agent);
    let [owner_asked] = owner_asked.as_slice() else {
        panic!("{owner_asked:?}")
    };
    assert_eq!(action_ids(owner_asked), ["deny"]);
    let lead_asked = pending(&host, &lead, agent);
    assert!(action_ids(&lead_asked[0]).contains(&"allow"));
    assert!(action_ids(&lead_asked[0]).contains(&"deny"));
    let person_asked = pending(&host, &Authority::default(), agent);
    assert!(action_ids(&person_asked[0]).contains(&"allow"));
    assert!(action_ids(&person_asked[0]).contains(&"deny"));
    process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: owner_asked.id.clone(),
                action: "deny".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    eventually(
        || {
            matches!(
                process(&host, owner.clone(), Operation::Requests(agent)),
                Ok(Reply::Requests(requests)) if requests.is_empty()
            )
        },
        "the background permission request was never resolved",
    );

    // What the person writes with an answer holds back a yes to what else waits.
    let ask = |key: &str| {
        let request = Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "ASK_PERMISSION again".into(),
            idempotency_key: key.into(),
        };
        let run = submit(&host, &owner, request).unwrap().run.id;
        (run, pending(&host, &owner, agent).remove(0))
    };
    let session = registry(&host).unwrap().lock().unwrap().agent(agent);
    let session = session.unwrap().session.unwrap().id();
    for (authority, note, writes) in [
        (&owner, "Leave it", 0),
        (&Authority::default(), "", 0),
        (&Authority::default(), "Leave it", 1),
    ] {
        let written = || host.services().written().so_far(session);
        let before = written();
        let (run, asked) = ask(&uuid::Uuid::new_v4().to_string());
        let command = Control::Answer {
            request_id: asked.id,
            action: "deny".into(),
            answers: vec![chat::Answer {
                field: chat::DENIAL_NOTE.into(),
                values: vec![note.into()],
            }],
        };
        process(
            &host,
            authority.clone(),
            Operation::Control { agent, command },
        )
        .unwrap();
        assert_eq!(settled(&host, run).state, State::Succeeded);
        assert_eq!(written(), before + writes);
    }

    // A non-declining answer refused solely because the run settled tells the
    // caller to refuse it and start the agent again, while refusing succeeds.
    let bg_plan = submit(
        &host,
        &owner,
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "BACKGROUND_PLAN while the turn ends".into(),
            idempotency_key: "bg-plan".into(),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, bg_plan.run.id).state, State::Succeeded);
    let owner_plan = pending(&host, &owner, agent);
    let [owner_plan] = owner_plan.as_slice() else {
        panic!("{owner_plan:?}")
    };
    assert_eq!(action_ids(owner_plan), ["deny"]);
    assert!(
        !owner_plan.description.contains("It can approve"),
        "{}",
        owner_plan.description
    );
    let refused = process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: owner_plan.id.clone(),
                action: "approve:manual".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap_err();
    assert!(
        refused.contains("Succeeded")
            && refused.contains("only refuse")
            && refused.contains("`cagents agent send`")
            && refused.contains("Full approvals"),
        "{refused}"
    );
    assert!(
        owner_plan.description.ends_with(&refused),
        "{}\nvs\n{refused}",
        owner_plan.description
    );
    let refused_edits = process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: owner_plan.id.clone(),
                action: "approve:acceptEdits".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap_err();
    assert!(
        refused_edits.contains("It can only keep the child planning")
            && !refused_edits.contains("It can approve"),
        "{refused_edits}"
    );
    process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: owner_plan.id.clone(),
                action: "deny".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    eventually(
        || {
            matches!(
                process(&host, owner.clone(), Operation::Requests(agent)),
                Ok(Reply::Requests(requests)) if requests.is_empty()
            )
        },
        "the background plan request was never resolved",
    );
    let followup = submit(
        &host,
        &owner,
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "start again after declining".into(),
            idempotency_key: "after-plan-decline".into(),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, followup.run.id).state, State::Succeeded);

    // Answering one of two pending requests on an active run filters the
    // remaining requests returned by `Control::Answer` through the same rule.
    let both_run = submit(
        &host,
        &owner,
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "BACKGROUND_PLAN ASK_PERMISSION".into(),
            idempotency_key: "active-two-requests".into(),
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let both = loop {
        if let Ok(Reply::Requests(requests)) =
            process(&host, owner.clone(), Operation::Requests(agent))
            && requests.len() == 2
        {
            break requests;
        }
        assert!(Instant::now() < deadline, "both requests never arrived");
        std::thread::sleep(Duration::from_millis(10));
    };
    let plan_req = both
        .iter()
        .find(|req| req.kind == chat::RequestKind::Plan)
        .expect("plan request");
    let perm_req = both
        .iter()
        .find(|req| req.kind == chat::RequestKind::Approval)
        .expect("approval request");
    assert_eq!(action_ids(plan_req), ["approve:manual", "deny"]);
    assert_eq!(action_ids(perm_req), ["deny"]);
    let Ok(Reply::Requests(remaining)) = process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: plan_req.id.clone(),
                action: "deny".into(),
                answers: Vec::new(),
            },
        },
    ) else {
        panic!("answering plan should return remaining requests");
    };
    let [remaining_perm] = remaining.as_slice() else {
        panic!("expected remaining approval: {remaining:?}")
    };
    assert_eq!(remaining_perm.id, perm_req.id);
    assert_eq!(action_ids(remaining_perm), ["deny"]);
    assert!(
        remaining_perm
            .description
            .contains("can't approve its child's tool requests"),
        "{}",
        remaining_perm.description
    );
    process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: perm_req.id.clone(),
                action: "deny".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    assert_eq!(settled(&host, both_run.run.id).state, State::Succeeded);

    // Once a person takes the agent over, its limited owner is offered no
    // actions (not even deny) and told so in the description, while a local
    // Full-approvals agent and the person still see every answer.
    let taken_run = submit(
        &host,
        &owner,
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "ASK_PERMISSION while taken over".into(),
            idempotency_key: "taken-over-perm".into(),
        },
    )
    .unwrap();
    let [taken_asked]: [chat::Request; 1] = pending(&host, &lead, agent).try_into().unwrap();
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .claim_agent_interaction(agent, None)
        .unwrap();
    let [owner_taken]: [chat::Request; 1] = pending(&host, &owner, agent).try_into().unwrap();
    assert!(
        owner_taken.actions.is_empty(),
        "taken-over agent offers no actions to limited owner: {:?}",
        owner_taken.actions
    );
    assert!(
        owner_taken
            .description
            .ends_with(super::settings::TAKEN_OVER),
        "{}",
        owner_taken.description
    );
    let refused_taken = process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: taken_asked.id,
                action: "deny".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap_err();
    assert_eq!(refused_taken, super::settings::TAKEN_OVER);
    let [lead_taken]: [chat::Request; 1] = pending(&host, &lead, agent).try_into().unwrap();
    assert!(action_ids(&lead_taken).contains(&"allow"));
    assert!(action_ids(&lead_taken).contains(&"deny"));
    let [person_taken]: [chat::Request; 1] = pending(&host, &Authority::default(), agent)
        .try_into()
        .unwrap();
    assert!(action_ids(&person_taken).contains(&"allow"));
    assert!(action_ids(&person_taken).contains(&"deny"));
    process(
        &host,
        Authority::default(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: person_taken.id,
                action: "deny".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    assert_eq!(settled(&host, taken_run.run.id).state, State::Succeeded);

    // On a plain chat (no agent record), a local Full-approvals agent is still
    // limited to refusal when Codex marks a request for a person, while the
    // person sees every answer and a limited owner cannot read the chat.
    let plain_id = TerminalId::new();
    let plain_session = chat::Session {
        id: plain_id,
        proof: Some(host.lock().unwrap().proof().clone()),
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: chat::Launch {
            provider: Provider::Codex,
            recipe: crate::model::LaunchRecipe::shell("/fixture".into()).unwrap(),
            session_id: None,
            draft_model: None,
        },
    };
    let marked_request = chat::Request {
        kind: chat::RequestKind::Approval,
        id: "marked-1".into(),
        title: "Command approval".into(),
        description: "Run: deploy".into(),
        fields: Vec::new(),
        actions: vec![
            chat::Choice {
                id: "decision-0".into(),
                label: chat::subject::ALLOW_ONCE.into(),
                description: String::new(),
            },
            chat::Choice {
                id: "decision-1".into(),
                label: chat::subject::DENY.into(),
                description: String::new(),
            },
        ],
        subject: Some(Box::new(chat::Subject {
            notes: vec![chat::subject::PERSON_DECIDES.into()],
            allows: Some("decision-0".into()),
            refuses: Some("decision-1".into()),
            ..Default::default()
        })),
    };
    let plain_handle = chat::runtime::Handle::fixture_asking_remote(vec![marked_request.clone()]);
    host.lock().unwrap().chats.insert(
        plain_id,
        crate::host::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: crate::host::chat::presentation::ChatStream::shared(
                plain_handle,
                uuid::Uuid::new_v4(),
                &plain_session,
                Default::default(),
                Default::default(),
            ),
        },
    );
    let plain_agent_id = AgentId::from_uuid(plain_id.as_uuid());
    let Ok(Reply::Requests(person_plain)) = process(
        &host,
        Authority::default(),
        Operation::Requests(plain_agent_id),
    ) else {
        panic!("person should read plain chat requests");
    };
    assert_eq!(person_plain, [marked_request]);
    let Ok(Reply::Requests(lead_plain)) = process(&host, lead, Operation::Requests(plain_agent_id))
    else {
        panic!("local full agent should read plain chat requests");
    };
    let [lead_plain] = lead_plain.as_slice() else {
        panic!("{lead_plain:?}")
    };
    assert_eq!(action_ids(lead_plain), ["decision-1"]);
    assert_eq!(lead_plain.subject.as_ref().unwrap().allows, None);
    assert_eq!(
        lead_plain.subject.as_ref().unwrap().refuses.as_deref(),
        Some("decision-1")
    );
    assert!(
        lead_plain
            .description
            .contains("Codex marks it for a person"),
        "{}",
        lead_plain.description
    );
    assert!(
        process(&host, owner, Operation::Requests(plain_agent_id)).is_err(),
        "limited owner must not read an unowned plain chat"
    );
}

#[test]
fn offered_requests_uses_declined_by_and_filters_outlasts_chat() {
    let choice = |id: &str, label: &str, description: &str| chat::Choice {
        id: id.into(),
        label: label.into(),
        description: description.into(),
    };
    let request = chat::Request {
        kind: chat::RequestKind::Approval,
        id: "req-1".into(),
        title: "Tool approval".into(),
        description: "ls".into(),
        fields: Vec::new(),
        actions: vec![
            choice("allow", "Allow", ""),
            choice("deny", "Deny", ""),
            choice("cancel", "Always allow", chat::ACP_LASTING_DESCRIPTION),
            choice("reject", "Always reject", chat::ACP_LASTING_DESCRIPTION),
            choice(
                "decline",
                "Always refuse",
                chat::ACP_REJECT_ONCE_DESCRIPTION,
            ),
        ],
        subject: Some(Box::new(chat::Subject {
            allows: Some("allow".into()),
            refuses: Some("decline".into()),
            ..Default::default()
        })),
    };
    let handle = chat::runtime::Handle::fixture_asking_remote(vec![request]);
    let filtered = super::offered_requests(&handle, &super::Answers::least(Provider::Antigravity));
    let [only] = filtered.as_slice() else {
        panic!("{filtered:?}")
    };
    let ids: Vec<&str> = only.actions.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["deny", "decline"]);
    assert_eq!(only.subject.as_ref().unwrap().allows, None);
    assert_eq!(
        only.subject.as_ref().unwrap().refuses.as_deref(),
        Some("decline")
    );
    assert!(
        only.description
            .contains("can't approve its child's tool requests"),
        "{}",
        only.description
    );
}

/// Its run has ended, so there is no turn to interrupt, but the subagent it
/// left at work can still be stopped, and only when that is asked for.
#[test]
fn an_owner_stops_the_subagents_a_finished_run_left_running() {
    if isolated("an_owner_stops_the_subagents_a_finished_run_left_running").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let owner = Authority::default();
    let root = path.parent().unwrap();
    std::fs::write(root.join("courier-release"), "").unwrap();
    request.prompt = "COURIER_BACKGROUND".into();
    let accepted = submit(&host, &owner, request).unwrap();
    let agent = accepted.agent.id;
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let session = chat_of(&host, agent);
    let handle = host.lock().unwrap().chats[&session].handle();
    let interrupt = |including_subagents| {
        process(
            &host,
            owner.clone(),
            Operation::Control {
                agent,
                command: Control::Interrupt {
                    including_subagents,
                },
            },
        )
    };
    eventually(
        || !handle.background_stops().turn,
        "the turn never came to rest",
    );
    assert_eq!(handle.background_stops().subagents, ["courier-child"]);

    let error = interrupt(false).unwrap_err();
    assert!(
        error.contains("no active run")
            && error.contains("is still running")
            && error.contains("--including-subagents"),
        "{error}"
    );
    assert!(!root.join("stopped-tasks").exists());

    interrupt(true).unwrap();
    eventually(
        || handle.background_stops().subagents.is_empty(),
        "the subagent went on",
    );
    assert_eq!(
        std::fs::read_to_string(root.join("stopped-tasks")).unwrap(),
        "stopped\n"
    );
    assert!(!root.join("interrupts").exists(), "no turn was interrupted");
    // Nothing is left to stop.
    let error = interrupt(true).unwrap_err();
    assert!(error.contains("no active run"), "{error}");
}

/// A conversation whose turn may be under way and whose background subagent
/// waits for a decision. It records what it was told to stop.
struct Delegating {
    turn: bool,
    separately: bool,
    stopped: Arc<Mutex<Vec<String>>>,
}
impl chat::protocol::Adapter for Delegating {
    fn initialize(&mut self) -> Result<chat::protocol::Step, String> {
        let mut events = vec![
            chat::Event::Ready(true),
            chat::Event::Capabilities(chat::Capabilities {
                stop_subagent: self.separately,
                ..Default::default()
            }),
        ];
        if self.turn {
            events.push(chat::Event::TurnStarted);
        }
        events.extend([
            chat::Event::Status {
                busy: true,
                detail: "Working".into(),
            },
            chat::Event::Subagent {
                id: "child".into(),
                kind: "Explore".into(),
                description: "Look around".into(),
                status: Some(chat::ToolStatus::Running),
                background: Some(true),
                model: None,
                waiting: None,
                detail: None,
            },
            chat::Event::Request(chat::Request {
                kind: chat::RequestKind::Approval,
                id: "asked".into(),
                title: "Run it?".into(),
                description: String::new(),
                fields: Vec::new(),
                actions: Vec::new(),
                subject: None,
            }),
        ]);
        Ok(chat::protocol::Step {
            events,
            ..Default::default()
        })
    }
    fn command(&mut self, command: Command) -> Result<chat::protocol::Step, String> {
        let mut events = Vec::new();
        match command {
            Command::StopSubagent { id } => self.stopped.lock().unwrap().push(id),
            // Closing the conversation waits for its turn to stop.
            Command::Interrupt => events.push(chat::Event::Status {
                busy: false,
                detail: "Stopped".into(),
            }),
            _ => {}
        }
        Ok(chat::protocol::Step {
            events,
            ..Default::default()
        })
    }
    fn receive(&mut self, _: serde_json::Value) -> Result<chat::protocol::Step, String> {
        Ok(Default::default())
    }
}
fn delegating(
    directory: &Path,
    turn: bool,
    separately: bool,
) -> (chat::runtime::Handle, Arc<Mutex<Vec<String>>>) {
    let mut recipe = crate::model::LaunchRecipe::shell(directory.into()).unwrap();
    // The adapter runs in this process, over a harmless local `cat`.
    recipe.program = "/bin/cat".into();
    recipe.arguments.clear();
    let spec = chat::protocol::ProcessSpec::from(&recipe);
    let stopped = Arc::new(Mutex::new(Vec::new()));
    let mut adapter = Delegating {
        turn,
        separately,
        stopped: stopped.clone(),
    };
    let mut initial = chat::protocol::Adapter::initialize(&mut adapter).unwrap();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle =
        chat::runtime::Handle::start(spec, Box::new(adapter), initial, store, None, |_| {})
            .unwrap();
    eventually(
        || handle.background_stops().subagents == ["child"] && !handle.requests().is_empty(),
        "the subagent never asked",
    );
    (handle, stopped)
}

/// An interrupt that includes subagents stops them where the provider can,
/// and otherwise says that they go on.
#[test]
fn an_interrupt_stops_the_subagents_it_includes_or_says_they_go_on() {
    let directory = tempfile::tempdir().unwrap();
    let (codex, stopped) = delegating(directory.path(), true, true);
    stop_included_subagents(Provider::Codex, &codex).unwrap();
    assert_eq!(*stopped.lock().unwrap(), ["child"]);
    codex.close().unwrap();

    let (omp, stopped) = delegating(directory.path(), true, false);
    let error = stop_included_subagents(Provider::Omp, &omp).unwrap_err();
    assert!(
        error.starts_with("The turn was interrupted, but") && error.contains("still running"),
        "{error}"
    );
    assert!(stopped.lock().unwrap().is_empty());
    omp.close().unwrap();
}

/// Where the interrupt only withdrew a prompt, no interrupt takes the
/// subagents with it, whatever the provider's would do, and the refusal claims
/// no interrupted turn.
#[test]
fn a_withdrawn_prompt_leaves_no_included_subagent_running_unsaid() {
    let directory = tempfile::tempdir().unwrap();
    for provider in [Provider::Codex, Provider::Claude] {
        for turn in [false, true] {
            let (handle, stopped) = delegating(directory.path(), turn, true);
            stop_remaining_subagents(provider, &handle, PROMPT_WITHDRAWN).unwrap();
            assert_eq!(*stopped.lock().unwrap(), ["child"]);
            handle.close().unwrap();
        }
    }

    let (omp, stopped) = delegating(directory.path(), false, false);
    let error = stop_remaining_subagents(Provider::Omp, &omp, PROMPT_WITHDRAWN).unwrap_err();
    assert!(
        error.starts_with("The prompt was withdrawn unsent, but")
            && error.contains("can't stop its background subagents"),
        "{error}"
    );
    assert!(!error.contains("interrupted"), "{error}");
    assert!(stopped.lock().unwrap().is_empty());
    omp.close().unwrap();
}

#[test]
fn a_failed_interrupt_names_the_withdrawn_prompts_after_one_full_stop() {
    for error in ["The subagents are still running.", "The provider is gone"] {
        assert_eq!(noting_withdrawn(error.into(), 0), error);
        assert_eq!(
            noting_withdrawn(error.into(), 2),
            format!(
                "{}. The 2 prompt(s) waiting behind it were withdrawn unsent",
                error.trim_end_matches('.')
            )
        );
    }
}

/// A subagent's question leaves nothing else to interrupt only while the
/// conversation has no turn of its own under way.
#[test]
fn a_subagents_question_does_not_hide_a_turn_under_way() {
    let directory = tempfile::tempdir().unwrap();
    for (turn, left) in [(false, vec!["child".to_owned()]), (true, Vec::new())] {
        let (handle, _) = delegating(directory.path(), turn, true);
        assert_eq!(handle.parent_turn_active(), Some(turn));
        assert_eq!(subagents_left_running(&handle), left);
        handle.close().unwrap();
    }
}

#[test]
fn a_late_between_turn_interrupt_ack_cannot_cancel_the_next_owned_run() {
    if isolated("a_late_between_turn_interrupt_ack_cannot_cancel_the_next_owned_run").is_some() {
        return;
    }
    between_turn_interrupt_ack_fixture(false);
}

#[cfg(target_os = "linux")]
#[test]
fn a_request_arriving_after_result_cannot_lend_its_interrupt_ack_to_the_next_owned_run() {
    owned_late_decision::run(
        "a_request_arriving_after_result_cannot_lend_its_interrupt_ack_to_the_next_owned_run",
        || between_turn_interrupt_ack_fixture(true),
    );
}

fn between_turn_interrupt_ack_fixture(request_after_result: bool) {
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    // A real private provider process withholds the idle interrupt response
    // until the next prompt has returned its result and awaits its own ACK.
    let script = r#"#!/bin/sh
set -eu
printf 'spawn\n' >> "$HOME/../spawns"
n=0
old=
current=
while IFS= read -r frame; do
  case "$frame" in
    *'"type":"control_request"'*)
      id=${frame#*'"request_id":"'}; id=${id%%'"'*}
      case "$frame" in
        *'"subtype":"interrupt"'*)
          if [ -z "$old" ]; then
            old=$id
            printf 'received\n' > "$HOME/../idle-interrupt"
          else
            current=$id
            printf '{"type":"result","uuid":"next-result","subtype":"success","is_error":false,"terminal_reason":"aborted_streaming"}\n'
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$old"
            # Observing this request proves the reader consumed the preceding
            # result and stale ACK; a filesystem marker alone would not.
            printf '{"type":"control_request","request_id":"ack-barrier","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"barrier","input":{"command":"true"}}}\n'
          fi
          ;;
        *) printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id" ;;
      esac
      ;;
    *'"type":"control_response"'*)
      case "$frame" in
        *'"ack-barrier"'*)
          printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"already settled"}}\n' "$current"
          ;;
      esac
      ;;
    *'"type":"user"'*)
      n=$((n + 1))
      if [ "$n" -eq 1 ]; then
        printf '{"type":"control_request","request_id":"background-first","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"first","input":{"command":"true"}}}\n'
        printf '{"type":"result","uuid":"first-result","is_error":false}\n'
      else
        printf 'started\n' > "$HOME/../next-prompt"
      fi
      ;;
  esac
done
"#;
    let script = if request_after_result {
        let request = "        printf '{\"type\":\"control_request\",\"request_id\":\"background-first\",\"request\":{\"subtype\":\"can_use_tool\",\"tool_name\":\"Bash\",\"tool_use_id\":\"first\",\"input\":{\"command\":\"true\"}}}\\n'\n";
        let result = "        printf '{\"type\":\"result\",\"uuid\":\"first-result\",\"is_error\":false}\\n'\n";
        let original = format!("{request}{result}");
        assert!(
            script.contains(&original),
            "fixture must reverse the actual decoder frames"
        );
        script.replacen(&original, &format!("{result}{request}"), 1)
    } else {
        script.to_owned()
    };
    std::fs::write(root.join("bin/claude"), script).unwrap();
    let owner = Authority::default();
    let accepted = submit(&host, &owner, request).unwrap();
    let agent = accepted.agent.id;
    let [first]: [chat::Request; 1] = pending_requests(&host, agent).try_into().unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let (record, _) = status(&host, &owner, agent).unwrap();
    let original_session = record.session.clone();
    let handle = host
        .lock()
        .unwrap()
        .chats
        .get(&record.session.as_ref().unwrap().id())
        .unwrap()
        .handle()
        .clone();
    // The native provider controls can interrupt background work between
    // managed turns. The owner API correctly refuses general idle interrupts.
    handle.command(Command::Interrupt).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root.join("idle-interrupt").exists() {
        assert!(
            Instant::now() < deadline,
            "the provider never received the idle interrupt"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let answer = |request_id: &str| Control::Answer {
        request_id: request_id.into(),
        action: "deny".into(),
        answers: vec![],
    };
    process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: answer(&first.id),
        },
    )
    .unwrap();
    assert!(
        handle.requests().is_empty(),
        "the settled decision must retire before the next prompt"
    );
    let followup = submit(
        &host,
        &owner,
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "next owned prompt".into(),
            idempotency_key: "next-after-idle-interrupt".into(),
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root.join("next-prompt").exists() {
        assert!(
            Instant::now() < deadline,
            "the provider never received the next prompt"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    )
    .unwrap();
    let [barrier]: [chat::Request; 1] = pending_requests(&host, agent).try_into().unwrap();
    assert_ne!(barrier.id, first.id);
    let (_, waiting) = status(&host, &owner, agent).unwrap();
    assert_eq!(waiting.id, followup.run.id);
    assert!(
        !waiting.state.is_terminal(),
        "the stale ACK settled the next run: {waiting:?}"
    );
    process(
        &host,
        owner.clone(),
        Operation::Control {
            agent,
            command: answer(&barrier.id),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, followup.run.id).state, State::Succeeded);
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let record = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap();
    assert_eq!(record.session, original_session);
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(root.join("spawns")).unwrap(),
        "spawn\n"
    );
    assert!(close(&host, &owner, agent).unwrap().closed);
}

#[test]
fn an_owner_answers_and_interrupts_only_its_own_active_run() {
    if isolated("an_owner_answers_and_interrupts_only_its_own_active_run").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let owner = Authority::default();
    request.prompt = "ASK_PERMISSION before running".into();
    let accepted = submit(&host, &owner, request).unwrap();
    let agent = accepted.agent.id;
    let control = |command| -> Result<Vec<chat::Request>, String> {
        match process(&host, owner.clone(), Operation::Control { agent, command })? {
            Reply::Requests(requests) => Ok(requests),
            reply => panic!("{reply:?}"),
        }
    };
    let answer = |request_id: &str, action: &str, answers| Control::Answer {
        request_id: request_id.into(),
        action: action.into(),
        answers,
    };

    let asked = pending_requests(&host, agent);
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}")
    };
    // Requests can become visible in the actor before its activity observer
    // commits the corresponding run state to the registry.
    let deadline = Instant::now() + Duration::from_secs(10);
    let waiting = loop {
        let (_, latest) = status(&host, &owner, agent).unwrap();
        assert_eq!(latest.id, accepted.run.id, "another run replaced the owner");
        assert!(
            !latest.state.is_terminal(),
            "the permission request's run settled before waiting: {latest:?}"
        );
        if latest.state == State::Waiting {
            break latest;
        }
        assert!(
            Instant::now() < deadline,
            "the permission request's run never waited: {latest:?}; requests: {:?}",
            process(&host, owner.clone(), Operation::Requests(agent))
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(waiting.state, State::Waiting);
    let error = control(answer(&asked.id, "always", Vec::new())).unwrap_err();
    assert!(error.contains("accepts the actions allow, deny"), "{error}");
    let error = control(answer(
        &asked.id,
        "allow",
        vec![chat::Answer {
            field: "reason".into(),
            values: vec!["because".into()],
        }],
    ))
    .unwrap_err();
    assert!(error.contains("has no field reason"), "{error}");
    assert!(
        control(answer(&asked.id, "allow", Vec::new()))
            .unwrap()
            .is_empty()
    );
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let root = path.parent().unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("decisions")).unwrap(),
        "allow\n"
    );
    let error = control(Control::Interrupt {
        including_subagents: false,
    })
    .unwrap_err();
    assert!(error.contains("no active run"), "{error}");

    // A person who takes the agent over still answers what it asks from here.
    let followup = submit(
        &host,
        &owner,
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "ASK_PERMISSION again".into(),
            idempotency_key: "second".into(),
        },
    )
    .unwrap();
    let asked = pending_requests(&host, agent);
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .claim_agent_interaction(agent, None)
        .unwrap();
    assert_eq!(pending_requests(&host, agent), asked);
    assert_eq!(status(&host, &owner, agent).unwrap().1.id, followup.run.id);
    control(answer(&asked[0].id, "deny", Vec::new())).unwrap();
    assert_eq!(settled(&host, followup.run.id).state, State::Succeeded);
    assert_eq!(
        std::fs::read_to_string(root.join("decisions")).unwrap(),
        "allow\ndeny\n"
    );
}

/// The person may have had it finish the work, which its owner would otherwise
/// start again.
#[test]
fn an_interrupted_runs_owner_is_told_that_a_person_took_the_agent_over() {
    use crate::agent_execution::TAKEN_OVER_AFTER_INTERRUPTION;
    if isolated("an_interrupted_runs_owner_is_told_that_a_person_took_the_agent_over").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let owner = Authority::default();
    let accepted = submit(&host, &owner, request.clone()).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let agent = accepted.agent.id;
    std::fs::write(path.parent().unwrap().join("exit-before-result"), "").unwrap();
    let cut_short = submit(
        &host,
        &owner,
        Submit {
            destination: Destination::Existing(agent),
            idempotency_key: "cut-short".into(),
            ..request
        },
    )
    .unwrap();
    let ended = settled(&host, cut_short.run.id);
    assert_eq!(ended.state, State::Interrupted, "{ended:?}");
    let reason = ended.result.diagnostic.unwrap_or_default();
    let said = |operation| match process(&host, owner.clone(), operation) {
        Ok(Reply::Status { run, .. }) => run.result.diagnostic.unwrap_or_default(),
        reply => panic!("{reply:?}"),
    };
    let reads = [Operation::Status(agent), Operation::Run(ended.id)];
    for read in reads.clone() {
        assert_eq!(said(read), reason);
    }

    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .claim_agent_interaction(agent, None)
        .unwrap();
    for read in reads {
        let said = said(read);
        assert!(said.starts_with(TAKEN_OVER_AFTER_INTERRUPTION), "{said}");
        assert!(said.ends_with(&reason), "{said}");
    }
}

#[test]
fn a_project_is_found_by_its_name() {
    if isolated("a_project_is_found_by_its_name").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let project = path.parent().unwrap().join("project");
    let read = |scope| match process(&host, Authority::default(), Operation::Directory(scope)) {
        Ok(Reply::Directory(directory)) => Ok(directory.scope),
        Ok(reply) => panic!("{reply:?}"),
        Err(error) => Err(error),
    };
    use crate::agent_execution::directory::Scope;
    assert_eq!(
        read(Scope::Project("service FIXTURE".into())).unwrap(),
        Scope::Project(project.clone())
    );
    let error = read(Scope::Project("elsewhere".into())).unwrap_err();
    assert!(
        error.contains("No open project is named elsewhere"),
        "{error}"
    );
    assert_eq!(
        read(Scope::Project(project.clone())).unwrap(),
        Scope::Project(project)
    );
}

#[test]
fn a_relaunched_parent_keeps_its_agents_and_a_rival_keeps_its_own() {
    use crate::agent_execution::{
        Lineage,
        directory::{Relation, Scope},
    };
    use crate::model::{LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession};
    if isolated("a_relaunched_parent_keeps_its_agents_and_a_rival_keeps_its_own").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    host.lock().unwrap().register_client(1);
    // Each shell runs until its marker file appears.
    let spawn =
        |id: TerminalId, recovery_origin: Option<TerminalId>, predecessor: Option<TerminalId>| {
            let marker = root.join(format!("exit-{id}"));
            let recipe = LaunchRecipe {
                unset_environment: Default::default(),
                program: "/bin/sh".into(),
                arguments: vec![
                    "-c".into(),
                    format!("while [ ! -e '{}' ]; do sleep 0.02; done", marker.display()),
                ],
                working_directory: root.join("project"),
                environment: Default::default(),
            };
            crate::host::state::spawn_terminal(
                &host,
                1,
                TerminalSession {
                    owned_codex_listener: None,
                    recovery_origin,
                    predecessor,
                    id,
                    launch: recipe.clone(),
                    transcript_path: None,
                    resume_hint: None,
                    continuity: TerminalContinuity::RelaunchAvailable {
                        recipe,
                        last_exit: None,
                    },
                },
                Default::default(),
            )
            .unwrap();
            registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .retained_agent_authority(id)
                .unwrap()
        };
    let exit = |id: TerminalId| {
        std::fs::write(root.join(format!("exit-{id}")), b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while host.lock().unwrap().any_live(&[id]) {
            assert!(Instant::now() < deadline, "the shell never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let list = |authority: &Authority| {
        let Reply::Listed(listed) = process(&host, authority.clone(), Operation::List).unwrap()
        else {
            panic!("list reply")
        };
        listed
            .into_iter()
            .map(|summary| summary.agent.id)
            .collect::<Vec<_>>()
    };

    let first = TerminalId::new();
    let first_authority = spawn(first, None, None);
    let mut rival_request = request.clone();
    rival_request.idempotency_key = "rival child".into();
    let mut child_request = request;
    child_request.idempotency_key = "child".into();
    let child = submit(&host, &first_authority, child_request).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);

    // A relaunch while the original still runs starts a lineage of its own.
    // This one was saved before predecessors were recorded, so it names only
    // its root.
    let rival = TerminalId::new();
    let rival_authority = spawn(rival, Some(first), None);
    assert!(list(&rival_authority).is_empty());
    assert!(status(&host, &rival_authority, child.agent.id).is_err());

    // Once it has exited, the next relaunch takes its agents over.
    exit(first);
    // The exited original can no longer act at all.
    assert!(process(&host, first_authority.clone(), Operation::List).is_err());
    let second = TerminalId::new();
    let second_authority = spawn(second, Some(first), Some(first));
    assert_eq!(list(&second_authority), vec![child.agent.id]);
    assert!(status(&host, &second_authority, child.agent.id).is_ok());

    let child_session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(child.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let child_authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(child_session)
        .unwrap();
    let Reply::Directory(directory) =
        process(&host, child_authority, Operation::Directory(Scope::All)).unwrap()
    else {
        panic!("directory reply")
    };
    let relation = |id: TerminalId| {
        directory
            .sessions
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| (entry.relation, entry.lineage))
    };
    assert_eq!(relation(second), Some((Relation::Parent, Lineage(first))));
    // The rival is a plain shell that owns nothing, so it is not listed.
    assert_eq!(relation(rival), None);

    // The rival's own lineage passes to its successor, though the chain's
    // root is the original.
    let rival_child = submit(&host, &rival_authority, rival_request).unwrap();
    assert_eq!(settled(&host, rival_child.run.id).state, State::Succeeded);
    exit(rival);
    let rival_next = TerminalId::new();
    let rival_next_authority = spawn(rival_next, Some(first), Some(rival));
    assert_eq!(list(&rival_next_authority), vec![rival_child.agent.id]);
    assert_eq!(list(&second_authority), vec![child.agent.id]);

    close(&host, &second_authority, child.agent.id).unwrap();
    close(&host, &rival_next_authority, rival_child.agent.id).unwrap();
    exit(second);
    exit(rival_next);
}

#[test]
fn full_mailbox_replies_are_retryable_without_reclassifying_invalid_requests() {
    use crate::{
        agent_execution::{
            AcceptanceError, Lineage,
            mailbox::{
                Inbox, MAX_PENDING, Message, Outgoing, Party, Receipt, State as Delivery, To,
            },
        },
        model::MessageId,
        terminal::ipc::{ClientRequest, ProtocolErrorCode, ServerResponse},
    };

    let directory = tempfile::tempdir().unwrap();
    let host = crate::host::service::test_host();
    host.lock()
        .unwrap()
        .install_model(Registry::at(&directory.path().join("mailbox.sqlite3")).unwrap());
    let store = registry(&host).unwrap();
    let recipient = Party {
        lineage: Some(Lineage(TerminalId::new())),
        session: None,
        title: Some("Busy recipient".into()),
        device: None,
    };
    let message = |from, to, created_ms| Message {
        id: MessageId::new(),
        from,
        to,
        reply_to: None,
        body: "Retain this fixture message".into(),
        wait_until_ms: None,
        state: Delivery::Pending,
        created_ms,
    };
    let incoming = message(recipient.clone(), Party::user(), 0);
    store.lock().unwrap().post_message(&incoming).unwrap();
    for at in 0..MAX_PENDING {
        store
            .lock()
            .unwrap()
            .post_message(&message(Party::user(), recipient.clone(), at as u64))
            .unwrap();
    }
    let query = Inbox {
        all: false,
        replies_to: None,
    };
    let pending = || {
        store
            .lock()
            .unwrap()
            .peek_messages(recipient.lineage, &query)
            .unwrap()
    };
    let before = pending();
    let outgoing = Outgoing {
        to: To::Sender(incoming.id.to_string()),
        body: "A reply must wait for an actual mailbox slot".into(),
        wait_ms: None,
    };
    // Synthetic User scope resolves normally in this temporary registry. This
    // fixture neither removes inherited authority nor proves a deployed caller.
    assert!(matches!(
        process_request(
            &host,
            Authority::default(),
            Operation::SendMessage(outgoing.clone())
        ),
        Err(AcceptanceError::MailboxFull(_))
    ));
    let invoke = |authority, outgoing| {
        crate::host::client::process_request(
            &host,
            1,
            ClientRequest::Agent {
                authority,
                operation: Operation::SendMessage(outgoing),
            },
        )
        .map(|(reply, _, _)| reply)
    };
    let refusal = invoke(Authority::default(), outgoing.clone()).unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::QueueFull);
    assert!(refusal.retryable);
    assert!(refusal.message.contains(&recipient.short().unwrap()));
    assert!(refusal.message.contains(&MAX_PENDING.to_string()));
    assert!(refusal.message.contains("once it has read them"));

    let mut empty = outgoing.clone();
    empty.body.clear();
    let mut unknown = outgoing.clone();
    unknown.to = To::Session(TerminalId::new().to_string());
    let mut foreign_reply = outgoing.clone();
    foreign_reply.to = To::Sender(MessageId::new().to_string());
    for (authority, outgoing) in [
        (Authority::default(), empty),
        (Authority::default(), unknown),
        (Authority::default(), foreign_reply),
        // A fresh unregistered fixture token must not disclose queue capacity.
        (
            Authority::session(uuid::Uuid::new_v4().to_string()),
            outgoing.clone(),
        ),
    ] {
        let refusal = invoke(authority, outgoing).unwrap_err();
        assert_eq!(refusal.code, ProtocolErrorCode::InvalidRequest);
        assert!(!refusal.retryable);
    }
    assert_eq!(pending(), before, "no refusal inserts or consumes mail");
    assert_eq!(
        store.lock().unwrap().message(incoming.id).unwrap(),
        Some(incoming.clone())
    );
    // Only an exact recipient receipt frees a slot. The service has no courier
    // or provider here; explicit resubmission must durably fill just that slot.
    store
        .lock()
        .unwrap()
        .acknowledge_messages(
            recipient.lineage,
            None,
            &Receipt {
                ids: vec![before[0].id],
            },
            now(),
        )
        .unwrap();
    let ServerResponse::Agent(Reply::Sent(sent)) =
        invoke(Authority::default(), outgoing.clone()).unwrap()
    else {
        panic!("one exact read must permit one explicit reply");
    };
    assert_eq!(sent.message.reply_to, Some(incoming.id));
    let after = pending();
    assert_eq!(after.len(), MAX_PENDING);
    assert!(after.contains(&sent.message));
    assert!(before[1..].iter().all(|message| after.contains(message)));
    let refusal = invoke(Authority::default(), outgoing.clone()).unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::QueueFull);
    assert!(refusal.retryable);
    assert_eq!(pending(), after);

    host.services().set_execution_registry(None);
    let refusal = invoke(Authority::default(), outgoing).unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::InvalidRequest);
    assert!(!refusal.retryable);
}

#[test]
fn a_linked_computers_session_owns_the_agents_it_starts_on_the_device() {
    use crate::device_trust::{LinkKey, Request};
    use crate::host::device_trust;

    if isolated("a_linked_computers_session_owns_the_agents_it_starts_on_the_device").is_some() {
        return;
    }
    let (host, request, registry_path) = fixture();
    let path_of_project = registry_path.with_file_name("project");
    // A live session here: an agent the person started, with Full approvals.
    let mut full = request.clone();
    let Destination::New(spec) = &mut full.destination else {
        unreachable!()
    };
    spec.permission_mode = Some("bypassPermissions".into());
    let accepted = submit(&host, &Authority::default(), full).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let registry = registry(&host).unwrap();
    let session = registry
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let local = registry
        .lock()
        .unwrap()
        .retained_agent_authority(session)
        .unwrap();

    // This daemon stands for both computers: its store holds the link to
    // the device and the device's record of this computer.
    let trust = registry_path.with_file_name("device-trust.json");
    let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
    device_trust::process_at(
        &trust,
        Request::SaveLink {
            device: "devx".into(),
            peer,
            key: key.clone(),
            agents_allowed: true,
        },
    )
    .unwrap();
    device_trust::process_at(
        &trust,
        Request::RegisterPeer {
            peer,
            label: "laptop".into(),
            key,
        },
    )
    .unwrap();
    let client = 41;
    let nonce = device_trust::challenge(&host, client).unwrap();
    let (signed, claim, proof) =
        device_trust::sign_at(&trust, &host, &local, "devx", &nonce).unwrap();
    assert_eq!(signed, peer);
    let remote =
        device_trust::authenticate_at(&trust, &host, client, peer, &claim, &proof).unwrap();
    let lineage = claim.lineage;
    // On the device the session keeps the ceiling it has here, so the agents
    // it starts there get no more than it could give them here.
    let ceiling = caller_ceiling(&host, &local).unwrap();
    assert!(ceiling.as_ref().unwrap().may_approve());
    assert_eq!(caller_ceiling(&host, &remote).unwrap(), ceiling);

    // Its proof holds the connection to a session's scope, whether or not it
    // goes on to authenticate: what is the person's alone is refused, and so
    // is every authority but the capability the proof issued.
    use crate::terminal_ipc::{ClientRequest, ProtocolErrorCode, ServerResponse};
    let delivery = host.lock().unwrap().register_client(client);
    let dispatch = |request| crate::host::client::process_request(&host, client, request);
    for refused in [
        ClientRequest::DeviceTrust {
            request: Request::Links,
        },
        ClientRequest::Agent {
            authority: Authority::default(),
            operation: Operation::List,
        },
        ClientRequest::Agent {
            authority: local.clone(),
            operation: Operation::List,
        },
    ] {
        let error = dispatch(refused).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied, "{error:?}");
    }
    let (listed, ..) = dispatch(ClientRequest::Agent {
        authority: remote.clone(),
        operation: Operation::List,
    })
    .unwrap();
    assert!(
        matches!(listed, ServerResponse::Agent(Reply::Listed(ref agents)) if agents.is_empty()),
        "{listed:?}"
    );

    let mut linked = request;
    linked.idempotency_key = "linked".into();
    let child = submit(&host, &remote, linked).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .agent(child.agent.id)
            .unwrap()
            .origin,
        Origin::Child {
            parent: crate::device_trust::peer_lineage(peer, lineage)
        }
    );
    let requests = |authority: &Authority| {
        process(
            &host,
            authority.clone(),
            Operation::Requests(child.agent.id),
        )
    };
    assert!(requests(&remote).is_ok());
    // The session's own capability here doesn't own it, nor does the person
    // at the device. Both may still act on any agent on their computer.
    assert!(requests(&local).is_ok());
    assert!(requests(&Authority::default()).is_ok());
    // The linked session may not, whatever its approvals: it reaches no other
    // session here, nor closes one or the channel it is in.
    let control = Operation::Control {
        agent: accepted.agent.id,
        command: Control::Interrupt {
            including_subagents: false,
        },
    };
    for operation in [
        Operation::Status(accepted.agent.id),
        Operation::Requests(accepted.agent.id),
        Operation::Close(accepted.agent.id),
        control,
    ] {
        let error = process(&host, remote.clone(), operation).unwrap_err();
        assert!(
            error.contains("does not own") && !error.contains("approvals"),
            "{error}"
        );
    }
    let HostedSession::Chat(other) = registry
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
    else {
        unreachable!()
    };
    for refused in closing_requests(&other, &path_of_project) {
        let error = dispatch(refused).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied, "{error:?}");
    }

    // A person stops sessions here using the device. This computer no longer
    // vouches for the session, so the open connection cannot prove itself
    // again, and once its capability lapses the device refuses it everything
    // and closes it.
    device_trust::process_at(
        &trust,
        Request::SetAgentsAllowed {
            device: "devx".into(),
            allowed: false,
        },
    )
    .unwrap();
    let nonce = device_trust::challenge(&host, client).unwrap();
    let error = device_trust::sign_at(&trust, &host, &local, "devx", &nonce).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    // Unlinking here deletes the key, so no renewal can be signed even when
    // the device cannot be reached to forget this computer.
    device_trust::process_at(
        &trust,
        Request::RemoveLink {
            device: "devx".into(),
        },
    )
    .unwrap();
    let error = device_trust::sign_at(&trust, &host, &local, "devx", &nonce).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert_eq!(error.message, crate::device_trust::unlinked("devx"));
    host.lock().unwrap().peers.lapse_now(client);
    for refused in [
        ClientRequest::Agent {
            authority: remote.clone(),
            operation: Operation::List,
        },
        ClientRequest::List,
        ClientRequest::PeerChallenge,
    ] {
        let error = dispatch(refused).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied, "{error:?}");
    }
    let error = requests(&remote).unwrap_err();
    assert!(error.contains("capability has ended"), "{error}");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !delivery.is_closed() {
        assert!(
            std::time::Instant::now() < deadline,
            "the device must close the lapsed connection"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    host.lock().unwrap().peers.disconnect(client);
    let error = requests(&remote).unwrap_err();
    assert!(error.contains("capability has ended"), "{error}");
}

#[test]
fn a_linked_computers_session_reads_only_its_own_mail() {
    use crate::{
        agent_execution::{
            Lineage,
            mailbox::{Inbox, Message, Party, State as Delivery},
        },
        model::MessageId,
    };

    if isolated("a_linked_computers_session_reads_only_its_own_mail").is_some() {
        return;
    }
    let (host, _, _) = fixture();
    let registry = registry(&host).unwrap();
    let peer = Lineage(TerminalId::new());
    let message = |to: Party, body: &str| Message {
        id: MessageId::new(),
        from: Party {
            lineage: Some(Lineage(TerminalId::new())),
            session: None,
            title: None,
            device: None,
        },
        to,
        reply_to: None,
        body: body.into(),
        wait_until_ms: None,
        state: Delivery::Pending,
        created_ms: now(),
    };
    let personal = message(Party::user(), "For the person at this device");
    let linked = message(
        Party {
            lineage: Some(peer),
            session: None,
            title: None,
            device: None,
        },
        "For the linked session",
    );
    {
        let mut registry = registry.lock().unwrap();
        registry.post_message(&personal).unwrap();
        registry.post_message(&linked).unwrap();
    }
    let token = host.lock().unwrap().peers.issue(
        1,
        uuid::Uuid::new_v4(),
        peer,
        crate::agent_execution::permission::Ceiling::unknown(),
    );
    let Reply::Inbox(read) = process(
        &host,
        Authority::session(token),
        Operation::PeekInbox(Inbox {
            all: false,
            replies_to: None,
        }),
    )
    .unwrap() else {
        panic!("inbox reply");
    };
    assert_eq!(
        read.iter().map(|message| message.id).collect::<Vec<_>>(),
        vec![linked.id]
    );
}

#[test]
fn disconnected_blocked_inbox_poll_keeps_mail_pending() {
    use crate::{
        agent_execution::{
            Lineage,
            mailbox::{Inbox, Message, Party, Receipt, State as Delivery},
        },
        model::MessageId,
        terminal_ipc::{read_frame, write_frame},
    };
    use std::{os::unix::net::UnixStream, sync::mpsc};

    if isolated("disconnected_blocked_inbox_poll_keeps_mail_pending").is_some() {
        return;
    }
    let (host, _, _) = fixture();
    let registry = registry(&host).unwrap();
    let message = Message {
        id: MessageId::new(),
        from: Party {
            lineage: Some(Lineage(TerminalId::new())),
            session: None,
            title: None,
            device: None,
        },
        to: Party::user(),
        reply_to: None,
        body: "Do not lose this delayed reply".into(),
        wait_until_ms: None,
        state: Delivery::Pending,
        created_ms: now(),
    };
    let mut blocked = registry.lock().unwrap();
    blocked.post_message(&message).unwrap();
    let (mut client, mut server) = UnixStream::pair().unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let server_host = Arc::clone(&host);
    let handler = std::thread::spawn(move || {
        let operation: Operation = read_frame(&mut server).unwrap().unwrap();
        started_tx.send(()).unwrap();
        // The registry lock above delays processing until after the polling
        // client disconnects, as a slow daemon request would.
        let reply = process(&server_host, Authority::default(), operation).unwrap();
        assert!(write_frame(&mut server, &reply).is_err());
    });
    let query = Inbox {
        all: false,
        replies_to: None,
    };
    write_frame(&mut client, &Operation::PeekInbox(query.clone())).unwrap();
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(client);
    drop(blocked);
    handler.join().unwrap();
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .message(message.id)
            .unwrap()
            .unwrap()
            .state,
        Delivery::Pending
    );
    let Reply::Inbox(retried) =
        process(&host, Authority::default(), Operation::PeekInbox(query)).unwrap()
    else {
        panic!("inbox reply");
    };
    assert_eq!(retried, vec![message.clone()]);
    assert_eq!(
        process(
            &host,
            Authority::default(),
            Operation::AcknowledgeInbox(Receipt {
                ids: vec![message.id]
            })
        )
        .unwrap(),
        Reply::InboxAcknowledged
    );
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .message(message.id)
            .unwrap()
            .unwrap()
            .state,
        Delivery::Read
    );
}

#[test]
fn queued_mail_wakes_when_parent_settles_with_a_running_background_child() {
    use crate::agent_execution::mailbox::{Outgoing, State as Delivery, To};
    if isolated("queued_mail_wakes_when_parent_settles_with_a_running_background_child").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    struct Release(std::path::PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, "release");
        }
    }
    let release = Release(root.join("courier-release"));
    request.prompt = "COURIER_BACKGROUND".into();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let (session, handle) = loop {
        let session = registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .session;
        if let Some(HostedSession::Chat(session)) = session
            && let Some(handle) = host
                .lock()
                .unwrap()
                .chats
                .get(&session.id)
                .map(|record| record.handle())
            && root.join("courier-busy").exists()
            && handle.background_subagents().len() == 1
        {
            assert!(!handle.is_idle());
            break (session.id, handle);
        }
        assert!(
            Instant::now() < deadline,
            "fixture never reached its gated busy parent"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let Reply::Sent(sent) = process(
        &host,
        Authority::default(),
        Operation::SendMessage(Outgoing {
            to: To::Session(session.to_string()),
            body: "Exact courier delivery after parent result".into(),
            wait_ms: None,
        }),
    )
    .unwrap() else {
        panic!("sent receipt");
    };
    let stored = || {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .message(sent.message.id)
            .unwrap()
            .unwrap()
    };
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wait_for_scan(0); // Completes before result; never wakes the courier.
    // The busy agent takes the message as a run that waits, unsent, for the
    // parent's turn to end.
    assert_eq!(stored().state, Delivery::Delivered);
    assert_eq!(
        std::fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert_eq!(handle.activity(), crate::agent::ActivityState::Working);
    std::fs::write(&release.0, "release").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let snapshot = handle.snapshot(None).unwrap();
        let deliveries = snapshot
            .items
            .iter()
            .filter(|item| {
                matches!(&item.content,
            chat::ItemContent::Delivery { body, .. } if body == &sent.message.body)
            })
            .count();
        let provider_prompts = std::fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count();
        if deliveries == 1 && provider_prompts == 2 && handle.is_idle() {
            assert_eq!(snapshot.activity(), crate::agent::ActivityState::Working);
            assert_eq!(
                snapshot
                    .subagents
                    .iter()
                    .filter(|child| child.status == chat::ToolStatus::Running)
                    .count(),
                1
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "eligible mail missed its parent-ready wake: {} visible deliveries",
            deliveries
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let delivered = stored();
    assert_eq!(delivered.state, Delivery::Delivered);
    assert_eq!(delivered.to.session, Some(session));
    assert_eq!(delivered.to.lineage, sent.message.to.lineage);
    courier.wake_and_wait_for_scan();
    assert_eq!(stored(), delivered);
    assert_eq!(
        std::fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        2,
        "one original prompt and one courier prompt, including after another scan"
    );
    drop(courier);
    close(&host, &Authority::default(), accepted.agent.id).unwrap();
}

/// An automation that answers permission prompts quotes the requests it
/// answers, so its sessions list only when the person asks for every one.
#[test]
fn a_prompt_answering_automations_sessions_list_only_when_everything_is_asked_for() {
    use crate::agent_execution::directory::Scope;
    if isolated("a_prompt_answering_automations_sessions_list_only_when_everything_is_asked_for")
        .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let project = path.parent().unwrap().join("project");
    let Destination::New(spec) = request.destination.clone() else {
        unreachable!()
    };
    let user = submit(&host, &Authority::default(), request.clone()).unwrap();
    settled(&host, user.run.id);
    let automation = crate::host::automations::service::create(
        &host,
        crate::automations::Definition {
            name: "Prompt answering fixture".into(),
            prompt: request.prompt.clone(),
            agent: spec,
            when: crate::automations::When::Schedule(crate::automations::Schedule {
                pattern: crate::automations::SchedulePattern::Daily { hour: 3, minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            bot: Default::default(),
            visibility: None,
            session_mode: crate::automations::SessionMode::Reuse,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        },
    )
    .unwrap();
    let accepted = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: uuid::Uuid::new_v4(),
            },
            None,
            true,
            None,
            now(),
        )
        .unwrap()
        .accepted
        .unwrap();
    dispatch_accepted(&host, accepted.clone()).unwrap();
    settled(&host, accepted.run.id);
    let session = |agent| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(agent)
            .unwrap()
            .session
            .unwrap()
            .id()
    };
    let (ordinary, answering) = (session(user.agent.id), session(accepted.agent.id));
    let listed = |scope| {
        let Reply::SessionsWithPlacement(listing) = process(
            &host,
            Authority::default(),
            Operation::SessionsWithPlacement(scope),
        )
        .unwrap() else {
            panic!("sessions reply");
        };
        let listed = listing
            .context
            .sessions
            .sessions
            .iter()
            .map(|member| member.session.id)
            .collect::<Vec<_>>();
        assert!(
            listing
                .placement
                .keys()
                .all(|session| listed.contains(session))
        );
        listed
    };
    assert!(
        listed(Scope::Project(project.clone())).contains(&answering),
        "a scheduled automation's session lists in its project"
    );
    // Only Codex may answer prompts, so the fixture's run becomes a prompt
    // answerer's in its stored definition rather than through validation.
    {
        let registry = registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        let mut answering = registry.automation(automation.id).unwrap();
        answering.definition.when = crate::automations::When::PermissionPrompt {
            scope: crate::automations::PromptScope::Project,
        };
        registry
            .fixture_connection()
            .execute(
                "UPDATE automations SET record=?2 WHERE id=?1",
                rusqlite::params![
                    automation.id.to_string(),
                    serde_json::to_string(&answering).unwrap()
                ],
            )
            .unwrap();
    }
    for scope in [
        Scope::Containing(project.clone()),
        Scope::Project(project.clone()),
    ] {
        let listed = listed(scope);
        assert!(listed.contains(&ordinary));
        assert!(!listed.contains(&answering));
    }
    let everything = listed(Scope::All);
    assert!(everything.contains(&ordinary));
    assert!(everything.contains(&answering));
    // The named listing says how many it left out, and lists them on request.
    use crate::agent_execution::directory::{Listed, Listing};
    let named = |listed, answerers| {
        let reply =
            super::session_listing(&host, &Authority::default(), listed, answerers).unwrap();
        let sessions = match reply.listing {
            Listing::Sessions(listing) => listing.context.sessions.sessions,
            Listing::Members(members) => members.sessions,
        };
        (
            sessions
                .iter()
                .map(|member| member.session.id)
                .collect::<Vec<_>>(),
            reply.answerers_left_out,
        )
    };
    let (sessions, left_out) = named(Listed::Scope(Scope::Project(project.clone())), false);
    assert!(sessions.contains(&ordinary) && !sessions.contains(&answering));
    assert_eq!(left_out, 1);
    let (sessions, left_out) = named(Listed::Scope(Scope::Project(project.clone())), true);
    assert!(sessions.contains(&ordinary) && sessions.contains(&answering));
    assert_eq!(left_out, 0);
    let channel = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .channel()
        .expect("an automation's agent runs in its channel");
    let Reply::Members(members) = process(
        &host,
        Authority::default(),
        Operation::Members(Some(channel)),
    )
    .unwrap() else {
        panic!("members reply");
    };
    assert!(
        !members
            .sessions
            .iter()
            .any(|member| member.session.id == answering),
        "a channel listing leaves it out"
    );
    let (sessions, left_out) = named(Listed::Channel(Some(channel)), false);
    assert!(!sessions.contains(&answering));
    assert_eq!(left_out, 1);
    let (sessions, left_out) = named(Listed::Channel(Some(channel)), true);
    assert!(sessions.contains(&answering));
    assert_eq!(left_out, 0);
    close(&host, &Authority::default(), user.agent.id).unwrap();
}

#[test]
fn a_limit_on_some_of_an_account_s_models_lets_a_follow_up_try_another() {
    let limit = crate::agent_execution::directory::UsageLimit {
        summary: "weekly limit reached".into(),
        reset: None,
        resets_at: Some(1_798_200_000),
    };
    let holds = |provider| follow_up_limit(provider, limit.clone()).resets_at.is_some();
    assert!(holds(Provider::Claude));
    assert!(holds(Provider::Codex));
    assert!(!holds(Provider::Antigravity));
}

#[test]
fn a_usage_limited_session_lists_its_limit_and_holds_its_messages() {
    use crate::agent_execution::mailbox::{Outgoing, State as Delivery, To};
    if isolated("a_usage_limited_session_lists_its_limit_and_holds_its_messages").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    request.prompt = "USAGE_LIMIT".into();
    let accepted = {
        let courier = super::mailbox::Courier::start(&host).unwrap();
        let accepted = submit(&host, &Authority::default(), request).unwrap();
        // The run waits for its account's reset, until its owner ends it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_run_is_held(accepted.run.id)
            .unwrap()
        {
            assert!(Instant::now() < deadline, "the limit holds the run");
            std::thread::sleep(Duration::from_millis(10));
        }
        process(
            &host,
            Authority::default(),
            Operation::Control {
                agent: accepted.agent.id,
                command: Control::Interrupt {
                    including_subagents: false,
                },
            },
        )
        .unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Cancelled);
        // What waited for the run is over as well.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            courier.wake_and_wait_for_scan();
            let waits = registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .limit_waits()
                .unwrap();
            if waits.is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "the wait ends with its run");
            std::thread::sleep(Duration::from_millis(10));
        }
        accepted
    };
    let session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let Reply::Sessions(listing) = process(
        &host,
        Authority::default(),
        Operation::Sessions(crate::agent_execution::directory::Scope::All),
    )
    .unwrap() else {
        panic!("sessions reply");
    };
    let member = listing
        .sessions
        .iter()
        .find(|member| member.session.id == session)
        .expect("the limited session is listed");
    let limit = member.limit.as_ref().expect("its limit is reported");
    assert_eq!(limit.summary, "Claude weekly limit reached");
    assert_eq!(
        limit.reset.as_deref(),
        Some("Nov 8, 8am (America/Vancouver)")
    );
    // The fixture has no usage reading to date the reset by.
    assert_eq!(limit.resets_at, None);
    assert_eq!(member.state_label(), Some("limited"));
    // A phone's listing, which reads no accounts, tells a limit from a failure too.
    let Reply::Context(context) = process(
        &host,
        Authority::default(),
        Operation::Context {
            scope: crate::agent_execution::directory::Scope::All,
            standing: false,
        },
    )
    .unwrap() else {
        panic!("context reply");
    };
    let plain = context
        .sessions
        .sessions
        .iter()
        .find(|member| member.session.id == session)
        .expect("the limited session is listed");
    assert_eq!(plain.limit.as_ref(), Some(limit));
    assert_eq!(plain.account, None);
    // The read older CLIs make keeps its layout and reports no limit.
    let Reply::Directory(directory) = process(
        &host,
        Authority::default(),
        Operation::Directory(crate::agent_execution::directory::Scope::All),
    )
    .unwrap() else {
        panic!("directory reply");
    };
    assert!(directory.sessions.iter().any(|entry| entry.id == session));

    let Reply::Delivered(delivery) = process(
        &host,
        Authority::default(),
        Operation::Send(Outgoing {
            to: To::Session(session.to_string()),
            body: "Can you look at this?".into(),
            wait_ms: Some(60_000),
        }),
    )
    .unwrap() else {
        panic!("delivery reply");
    };
    let recipient = delivery
        .recipient
        .as_ref()
        .expect("the recipient is reported");
    assert_eq!(recipient.session.id, session);
    assert_eq!(recipient.limit.as_ref(), Some(limit));
    assert_eq!(
        delivery.sent.message.wait_until_ms, None,
        "no reply can come before the limit resets, so none is held for the asker"
    );
    // A surface showing the conversation, hidden as most are, hears of its
    // limit from the courier without reading the transcript.
    let subscriber = 9_001;
    let queue = {
        let mut state = host.lock().unwrap();
        let queue = state.register_client(subscriber);
        state
            .chats
            .get_mut(&session)
            .unwrap()
            .stream()
            .subscribers
            .insert(subscriber, false);
        queue
    };
    let (limits, heard) = std::sync::mpsc::channel();
    let reader = {
        let queue = queue.clone();
        std::thread::spawn(move || {
            while let Some(outbound) = queue.pop() {
                if let crate::terminal_ipc::ServerMessage::ChatLimit { chat_id, limit } =
                    outbound.into_message()
                {
                    limits.send((chat_id, limit)).unwrap();
                }
            }
        })
    };
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wake_and_wait_for_scan();
    assert_eq!(
        heard.recv_timeout(Duration::from_secs(5)).unwrap(),
        (session, Some(limit.clone())),
        "the subscriber is told of the limit"
    );
    courier.wake_and_wait_for_scan();
    assert!(
        heard.recv_timeout(Duration::from_millis(200)).is_err(),
        "a limit it was told of is not repeated"
    );
    let stored = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .message(delivery.sent.message.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.state,
        Delivery::Pending,
        "the limit holds the message"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1,
        "the limited provider received no courier prompt"
    );

    // A limit of unknown end is no reason to refuse a follow-up run, which
    // is what shows whether it still holds. While that run works, the
    // provider's last error is not its fate: the session is not limited, and
    // the subscriber hears so. The run succeeds, so the limit stays lifted
    // and the held message is delivered.
    let follow_up = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "carry on HOLD_CLEANUP_BUSY".into(),
            idempotency_key: "after-the-limit".into(),
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root.join("cleanup-busy").exists() {
        assert!(Instant::now() < deadline, "the follow-up turn starts");
        std::thread::sleep(Duration::from_millis(10));
    }
    let Reply::Sessions(listing) = process(
        &host,
        Authority::default(),
        Operation::Sessions(crate::agent_execution::directory::Scope::All),
    )
    .unwrap() else {
        panic!("sessions reply");
    };
    let working = listing
        .sessions
        .iter()
        .find(|member| member.session.id == session)
        .expect("the working session is listed");
    assert_eq!(working.limit, None, "a working session is not limited");
    courier.wake_and_wait_for_scan();
    assert_eq!(
        heard.recv_timeout(Duration::from_secs(5)).unwrap(),
        (session, None),
        "the subscriber hears the limit lifted while the turn works"
    );
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    assert_eq!(settled(&host, follow_up.run.id).state, State::Succeeded);
    courier.wake_and_wait_for_scan();
    assert!(
        heard.try_recv().is_err(),
        "a lifted limit that stays lifted is not told again"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .message(delivery.sent.message.id)
        .unwrap()
        .unwrap()
        .state
        == Delivery::Pending
    {
        assert!(
            Instant::now() < deadline,
            "the held message is delivered once the limit lifts"
        );
        courier.wake_and_wait_for_scan();
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(courier);
    queue.close_after_drain();
    reader.join().unwrap();
    close(&host, &Authority::default(), accepted.agent.id).unwrap();
}

#[test]
fn sessions_message_their_parent_peers_and_the_user_and_replies_find_their_askers() {
    use crate::agent_execution::{
        Lineage,
        mailbox::{Inbox, Message, Outgoing, Reach, Sent, State as Delivery, To, short},
    };
    if isolated("sessions_message_their_parent_peers_and_the_user_and_replies_find_their_askers")
        .is_some()
    {
        return;
    }
    let (host, request, _) = fixture();
    let courier = mailbox::Courier::start(&host).unwrap();
    let session_of = |agent: AgentId| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(agent)
            .unwrap()
            .session
            .unwrap()
            .id()
    };
    let authority_of = |session: TerminalId| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(session)
            .unwrap()
    };
    let parent = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let parent_session = session_of(parent.agent.id);
    let parent_authority = authority_of(parent_session);
    let mut child_request = request;
    child_request.idempotency_key = "child".into();
    let child = submit(&host, &parent_authority, child_request).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let child_session = session_of(child.agent.id);
    let child_authority = authority_of(child_session);

    let send = |authority: &Authority, to: To, body: &str, wait_ms: Option<u64>| match process(
        &host,
        authority.clone(),
        Operation::SendMessage(Outgoing {
            to,
            body: body.into(),
            wait_ms,
        }),
    )? {
        Reply::Sent(sent) => Ok::<Sent, String>(sent),
        reply => panic!("unexpected reply {reply:?}"),
    };
    let read = |authority: &Authority, replies_to| {
        let Reply::Inbox(messages) = process(
            &host,
            authority.clone(),
            Operation::Inbox(Inbox {
                all: false,
                replies_to,
            }),
        )
        .unwrap() else {
            panic!("inbox reply")
        };
        messages
    };
    let stored = |message: &Message| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .message(message.id)
            .unwrap()
            .unwrap()
    };
    let delivered = |message: &Message| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let current = stored(message);
            if current.state == Delivery::Delivered {
                return current;
            }
            assert!(Instant::now() < deadline, "never delivered: {current:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let transcript = |session: TerminalId, expected_sender: &str, expected_body: &str| {
        let handle = host.lock().unwrap().chats[&session].handle();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = handle.snapshot(None).unwrap();
            // The mailbox records its at-most-once delivery claim before
            // enqueueing the actor command. Its old idle snapshot can still
            // be visible then; wait for this exact delivery as well as idle.
            let visible = snapshot.items.iter().any(|item| {
                item.role == chat::Role::User
                    && matches!(&item.content, chat::ItemContent::Delivery {
                        kind: chat::DeliveryKind::Message,
                        sender,
                        body,
                        ..
                    } if sender == expected_sender && body == expected_body)
            });
            if visible && !snapshot.busy && snapshot.ready {
                return snapshot.items;
            }
            assert!(
                Instant::now() < deadline,
                "delivery never became visible in a settled conversation"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    // A child reaches the session that started it, which sees who wrote.
    let sent = send(&child_authority, To::Parent, "Tests pass on my side", None).unwrap();
    assert_eq!(sent.reach, Reach::Conversation);
    assert_eq!(sent.message.to.lineage, Some(Lineage(parent_session)));
    assert_eq!(sent.message.from.session, Some(child_session));
    // A delegated agent without a title of its own goes by its channel's.
    assert!(sent.message.from.title.is_some());
    assert_eq!(delivered(&sent.message).to.session, Some(parent_session));
    let shown = transcript(parent_session, &short(child_session), &sent.message.body)
        .into_iter()
        .find_map(|item| match item.content.clone() {
            chat::ItemContent::Delivery {
                kind: chat::DeliveryKind::Message,
                sender,
                body,
                ..
            } => Some((item.role, sender, body)),
            _ => None,
        });
    assert_eq!(
        shown,
        Some((
            chat::Role::User,
            short(child_session),
            "Tests pass on my side".to_owned()
        ))
    );

    // The parent answers by the message's short ID; the reply finds the child.
    let reply = send(
        &parent_authority,
        To::Sender(short(sent.message.id)),
        "Thanks; merge it",
        None,
    )
    .unwrap();
    assert_eq!(reply.message.reply_to, Some(sent.message.id));
    assert_eq!(reply.message.to.lineage, Some(Lineage(child_session)));
    delivered(&reply.message);
    // Only the recipient may answer a message.
    assert!(
        send(
            &parent_authority,
            To::Sender(short(reply.message.id)),
            "x",
            None
        )
        .is_err()
    );

    // A user-started agent's parent is the user, who reads it from the CLI.
    let to_user = send(&parent_authority, To::Parent, "Done", None).unwrap();
    assert_eq!(to_user.message.to.lineage, None);
    assert_eq!(to_user.reach, Reach::Inbox);
    let inbox = read(&Authority::default(), None);
    assert_eq!(
        inbox.iter().map(|m| m.id).collect::<Vec<_>>(),
        [to_user.message.id]
    );
    assert_eq!(inbox[0].state, Delivery::Read);
    assert!(read(&Authority::default(), None).is_empty());

    // The user names a session by a prefix of its ID, its lineage or its agent.
    let by_agent = send(
        &Authority::default(),
        To::Session(child.agent.id.to_string()[..8].to_owned()),
        "Status?",
        None,
    )
    .unwrap();
    assert_eq!(by_agent.message.to.lineage, Some(Lineage(child_session)));
    assert_eq!(by_agent.message.from.lineage, None);
    delivered(&by_agent.message);
    for refused in [
        send(
            &parent_authority,
            To::Session(parent_session.to_string()),
            "me",
            None,
        ),
        send(
            &Authority::default(),
            To::Session("abc".into()),
            "short",
            None,
        ),
        send(
            &Authority::default(),
            To::Session("ffffffff-none".into()),
            "nobody",
            None,
        ),
        send(&Authority::default(), To::Parent, "orphan", None),
    ] {
        assert!(refused.is_err(), "{refused:?}");
    }

    // The reply command requests immediate delivery. An active ask still
    // gets first access to its answer.
    let question = send(&child_authority, To::Parent, "Which branch?", Some(60_000)).unwrap();
    delivered(&question.message);
    let Reply::Handed(answer) = process(
        &host,
        parent_authority.clone(),
        Operation::Deliver(Outgoing {
            to: To::Sender(question.message.id.to_string()),
            body: "main".into(),
            wait_ms: None,
        }),
    )
    .unwrap() else {
        panic!("expected a handed receipt");
    };
    let answer = answer.delivery.sent.message;
    courier.wake_and_wait_for_scan();
    assert_eq!(stored(&answer).state, Delivery::Pending);
    assert!(read(&parent_authority, Some(question.message.id)).is_empty());
    let answers = read(&child_authority, Some(question.message.id));
    assert_eq!(
        answers.iter().map(|m| m.id).collect::<Vec<_>>(),
        [answer.id]
    );
    assert_eq!(stored(&answer).state, Delivery::Read);

    close(&host, &parent_authority, child.agent.id).unwrap();
    close(&host, &Authority::default(), parent.agent.id).unwrap();
}

#[test]
fn mailbox_names_prefer_the_callers_open_agent_and_refuse_an_unowned_tie() {
    use crate::agent_execution::{
        Lineage,
        mailbox::{Outgoing, Reach, To},
    };
    if isolated("mailbox_names_prefer_the_callers_open_agent_and_refuse_an_unowned_tie").is_some() {
        return;
    }
    let (host, mut request, _) = fixture();
    let user = Authority::default();
    let start = |owner: &Authority, request: Submit| {
        let accepted = submit(&host, owner, request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        let registry = registry(&host).unwrap();
        let store = registry.lock().unwrap();
        let agent = store.agent(accepted.agent.id).unwrap();
        let session = agent.session.unwrap().id();
        (
            agent.id,
            session,
            store.retained_agent_authority(session).unwrap(),
        )
    };
    // Two characters are enough for an exact name.
    request.name = Some("qa".into());
    let (parent, parent_session, parent_authority) = start(&user, request.clone());
    request.idempotency_key = "child".into();
    let (child, child_session, child_authority) = start(&parent_authority, request);

    let send = |authority: &Authority, handle: &str| {
        process(
            &host,
            authority.clone(),
            Operation::Send(Outgoing {
                to: To::Session(handle.into()),
                body: "Check the result".into(),
                wait_ms: None,
            }),
        )
    };
    for (sender, session) in [(&user, parent_session), (&parent_authority, child_session)] {
        let Reply::Delivered(delivery) = send(sender, " QA ").unwrap() else {
            panic!("expected a delivery");
        };
        assert_eq!(delivery.sent.reach, Reach::Conversation);
        let store = registry(&host).unwrap();
        let message = store
            .lock()
            .unwrap()
            .message(delivery.sent.message.id)
            .unwrap()
            .unwrap();
        assert_eq!(message.to.lineage, Some(Lineage(session)));
        assert_eq!(message.body, "Check the result");
    }

    let error = send(&child_authority, "qa").unwrap_err();
    assert!(error.contains("ambiguous"), "{error}");
    for id in [parent, child] {
        assert!(error.contains(&id.to_string()), "{error}");
    }
    let Reply::Delivered(delivery) = send(&child_authority, &parent.to_string()).unwrap() else {
        panic!("expected a delivery by the listed ID");
    };
    assert_eq!(
        delivery.sent.message.to.lineage,
        Some(Lineage(parent_session))
    );

    close(&host, &parent_authority, child).unwrap();
    close(&host, &user, parent).unwrap();
}

#[test]
fn an_agents_connection_changes_only_the_terminals_its_lineage_controls() {
    use crate::{
        agent_execution::Lineage,
        host::client::process_request,
        model::{LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession},
        terminal_ipc::{ProtocolErrorCode, TerminalSpawnOptions},
    };
    if isolated("an_agents_connection_changes_only_the_terminals_its_lineage_controls").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap().to_owned();
    let shell = |id: TerminalId| {
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "cat".into()],
            working_directory: root.join("project"),
            environment: Default::default(),
        };
        TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id,
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        }
    };
    const USER: u64 = 1;
    const AGENT: u64 = 2;
    const PEER: u64 = 3;
    for client in [USER, AGENT, PEER] {
        host.lock().unwrap().register_client(client);
    }
    let request_as = |client: u64, request: ClientRequest| {
        process_request(&host, client, request).map(|(response, _, _)| response)
    };
    let spawn_as = |client: u64, session: TerminalSession| {
        request_as(
            client,
            ClientRequest::Spawn {
                session,
                options: TerminalSpawnOptions::default(),
            },
        )
    };
    let attach = |client: u64, terminal_id: TerminalId| {
        request_as(
            client,
            ClientRequest::Attach {
                terminal_id,
                after_generation: 0,
                after_event_sequence: 0,
            },
        )
        .unwrap();
    };
    let input = |client: u64, terminal_id: TerminalId| {
        request_as(
            client,
            ClientRequest::Input {
                terminal_id,
                bytes: b"x".to_vec(),
            },
        )
    };
    let denied = |result: Result<ServerResponse, crate::terminal_ipc::ProtocolError>| {
        assert_eq!(
            result.unwrap_err().code,
            ProtocolErrorCode::PermissionDenied
        );
    };
    let authority = |session: TerminalId| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(session)
            .unwrap()
    };

    // The user starts two agent sessions; each connection acts for one.
    let (agent, peer) = (TerminalId::new(), TerminalId::new());
    for session in [agent, peer] {
        spawn_as(USER, shell(session)).unwrap();
    }
    let authenticate = |client: u64, session: TerminalId| {
        request_as(
            client,
            ClientRequest::Authenticate {
                authority: authority(session),
            },
        )
    };
    authenticate(AGENT, agent).unwrap();
    authenticate(PEER, peer).unwrap();
    denied(authenticate(AGENT, peer));

    // A plain shell's limited ceiling applies to its own shell and to new
    // terminals, even when the connection authenticated and owns the target.
    attach(AGENT, agent);
    denied(input(AGENT, agent));
    let refused = TerminalId::new();
    denied(spawn_as(AGENT, shell(refused)));
    assert!(!host.lock().unwrap().terminals.contains_key(&refused));
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .lineage_recorded(refused)
            .unwrap()
    );

    // An older registry may already record a terminal owned by this lineage.
    let started = TerminalId::new();
    spawn_as(USER, shell(started)).unwrap();
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .own_terminal(Lineage(started), Lineage(agent))
        .unwrap();
    attach(AGENT, started);
    denied(input(AGENT, started));
    request_as(
        AGENT,
        ClientRequest::Resize {
            terminal_id: started,
            size: crate::terminal_ipc::WireTerminalSize {
                columns: 100,
                rows: 30,
                cell_width_px: 9,
                cell_height_px: 18,
            },
        },
    )
    .unwrap();

    // It reads a peer's terminal but cannot type into, resize or close it.
    attach(AGENT, peer);
    assert!(matches!(
        request_as(
            AGENT,
            ClientRequest::Snapshot {
                terminal_id: peer,
                after_generation: 0,
            },
        )
        .unwrap(),
        ServerResponse::Snapshot { .. }
    ));
    denied(input(AGENT, peer));
    denied(request_as(
        AGENT,
        ClientRequest::ShutdownTerminal { terminal_id: peer },
    ));
    denied(request_as(
        AGENT,
        ClientRequest::CloseTerminalChecked {
            terminal_id: peer,
            allow_active: true,
        },
    ));
    // Nor what the peer started.
    attach(PEER, started);
    denied(input(PEER, started));

    // An agent may start a terminal, not take over another lineage by naming
    // a predecessor or reusing a session's ID.
    let mut relaunch = shell(TerminalId::new());
    relaunch.predecessor = Some(peer);
    denied(spawn_as(AGENT, relaunch));
    assert_eq!(
        spawn_as(AGENT, shell(peer)).unwrap_err().code,
        ProtocolErrorCode::TerminalAlreadyExists
    );
    // Everything outside the terminal surface stays with the user.
    denied(request_as(AGENT, ClientRequest::ChatList));
    denied(request_as(AGENT, ClientRequest::Shutdown));
    // Including a request that would carry the user's own authority.
    denied(request_as(
        AGENT,
        ClientRequest::Agent {
            authority: Authority::default(),
            operation: Operation::Directory(crate::agent_execution::directory::Scope::All),
        },
    ));

    // A delegated agent's session is its owner's to change, not the reverse.
    let mut delegated = request.clone();
    delegated.idempotency_key = "delegated".into();
    let child = submit(&host, &authority(agent), delegated).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let child_session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(child.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let change = |client: u64, terminal_id: TerminalId| {
        super::terminals::admit(
            &host,
            client,
            &ClientRequest::Input {
                terminal_id,
                bytes: Vec::new(),
            },
        )
    };
    let session_of = |agent: AgentId| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(agent)
            .unwrap()
            .session
            .unwrap()
            .id()
    };
    let resize = |client: u64, terminal_id: TerminalId| {
        super::terminals::admit(
            &host,
            client,
            &ClientRequest::Resize {
                terminal_id,
                size: crate::terminal_ipc::WireTerminalSize {
                    columns: 100,
                    rows: 30,
                    cell_width_px: 9,
                    cell_height_px: 18,
                },
            },
        )
    };
    // Typing into a delegated agent's session acts as its person, who may
    // approve its tool requests, so an agent whose own approvals are limited,
    // as a plain shell's count, may only arrange it.
    let limited = |result: Result<(), crate::terminal_ipc::ProtocolError>| {
        let error = result.unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
        assert!(
            error.message.ends_with(
                "'s session because its approvals are limited. Use `cagents agent send` instead."
            ),
            "{}",
            error.message
        );
    };
    for request in [
        ClientRequest::Input {
            terminal_id: child_session,
            bytes: b"/answer request-1 allow\n".to_vec(),
        },
        ClientRequest::Paste {
            terminal_id: child_session,
            text: "allow".into(),
            origin: crate::terminal::PasteOrigin::Clipboard,
        },
    ] {
        limited(super::terminals::admit(&host, AGENT, &request));
    }
    resize(AGENT, child_session).unwrap();
    change(PEER, child_session).unwrap_err();
    // A person still types into it.
    change(USER, child_session).unwrap();
    const CHILD: u64 = 4;
    host.lock().unwrap().register_client(CHILD);
    request_as(
        CHILD,
        ClientRequest::Authenticate {
            authority: authority(child_session),
        },
    )
    .unwrap();
    assert_eq!(
        change(CHILD, child_session).unwrap_err().code,
        ProtocolErrorCode::PermissionDenied
    );
    assert_eq!(
        change(CHILD, agent).unwrap_err().code,
        ProtocolErrorCode::PermissionDenied
    );
    // So at every depth: the child, which asks for approval itself, cannot
    // type into its own child's session, nor can its parent.
    let mut nested = request.clone();
    nested.idempotency_key = "grandchild".into();
    let grandchild = submit(&host, &authority(child_session), nested).unwrap();
    assert_eq!(settled(&host, grandchild.run.id).state, State::Succeeded);
    let grandchild_session = session_of(grandchild.agent.id);
    limited(change(CHILD, grandchild_session));
    assert_eq!(
        change(AGENT, grandchild_session).unwrap_err().code,
        ProtocolErrorCode::PermissionDenied
    );

    // An agent that runs with nothing asking may type into its child's.
    let full = TerminalId::new();
    let mut unrestricted = shell(full);
    unrestricted.launch.program = root.join("bin/claude").display().to_string();
    unrestricted.launch.arguments = vec!["--dangerously-skip-permissions".into()];
    spawn_as(USER, unrestricted).unwrap();
    const FULL: u64 = 5;
    host.lock().unwrap().register_client(FULL);
    authenticate(FULL, full).unwrap();
    let asking_request = request.clone();
    let mut trusted = request.clone();
    trusted.idempotency_key = "trusted".into();
    let trusted = submit(&host, &authority(full), trusted).unwrap();
    assert_eq!(settled(&host, trusted.run.id).state, State::Succeeded);
    change(FULL, session_of(trusted.agent.id)).unwrap();
    // Full agents can still start and type into fresh terminals they own.
    let full_started = TerminalId::new();
    spawn_as(FULL, shell(full_started)).unwrap();
    let store = registry(&host).unwrap();
    {
        let store = store.lock().unwrap();
        assert_eq!(
            store.terminal_owner(Lineage(full_started)).unwrap(),
            Some(Lineage(full))
        );
        assert_eq!(
            store.session_lineage(full_started).unwrap(),
            Some(Lineage(full_started))
        );
        assert!(
            store
                .retained_agent_authority(full_started)
                .unwrap()
                .token()
                .is_some()
        );
    }
    attach(FULL, full_started);
    input(FULL, full_started).unwrap();

    // A concurrent scoped start can pass the unused-ID check while a
    // person's start holds the in-memory reservation, before its SQL commit.
    let racing = TerminalId::new();
    let request = ClientRequest::Spawn {
        session: shell(racing),
        options: TerminalSpawnOptions::default(),
    };
    let competing_host = host.clone();
    crate::host::state::AFTER_SPAWN_RESERVATION.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            // On a thread of its own, as each connection has: unoptimized,
            // two requests nested on one overflow a test's stack.
            let error = std::thread::spawn(move || {
                process_request(&competing_host, FULL, request).map(|_| ())
            })
            .join()
            .unwrap()
            .unwrap_err();
            assert_eq!(error.code, ProtocolErrorCode::TerminalAlreadyExists);
        }));
    });
    spawn_as(USER, shell(racing)).unwrap();
    assert_eq!(
        store
            .lock()
            .unwrap()
            .terminal_owner(Lineage(racing))
            .unwrap(),
        None
    );
    assert_eq!(
        spawn_as(FULL, shell(racing)).unwrap_err().code,
        ProtocolErrorCode::TerminalAlreadyExists
    );
    denied(input(FULL, racing));

    // The used-ID fence can also appear after admission. The transaction
    // must preserve the committed capability and owner in that case.
    let fenced = shell(TerminalId::new());
    let fenced_id = fenced.id;
    let prior_owner = Lineage(peer);
    let fencing_store = store.clone();
    crate::host::state::AFTER_SPAWN_RESERVATION.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let mut store = fencing_store.lock().unwrap();
            store
                .register_agent_authority(&HostedSession::Terminal(fenced))
                .unwrap();
            store.own_terminal(Lineage(fenced_id), prior_owner).unwrap();
        }));
    });
    assert_eq!(
        spawn_as(FULL, shell(fenced_id)).unwrap_err().code,
        ProtocolErrorCode::TerminalAlreadyExists
    );
    assert_eq!(
        store
            .lock()
            .unwrap()
            .terminal_owner(Lineage(fenced_id))
            .unwrap(),
        Some(prior_owner)
    );
    assert!(!host.lock().unwrap().is_live(&fenced_id));

    // A session that may run in a sandbox, as a plain shell may, cannot type
    // into the provider CLI it already owns, which runs outside it.
    let mut provider = shell(TerminalId::new());
    provider.launch.program = root.join("bin/claude").display().to_string();
    let provider_id = provider.id;
    spawn_as(USER, provider).unwrap();
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .own_terminal(Lineage(provider_id), Lineage(agent))
        .unwrap();
    let error = change(AGENT, provider_id).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert_eq!(
        error.message,
        format!(
            "This session runs as a program cagents doesn't recognise, which may keep it in a sandbox, and Claude Code's terminal {provider_id} runs outside it, so it can't type there. A person can type there in cagents."
        )
    );
    denied(input(AGENT, started));
    change(FULL, full).unwrap();

    // An agent that asks, outside any sandbox, starts and types into its own
    // terminals, as it could run tmux itself: its provider approved the
    // command (#7855). Its own session may show its permission prompts, and a
    // delegated agent's those of the child, so typing there still takes Full.
    let asking = TerminalId::new();
    let mut asker = shell(asking);
    asker.launch.program = root.join("bin/claude").display().to_string();
    asker.launch.arguments = vec!["--permission-mode".into(), "default".into()];
    spawn_as(USER, asker).unwrap();
    const ASKING: u64 = 6;
    host.lock().unwrap().register_client(ASKING);
    authenticate(ASKING, asking).unwrap();
    let asking_started = TerminalId::new();
    spawn_as(ASKING, shell(asking_started)).unwrap();
    attach(ASKING, asking_started);
    input(ASKING, asking_started).unwrap();
    let error = change(ASKING, asking).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        error
            .message
            .contains("could answer its own permission prompts"),
        "{}",
        error.message
    );
    let mut delegated = asking_request;
    delegated.idempotency_key = "asking".into();
    let delegated = submit(&host, &authority(asking), delegated).unwrap();
    assert_eq!(settled(&host, delegated.run.id).state, State::Succeeded);
    limited(change(ASKING, session_of(delegated.agent.id)));
    // Nor another session's terminal.
    denied(input(ASKING, full_started));
    // A provider CLI it starts in a terminal is a child of its own, so it
    // runs in no looser a mode than the agent's.
    let claude_in = |arguments: &[&str]| {
        let mut session = shell(TerminalId::new());
        session.launch.program = root.join("bin/claude").display().to_string();
        session.launch.arguments = arguments.iter().map(|&argument| argument.into()).collect();
        session
    };
    let error = spawn_as(ASKING, claude_in(&["--dangerously-skip-permissions"])).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert_eq!(
        error.message,
        "This agent runs in default mode, so it can't start a terminal running Claude Code in bypassPermissions mode. Start it in a mode within this agent's own, or ask the person to start the terminal."
    );
    let within = claude_in(&["--permission-mode", "plan"]);
    let within_id = within.id;
    spawn_as(ASKING, within).unwrap();

    // A sandboxed agent's terminal would run outside its sandbox.
    let codex = root.join("bin/codex");
    std::fs::write(&codex, "#!/bin/sh\nexec cat\n").unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
    let sandboxed = TerminalId::new();
    let mut boxed = shell(sandboxed);
    boxed.launch.program = codex.display().to_string();
    boxed.launch.arguments = [
        "--ask-for-approval",
        "on-request",
        "--sandbox",
        "workspace-write",
    ]
    .map(String::from)
    .into();
    spawn_as(USER, boxed).unwrap();
    const SANDBOXED: u64 = 7;
    host.lock().unwrap().register_client(SANDBOXED);
    authenticate(SANDBOXED, sandboxed).unwrap();
    let error = spawn_as(SANDBOXED, shell(TerminalId::new())).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        error
            .message
            .starts_with("This session runs inside Codex's workspace-write sandbox, and a terminal cagents starts would run outside it"),
        "{}",
        error.message
    );
    // An Antigravity terminal under cagents' review policy counts as asking
    // and starts its own terminals (#7859), until its account's settings
    // sandbox it.
    let agy = root.join("bin/agy");
    std::fs::write(
        &agy,
        "#!/bin/sh\n[ \"$1\" = --version ] && echo 1.5.22 && exit 0\nexec cat\n",
    )
    .unwrap();
    std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o700)).unwrap();
    let agy_home = root.join("agy-home");
    let agy_settings = agy_home.join(".gemini/antigravity-cli");
    std::fs::create_dir_all(&agy_settings).unwrap();
    let mut reviewed = shell(TerminalId::new());
    reviewed.launch.program = agy.display().to_string();
    reviewed.launch.arguments = [
        "--mode",
        "auto",
        "--settings",
        crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS,
    ]
    .map(String::from)
    .into();
    reviewed.launch.environment = [("HOME".into(), agy_home.display().to_string())].into();
    let reviewed_id = reviewed.id;
    spawn_as(USER, reviewed).unwrap();
    const REVIEWED: u64 = 10;
    host.lock().unwrap().register_client(REVIEWED);
    authenticate(REVIEWED, reviewed_id).unwrap();
    let reviewed_started = TerminalId::new();
    spawn_as(REVIEWED, shell(reviewed_started)).unwrap();
    std::fs::write(
        agy_settings.join("settings.json"),
        r#"{"enableTerminalSandbox": true}"#,
    )
    .unwrap();
    let error = spawn_as(REVIEWED, shell(TerminalId::new())).unwrap_err();
    assert!(
        error
            .message
            .starts_with("This session runs inside Antigravity's sandbox"),
        "{}",
        error.message
    );

    // Muse keeps its sandbox in every mode until its launch turns it off.
    let muse = root.join("bin/muse");
    std::fs::write(&muse, "#!/bin/sh\nexec cat\n").unwrap();
    std::fs::set_permissions(&muse, std::fs::Permissions::from_mode(0o700)).unwrap();
    let muse_in = |arguments: &[&str]| {
        let mut session = shell(TerminalId::new());
        session.launch.program = muse.display().to_string();
        session.launch.arguments = arguments.iter().map(|&argument| argument.into()).collect();
        session
    };
    let boxed_muse = muse_in(&["--approval-mode", "never"]);
    let boxed_muse_id = boxed_muse.id;
    spawn_as(USER, boxed_muse).unwrap();
    const MUSE: u64 = 8;
    host.lock().unwrap().register_client(MUSE);
    authenticate(MUSE, boxed_muse_id).unwrap();
    let error = spawn_as(MUSE, shell(TerminalId::new())).unwrap_err();
    assert!(
        error
            .message
            .starts_with("This session runs inside Muse's sandbox"),
        "{}",
        error.message
    );
    let open_muse = muse_in(&["--approval-mode", "never", "--disable-sandbox"]);
    let open_muse_id = open_muse.id;
    spawn_as(USER, open_muse).unwrap();
    const OPEN_MUSE: u64 = 9;
    host.lock().unwrap().register_client(OPEN_MUSE);
    authenticate(OPEN_MUSE, open_muse_id).unwrap();
    let open_muse_started = TerminalId::new();
    spawn_as(OPEN_MUSE, shell(open_muse_started)).unwrap();

    // The user changes every terminal, and an agent's connection forgets
    // whom it acted for once it disconnects.
    let terminals = [
        agent,
        peer,
        started,
        full_started,
        full,
        provider_id,
        racing,
        asking,
        asking_started,
        within_id,
        sandboxed,
        boxed_muse_id,
        open_muse_id,
        open_muse_started,
        reviewed_id,
        reviewed_started,
    ];
    for terminal in terminals {
        attach(USER, terminal);
        input(USER, terminal).unwrap();
    }
    host.lock().unwrap().unregister_client(AGENT);
    assert!(!host.client_standing().is_agent(AGENT));
    close(&host, &authority(agent), child.agent.id).unwrap();
    close(&host, &authority(asking), delegated.agent.id).unwrap();
    for terminal in terminals {
        request_as(
            USER,
            ClientRequest::ShutdownTerminal {
                terminal_id: terminal,
            },
        )
        .unwrap();
    }
}

#[test]
fn unavailable_retained_startup_snapshot_preserves_owner_and_returns_interrupted() {
    let (handle, _) = chat::runtime::Handle::fixture_remote_attachment_pair();
    let identity = handle.actor_identity().unwrap();
    let result = provider_launch_snapshot(&handle);
    assert!(
        matches!(result, Err((State::Interrupted, reason)) if reason.contains("ownership was preserved"))
    );
    assert_eq!(handle.actor_identity(), Some(identity));
    assert!(handle.owns_work());
    assert!(!handle.is_completed());
}

#[test]
fn startup_readiness_retries_an_unanswered_snapshot_within_its_budget() {
    // One missed helper RPC is not evidence of exit: the readiness wait keeps
    // asking until its own budget ends, then preserves ownership as before.
    let (handle, _) = chat::runtime::Handle::fixture_remote_attachment_pair();
    let start = Instant::now();
    let result = await_provider_ready_until(&handle, start + Duration::from_millis(300), || false);
    assert!(start.elapsed() >= Duration::from_millis(300));
    assert!(
        matches!(&result, Err((State::Interrupted, reason)) if reason.contains("ownership was preserved")),
        "{result:?}"
    );
    assert!(handle.owns_work());

    // An attachment that already recorded its failure does not wait out the
    // budget.
    let failed = chat::runtime::Handle::fixture_failed_remote();
    let start = Instant::now();
    let result = await_provider_ready_until(&failed, start + Duration::from_secs(30), || false);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(
        matches!(&result, Err((State::Interrupted, _))),
        "{result:?}"
    );
}

#[test]
fn execution_gates_reclaim_failed_and_repeated_close_churn() {
    if isolated("execution_gates_reclaim_failed_and_repeated_close_churn").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    // Accept without dispatch: closing this agent exercises durable retirement
    // without starting a provider, and subsequent closes use the repair path.
    let accepted = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .submit_agent(&Origin::User, &request, now())
        .unwrap();
    assert!(
        close(&host, &Authority::default(), accepted.agent.id)
            .unwrap()
            .closed
    );
    for _ in 0..256 {
        assert!(close(&host, &Authority::default(), AgentId::new()).is_err());
        assert!(
            close(&host, &Authority::default(), accepted.agent.id)
                .unwrap()
                .closed
        );
        assert!(host.execution().agent_gates_len() <= 1);
    }
    assert!(!host.execution().has_live_agent_gates());
    assert!(!path.parent().unwrap().join("spawns").exists());
}

#[test]
fn execution_gates_preserve_waiters_during_reclamation() {
    if isolated("execution_gates_preserve_waiters_during_reclamation").is_some() {
        return;
    }
    let (host, _, _) = fixture();
    let agent = AgentId::new();
    let holder = agent_gate(&host, agent);
    let held = holder.lock().unwrap();
    let (ready, waiting) = std::sync::mpsc::channel();
    let (finish, finished) = std::sync::mpsc::channel();
    let other = host.clone();
    let thread = std::thread::spawn(move || {
        let gate = agent_gate(&other, agent);
        ready.send(Arc::downgrade(&gate)).unwrap();
        let _held = gate.lock().unwrap();
        finished.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let waiter = waiting.recv_timeout(Duration::from_secs(10)).unwrap();
    for _ in 0..256 {
        drop(agent_gate(&host, AgentId::new()));
        let current = agent_gate(&host, agent);
        assert!(Arc::ptr_eq(&holder, &current));
        assert!(current.try_lock().is_err());
        assert!(host.execution().agent_gates_len() <= 2);
    }
    drop(held);
    drop(holder);
    // Only the waiter now owns the gate. A fresh lookup must still join it.
    let current = agent_gate(&host, agent);
    assert!(Arc::ptr_eq(&waiter.upgrade().unwrap(), &current));
    finish.send(()).unwrap();
    thread.join().unwrap();
    drop(current);
    assert!(waiter.upgrade().is_none());
    drop(agent_gate(&host, AgentId::new()));
    assert!(!host.execution().contains_agent_gate(&agent));
}

#[test]
fn execution_gates_keep_existing_callers_after_successful_close() {
    if isolated("execution_gates_keep_existing_callers_after_successful_close").is_some() {
        return;
    }
    let (host, request, _) = fixture();
    let accepted = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .submit_agent(&Origin::User, &request, now())
        .unwrap();
    let pending = agent_gate(&host, accepted.agent.id);
    assert!(
        close(&host, &Authority::default(), accepted.agent.id)
            .unwrap()
            .closed
    );
    let next = agent_gate(&host, accepted.agent.id);
    assert!(Arc::ptr_eq(&pending, &next));
    let held = pending.lock().unwrap();
    assert!(next.try_lock().is_err());
    drop(held);
    assert!(
        close(&host, &Authority::default(), accepted.agent.id)
            .unwrap()
            .closed
    );
    assert!(Arc::ptr_eq(&pending, &agent_gate(&host, accepted.agent.id)));
}

#[test]
fn console_lines_summarize_steps_without_their_payloads() {
    use chat::{
        ChangeKind, CommandAction, DeliveryKind, FileChange, Item, ItemContent, Role, ToolStatus,
    };
    let item = |role, content| Item {
        started_at: None,
        id: "item".into(),
        role,
        content,
        at: None,
    };
    let command = |action, label: &str, status, exit_code| {
        item(
            Role::Assistant,
            ItemContent::Command {
                label: label.into(),
                command: "cargo test --locked\nexit 0".into(),
                working_directory: "/repo".into(),
                action,
                status,
                exit_code,
                duration_ms: None,
                output: "SECRET_OUTPUT".into(),
            },
        )
    };
    let tool = |status| {
        item(
            Role::Assistant,
            ItemContent::Tool {
                name: "Agent".into(),
                input: "{\"prompt\":\"internal instructions\"}".into(),
                output: "agentId: internal metadata".into(),
                status,
            },
        )
    };
    let change = |path: &str, kind| FileChange {
        lines: crate::chat::LineOrigin::File,
        path: path.into(),
        kind,
        diff: "+SECRET_DIFF".into(),
        patch_too_large: false,
    };
    let changes = |changes| {
        item(
            Role::Assistant,
            ItemContent::Changes {
                changes,
                status: ToolStatus::Succeeded,
            },
        )
    };
    let delivery = |kind, body: &str| {
        item(
            Role::User,
            ItemContent::Delivery {
                kind,
                from: "Explore".into(),
                sender: "task".into(),
                summary: "Mapped the console".into(),
                body: body.into(),
            },
        )
    };
    let items = [
        item(
            Role::Assistant,
            ItemContent::Text {
                text: "Done.".into(),
                thinking: false,
                phase: Default::default(),
            },
        ),
        item(
            Role::Assistant,
            ItemContent::Text {
                text: "private reasoning".into(),
                thinking: true,
                phase: Default::default(),
            },
        ),
        command(CommandAction::Run, " \n", ToolStatus::Succeeded, Some(0)),
        command(
            CommandAction::Run,
            "Run the tests",
            ToolStatus::Failed,
            Some(101),
        ),
        command(
            CommandAction::Run,
            "Run the tests",
            ToolStatus::Running,
            None,
        ),
        command(
            CommandAction::Read,
            "Read src/app.rs",
            ToolStatus::Succeeded,
            None,
        ),
        tool(ToolStatus::Succeeded),
        tool(ToolStatus::Denied),
        tool(ToolStatus::Running),
        changes(vec![]),
        changes(vec![change("src/new.rs", ChangeKind::Added)]),
        changes(vec![
            change("a.rs", ChangeKind::Updated),
            change("b.rs", ChangeKind::Deleted),
        ]),
        delivery(DeliveryKind::Report, "FULL_REPORT_BODY"),
        delivery(DeliveryKind::Message, "Please rerun the build.\n"),
    ];
    let lines = items
        .iter()
        .filter_map(|item| console_line(item, 0))
        .collect::<String>();
    let report = chat::delivery_heading(
        DeliveryKind::Report,
        "Explore",
        "task",
        "Mapped the console",
    );
    let message = chat::delivery_heading(
        DeliveryKind::Message,
        "Explore",
        "task",
        "Mapped the console",
    );
    assert_eq!(
        lines,
        format!(
            "Assistant: Done.\n\
             Ran cargo test --locked\n\
             Ran cargo test --locked (failed, exit 101)\n\
             Read src/app.rs\n\
             Called Agent\n\
             Called Agent (denied)\n\
             Added src/new.rs\n\
             Edited 2 files\n\
             {report}\n\
             {message}:\nPlease rerun the build.\n"
        )
    );
    for hidden in [
        "private reasoning",
        "SECRET",
        "exit 0",
        "internal",
        "FULL_REPORT_BODY",
    ] {
        assert!(!lines.contains(hidden), "{hidden} leaked into {lines:?}");
    }
    // Settling the running steps in sequence only appends to what the client
    // already printed, so it never reprints the transcript.
    let mut settled = items.to_vec();
    for item in &mut settled {
        if let ItemContent::Command { status, .. } | ItemContent::Tool { status, .. } =
            &mut item.content
            && *status == ToolStatus::Running
        {
            *status = ToolStatus::Succeeded;
        }
    }
    let before = items[..5]
        .iter()
        .filter_map(|item| console_line(item, 0))
        .collect::<String>();
    let after = settled[..5]
        .iter()
        .filter_map(|item| console_line(item, 0))
        .collect::<String>();
    assert!(after.starts_with(&before) && after.len() > before.len());
}

#[test]
fn a_console_command_line_falls_back_to_its_description_only_without_a_command() {
    let command = |command: &str| chat::Item {
        started_at: None,
        id: "command".into(),
        role: chat::Role::Assistant,
        content: chat::ItemContent::Command {
            label: "Run the tests".into(),
            command: command.into(),
            working_directory: String::new(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        },
        at: None,
    };
    assert_eq!(
        console_line(&command(" \n"), 0).as_deref(),
        Some("Ran Run the tests\n")
    );
    assert_eq!(
        console_line(&command("cargo test --locked\nexit 0"), 0).as_deref(),
        Some("Ran cargo test --locked\n")
    );
}

fn console_snapshot(texts: &[&str], busy: bool) -> chat::Snapshot {
    chat::Snapshot {
        busy,
        items: texts
            .iter()
            .enumerate()
            .map(|(index, text)| {
                std::sync::Arc::new(chat::Item {
                    started_at: None,
                    id: index.to_string(),
                    role: chat::Role::Assistant,
                    content: chat::ItemContent::Text {
                        text: (*text).into(),
                        thinking: false,
                        phase: Default::default(),
                    },
                    at: None,
                })
            })
            .collect(),
        ..Default::default()
    }
}

/// The client prints only complete lines, so the daemon leaves the line a
/// provider is still writing unterminated, and only that one.
#[test]
fn console_text_leaves_only_a_line_still_being_written_open() {
    let (text, _) = console_text(&console_snapshot(&["One.", "Two"], true), 0);
    assert_eq!(text, "Assistant: One.\nAssistant: Two");
    let (text, _) = console_text(&console_snapshot(&["One.", "Two"], false), 0);
    assert_eq!(text, "Assistant: One.\nAssistant: Two\n");
    // Text followed by a step in progress is finished: it is not held back
    // for as long as that step runs.
    let mut running = console_snapshot(&["About to run the tests."], true);
    running.items.push(std::sync::Arc::new(chat::Item {
        started_at: None,
        id: "tool".into(),
        role: chat::Role::Assistant,
        content: chat::ItemContent::Tool {
            name: "Bash".into(),
            input: String::new(),
            output: String::new(),
            status: chat::ToolStatus::Running,
        },
        at: None,
    }));
    let (text, _) = console_text(&running, 0);
    assert_eq!(text, "Assistant: About to run the tests.\n");
}

#[test]
fn console_text_prints_a_notice_that_ends_a_busy_run() {
    let mut snapshot = console_snapshot(&["One."], true);
    snapshot.items.push(std::sync::Arc::new(chat::Item {
        started_at: None,
        id: "notice".into(),
        role: chat::Role::System,
        content: chat::ItemContent::Text {
            text: "Reconnecting to the model".into(),
            thinking: false,
            phase: Default::default(),
        },
        at: None,
    }));
    assert!(
        console_text(&snapshot, 0)
            .0
            .ends_with("Reconnecting to the model\n")
    );
}

/// A line the client printed never comes back shorter, which would make it
/// look new when the front of a long transcript is dropped.
#[test]
fn console_text_drops_whole_items_from_the_front_of_a_long_transcript() {
    let limit = crate::agent_execution::MAX_RESULT_BYTES;
    let old = "o".repeat(limit / 2);
    let new = "n".repeat(limit / 2 + 64);
    let (text, truncated) = console_text(&console_snapshot(&[&old, &new, "Last."], false), 0);
    assert!(truncated);
    assert_eq!(text, format!("Assistant: {new}\nAssistant: Last.\n"));

    // An item too long to fit at all is still a complete line.
    let huge = "h".repeat(limit + 1);
    let (text, truncated) = console_text(&console_snapshot(&[&huge], false), 0);
    assert!(truncated);
    assert!(text.len() <= limit && text.ends_with('\n'));

    let mut paged = console_snapshot(&["Recent."], false);
    paged.has_earlier = true;
    assert_eq!(
        console_text(&paged, 0),
        ("Assistant: Recent.\n".to_owned(), true)
    );
}

#[test]
fn console_says_a_step_is_running_only_once_it_has_taken_a_while() {
    let started = 1_000_000;
    let command = chat::Item {
        started_at: Some(started),
        id: "command".into(),
        role: chat::Role::Assistant,
        content: chat::ItemContent::Command {
            label: String::new(),
            command: "cargo test".into(),
            working_directory: String::new(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Running,
            exit_code: None,
            duration_ms: None,
            output: "PAYLOAD".into(),
        },
        at: None,
    };
    assert_eq!(console_line(&command, started + 4_999), None);
    assert_eq!(
        console_line(&command, started + 5_000).as_deref(),
        Some("Running cargo test\n")
    );
    // A replayed step has no known start, so its age is unknown too.
    let replayed = chat::Item {
        started_at: None,
        ..command
    };
    assert_eq!(console_line(&replayed, started + 60_000), None);
}

#[test]
fn console_holds_no_line_back_for_a_text_block_that_is_still_empty() {
    let (text, _) = console_text(&console_snapshot(&["One.", ""], true), 0);
    assert_eq!(text, "Assistant: One.\n");
}

#[test]
fn console_prints_a_paged_item_as_one_step() {
    let part = |id: &str, content| chat::Item {
        started_at: None,
        id: id.into(),
        role: chat::Role::Assistant,
        content,
        at: None,
    };
    let tool = |name: &str| chat::ItemContent::Tool {
        name: name.into(),
        input: "PAYLOAD".into(),
        output: "PAYLOAD".into(),
        status: chat::ToolStatus::Succeeded,
    };
    // A provider's own ID can contain the store's marker without being a part.
    assert_eq!(
        console_line(&part("provider:native-part:tool", tool("Agent")), 0).as_deref(),
        Some("Called Agent\n")
    );
    let text = chat::ItemContent::Text {
        text: "and the rest.".into(),
        thinking: false,
        phase: Default::default(),
    };
    assert_eq!(
        console_line(&part("answer:native-part:1:text:0-0:0-0", text), 0).as_deref(),
        Some("and the rest.\n")
    );
}

#[test]
fn console_prints_a_provider_notice_as_one_unlabelled_line() {
    let notice = |id: &str, text: &str| chat::Item {
        id: id.into(),
        role: chat::Role::System,
        content: chat::ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    };
    let line = |id: &str, text: &str| console_line(&notice(id, text), 0);
    assert_eq!(
        line("summary", "Searched the retry path").as_deref(),
        Some("Searched the retry path\n")
    );
    assert_eq!(
        line("output", "Current model: example\nsecond\nthird").as_deref(),
        Some("Current model: example…\n"),
        "command output filed as a notice stays one line"
    );
    assert_eq!(line("done", "Done\n\n").as_deref(), Some("Done\n"));
    let long = line("long", &"x".repeat(5_000)).unwrap();
    assert!(long.ends_with("…\n"));
    assert!(long.len() <= CONSOLE_NOTICE_BYTES + 1, "{}", long.len());
    let fits = "y".repeat(CONSOLE_NOTICE_BYTES);
    assert_eq!(
        line("fits", &fits),
        Some(format!("{fits}\n")),
        "a whole line at the limit is printed as it is"
    );
    let over = line("over", &"y".repeat(CONSOLE_NOTICE_BYTES + 1)).unwrap();
    assert!(over.ends_with("…\n"), "{over}");
    assert!(over.len() <= CONSOLE_NOTICE_BYTES + 1, "{}", over.len());
    let wide = line("wide", &"é".repeat(CONSOLE_NOTICE_BYTES)).unwrap();
    assert!(
        wide.ends_with("é…\n"),
        "cut on a character boundary: {wide}"
    );
    assert!(wide.len() <= CONSOLE_NOTICE_BYTES + 1, "{}", wide.len());
    let spaced = format!("{} tail", "z".repeat(CONSOLE_NOTICE_BYTES - 4));
    assert_eq!(
        line("spaced", &spaced),
        Some(format!("{}…\n", "z".repeat(CONSOLE_NOTICE_BYTES - 4))),
        "a cut after a space leaves none before the ellipsis"
    );
    assert_eq!(
        line(
            "frame",
            r#"{"type":"model_refusal_fallback","retracted":[]}"#
        ),
        None,
        "a protocol frame is not a message"
    );
    assert_eq!(line("fragments", r#"[{"text":"internal"}]"#), None);
    assert_eq!(
        line(
            "output:native-part:1:text:0-0:0-0",
            "the rest of the output"
        ),
        None,
        "a later part of a notice adds no line"
    );
}

#[test]
fn console_counts_the_files_a_paged_edit_adds_in_each_part() {
    let change = |path: &str| chat::FileChange {
        lines: crate::chat::LineOrigin::File,
        path: path.into(),
        kind: chat::ChangeKind::Updated,
        diff: String::new(),
        patch_too_large: false,
    };
    let part = |id: &str, paths: &[&str]| {
        std::sync::Arc::new(chat::Item {
            started_at: None,
            id: id.into(),
            role: chat::Role::Assistant,
            content: chat::ItemContent::Changes {
                changes: paths.iter().map(|path| change(path)).collect(),
                status: chat::ToolStatus::Succeeded,
            },
            at: None,
        })
    };
    let snapshot = chat::Snapshot {
        items: vec![
            part("edit", &["a.rs"]),
            part("edit:native-part:1:changes:0-0:0-0", &["a.rs"]),
            part(
                "edit:native-part:2:changes:0-0:0-0",
                &["a.rs", "b.rs", "c.rs"],
            ),
        ],
        ..Default::default()
    };
    let (text, _) = console_text(&snapshot, 0);
    assert_eq!(text, "Edited a.rs\nEdited 2 more files\n");
}

/// A step is never paged, so a label that reads like a part mark is the
/// provider's own and is printed as given when no command is supplied.
#[test]
fn console_keeps_a_label_that_reads_like_a_part_mark() {
    let command = |command: &str| chat::Item {
        started_at: None,
        id: "command".into(),
        role: chat::Role::Assistant,
        content: chat::ItemContent::Command {
            label: "cargo test (part 1/8)".into(),
            command: command.into(),
            working_directory: String::new(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: None,
            duration_ms: None,
            output: "PAYLOAD".into(),
        },
        at: None,
    };
    assert_eq!(
        console_line(&command("cargo test"), 0).as_deref(),
        Some("Ran cargo test\n")
    );
    assert_eq!(
        console_line(&command(""), 0).as_deref(),
        Some("Ran cargo test (part 1/8)\n")
    );
}

/// Waits for `condition`, failing with `reason` after a few seconds.
pub(in crate::host) fn eventually(mut condition: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "{reason}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Reconciles the authority of reopened chats, trying again while it is busy, as
/// another thread can hold an agent's control just then. The app does so after
/// any error, but another one can leave part of the work done for the next try to
/// go on from, so it fails at once here.
#[cfg(target_os = "linux")]
fn reopened_authority_reconciles(host: &SharedHost) {
    eventually(
        || match crate::host::chat::reconcile_reopened_authority(host) {
            Ok(()) => true,
            Err(error) => {
                assert!(error.contains("is busy"), "{error}");
                false
            }
        },
        "the authority of the reopened chats stayed busy",
    );
}

fn deliver(host: &SharedHost, to: String, body: &str) -> crate::agent_execution::mailbox::Handed {
    use crate::agent_execution::mailbox::{Outgoing, To};
    let Reply::Handed(handed) = process(
        host,
        Authority::default(),
        Operation::Deliver(Outgoing {
            to: To::Session(to),
            body: body.into(),
            wait_ms: None,
        }),
    )
    .unwrap() else {
        panic!("expected a handed receipt");
    };
    handed
}

/// Leaves the agent a message from cagents itself, for the courier to hand
/// over.
fn cagents_says(host: &SharedHost, agent: AgentId) -> crate::model::MessageId {
    let from = crate::agent_execution::mailbox::Party::cagents();
    leaves_message(host, agent, from, "Pull request #7 conflicts with main")
}

/// Leaves the agent a message of `from`'s, for the courier to hand over.
fn leaves_message(
    host: &SharedHost,
    agent: AgentId,
    from: crate::agent_execution::mailbox::Party,
    body: &str,
) -> crate::model::MessageId {
    use crate::agent_execution::mailbox::{Message, Party, State as Delivery};
    let registry = registry(host).unwrap();
    let mut registry = registry.lock().unwrap();
    let session = registry.agent(agent).unwrap().session.unwrap().id();
    let lineage = registry.session_lineage(session).unwrap();
    let message = Message {
        id: crate::model::MessageId::new(),
        from,
        to: Party {
            lineage: Some(lineage.unwrap_or(crate::agent_execution::Lineage(session))),
            ..Party::user()
        },
        reply_to: None,
        body: body.into(),
        wait_until_ms: None,
        state: Delivery::Pending,
        created_ms: now(),
    };
    registry.keep_message_once(&message).unwrap();
    message.id
}

/// Has the daemon keep its record of its chats, which is written until the
/// returned value is dropped.
fn records_chats(host: &SharedHost, root: &Path) -> crate::host::unfinished::Writer {
    let (chats, writer) = crate::host::unfinished::Handle::at(&root.join("chats.sqlite3")).unwrap();
    host.services().set_unfinished(Some(chats));
    writer
}

/// The person's Stop stands, and nothing of cagents' message is left to give.
fn assert_stays_stopped(host: &SharedHost, agent: AgentId, message: crate::model::MessageId) {
    let registry = registry(host).unwrap();
    let registry = registry.lock().unwrap();
    let session = registry.agent(agent).unwrap().session.unwrap().id();
    assert_eq!(
        crate::host::unfinished::is_halted(host, &registry, session).unwrap(),
        Some(true)
    );
    assert_eq!(
        registry.message(message).unwrap().unwrap().state,
        crate::agent_execution::mailbox::State::Read
    );
    assert!(registry.unfinished_agent_runs(agent).unwrap().is_empty());
}

fn prompts(root: &Path) -> usize {
    std::fs::read_to_string(root.join("prompts"))
        .unwrap_or_default()
        .lines()
        .count()
}

/// Waits until the fake provider has noted its first interrupt. Its shell makes
/// the file before it writes the line, so the file alone doesn't say so.
fn provider_interrupted_once(root: &Path) {
    eventually(
        || {
            std::fs::read_to_string(root.join("interrupts"))
                .is_ok_and(|interrupts| interrupts == "interrupt\n")
        },
        "the provider never got exactly one interrupt",
    );
}

thread_local! {
    static BEFORE_DISPATCH_INPUT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_REOPENING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn before_dispatch_input() {
    if let Some(action) = BEFORE_DISPATCH_INPUT.with(|slot| slot.borrow_mut().take()) {
        action();
    }
}

pub(super) fn before_reopening() {
    if let Some(action) = BEFORE_REOPENING.with(|slot| slot.borrow_mut().take()) {
        action();
    }
}

/// Runs `action` once this thread is about to open an agent's conversation
/// again.
pub(super) fn when_reopening(action: impl FnOnce() + 'static) {
    BEFORE_REOPENING.with(|slot| *slot.borrow_mut() = Some(Box::new(action)));
}

#[test]
fn ordinary_shutdown_before_first_input_leaves_the_prompt_unsent() {
    if isolated("ordinary_shutdown_before_first_input_leaves_the_prompt_unsent").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let registry = registry(&host).unwrap();
    let accepted = {
        let mut registry = registry.lock().unwrap();
        let accepted = registry
            .submit_agent(&Origin::User, &request, now())
            .unwrap();
        assert!(registry.claim_agent_dispatch(&accepted, now()).unwrap());
        accepted
    };
    let shutdown = host.clone();
    BEFORE_DISPATCH_INPUT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            shutdown.lock().unwrap().request_shutdown()
        }));
    });
    assert!(matches!(
        dispatch(&host, &accepted, None),
        Err((State::Interrupted, _))
    ));
    assert_eq!(prompts(path.parent().unwrap()), 0);
    super::super::finish_chat_shutdown(&host).unwrap();
}

fn settled_agent_before_resume(
    host: &SharedHost,
    mut request: Submit,
) -> (Run, chat::runtime::Handle) {
    request.prompt = "SELF_RESUMED_TURN".into();
    let accepted = submit(host, &Authority::default(), request).unwrap();
    let first = settled(host, accepted.run.id);
    assert_eq!(first.state, State::Succeeded);
    let (agent, _) = status(host, &Authority::default(), first.agent).unwrap();
    let Some(HostedSession::Chat(session)) = agent.session else {
        panic!("expected the Claude actor");
    };
    let handle = live_chat(host, &session).unwrap();
    eventually(|| handle.is_idle(), "first turn stayed busy");
    (first, handle)
}

fn resume_provider_turn(root: &Path, handle: &chat::runtime::Handle) {
    std::fs::write(root.join("resume-turn"), "").unwrap();
    eventually(
        || handle.parent_activity() == Some(State::Running),
        "the provider's autonomous turn did not start",
    );
}

#[test]
fn agent_resumed_turn_is_visible_without_rewriting_the_completed_run() {
    if isolated("agent_resumed_turn_is_visible_without_rewriting_the_completed_run").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let (first, handle) = settled_agent_before_resume(&host, request.clone());
    let call = |operation| process(&host, Authority::default(), operation).unwrap();
    let listed = |expected_run: RunId, expected_state: State| {
        assert!(matches!(
            call(Operation::List),
            Reply::Listed(agents)
                if agents.len() == 1 && agents[0].run == expected_run && agents[0].state == expected_state
        ));
    };
    listed(first.id, State::Succeeded);
    resume_provider_turn(root, &handle);
    listed(first.id, State::Running);
    assert!(matches!(call(Operation::Run(first.id)), Reply::Status { run, .. } if run == first));

    let Reply::Prompted {
        accepted,
        start: Start::Queued { behind: None },
    } = call(Operation::Prompt {
        request: Submit {
            destination: Destination::Existing(first.agent),
            prompt: "Send after the resumed turn".into(),
            idempotency_key: "after-resume".into(),
            ..request
        },
        interrupt: false,
    })
    else {
        panic!("the pending parent turn must queue the follow-up");
    };
    assert_eq!(prompts(root), 1);
    let courier = mailbox::Courier::start(&host).unwrap();
    std::fs::write(root.join("resume-result"), "").unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    eventually(|| handle.is_idle(), "the follow-up turn stayed busy");
    assert_eq!(prompts(root), 2);
    listed(accepted.run.id, State::Succeeded);
    drop(courier);
    call(Operation::Close(first.agent));
}

#[test]
fn agent_resumed_turn_between_readiness_and_dispatch_requeues_the_exact_run() {
    if isolated("agent_resumed_turn_between_readiness_and_dispatch_requeues_the_exact_run")
        .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    requeue_resumed_turn(&host, request, path.parent().unwrap(), false);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn retained_agent_resumed_turn_between_readiness_and_dispatch_requeues_the_exact_run() {
    if retained_automation::isolated_retained() {
        return;
    }
    let (host, request, path) = fixture();
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let notifications = crate::host::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    requeue_resumed_turn(&host, request, path.parent().unwrap(), true);
}

fn requeue_resumed_turn(host: &SharedHost, request: Submit, root: &Path, retained: bool) {
    let (first, handle) = settled_agent_before_resume(host, request.clone());
    assert_eq!(handle.actor_identity().is_some(), retained);
    let registry = registry(host).unwrap();
    let accepted = {
        let mut store = registry.lock().unwrap();
        let accepted = store
            .submit_agent(
                &Origin::User,
                &Submit {
                    destination: Destination::Existing(first.agent),
                    prompt: "Wait for the actor to take this".into(),
                    idempotency_key: "dispatch-after-resume".into(),
                    ..request
                },
                now(),
            )
            .unwrap();
        assert!(store.claim_agent_dispatch(&accepted, now()).unwrap());
        accepted
    };

    let trigger = root.to_owned();
    BEFORE_DISPATCH_INPUT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || resume_provider_turn(&trigger, &handle)));
    });
    dispatch(host, &accepted, None).unwrap();
    assert!(
        registry
            .lock()
            .unwrap()
            .agent_run_is_queued(accepted.run.id)
            .unwrap(),
        "the provider refused before taking the prompt"
    );
    assert_eq!(prompts(root), 1);

    let courier = mailbox::Courier::start(host).unwrap();
    std::fs::write(root.join("resume-result"), "").unwrap();
    assert_eq!(settled(host, accepted.run.id).state, State::Succeeded);
    assert_eq!(prompts(root), 2);
    drop(courier);
    close(host, &Authority::default(), first.agent).unwrap();
}

/// Starts the agent's first run on a turn the fake provider holds until
/// `cleanup-release` exists, and returns once the provider is in that turn.
fn busy_agent(host: &SharedHost, mut request: Submit, root: &Path) -> Accepted {
    request.prompt = "HOLD_CLEANUP_BUSY".into();
    let accepted = submit(host, &Authority::default(), request).unwrap();
    eventually(
        || root.join("cleanup-busy").exists(),
        "the provider never began its held turn",
    );
    accepted
}

/// The daemon went away before its answer arrived, so the sender asks again.
#[test]
fn a_message_sent_again_under_its_id_starts_one_run() {
    use crate::agent_execution::mailbox::{Handoff, Outgoing, To};
    if isolated("a_message_sent_again_under_its_id_starts_one_run").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = submit(&host, &Authority::default(), request).unwrap();
    settled(&host, first.run.id);
    let before = prompts(root);

    let id = crate::model::MessageId::new();
    let send = |body: &str| {
        mailbox::hand_once(
            &host,
            &Authority::default(),
            id,
            Outgoing {
                to: To::Session(first.agent.id.to_string()),
                body: body.into(),
                wait_ms: None,
            },
        )
    };
    let sent = send("Also check the docs").unwrap();
    assert_eq!(sent.delivery.sent.message.id, id);
    let Some(Handoff::Run { run, .. }) = sent.agent else {
        panic!("a settled agent takes the message as a run: {sent:?}");
    };
    assert_eq!(settled(&host, run).state, State::Succeeded);

    let again = send("Also check the docs").unwrap();
    assert_eq!(again.delivery.sent.message.id, id);
    assert!(
        matches!(again.agent, Some(Handoff::Run { run: same, .. }) if same == run),
        "{again:?}"
    );
    assert!(send("Something else").is_err(), "one ID names one message");
    assert_eq!(prompts(root), before + 1);
}

/// The daemon went away before its answer arrived, and the sender asks again
/// while an update installs. Refused, they would send it as a new one later.
#[test]
fn what_was_accepted_before_is_answered_while_an_update_installs() {
    if isolated("what_was_accepted_before_is_answered_while_an_update_installs").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let send = |request: &Submit| submit(&host, &Authority::default(), request.clone());
    let first = send(&request).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let follow_up = Submit {
        name: None,
        destination: Destination::Existing(first.agent.id),
        prompt: "Also check the docs".into(),
        idempotency_key: "follow-up".into(),
    };
    let second = send(&follow_up).unwrap();
    assert_eq!(settled(&host, second.run.id).state, State::Succeeded);
    let before = prompts(root);

    let runtime = root.join("update");
    std::fs::create_dir(&runtime).unwrap();
    let _courier = mailbox::Courier::start_in(&host, Some(runtime.clone())).unwrap();
    let fence = if crate::instance::IS_DEVELOPMENT {
        "cagents-development-ui.lock.update"
    } else {
        "cagents-ui.lock.update"
    };
    let fence = crate::instance::owned_file_lock(
        std::fs::File::create(runtime.join(fence)).unwrap(),
        libc::LOCK_EX,
    )
    .unwrap();
    for (known, run) in [(&request, first.run.id), (&follow_up, second.run.id)] {
        let again = send(known).unwrap();
        assert!(!again.created);
        assert_eq!(again.run.id, run);
        let mut other = known.clone();
        other.idempotency_key.push_str("-other");
        let refused = send(&other).unwrap_err();
        assert!(
            matches!(refused, AcceptanceError::UpdateInProgress),
            "{refused}"
        );
    }
    drop(fence);
    assert_eq!(prompts(root), before);
}

#[test]
fn a_message_to_a_settled_agent_starts_a_run_with_it() {
    use crate::agent_execution::{
        Lineage, Start,
        mailbox::{Handoff, State as Delivery},
    };
    if isolated("a_message_to_a_settled_agent_starts_a_run_with_it").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    request.name = Some("reviewer".into());
    let first = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let (bound, _) = status(&host, &Authority::default(), first.agent.id).unwrap();
    let session = bound.session.unwrap().id();

    let handed = deliver(&host, "reviewer".into(), "Review the result");
    assert_eq!(
        handed.delivery.sent.message.to.lineage,
        Some(Lineage(session))
    );
    let Some(Handoff::Run {
        agent,
        run,
        start: Start::Sent { resumed: false },
    }) = handed.agent
    else {
        panic!("a settled agent takes the message as a run now: {handed:?}");
    };
    assert_eq!(agent, first.agent.id);
    let run = settled(&host, run);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    // Its owner sees the work as the agent's latest run, not a turn no run
    // recorded.
    let (_, latest) = status(&host, &Authority::default(), agent).unwrap();
    assert_eq!(latest.id, run.id);
    let message = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .message(handed.delivery.sent.message.id)
        .unwrap()
        .unwrap();
    assert_eq!(message.state, Delivery::Delivered);
    assert_eq!(prompts(root), 2);
    assert_eq!(
        std::fs::read_to_string(root.join("spawns"))
            .unwrap()
            .lines()
            .count(),
        1,
        "the same provider took it"
    );
}

#[test]
fn an_update_keeps_a_sent_message_pending_until_delivery_can_resume() {
    if isolated("an_update_keeps_a_sent_message_pending_until_delivery_can_resume").is_some() {
        return;
    }
    assert_update_defers_delivery(true);
}

#[test]
fn an_update_defers_direct_agent_work_without_a_courier() {
    if isolated("an_update_defers_direct_agent_work_without_a_courier").is_some() {
        return;
    }
    assert_update_defers_delivery(false);
}

fn assert_update_defers_delivery(start_courier: bool) {
    use crate::{
        agent_execution::mailbox::{Handoff, Outgoing, State as Delivery, To},
        terminal_ipc::{ClientRequest, ProtocolErrorCode, ServerResponse},
    };
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let courier = start_courier.then(|| mailbox::Courier::start_with_update_fence(&host).unwrap());
    assert_eq!(host.services().mailbox().is_some(), start_courier);
    let agent_request = |operation| {
        crate::host::client::process_request(
            &host,
            0,
            ClientRequest::Agent {
                authority: Authority::default(),
                operation,
            },
        )
    };

    let guard = crate::instance::UiUpdateGuard::acquire().unwrap();
    let ServerResponse::Agent(Reply::Handed(handed)) =
        agent_request(Operation::Deliver(Outgoing {
            to: To::Session(first.agent.id.to_string()),
            body: "Review the result after the update".into(),
            wait_ms: None,
        }))
        .unwrap()
        .0
    else {
        panic!("expected a sent message receipt");
    };
    assert!(matches!(handed.agent, Some(Handoff::Held { agent, .. }) if agent == first.agent.id));
    let error = agent_request(Operation::Prompt {
        request: Submit {
            destination: Destination::Existing(first.agent.id),
            prompt: "A direct follow-up".into(),
            idempotency_key: "during-update".into(),
            ..request
        },
        interrupt: false,
    })
    .expect_err("new agent work was accepted during the update");
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(error.retryable);

    let registry = registry(&host).unwrap();
    let message = || {
        registry
            .lock()
            .unwrap()
            .message(handed.delivery.sent.message.id)
            .unwrap()
            .unwrap()
    };
    let latest = || {
        status(&host, &Authority::default(), first.agent.id)
            .unwrap()
            .1
    };
    let courier =
        courier.unwrap_or_else(|| mailbox::Courier::start_with_update_fence(&host).unwrap());
    courier.wake_and_wait_for_scan();
    assert_eq!(message().state, Delivery::Pending);
    assert_eq!(latest().id, first.run.id);
    assert_eq!(prompts(root), 1);

    drop(guard);
    eventually(
        || latest().id != first.run.id,
        "the saved message did not start a run",
    );
    assert_eq!(settled(&host, latest().id).state, State::Succeeded);
    courier.wake_and_wait_for_scan();
    assert_eq!(message().state, Delivery::Delivered);
    assert_eq!(
        prompts(root),
        2,
        "the saved message reached its provider once"
    );
}

/// An agent at work on a run, in a turn that takes messages now.
fn agent_taking_messages(host: &SharedHost, mut request: Submit, root: &Path) -> Accepted {
    std::fs::write(root.join("takes-steers"), "").unwrap();
    request.prompt = "HOLD_TAKING_MESSAGES".into();
    let accepted = submit(host, &Authority::default(), request).unwrap();
    // The run is accepted before its chat opens.
    eventually(|| root.join("turn-open").exists(), "the turn never opened");
    let handle = chat_handle(host, accepted.agent.id);
    eventually(
        || handle.courier_entry() == Some(chat::runtime::CourierEntry::Steer),
        "the turn never took messages",
    );
    eventually(
        || {
            status(host, &Authority::default(), accepted.agent.id)
                .unwrap()
                .1
                .state
                == State::Running
        },
        "the run never entered Running",
    );
    eventually(
        || {
            handle
                .snapshot(None)
                .is_some_and(|s| s.usage.input_tokens > 0)
        },
        "the turn's message_start never projected",
    );
    handle.command(chat::Command::LoadLater).unwrap();
    accepted
}

fn chat_handle(host: &SharedHost, agent: AgentId) -> chat::runtime::Handle {
    let (agent, _) = status(host, &Authority::default(), agent).unwrap();
    let Some(HostedSession::Chat(session)) = agent.session else {
        panic!("expected the agent's chat");
    };
    live_chat(host, &session).unwrap()
}

/// Every message the fake provider's open turn took, one frame a line.
fn steered(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join("steered-frames"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn message_state(
    host: &SharedHost,
    id: crate::model::MessageId,
) -> crate::agent_execution::mailbox::State {
    let registry = registry(host).unwrap();
    let registry = registry.lock().unwrap();
    registry.message(id).unwrap().unwrap().state
}

fn latest_run(host: &SharedHost, agent: AgentId) -> RunId {
    status(host, &Authority::default(), agent).unwrap().1.id
}

/// It arrives under its sender's name and ID, and the run it joins stays
/// whoever's asked for it: one run, one answer.
#[test]
fn a_message_reaches_an_agent_at_work_in_its_running_turn() {
    use crate::agent_execution::mailbox::{State as Delivery, Taken};
    if isolated("a_message_reaches_an_agent_at_work_in_its_running_turn").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = agent_taking_messages(&host, request, root);
    let agent = first.agent.id;
    // The sender hands it over by itself: a courier at work could take it
    // first, on any wake, and the sender would then hear nothing of the turn.
    mailbox::Courier::paused_for_test(&host).unwrap();

    let handed = deliver(&host, agent.to_string(), "Look at the other file");
    assert_eq!(handed.agent, None, "no run of its own: {handed:?}");
    assert_eq!(handed.delivery.taken, Some(Taken::Steered), "{handed:?}");
    let id = handed.delivery.sent.message.id;
    assert_eq!(message_state(&host, id), Delivery::Delivered);
    let taken = steered(root);
    assert_eq!(taken.len(), 1, "{taken:?}");
    assert!(taken[0].contains("Look at the other file"), "{taken:?}");
    assert!(
        taken[0].contains(&id.to_string()[..crate::model::MIN_ID_PREFIX]),
        "it is framed as a message, with the ID a reply names: {taken:?}"
    );
    assert_eq!(latest_run(&host, agent), first.run.id);
    let (_, run) = status(&host, &Authority::default(), agent).unwrap();
    assert_eq!(run.state, State::Running);

    // The next one goes into the same turn, whose end is the run's.
    let last = deliver(&host, agent.to_string(), "END_THE_TURN");
    assert_eq!(last.agent, None, "{last:?}");
    let ended = settled(&host, first.run.id);
    assert_eq!(ended.state, State::Succeeded, "{ended:?}");
    assert_eq!(ended.result.text, "SERVICE_RESULT_1");
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wake_and_wait_for_scan();
    assert_eq!(latest_run(&host, agent), first.run.id);
    assert_eq!(steered(root).len(), 2);
    assert_eq!(prompts(root), 1, "no message began a turn");
}

/// A question its sender waits on stays in the agent's inbox, where it ends
/// the agent's own wait, and holds back nothing sent after it.
#[test]
fn messages_that_wait_for_a_turn_arrive_in_it_together_past_a_question() {
    use crate::agent_execution::{
        Lineage,
        mailbox::{Message, Party, State as Delivery},
    };
    if isolated("messages_that_wait_for_a_turn_arrive_in_it_together_past_a_question").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = agent_taking_messages(&host, request, root);
    let agent = first.agent.id;
    let question = Message {
        id: crate::model::MessageId::new(),
        from: Party {
            lineage: Some(Lineage(TerminalId::new())),
            ..Party::user()
        },
        to: Party {
            lineage: Some(Lineage(chat_of(&host, agent))),
            ..Party::user()
        },
        reply_to: None,
        body: "Which file?".into(),
        wait_until_ms: Some(now() + 600_000),
        state: Delivery::Pending,
        created_ms: now(),
    };
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .keep_message_once(&question)
        .unwrap();
    let one = leaves_message(&host, agent, Party::user(), "The first note");
    let two = leaves_message(&host, agent, Party::user(), "The second note");
    let courier = mailbox::Courier::start(&host).unwrap();
    eventually(
        || {
            [one, two]
                .into_iter()
                .all(|id| message_state(&host, id) == Delivery::Delivered)
        },
        "the messages never reached the turn",
    );
    eventually(|| !steered(root).is_empty(), "the turn never took them");
    let taken = steered(root);
    assert_eq!(taken.len(), 1, "both arrive at once: {taken:?}");
    let first_note = taken[0].find("The first note").expect("the first message");
    let second_note = taken[0]
        .find("The second note")
        .expect("the second message");
    assert!(first_note < second_note, "{taken:?}");
    assert!(!taken[0].contains("Which file?"), "{taken:?}");
    assert_eq!(message_state(&host, question.id), Delivery::Pending);
    assert_eq!(latest_run(&host, agent), first.run.id);

    // Unread by the end of the turn, the question becomes the next run.
    deliver(&host, agent.to_string(), "END_THE_TURN");
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    eventually(
        || latest_run(&host, agent) != first.run.id,
        "the question never became a run",
    );
    assert_eq!(
        settled(&host, latest_run(&host, agent)).state,
        State::Succeeded
    );
    assert_eq!(prompts(root), 2);
    drop(courier);
}

/// What the provider gives back unread becomes the agent's next run, once.
#[test]
fn a_message_the_running_turn_drops_becomes_the_agents_next_run() {
    use crate::agent_execution::mailbox::State as Delivery;
    if isolated("a_message_the_running_turn_drops_becomes_the_agents_next_run").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let courier = mailbox::Courier::start(&host).unwrap();
    let first = agent_taking_messages(&host, request, root);
    let agent = first.agent.id;
    let handed = deliver(&host, agent.to_string(), "DROP_IT");
    assert_eq!(handed.agent, None, "{handed:?}");
    let id = handed.delivery.sent.message.id;
    eventually(
        || message_state(&host, id) == Delivery::Pending,
        "the dropped message never came back",
    );
    courier.wake_and_wait_for_scan();
    assert_eq!(steered(root).len(), 1, "that turn is not asked again");
    assert_eq!(latest_run(&host, agent), first.run.id);

    super::interrupt(&host, &Authority::default(), agent, false).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Cancelled);
    eventually(
        || latest_run(&host, agent) != first.run.id,
        "the message never became a run",
    );
    let next = settled(&host, latest_run(&host, agent));
    assert_eq!(next.state, State::Succeeded, "{next:?}");
    assert_eq!(message_state(&host, id), Delivery::Delivered);
    assert_eq!(prompts(root), 2, "it arrived once");
}

/// Claude Code holds a message for the turn's next step. Where the turn ends
/// first, it goes on with the message in a turn of its own, which answers no
/// run and changes nothing of the one that ended.
#[test]
fn a_message_the_turn_ended_before_leaves_the_run_its_own_answer() {
    use crate::agent_execution::mailbox::{State as Delivery, Taken};
    if isolated("a_message_the_turn_ended_before_leaves_the_run_its_own_answer").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    std::fs::write(root.join("takes-steers"), "").unwrap();
    let first = busy_agent(&host, request, root);
    let agent = first.agent.id;
    let handle = chat_handle(&host, agent);
    eventually(
        || handle.courier_entry() == Some(chat::runtime::CourierEntry::Steer),
        "the turn never took messages",
    );
    eventually(
        || status(&host, &Authority::default(), agent).unwrap().1.state == State::Running,
        "the run never entered Running",
    );
    handle.command(chat::Command::LoadLater).unwrap();
    // As above, only the sender hands it over.
    mailbox::Courier::paused_for_test(&host).unwrap();
    let handed = deliver(&host, agent.to_string(), "After all, stop");
    assert_eq!(handed.agent, None, "{handed:?}");
    assert_eq!(handed.delivery.taken, Some(Taken::NextStep), "{handed:?}");
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    let ended = settled(&host, first.run.id);
    assert_eq!(ended.state, State::Succeeded, "{ended:?}");
    assert_eq!(ended.result.text, "SERVICE_RESULT_1");
    eventually(|| prompts(root) == 2, "Claude never went on with it");
    eventually(|| handle.is_idle(), "that turn never ended");
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wake_and_wait_for_scan();
    let id = handed.delivery.sent.message.id;
    assert_eq!(message_state(&host, id), Delivery::Delivered);
    assert_eq!(latest_run(&host, agent), first.run.id);
    assert_eq!(settled(&host, first.run.id), ended);
    assert_eq!(prompts(root), 2, "it arrived once");
}

/// One that waits on its inbox, as `cagents agent wait` does, finds it there:
/// steered, it would arrive only once that wait was over.
#[test]
fn a_message_ends_the_wait_of_an_agent_that_watches_its_inbox() {
    use crate::agent_execution::mailbox::{Inbox, State as Delivery};
    if isolated("a_message_ends_the_wait_of_an_agent_that_watches_its_inbox").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let courier = mailbox::Courier::start(&host).unwrap();
    let first = agent_taking_messages(&host, request, root);
    let agent = first.agent.id;
    let reader = agent_authority(&host, agent);
    let query = Inbox {
        all: false,
        replies_to: None,
    };
    assert!(
        mailbox::inbox(&host, &reader, query.clone())
            .unwrap()
            .is_empty()
    );
    let handed = deliver(&host, agent.to_string(), "Stop waiting");
    assert_eq!((handed.agent, handed.delivery.taken), (None, None));
    let id = handed.delivery.sent.message.id;
    let read = mailbox::inbox(&host, &reader, query).unwrap();
    assert_eq!(read.iter().map(|read| read.id).collect::<Vec<_>>(), [id]);
    assert_eq!(message_state(&host, id), Delivery::Read);

    // One that looks no more hears the next in its turn.
    let next = deliver(&host, agent.to_string(), "Go on");
    let id = next.delivery.sent.message.id;
    eventually(
        || message_state(&host, id) == Delivery::Delivered,
        "the message never reached the turn",
    );
    eventually(|| steered(root).len() == 1, "the turn never took it");
    assert_eq!(latest_run(&host, agent), first.run.id);
    drop(courier);
}

/// A daemon that died after it claimed a message for the turn, and before
/// that had it, leaves it to the next one, which gives it to the same turn.
#[test]
fn a_message_a_lost_daemon_claimed_reaches_the_running_turn_once() {
    use crate::agent_execution::mailbox::{Party, State as Delivery};
    if isolated("a_message_a_lost_daemon_claimed_reaches_the_running_turn_once").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = agent_taking_messages(&host, request, root);
    let agent = first.agent.id;
    let id = leaves_message(&host, agent, Party::user(), "From before the crash");
    let session = chat_of(&host, agent);
    let claimed = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .deliver_messages(&[id], session, now(), uuid::Uuid::new_v4())
        .unwrap();
    assert_eq!(claimed.ids, [id]);
    let courier = mailbox::Courier::start(&host).unwrap();
    eventually(|| !steered(root).is_empty(), "the message was lost");
    eventually(
        || message_state(&host, id) == Delivery::Delivered,
        "the message was never settled",
    );
    courier.wake_and_wait_for_scan();
    let taken = steered(root);
    assert_eq!(taken.len(), 1, "{taken:?}");
    assert!(taken[0].contains("From before the crash"), "{taken:?}");
    assert_eq!(latest_run(&host, agent), first.run.id);
}

/// Feedback for a session carries the person's own words with no frame, so it
/// waits for a turn of its own rather than pass for the run's prompt.
#[test]
fn feedback_in_the_persons_words_waits_for_the_run_to_end() {
    use crate::agent_execution::{
        Lineage,
        mailbox::{Message, Party, State as Delivery},
    };
    if isolated("feedback_in_the_persons_words_waits_for_the_run_to_end").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let courier = mailbox::Courier::start(&host).unwrap();
    let first = agent_taking_messages(&host, request, root);
    let agent = first.agent.id;
    let session = chat_of(&host, agent);
    let feedback = Message {
        id: crate::model::MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(Lineage(session)),
            ..Party::user()
        },
        reply_to: None,
        body: "Please rename the test".into(),
        wait_until_ms: None,
        state: Delivery::Pending,
        created_ms: now(),
    };
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .post_exact_user_message(&feedback, session)
        .unwrap();
    courier.wake_and_wait_for_scan();
    assert_eq!(message_state(&host, feedback.id), Delivery::Pending);
    assert!(steered(root).is_empty());

    deliver(&host, agent.to_string(), "END_THE_TURN");
    let ended = settled(&host, first.run.id);
    assert_eq!(ended.state, State::Succeeded, "{ended:?}");
    eventually(
        || message_state(&host, feedback.id) == Delivery::Delivered,
        "the feedback never arrived",
    );
    eventually(|| prompts(root) == 2, "the feedback began no turn");
    assert_eq!(steered(root).len(), 1);
}

#[test]
fn a_message_to_a_busy_agent_becomes_its_next_run_when_the_run_settles() {
    use crate::agent_execution::{
        Start,
        mailbox::{Handoff, State as Delivery},
    };
    if isolated("a_message_to_a_busy_agent_becomes_its_next_run_when_the_run_settles").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = busy_agent(&host, request, root);
    let courier = mailbox::Courier::start(&host).unwrap();

    let handed = deliver(&host, first.agent.id.to_string(), "After your run");
    let Some(Handoff::Run {
        agent,
        run: queued,
        start: Start::Queued {
            behind: Some(behind),
        },
    }) = handed.agent
    else {
        panic!("a busy agent queues the message as its next run: {handed:?}");
    };
    assert_eq!((agent, behind), (first.agent.id, first.run.id));
    let message = |host: &SharedHost| {
        registry(host)
            .unwrap()
            .lock()
            .unwrap()
            .message(handed.delivery.sent.message.id)
            .unwrap()
            .unwrap()
    };
    // The run has the message; it waits unsent, interrupting nothing.
    assert_eq!(message(&host).state, Delivery::Delivered);
    courier.wake_and_wait_for_scan();
    assert!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_run_is_queued(queued)
            .unwrap()
    );
    assert_eq!(prompts(root), 1, "nothing interrupts");

    std::fs::write(root.join("cleanup-release"), "").unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let next = settled(&host, queued);
    assert_eq!(next.state, State::Succeeded, "{next:?}");
    assert_eq!(prompts(root), 2);
    drop(courier);
}

#[test]
fn a_message_waiting_as_a_run_goes_after_the_persons_followups() {
    use crate::agent_execution::{Start, mailbox::Handoff};
    if isolated("a_message_waiting_as_a_run_goes_after_the_persons_followups").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = busy_agent(&host, request, root);
    let courier = mailbox::Courier::start(&host).unwrap();
    let handed = deliver(&host, first.agent.id.to_string(), "After your run");
    let Some(Handoff::Run {
        run: queued,
        start: Start::Queued { .. },
        ..
    }) = handed.agent
    else {
        panic!("a busy agent queues the message as its next run: {handed:?}");
    };
    let HostedSession::Chat(session) = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(first.agent.id)
        .unwrap()
        .session
        .unwrap()
    else {
        unreachable!()
    };
    super::super::chat::process(
        &host,
        17,
        ClientRequest::ChatAttach {
            session: session.clone(),
        },
    )
    .unwrap();
    let holds = |held| {
        super::super::chat::process(
            &host,
            17,
            ClientRequest::ChatHoldsFollowups {
                chat_id: session.id,
                held,
            },
        )
        .unwrap()
    };
    // The person writes a follow-up during the run; when it ends, the
    // window sends it before the message's run starts.
    holds(true);
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    eventually(
        || {
            host.lock()
                .unwrap()
                .chats
                .get(&session.id)
                .is_some_and(|record| record.handle().is_idle())
        },
        "the conversation never became idle",
    );
    courier.wake_and_wait_for_scan();
    assert!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_run_is_queued(queued)
            .unwrap(),
        "the message's run waits for the person's follow-up"
    );
    assert_eq!(prompts(root), 1);

    holds(false);
    let next = settled(&host, queued);
    assert_eq!(next.state, State::Succeeded, "{next:?}");
    assert_eq!(prompts(root), 2);
    drop(courier);
}

#[test]
fn messages_and_follow_ups_reach_an_agent_in_the_order_they_were_accepted() {
    use crate::agent_execution::{
        Start,
        mailbox::{Handoff, Outgoing, State as Delivery, To},
    };
    if isolated("messages_and_follow_ups_reach_an_agent_in_the_order_they_were_accepted").is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = busy_agent(&host, request.clone(), root);
    let agent = first.agent.id;

    // A message left without being handed over, as when the courier has not
    // reached it yet.
    let Reply::Delivered(earlier) = process(
        &host,
        Authority::default(),
        Operation::Send(Outgoing {
            to: To::Session(agent.to_string()),
            body: "First".into(),
            wait_ms: None,
        }),
    )
    .unwrap() else {
        panic!("expected a sent receipt");
    };
    let earlier = earlier.sent.message.id;
    // A later one waits behind it, rather than overtaking it.
    let later = deliver(&host, agent.to_string(), "Second");
    assert_eq!(later.agent, Some(Handoff::Behind { agent }));
    let message = |id| {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .message(id)
            .unwrap()
            .unwrap()
            .state
    };
    assert_eq!(message(later.delivery.sent.message.id), Delivery::Pending);

    // A follow-up accepted after both hands them over first, in order, and
    // waits behind them.
    let Reply::Prompted { accepted, start } = process(
        &host,
        Authority::default(),
        Operation::Prompt {
            request: Submit {
                destination: Destination::Existing(agent),
                prompt: "Third".into(),
                idempotency_key: "ordered-follow-up".into(),
                ..request
            },
            interrupt: false,
        },
    )
    .unwrap() else {
        panic!("expected a prompted receipt");
    };
    assert_eq!(
        start,
        Start::Queued {
            behind: Some(first.run.id)
        }
    );
    for id in [earlier, later.delivery.sent.message.id] {
        assert_eq!(message(id), Delivery::Delivered);
    }
    let store = registry(&host).unwrap();
    let keys = |runs: &[crate::agent_execution::Run]| -> Vec<String> {
        let store = store.lock().unwrap();
        runs.iter()
            .map(|run| store.agent_request(run.id).unwrap().idempotency_key)
            .collect()
    };
    let queue = store.lock().unwrap().unfinished_agent_runs(agent).unwrap();
    let key = crate::host::model::MESSAGE_RUN_KEY;
    assert_eq!(
        keys(&queue[1..]),
        [
            format!("{key}{earlier}"),
            format!("{key}{}", later.delivery.sent.message.id),
            "ordered-follow-up".into(),
        ]
    );

    // They run in that order once the current run ends.
    let courier = mailbox::Courier::start(&host).unwrap();
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    let ran: Vec<_> = queue.iter().map(|run| settled(&host, run.id)).collect();
    assert!(
        ran.iter().all(|run| run.state == State::Succeeded),
        "{ran:?}"
    );
    assert_eq!(ran.last().unwrap().id, accepted.run.id);
    let started: Vec<_> = ran.iter().map(|run| run.started_ms.unwrap()).collect();
    assert!(started.is_sorted(), "{started:?}");
    assert_eq!(prompts(root), 4);
    drop(courier);
}

#[test]
fn a_prompt_for_a_busy_agent_waits_unsent_and_runs_when_the_run_settles() {
    use crate::agent_execution::Start;
    if isolated("a_prompt_for_a_busy_agent_waits_unsent_and_runs_when_the_run_settles").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = busy_agent(&host, request.clone(), root);
    let courier = mailbox::Courier::start(&host).unwrap();
    let follow_up = Submit {
        destination: Destination::Existing(first.agent.id),
        prompt: "Next".into(),
        idempotency_key: "busy-follow-up".into(),
        ..request
    };
    let prompt = |follow_up: Submit| {
        let Reply::Prompted { accepted, start } = process(
            &host,
            Authority::default(),
            Operation::Prompt {
                request: follow_up,
                interrupt: false,
            },
        )
        .unwrap() else {
            panic!("expected a prompted receipt");
        };
        (accepted, start)
    };
    let (queued, start) = prompt(follow_up.clone());
    assert_eq!(
        start,
        Start::Queued {
            behind: Some(first.run.id)
        }
    );
    assert_eq!(queued.run.state, State::Accepted);
    // A retry whose answer was lost says the same.
    let (retried, start) = prompt(follow_up);
    assert_eq!((retried.run.id, retried.created), (queued.run.id, false));
    assert!(matches!(start, Start::Queued { .. }), "{start:?}");
    courier.wake_and_wait_for_scan();
    assert_eq!(prompts(root), 1, "the queued prompt was not sent early");

    std::fs::write(root.join("cleanup-release"), "").unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let next = settled(&host, queued.run.id);
    assert_eq!(next.state, State::Succeeded, "{next:?}");
    assert_eq!(prompts(root), 2);
    drop(courier);
}

/// Neither a follow-up for an idle agent nor a new agent is lost to its caller
/// because every agent slot is taken: each starts by itself once another run
/// ends.
#[test]
fn a_prompt_past_the_agent_limit_waits_unsent_and_runs_when_a_slot_frees() {
    use crate::agent_execution::{WAITS_FOR_SLOT, concurrency::Setting};
    if isolated("a_prompt_past_the_agent_limit_waits_unsent_and_runs_when_a_slot_frees").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let idle = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, idle.run.id).state, State::Succeeded);
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .use_concurrency(Setting::fixed(1));
    let other = Submit {
        idempotency_key: "takes-the-slot".into(),
        ..request.clone()
    };
    let busy = busy_agent(&host, other, root);
    let sent = prompts(root);

    let courier = mailbox::Courier::start(&host).unwrap();
    let (waiting, start) = super::prompt(
        &host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(idle.agent.id),
            prompt: "Next".into(),
            idempotency_key: "past-the-limit".into(),
            ..request.clone()
        },
        false,
    )
    .unwrap();
    assert_eq!(start, Start::Queued { behind: None });
    assert_eq!(
        waiting.run.result.diagnostic.as_deref(),
        Some(WAITS_FOR_SLOT)
    );
    let new = Submit {
        idempotency_key: "new-agent".into(),
        ..request
    };
    let new = submit(&host, &Authority::default(), new).unwrap();
    assert_eq!(new.run.result.diagnostic.as_deref(), Some(WAITS_FOR_SLOT));
    courier.wake_and_wait_for_scan();
    assert_eq!(prompts(root), sent, "it was sent without a slot");

    std::fs::write(root.join("cleanup-release"), "").unwrap();
    assert_eq!(settled(&host, busy.run.id).state, State::Succeeded);
    for waited in [waiting.run.id, new.run.id] {
        let ran = settled(&host, waited);
        assert_eq!(ran.state, State::Succeeded, "{ran:?}");
        assert_eq!(ran.result.diagnostic, None);
    }
    assert_eq!(prompts(root), sent + 2);
    drop(courier);
}

/// With every agent slot taken, asking an idle agent whose queued prompt waits
/// for a slot wakes the courier and starts that prompt and then the question
/// past the limit without waiting for unrelated runs to end.
#[test]
fn a_question_behind_a_slot_waiting_prompt_starts_both_past_the_limit() {
    use crate::agent_execution::{
        WAITS_FOR_SLOT,
        concurrency::Setting,
        mailbox::{Handoff, Outgoing, To},
    };
    if isolated("a_question_behind_a_slot_waiting_prompt_starts_both_past_the_limit").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let helper = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, helper.run.id).state, State::Succeeded);
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .use_concurrency(Setting::fixed(1));
    let other = Submit {
        idempotency_key: "takes-the-slot".into(),
        ..request.clone()
    };
    let busy = busy_agent(&host, other, root);
    let sent = prompts(root);

    let courier = mailbox::Courier::start(&host).unwrap();
    let (waiting, start) = super::prompt(
        &host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(helper.agent.id),
            prompt: "Do this next".into(),
            idempotency_key: "past-the-limit".into(),
            ..request.clone()
        },
        false,
    )
    .unwrap();
    assert_eq!(start, Start::Queued { behind: None });
    assert_eq!(
        waiting.run.result.diagnostic.as_deref(),
        Some(WAITS_FOR_SLOT)
    );
    let bystander = submit(
        &host,
        &Authority::default(),
        Submit {
            idempotency_key: "bystander".into(),
            ..request
        },
    )
    .unwrap();
    assert_eq!(
        bystander.run.result.diagnostic.as_deref(),
        Some(WAITS_FOR_SLOT)
    );
    courier.wake_and_wait_for_scan();
    assert_eq!(prompts(root), sent, "nothing starts without a slot");

    let asked = mailbox::hand(
        &host,
        &Authority::default(),
        Outgoing {
            to: To::Session(helper.agent.id.to_string()),
            body: "Which one?".into(),
            wait_ms: Some(60_000),
        },
    )
    .unwrap();
    assert_eq!(
        asked.agent,
        Some(Handoff::Waiting {
            agent: helper.agent.id,
            behind: Some(waiting.run.id),
        })
    );

    // Without releasing `busy`, both the queued prompt and the question behind
    // it run past the limit, while the unrelated bystander still waits.
    let ran = settled(&host, waiting.run.id);
    assert_eq!(ran.state, State::Succeeded, "{ran:?}");
    assert_eq!(ran.result.diagnostic, None);
    eventually(
        || prompts(root) == sent + 2,
        "the question behind the queued prompt never ran",
    );
    let question_id = asked.delivery.sent.message.id;
    let question_key = format!("{}{question_id}", crate::agent_execution::MESSAGE_RUN_KEY);
    let question_run = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .submitted(&Origin::User, &question_key)
        .unwrap()
        .expect("the question became a run")
        .accepted
        .run
        .id;
    assert_eq!(settled(&host, question_run).state, State::Succeeded);
    assert!(waits_for_slot(&host, bystander.run.id));

    std::fs::write(root.join("cleanup-release"), "").unwrap();
    assert_eq!(settled(&host, busy.run.id).state, State::Succeeded);
    assert_eq!(settled(&host, bystander.run.id).state, State::Succeeded);
    drop(courier);
}

/// Lets the person have one agent run at once, which another agent has. The
/// run is never sent, so nothing but the test ends it.
fn take_the_only_slot(host: &SharedHost, request: &Submit) -> Accepted {
    use crate::agent_execution::concurrency::Setting;
    let registry = registry(host).unwrap();
    let mut registry = registry.lock().unwrap();
    registry.use_concurrency(Setting::fixed(1));
    registry
        .submit_agent(
            &Origin::User,
            &Submit {
                idempotency_key: "takes-the-slot".into(),
                ..request.clone()
            },
            now(),
        )
        .unwrap()
}

/// Starts a run of a saved command with `request`, as one accepted on
/// `account` over a refused other, with the note `unlisted`.
pub(super) fn run_command(
    host: &SharedHost,
    request: Submit,
    account: &Account,
    (reason, window): (
        crate::commands::RoutingReason,
        Option<crate::account::routing::ScoredWindow>,
    ),
    unlisted: Option<&str>,
) -> crate::commands::RunSummary {
    use crate::commands::{
        Accepts, Accounts, Definition, RefusalReason, RefusedCandidate, RoutingDecision,
        RunOutcome, RunRequest, Session, Variant,
    };
    let command = uuid::Uuid::new_v4();
    let (existing, project) = {
        let store = registry(host).unwrap();
        let mut store = store.lock().unwrap();
        store
            .create_command(
                command,
                Definition {
                    name: "Tidy up".into(),
                    description: String::new(),
                    accepts: Accepts::Nothing,
                    prompt: "Tidy up".into(),
                    input_label: None,
                    variants: vec![Variant {
                        provider: account.provider,
                        model: None,
                        reasoning_effort: None,
                        permission_mode: None,
                    }],
                    accounts: Accounts::Auto,
                    session: Session::Background,
                },
            )
            .unwrap();
        match &request.destination {
            Destination::New(spec) => (None, spec.target.repository.clone()),
            Destination::Existing(agent) => {
                let spec = store.agent(*agent).unwrap().spec;
                (Some(*agent), spec.target.repository)
            }
            Destination::Saved(..) => unreachable!(),
        }
    };
    let routing = RoutingDecision {
        provider: account.provider,
        account: account.id(),
        model: None,
        reason,
        effort: None,
        variant_index: 0,
        window,
        refused: vec![RefusedCandidate {
            provider: account.provider,
            account: None,
            variant_index: 0,
            reason: RefusalReason::PermissionDenied,
        }],
    };
    let launch = match &request.destination {
        Destination::New(spec) => {
            let accounts = account_selection::AccountSelection::current(host).unwrap();
            let reservations = Arc::clone(host.account_reservations());
            let reserved = account_selection::Routing::lock(&reservations).reserve(
                account,
                accounts.proposal().autonomous,
                accounts.now(),
                None,
            );
            let spec = Spec {
                account: Some(account.id()),
                ..spec.clone()
            };
            Some((spec, reserved))
        }
        _ => None,
    };
    let asked = RunRequest {
        command,
        revision: 1,
        subject: None,
        input: None,
        project: None,
        agent: existing,
        account: None,
        idempotency_key: uuid::Uuid::new_v4(),
    };
    let prepared = crate::host::model::command_runs::Prepared {
        request: &asked,
        subject: None,
        project: &project,
        place: &project,
        session: Session::Background,
        routing: Some(&routing),
        unlisted,
        continued_in_background: false,
        remember_project: None,
        existing_ceilings: &[],
    };
    let outcome = submit_command(
        host,
        &Origin::User,
        request,
        &prepared,
        launch,
        Default::default(),
        None,
    )
    .unwrap();
    let RunOutcome::Started(run) = outcome else {
        panic!("{outcome:?}");
    };
    run
}

/// What the command's `run` is recorded as now.
pub(super) fn command_run(host: &SharedHost, run: RunId) -> crate::commands::RunSummary {
    let store = registry(host).unwrap();
    let store = store.lock().unwrap();
    store.command_run(&Origin::User, run).unwrap().summary
}

fn waits_for_slot(host: &SharedHost, run: RunId) -> bool {
    let registry = registry(host).unwrap();
    let registry = registry.lock().unwrap();
    registry.agent_run_waits_for_slot(run).unwrap()
}

/// A new agent whose channel is deleted while it waits for a slot has nowhere
/// to start, and says so rather than wait for good.
#[test]
fn a_new_agent_that_waits_for_a_slot_ends_with_its_channel() {
    if isolated("a_new_agent_that_waits_for_a_slot_ends_with_its_channel").is_some() {
        return;
    }
    let (host, request, _path) = fixture();
    take_the_only_slot(&host, &request);
    let waiting = submit(
        &host,
        &Authority::default(),
        Submit {
            idempotency_key: "new-agent".into(),
            ..request
        },
    )
    .unwrap();
    assert!(waits_for_slot(&host, waiting.run.id));
    let others = |accepted: &Accepted| accepted.agent.id != waiting.agent.id;
    assert!(super::start_queued(&host, others).unwrap());
    assert!(waits_for_slot(&host, waiting.run.id));

    let crate::agent_execution::Placement::Channel(channel) = waiting.agent.placement else {
        panic!("a new agent goes in a channel");
    };
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .apply(&crate::workspace_model::ModelEdit::DeleteChannel { id: channel })
        .unwrap();
    super::start_queued(&host, others).unwrap();
    let ended = settled(&host, waiting.run.id);
    assert_eq!(ended.state, State::Failed);
    assert_eq!(
        ended.result.diagnostic.as_deref(),
        Some("Not started: The channel is no longer open")
    );
}

/// An account isn't removed from under an agent that waits to start on it,
/// whoever chose the account, and no agent is accepted on it meanwhile.
#[test]
fn an_account_is_not_removed_while_an_agent_waits_to_start_on_it() {
    use super::account_selection::tests::Accounts;
    use crate::{
        account::{UsageStatus, remote::Operation as Lifecycle},
        host::AccountReservation,
    };
    if isolated("an_account_is_not_removed_while_an_agent_waits_to_start_on_it").is_some() {
        return;
    }
    let (host, request, _path) = fixture();
    let accounts = Accounts::of(Provider::Claude);
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    accounts.keep(&accounts.other, UsageStatus::Ok, 0.1);
    take_the_only_slot(&host, &request);
    let ask = |key: &str, named: Option<&Account>| {
        let mut request = Submit {
            name: Some(key.into()),
            idempotency_key: key.into(),
            ..request.clone()
        };
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.account = named.map(Account::id);
        submit(&host, &Authority::default(), request)
    };
    let archive = |account: &Account| {
        AccountReservation::for_operation(
            &host,
            &Lifecycle::Archive {
                id: account.id(),
                move_to: None,
            },
        )
    };
    for (key, named, account) in [
        ("picked", None, &accounts.default),
        ("named", Some(&accounts.other), &accounts.other),
    ] {
        let waiting = ask(key, named).unwrap();
        assert!(waits_for_slot(&host, waiting.run.id));
        assert_eq!(waiting.agent.spec.account, Some(account.id()));
        let Err(refused) = archive(account) else {
            panic!("the account was let go of under its agent");
        };
        assert!(refused.retryable, "{refused:?}");
        let close = format!("`cagents agent close {}`", waiting.agent.id);
        let title = {
            let registry = registry(&host).unwrap();
            let registry = registry.lock().unwrap();
            let channel = waiting.agent.channel().unwrap();
            registry.channel(channel).unwrap().unwrap().title
        };
        let shown = format!("in the channel “{title}” is waiting to start");
        for said in [key, &close, &shown] {
            assert!(refused.message.contains(said), "{refused:?}");
        }
        assert!(waits_for_slot(&host, waiting.run.id), "it still waits");
        let second_name = format!("{key}-second");
        let second = ask(&second_name, Some(account)).unwrap();
        let refused = archive(account).err().unwrap().message;
        assert!(refused.starts_with("2 agents are waiting"), "{refused}");
        let close_second = format!("`cagents agent close {}`", second.agent.id);
        for said in [key, second_name.as_str(), &close, &close_second] {
            assert!(refused.contains(said), "{refused}");
        }
        process(
            &host,
            Authority::default(),
            Operation::Close(second.agent.id),
        )
        .unwrap();

        process(
            &host,
            Authority::default(),
            Operation::Close(waiting.agent.id),
        )
        .unwrap();
        let removing = archive(account).unwrap();
        let late = ask("late", Some(account)).unwrap_err().to_string();
        assert!(late.contains("being removed"), "{late}");
        drop(removing);
    }
}

/// An agent that a killed daemon left with its launch reserved can't be
/// closed. Its run was interrupted, so it keeps no account from being removed.
/// One with a prompt queued for its conversation does, though no pane shows it.
#[test]
fn an_account_is_kept_for_an_agents_unfinished_work_only() {
    use super::account_selection::tests::Accounts;
    use crate::{account::remote::Operation as Lifecycle, host::AccountReservation};
    if isolated("an_account_is_kept_for_an_agents_unfinished_work_only").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let accounts = Accounts::of(Provider::Claude);
    let account = &accounts.other;
    let archive = || {
        AccountReservation::for_operation(
            &host,
            &Lifecycle::Archive {
                id: account.id(),
                move_to: None,
            },
        )
    };
    let session = || {
        HostedSession::Chat(chat::Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Claude,
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                recipe: crate::model::LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: path.parent().unwrap().join("project"),
                    environment: [(
                        "CLAUDE_CONFIG_DIR".to_owned(),
                        account.resolved_home().unwrap().display().to_string(),
                    )]
                    .into(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        })
    };
    let registry = registry(&host).unwrap();
    let accept = |key: &str| {
        let mut request = Submit {
            name: Some(key.into()),
            idempotency_key: key.into(),
            ..request.clone()
        };
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.account = Some(account.id());
        registry
            .lock()
            .unwrap()
            .submit_agent(&Origin::User, &request, now())
            .unwrap()
    };

    let lost = accept("lost");
    {
        let mut registry = registry.lock().unwrap();
        assert!(registry.claim_agent_dispatch(&lost, now()).unwrap());
        registry
            .reserve_agent_launch(lost.agent.id, &session())
            .unwrap();
        registry.interrupt_unproven_agent_runs(now()).unwrap();
        assert_eq!(
            registry.agent_run(lost.run.id).unwrap().state,
            State::Interrupted
        );
        assert!(
            registry
                .active_agents()
                .unwrap()
                .iter()
                .any(|agent| agent.id == lost.agent.id),
            "its launch is still reserved"
        );
    }
    drop(archive().unwrap());

    let queued = accept("queued");
    registry
        .lock()
        .unwrap()
        .bind_agent(queued.agent.id, None, session())
        .unwrap();
    let refused = archive().err().unwrap();
    assert!(refused.retryable, "{refused:?}");
    for said in ["queued", "still has work to do on this account"] {
        assert!(refused.message.contains(said), "{refused:?}");
    }
}

/// A saved command starts no agent on an account being removed, not even one
/// that would only wait for a slot.
#[test]
fn a_saved_command_is_refused_on_an_account_being_removed() {
    use super::account_selection::tests::Accounts;
    use crate::{
        account::{UsageStatus, remote::Operation as Lifecycle},
        commands::{
            Accepts, Accounts as Choice, Definition, Request, Response, RunError, RunRequest,
            Session, Variant,
        },
        host::AccountReservation,
    };
    use uuid::Uuid;
    if isolated("a_saved_command_is_refused_on_an_account_being_removed").is_some() {
        return;
    }
    let (host, original, _path) = fixture();
    let accounts = Accounts::of(Provider::Claude);
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    accounts.keep(&accounts.other, UsageStatus::Ok, 0.1);
    take_the_only_slot(&host, &original);
    let Destination::New(spec) = original.destination else {
        unreachable!()
    };
    let request = |operation| {
        let ServerResponse::Command(response) = super::super::client::process_request(
            &host,
            1,
            ClientRequest::Command {
                authority: Authority::default(),
                operation,
            },
        )
        .unwrap()
        .0
        else {
            panic!("expected a saved command reply");
        };
        response
    };
    let command = Uuid::new_v4();
    let created = request(Request::Create {
        request: command,
        definition: Definition {
            name: "Read".into(),
            description: String::new(),
            accepts: Accepts::Nothing,
            prompt: "Read the owned fixture".into(),
            input_label: None,
            variants: vec![Variant {
                provider: Provider::Claude,
                model: None,
                reasoning_effort: None,
                permission_mode: None,
            }],
            accounts: Choice::Auto,
            session: Session::Background,
        },
    });
    assert!(matches!(created, Response::Command(_)), "{created:?}");
    let run = || {
        request(Request::Run(RunRequest {
            command,
            revision: 1,
            subject: None,
            input: None,
            project: Some(spec.target.repository.clone()),
            agent: None,
            idempotency_key: Uuid::new_v4(),
            account: Some(accounts.other.id()),
        }))
    };
    let removing = AccountReservation::for_operation(
        &host,
        &Lifecycle::Archive {
            id: accounts.other.id(),
            move_to: None,
        },
    )
    .unwrap();
    let refused = run();
    assert!(
        matches!(&refused, Response::Refused(RunError::Unavailable(why))
            if why.contains("being removed")),
        "{refused:?}"
    );
    drop(removing);
    let accepted = run();
    assert!(matches!(accepted, Response::Run(_)), "{accepted:?}");
}

/// Raising the limit changes no run, so the courier has to look by itself.
#[test]
fn a_raised_agent_limit_starts_what_waits_for_a_slot() {
    if isolated("a_raised_agent_limit_starts_what_waits_for_a_slot").is_some() {
        return;
    }
    let (host, request, _path) = fixture();
    let idle = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, idle.run.id).state, State::Succeeded);
    take_the_only_slot(&host, &request);
    let (waiting, start) = super::prompt(
        &host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(idle.agent.id),
            idempotency_key: "waits".into(),
            ..request
        },
        false,
    )
    .unwrap();
    assert_eq!(start, Start::Queued { behind: None });
    let other_agents = |accepted: &Accepted| accepted.agent.id != idle.agent.id;
    assert!(
        super::start_queued(&host, other_agents).unwrap(),
        "the courier must look again without an edge"
    );
    assert!(waits_for_slot(&host, waiting.run.id));

    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .use_concurrency(crate::agent_execution::concurrency::Setting::fixed(2));
    assert!(!super::start_queued(&host, other_agents).unwrap());
    let ran = settled(&host, waiting.run.id);
    assert_eq!(ran.state, State::Succeeded, "{ran:?}");
}

/// A prompt that waits for a slot does so before its agent's conversation is
/// opened again, and can still be taken back.
#[test]
fn an_interrupt_withdraws_a_prompt_that_waits_for_a_slot_without_a_process() {
    if isolated("an_interrupt_withdraws_a_prompt_that_waits_for_a_slot_without_a_process").is_some()
    {
        return;
    }
    let (host, request, _path) = fixture();
    let idle = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, idle.run.id).state, State::Succeeded);
    super::super::finish_chat_shutdown(&host).unwrap();
    take_the_only_slot(&host, &request);
    let prompt = |key: &str| {
        super::prompt(
            &host,
            &Authority::default(),
            Submit {
                destination: Destination::Existing(idle.agent.id),
                idempotency_key: key.into(),
                ..request.clone()
            },
            false,
        )
        .unwrap()
    };
    let (waiting, start) = prompt("withdrawn");
    assert_eq!(start, Start::Queued { behind: None });
    process(
        &host,
        Authority::default(),
        Operation::Control {
            agent: idle.agent.id,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    )
    .unwrap();
    let ended = settled(&host, waiting.run.id);
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.result.diagnostic.as_deref(), Some(super::WITHDRAWN));

    // Closing the agent ends one too, which then promises nothing.
    let (waiting, _) = prompt("closes");
    assert!(waits_for_slot(&host, waiting.run.id));
    close(&host, &Authority::default(), idle.agent.id).unwrap();
    let ended = settled(&host, waiting.run.id);
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.result.diagnostic, None);
}

/// As while its conversation is opened again, with a slot to run in.
#[test]
fn an_interrupt_withdraws_a_prompt_while_no_process_runs() {
    if isolated("an_interrupt_withdraws_a_prompt_while_no_process_runs").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let idle = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, idle.run.id).state, State::Succeeded);
    super::super::finish_chat_shutdown(&host).unwrap();
    let waiting = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .submit_agent_next(
            &Origin::User,
            &Submit {
                destination: Destination::Existing(idle.agent.id),
                idempotency_key: "waits".into(),
                ..request
            },
            now(),
        )
        .unwrap();
    process(
        &host,
        Authority::default(),
        Operation::Control {
            agent: idle.agent.id,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    )
    .unwrap();
    let ended = settled(&host, waiting.run.id);
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.result.diagnostic.as_deref(), Some(super::WITHDRAWN));
    assert_eq!(start(&host, &waiting).unwrap_err(), super::WITHDRAWN);
    assert_eq!(prompts(path.parent().unwrap()), 1);
}

/// It has no turn to stop, but what cagents wrote to it must not start one.
#[test]
fn an_interrupt_stands_while_no_process_runs() {
    if isolated("an_interrupt_stands_while_no_process_runs").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let _chats = records_chats(&host, root);
    let idle = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, idle.run.id).state, State::Succeeded);
    super::super::finish_chat_shutdown(&host).unwrap();
    let agent = idle.agent.id;
    let message = cagents_says(&host, agent);
    let interrupt = || {
        process(
            &host,
            Authority::default(),
            Operation::Control {
                agent,
                command: Control::Interrupt {
                    including_subagents: false,
                },
            },
        )
        .unwrap_err()
    };
    assert_eq!(
        interrupt(),
        "The agent has no active run; its latest is Succeeded"
    );
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wake_and_wait_for_scan();
    assert_stays_stopped(&host, agent, message);
    assert_eq!(prompts(root), 1);
    drop(courier);

    close(&host, &Authority::default(), agent).unwrap();
    assert_eq!(interrupt(), "The agent is closed");
}

/// The provider of a held agent still runs, so an interrupt that takes back
/// what waits for a slot says that it stopped nothing else.
#[test]
fn an_interrupt_of_a_held_agent_withdraws_what_waits_and_says_it_reached_nothing() {
    if isolated("an_interrupt_of_a_held_agent_withdraws_what_waits_and_says_it_reached_nothing")
        .is_some()
    {
        return;
    }
    interrupts_a_held_agent(true);
}

/// So does one that takes back what waits only for the agent.
#[test]
fn an_interrupt_of_a_held_agent_withdraws_its_queue() {
    if isolated("an_interrupt_of_a_held_agent_withdraws_its_queue").is_some() {
        return;
    }
    interrupts_a_held_agent(false);
}

fn interrupts_a_held_agent(waits_for_slot: bool) {
    use crate::host::state::HeldAgent;
    let (host, request, _path) = fixture();
    let idle = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, idle.run.id).state, State::Succeeded);
    let (agent, _) = status(&host, &Authority::default(), idle.agent.id).unwrap();
    let Some(HostedSession::Chat(session)) = agent.session else {
        panic!("expected the Claude actor");
    };
    let attached = {
        let mut state = host.lock().unwrap();
        state.hold_agent(
            session.id,
            HeldAgent {
                agent: Some(agent.id),
                title: None,
                reason: "the console did not start".into(),
                helper: crate::daemon::holder_registry::Process::read(std::process::id() as i32)
                    .unwrap(),
                sources: vec![session.clone()],
                runs: None,
            },
        );
        state.chats.remove(&session.id).unwrap()
    };
    if waits_for_slot {
        take_the_only_slot(&host, &request);
    }
    let registry = registry(&host).unwrap();
    let waiting = registry
        .lock()
        .unwrap()
        .submit_agent_next(
            &Origin::User,
            &Submit {
                destination: Destination::Existing(agent.id),
                idempotency_key: "waits".into(),
                ..request
            },
            now(),
        )
        .unwrap();
    let error = process(
        &host,
        Authority::default(),
        Operation::Control {
            agent: agent.id,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    )
    .unwrap_err();
    assert!(error.contains("the console did not start"), "{error}");
    assert!(error.contains("withdrawn unsent"), "{error}");
    let ended = settled(&host, waiting.run.id);
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.result.diagnostic.as_deref(), Some(super::WITHDRAWN));

    let mut state = host.lock().unwrap();
    state.chats.insert(session.id, attached);
    state.settle_native_adoption(session.id);
}

/// Work is not stopped for a prompt that could not run in its place.
#[test]
fn an_interrupting_prompt_without_a_slot_stops_nothing() {
    if isolated("an_interrupting_prompt_without_a_slot_stops_nothing").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    std::fs::write(root.join("takes-steers"), "").unwrap();
    let (first, handle) = settled_agent_before_resume(&host, request.clone());
    resume_provider_turn(root, &handle);
    let holder = take_the_only_slot(&host, &request);
    let correction = Submit {
        destination: Destination::Existing(first.agent),
        prompt: "Go another way".into(),
        idempotency_key: "correction".into(),
        ..request
    };
    let (waiting, start) =
        super::prompt(&host, &Authority::default(), correction.clone(), true).unwrap();
    assert_eq!(start, Start::Queued { behind: None });
    assert!(waits_for_slot(&host, waiting.run.id));

    // Nor by the first of two at once, which finds the other ahead of it.
    let second = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .submit_agent_next(
            &Origin::User,
            &Submit {
                idempotency_key: "second-correction".into(),
                ..correction
            },
            now(),
        )
        .unwrap();
    let (start, target) = super::start_with_interrupt(&host, &waiting, true).unwrap();
    assert_eq!(
        start,
        Start::Queued {
            behind: Some(second.run.id)
        }
    );
    assert!(target.is_none());
    assert_eq!(handle.parent_activity(), Some(State::Running));
    assert!(!root.join("interrupts").exists());

    // With the slot free, the turn ends by itself and the prompt goes.
    for run in [second.run.id, holder.run.id] {
        assert!(finish_failure_registry(
            &registry(&host).unwrap(),
            run,
            State::Cancelled,
            "fixture".into(),
            None,
        ));
    }
    std::fs::write(root.join("resume-result"), "").unwrap();
    eventually(|| handle.is_idle(), "the turn never ended");
    super::start_queued(&host, |_| false).unwrap();
    let ran = settled(&host, waiting.run.id);
    assert_eq!(ran.state, State::Succeeded, "{ran:?}");
    assert!(!root.join("interrupts").exists());
}

/// The agent reads a prompt that interrupts it first, then what waited, in
/// its order.
#[test]
fn an_interrupting_prompt_is_what_the_agent_reads_next() {
    if isolated("an_interrupting_prompt_is_what_the_agent_reads_next").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    request.prompt = "HOLD_UNTIL_INTERRUPT".into();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    eventually(
        || root.join("turn-open").exists(),
        "the provider never began its open turn",
    );
    let agent = first.agent.id;
    let waiting = queue_in_order(&host, &request, agent, &[2, 3, 4]);
    let courier = mailbox::Courier::start(&host).unwrap();
    let (next, start) = super::prompt(
        &host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(agent),
            prompt: "QUEUE_ORDER_9".into(),
            idempotency_key: "correction".into(),
            ..request
        },
        true,
    )
    .unwrap();
    assert_eq!(
        start,
        Start::Queued {
            behind: Some(first.run.id)
        }
    );
    assert_eq!(settled(&host, first.run.id).state, State::Cancelled);
    for run in waiting.into_iter().chain([next.run.id]) {
        assert_eq!(settled(&host, run).state, State::Succeeded);
    }
    assert_eq!(provider_order(root), [9, 2, 3, 4]);
    drop(courier);
}

/// An interrupt also stops a turn no run started, leaving the finished run as
/// it was, and once that turn has ended there is nothing to stop again.
#[test]
fn an_interrupt_stops_a_turn_no_run_started() {
    if isolated("an_interrupt_stops_a_turn_no_run_started").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let (first, handle) = settled_agent_before_resume(&host, request);
    let interrupt = || {
        process(
            &host,
            Authority::default(),
            Operation::Control {
                agent: first.agent,
                command: Control::Interrupt {
                    including_subagents: false,
                },
            },
        )
    };
    let interrupts = || std::fs::read_to_string(root.join("interrupts")).unwrap();
    resume_provider_turn(root, &handle);

    interrupt().unwrap();
    std::fs::write(root.join("resume-result"), "").unwrap();
    provider_interrupted_once(root);
    assert_eq!(settled(&host, first.id), first);

    eventually(
        || handle.parent_turn_active() == Some(false),
        "the interrupted turn never ended",
    );
    let error = interrupt().unwrap_err();
    assert!(error.contains("no active run"), "{error}");
    assert_eq!(interrupts(), "interrupt\n");
}

/// A prompt that interrupts a turn no run started stops that turn, and says
/// so where it can't, keeping its run.
#[test]
fn an_interrupting_prompt_stops_a_turn_no_run_started_or_says_it_did_not() {
    if isolated("an_interrupting_prompt_stops_a_turn_no_run_started_or_says_it_did_not").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    std::fs::write(root.join("takes-steers"), "").unwrap();
    let (first, handle) = settled_agent_before_resume(&host, request.clone());
    resume_provider_turn(root, &handle);
    let prompt = |key: &str| {
        super::prompt(
            &host,
            &Authority::default(),
            Submit {
                destination: Destination::Existing(first.agent),
                prompt: format!("Go another way, {key}"),
                idempotency_key: key.into(),
                ..request.clone()
            },
            true,
        )
    };
    let (next, start) = prompt("stops").unwrap();
    assert_eq!(start, Start::Queued { behind: None });

    // What the person queued goes first, and stopping now could reach it.
    handle
        .command(Command::Prompt {
            text: "And then".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    let error = prompt("refused").unwrap_err().to_string();
    let queue = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .unfinished_agent_runs(first.agent)
        .unwrap();
    assert_eq!(queue.len(), 2, "{queue:?}");
    assert_eq!(queue[1].id, next.run.id);
    assert_eq!(
        error,
        format!(
            "Nothing was stopped: {}. Run {} {}",
            chat::protocol::PERSON_QUEUED,
            queue[0].id,
            crate::agent_execution::WAITS_NEXT
        )
    );

    std::fs::write(root.join("resume-result"), "").unwrap();
    provider_interrupted_once(root);
}

#[test]
fn an_interrupting_prompt_leaves_the_turn_of_whoever_took_the_agent_over() {
    if isolated("an_interrupting_prompt_leaves_the_turn_of_whoever_took_the_agent_over").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let parent = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let owner = agent_authority(&host, parent.agent.id);
    let child = submit(
        &host,
        &owner,
        Submit {
            prompt: "SELF_RESUMED_TURN".into(),
            idempotency_key: "child".into(),
            ..request.clone()
        },
    )
    .unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let agent = child.agent.id;
    let (record, _) = status(&host, &owner, agent).unwrap();
    let Some(HostedSession::Chat(session)) = record.session else {
        panic!("expected the agent's chat");
    };
    let handle = live_chat(&host, &session).unwrap();
    eventually(|| handle.is_idle(), "the first turn stayed busy");
    resume_provider_turn(root, &handle);
    super::super::chat::process(
        &host,
        17,
        ClientRequest::ChatAttach {
            session: session.clone(),
        },
    )
    .unwrap();
    super::interactive(
        &host,
        17,
        ClientRequest::ChatCommand {
            chat_id: session.id,
            command: Command::Prompt {
                text: "I'll take it from here".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        },
        |_| Ok(ServerResponse::Accepted),
    )
    .unwrap();

    let error = super::prompt(
        &host,
        &owner,
        Submit {
            destination: Destination::Existing(agent),
            prompt: "Go another way".into(),
            idempotency_key: "correction".into(),
            ..request
        },
        true,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.starts_with(&format!("Nothing was stopped: {}. Run ", super::TAKEN_OVER)),
        "{error}"
    );
    assert_eq!(handle.parent_activity(), Some(State::Running));
    std::fs::write(root.join("resume-result"), "").unwrap();
    eventually(|| handle.is_idle(), "the person's turn never ended");
    assert!(!root.join("interrupts").exists(), "their turn was stopped");
}

#[test]
fn an_interrupt_names_what_it_withdrew_and_what_runs_next() {
    if isolated("an_interrupt_names_what_it_withdrew_and_what_runs_next").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    request.prompt = "HOLD_UNTIL_INTERRUPT".into();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    eventually(
        || root.join("turn-open").exists(),
        "the provider never began its open turn",
    );
    let agent = first.agent.id;
    let queued = queue_in_order(&host, &request, agent, &[1, 2, 3, 4]);
    let interrupted = super::interrupt(&host, &Authority::default(), agent, false).unwrap();
    assert_eq!(
        interrupted,
        Interrupted {
            withdrawn: vec![queued[0], queued[2]],
            next: Some(queued[1]),
        }
    );
    assert_eq!(settled(&host, first.run.id).state, State::Cancelled);
    let courier = mailbox::Courier::start(&host).unwrap();
    for run in [queued[1], queued[3]] {
        assert_eq!(settled(&host, run).state, State::Succeeded);
    }
    assert_eq!(provider_order(root), [2, 4]);
    drop(courier);
}

#[test]
fn a_late_follow_up_interrupt_leaves_the_already_dispatched_prompt_running() {
    if isolated("a_late_follow_up_interrupt_leaves_the_already_dispatched_prompt_running").is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = busy_agent(&host, request.clone(), root);
    let agent = first.agent.id;
    let (next, decision) = accept(
        &host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(agent),
            prompt: "ASK_PERMISSION for the next run".into(),
            idempotency_key: "late-interrupt-follow-up".into(),
            ..request
        },
        true,
    )
    .unwrap();
    let (receipt, target) = decision.unwrap();
    assert_eq!(
        receipt,
        Start::Queued {
            behind: Some(first.run.id)
        }
    );
    // The worker can finish the old turn and the courier can dispatch the
    // queued prompt between its acceptance and admission of the interrupt.
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    assert!(matches!(start(&host, &next).unwrap(), Start::Sent { .. }));
    let asked = pending_requests(&host, agent);
    let [asked] = asked.as_slice() else {
        panic!("{asked:?}");
    };

    interrupt_ahead(
        &host,
        agent,
        next.run.id,
        Some(first.run.id),
        target.unwrap(),
        Some(chat::StopCause::Person),
    )
    .unwrap();

    process(
        &host,
        Authority::default(),
        Operation::Control {
            agent,
            command: Control::Answer {
                request_id: asked.id.clone(),
                action: "allow".into(),
                answers: Vec::new(),
            },
        },
    )
    .unwrap();
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
    assert!(!root.join("interrupts").exists());
}

#[test]
fn an_interrupt_withdraws_the_prompts_waiting_behind_the_run() {
    if isolated("an_interrupt_withdraws_the_prompts_waiting_behind_the_run").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = busy_agent(&host, request.clone(), root);
    let queued = submit(
        &host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(first.agent.id),
            prompt: "Withdrawn".into(),
            idempotency_key: "withdrawn".into(),
            ..request
        },
    )
    .unwrap();
    // Let the held turn end with the interrupt, as a provider does.
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    let _ = process(
        &host,
        Authority::default(),
        Operation::Control {
            agent: first.agent.id,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    );
    let withdrawn = settled(&host, queued.run.id);
    assert_eq!(withdrawn.state, State::Cancelled, "{withdrawn:?}");
    assert_eq!(
        withdrawn.result.diagnostic.as_deref(),
        Some(WITHDRAWN),
        "{withdrawn:?}"
    );
    settled(&host, first.run.id);
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wake_and_wait_for_scan();
    assert_eq!(prompts(root), 1, "a withdrawn prompt is never sent");
}

#[test]
fn a_second_interrupt_reaches_the_same_run_after_withdrawing_a_newer_prompt() {
    if isolated("a_second_interrupt_reaches_the_same_run_after_withdrawing_a_newer_prompt")
        .is_some()
    {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    let first_interrupt = root.join("withhold-first-interrupt");
    std::fs::write(&first_interrupt, "").unwrap();
    let owner = Authority::default();
    request.prompt = "HOLD_UNTIL_INTERRUPT".into();
    let first = submit(&host, &owner, request.clone()).unwrap();
    let agent = first.agent.id;
    eventually(
        || root.join("turn-open").exists(),
        "the provider never began its open turn",
    );
    let queued = queue_in_order(&host, &request, agent, &[1])[0];
    let stop = || {
        process(
            &host,
            owner.clone(),
            Operation::Control {
                agent,
                command: Control::Interrupt {
                    including_subagents: false,
                },
            },
        )
    };
    let interrupts = || std::fs::read_to_string(root.join("interrupts")).unwrap();

    stop().unwrap();
    eventually(
        || !first_interrupt.exists(),
        "the provider never received the first interrupt",
    );
    let store = registry(&host).unwrap();
    let running = store.lock().unwrap().agent_run(first.run.id).unwrap();
    assert_eq!(running.state, State::Running);
    let withdrawn = store.lock().unwrap().agent_run(queued).unwrap();
    assert_eq!(withdrawn.state, State::Cancelled);
    assert_eq!(withdrawn.result.diagnostic.as_deref(), Some(WITHDRAWN));
    assert_eq!(status(&host, &owner, agent).unwrap().1, withdrawn);
    assert_eq!(interrupts(), "interrupt\n");

    stop().unwrap();
    let stopped = settled(&host, first.run.id);
    assert_eq!(stopped.state, State::Cancelled);
    assert_eq!(stopped.provider_key, running.provider_key);
    assert_eq!(interrupts(), "interrupt\ninterrupt\n");
    assert_eq!(prompts(root), 1);
    assert!(!store.lock().unwrap().agent_is_interactive(agent).unwrap());

    assert_eq!(
        stop().unwrap_err(),
        "The agent has no active run; its latest is Cancelled"
    );
    assert_eq!(interrupts(), "interrupt\ninterrupt\n");
    close(&host, &owner, agent).unwrap();
}

/// What cagents itself wrote is no exception to a stop, as a colleague's
/// message is.
#[test]
fn an_interrupt_withdraws_what_cagents_wrote_behind_the_run() {
    if isolated("an_interrupt_withdraws_what_cagents_wrote_behind_the_run").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let _chats = records_chats(&host, root);
    let first = busy_agent(&host, request, root);
    let agent = first.agent.id;
    let message = cagents_says(&host, agent);
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wake_and_wait_for_scan();
    let (_, queued) = status(&host, &Authority::default(), agent).unwrap();
    assert_ne!(queued.id, first.run.id, "it waits as the agent's next run");
    // The held turn may end before the interrupt; nothing is handed over then.
    drop(courier);

    std::fs::write(root.join("cleanup-release"), "").unwrap();
    let _ = process(
        &host,
        Authority::default(),
        Operation::Control {
            agent,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    );
    let withdrawn = settled(&host, queued.id);
    assert_eq!(withdrawn.state, State::Cancelled, "{withdrawn:?}");
    assert_eq!(withdrawn.result.diagnostic.as_deref(), Some(WITHDRAWN));
    settled(&host, first.run.id);
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wake_and_wait_for_scan();
    assert_eq!(prompts(root), 1, "the provider never got it");
    assert_stays_stopped(&host, agent, message);
}

#[test]
fn an_interrupt_keeps_the_messages_waiting_behind_the_run() {
    use crate::agent_execution::{
        Start,
        mailbox::{Handoff, State as Delivery},
    };
    if isolated("an_interrupt_keeps_the_messages_waiting_behind_the_run").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = busy_agent(&host, request.clone(), root);
    let handed = deliver(&host, first.agent.id.to_string(), "From a colleague");
    let Some(Handoff::Run {
        run: message_run,
        start: Start::Queued { .. },
        ..
    }) = handed.agent
    else {
        panic!("a busy agent queues the message: {handed:?}");
    };
    let prompt = submit(
        &host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(first.agent.id),
            prompt: "Withdrawn".into(),
            idempotency_key: "withdrawn-after-message".into(),
            ..request
        },
    )
    .unwrap();
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    let _ = process(
        &host,
        Authority::default(),
        Operation::Control {
            agent: first.agent.id,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    );
    // The owner's own prompt is withdrawn; the message stays a run.
    let withdrawn = settled(&host, prompt.run.id);
    assert_eq!(withdrawn.result.diagnostic.as_deref(), Some(WITHDRAWN));
    settled(&host, first.run.id);
    let courier = mailbox::Courier::start(&host).unwrap();
    let ran = settled(&host, message_run);
    assert_eq!(ran.state, State::Succeeded, "{ran:?}");
    let message = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .message(handed.delivery.sent.message.id)
        .unwrap()
        .unwrap();
    assert_eq!(message.state, Delivery::Delivered);
    assert_eq!(prompts(root), 2, "the message ran once, as its run");
    drop(courier);
}

/// Queues, behind `agent`'s current run, a prompt of the person's own for
/// each odd `order` and a message for each even one, each saying its order.
fn queue_in_order(
    host: &SharedHost,
    request: &Submit,
    agent: AgentId,
    orders: &[usize],
) -> Vec<RunId> {
    use crate::agent_execution::{Start, mailbox::Handoff};
    orders
        .iter()
        .map(|order| {
            let body = format!("QUEUE_ORDER_{order}");
            if order % 2 == 1 {
                let (accepted, start) = super::prompt(
                    host,
                    &Authority::default(),
                    Submit {
                        destination: Destination::Existing(agent),
                        prompt: body,
                        idempotency_key: format!("queued-{order}"),
                        ..request.clone()
                    },
                    false,
                )
                .unwrap();
                assert!(matches!(start, Start::Queued { .. }), "{start:?}");
                accepted.run.id
            } else {
                let handed = deliver(host, agent.to_string(), &body);
                let Some(Handoff::Run {
                    run,
                    start: Start::Queued { .. },
                    ..
                }) = handed.agent
                else {
                    panic!("a busy agent queues the message: {handed:?}");
                };
                run
            }
        })
        .collect()
}

fn waiting_work(host: &SharedHost, agent: AgentId) -> Vec<crate::chat::waiting_work::Entry> {
    crate::host::chat_activity::waiting_work(host, 17, chat_of(host, agent)).unwrap()
}

/// The person's Stop in an agent's chat ends its turn and nothing else: what
/// others queued goes on, in its order, and the chat's queue says so.
#[test]
fn the_persons_stop_keeps_what_others_queued() {
    use crate::chat::waiting_work::{For, Sender};
    if isolated("the_persons_stop_keeps_what_others_queued").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    request.prompt = "HOLD_UNTIL_INTERRUPT".into();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    eventually(
        || root.join("turn-open").exists(),
        "the provider never began its open turn",
    );
    let agent = first.agent.id;
    // The first run is the turn itself, which waits for nothing.
    eventually(
        || waiting_work(&host, agent).is_empty(),
        "the run at work still reads as waiting",
    );
    let queued = queue_in_order(&host, &request, agent, &[1, 2, 3]);
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wake_and_wait_for_scan();
    let waiting = waiting_work(&host, agent);
    let ids: Vec<_> = waiting.iter().map(|entry| entry.id).collect();
    let runs: Vec<_> = queued.iter().map(|run| run.as_uuid()).collect();
    assert_eq!(ids, runs);
    // The second is a message, which lets what the person wrote in the chat
    // go first. The prompt behind it then waits for that too.
    let after: Vec<_> = waiting.iter().map(|entry| entry.after_person).collect();
    assert_eq!(after, [false, true, true]);
    for (entry, order) in waiting.iter().zip(1..) {
        // The message as it was written, without the frame its run has.
        assert_eq!(entry.text, format!("QUEUE_ORDER_{order}"));
        assert_eq!(entry.from, Some(Sender::Person));
        assert_eq!((entry.files, entry.waits), (0, For::Turn));
    }

    let Some(HostedSession::Chat(session)) = status(&host, &Authority::default(), agent)
        .unwrap()
        .0
        .session
    else {
        panic!("expected the agent's chat");
    };
    let chat_id = session.id;
    super::super::chat::process(&host, 17, ClientRequest::ChatAttach { session }).unwrap();
    let stopped = super::super::chat::process(
        &host,
        17,
        ClientRequest::ChatCommand {
            chat_id,
            command: Command::Interrupt,
        },
    );
    assert!(
        matches!(stopped, Ok(ServerResponse::Accepted)),
        "{stopped:?}"
    );
    assert_eq!(settled(&host, first.run.id).state, State::Cancelled);
    for run in queued {
        assert_eq!(settled(&host, run).state, State::Succeeded);
    }
    assert_eq!(provider_order(root), [1, 2, 3]);
    assert!(waiting_work(&host, agent).is_empty());
    drop(courier);
}

/// The person at `client` removes `run` from the queue of `agent`'s chat.
fn remove_waiting_work(
    host: &SharedHost,
    client: u64,
    agent: AgentId,
    run: RunId,
) -> Result<Vec<RunId>, crate::terminal_ipc::ProtocolError> {
    let chat = chat_of(host, agent);
    crate::host::chat_activity::remove_waiting_work(host, client, chat, run.as_uuid()).map(|left| {
        left.iter()
            .map(|entry| RunId::from_uuid(entry.id))
            .collect()
    })
}

/// What the person removes from the chat's queue never goes to the agent, nor
/// comes back as a message, and whoever gave it can see so. The rest goes on.
#[test]
fn what_the_person_removes_from_the_queue_never_goes() {
    use crate::{
        agent_execution::{
            Lineage,
            mailbox::{Inbox, Party, State as Delivery},
        },
        terminal_ipc::ProtocolErrorCode,
    };
    if isolated("what_the_person_removes_from_the_queue_never_goes").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let _chats = records_chats(&host, root);
    let first = busy_agent(&host, request.clone(), root);
    let agent = first.agent.id;
    eventually(
        || waiting_work(&host, agent).is_empty(),
        "the run at work still reads as waiting",
    );
    let prompt = queue_in_order(&host, &request, agent, &[1])[0];
    let lead = Party {
        lineage: Some(Lineage(TerminalId::new())),
        title: Some("Lead".into()),
        ..Party::user()
    };
    let message = leaves_message(&host, agent, lead.clone(), "QUEUE_ORDER_2");
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wake_and_wait_for_scan();
    let kept = queue_in_order(&host, &request, agent, &[3])[0];
    let waiting: Vec<_> = waiting_work(&host, agent)
        .iter()
        .map(|entry| RunId::from_uuid(entry.id))
        .collect();
    let [_, given, _] = waiting[..] else {
        panic!("a prompt, a message and a prompt wait: {waiting:?}");
    };
    assert_eq!(waiting, [prompt, given, kept]);

    let session = 52;
    host.client_standing()
        .lock()
        .agent_clients
        .insert(session, Lineage(TerminalId::new()));
    let refused = remove_waiting_work(&host, session, agent, prompt).unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::PermissionDenied);
    let sent = remove_waiting_work(&host, 17, agent, first.run.id).unwrap_err();
    assert!(sent.message.contains("already sent"), "{sent:?}");
    assert_eq!(
        waiting_work(&host, agent).len(),
        3,
        "a refusal drops nothing"
    );

    assert_eq!(
        remove_waiting_work(&host, 17, agent, prompt).unwrap(),
        [given, kept]
    );
    assert_eq!(
        remove_waiting_work(&host, 17, agent, given).unwrap(),
        [kept]
    );
    let gone = remove_waiting_work(&host, 17, agent, given).unwrap_err();
    assert_eq!(gone.message, LEFT_THE_QUEUE);
    courier.wake_and_wait_for_scan();
    assert_eq!(waiting_work(&host, agent).len(), 1, "it came back");
    for run in [prompt, given] {
        let run = settled(&host, run);
        assert_eq!(run.state, State::Cancelled);
        assert_eq!(run.result.diagnostic.as_deref(), Some(REMOVED));
    }
    {
        let registry = registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        assert_eq!(
            registry.message(message).unwrap().unwrap().state,
            Delivery::Read
        );
        let replies = Inbox {
            all: false,
            replies_to: Some(message),
        };
        let told = registry.peek_messages(lead.lineage, &replies).unwrap();
        let [told] = &told[..] else {
            panic!("its sender is told once: {told:?}");
        };
        assert!(told.from.is_cagents());
        assert!(told.body.contains("removed your message"), "{}", told.body);
    }

    std::fs::write(root.join("cleanup-release"), "").unwrap();
    assert_eq!(settled(&host, kept).state, State::Succeeded);
    assert_eq!(provider_order(root), [3]);
    drop(courier);
}

/// A run whose provider is still starting has gone nowhere yet, so it can be
/// removed too.
#[test]
fn the_person_removes_what_a_starting_provider_was_to_get() {
    if isolated("the_person_removes_what_a_starting_provider_was_to_get").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    hold_provider_initialization(root);
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    await_undelivered(&host, &accepted);
    let agent = accepted.agent.id;
    let left = remove_waiting_work(&host, 17, agent, accepted.run.id).unwrap();
    assert!(left.is_empty(), "{left:?}");
    std::fs::write(root.join("initialize-release"), "").unwrap();
    eventually(
        || agent_gate(&host, agent).lock().unwrap().is_none(),
        "its dispatcher never gave up",
    );
    let removed = settled(&host, accepted.run.id);
    assert_eq!(removed.state, State::Cancelled);
    assert_eq!(removed.result.diagnostic.as_deref(), Some(REMOVED));
    assert_eq!(prompts(root), 0);
}

/// An agent's own prompt to one it started names it, and what cagents wrote
/// names cagents.
#[test]
fn what_waits_for_an_agent_names_who_gave_it() {
    use crate::chat::waiting_work::Sender;
    if isolated("what_waits_for_an_agent_names_who_gave_it").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let _chats = records_chats(&host, root);
    let first = busy_agent(&host, request, root);
    let agent = first.agent.id;
    // The first run is the turn itself, which waits for nothing.
    eventually(
        || waiting_work(&host, agent).is_empty(),
        "the run at work still reads as waiting",
    );
    let session = TerminalId::new();
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt: "é".repeat(crate::chat::waiting_work::TEXT_BYTES),
                idempotency_key: crate::agent_execution::owner_run_key(session, "next"),
            },
            now(),
        )
        .unwrap();
    cagents_says(&host, agent);
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wake_and_wait_for_scan();
    let waiting = waiting_work(&host, agent);
    let from: Vec<_> = waiting.iter().map(|entry| entry.from.clone()).collect();
    assert_eq!(
        from,
        [Some(Sender::Chat { title: None }), Some(Sender::Cagents)]
    );
    assert_eq!(
        waiting[0].text.len(),
        crate::chat::waiting_work::TEXT_BYTES,
        "a long prompt is cut"
    );
    assert_eq!(waiting[1].text, "Pull request #7 conflicts with main");
    drop(courier);
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    settled(&host, first.run.id);
}

#[test]
fn work_waiting_for_a_slot_says_so_to_the_person_alone() {
    use crate::{chat::waiting_work::For, terminal_ipc::ProtocolErrorCode};
    if isolated("work_waiting_for_a_slot_says_so_to_the_person_alone").is_some() {
        return;
    }
    let (host, request, _path) = fixture();
    let idle = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, idle.run.id).state, State::Succeeded);
    let agent = idle.agent.id;
    take_the_only_slot(&host, &request);
    super::prompt(
        &host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(agent),
            idempotency_key: "waits".into(),
            ..request
        },
        false,
    )
    .unwrap();
    let waits: Vec<_> = waiting_work(&host, agent)
        .iter()
        .map(|entry| entry.waits)
        .collect();
    assert_eq!(waits, [For::Slot]);

    let client = 52;
    host.client_standing()
        .lock()
        .agent_clients
        .insert(client, crate::agent_execution::Lineage(TerminalId::new()));
    let refused =
        crate::host::chat_activity::waiting_work(&host, client, chat_of(&host, agent)).unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::PermissionDenied);
}

/// Before it suspends an agent's turn, an update stops the turn's background
/// subagents on their own, through a plain chat command (#5793). That stop is
/// the update's, not a person taking the agent over, so the run still carries
/// on after the update. Without an update holding new turns, the same stop
/// is a person's.
#[test]
fn an_updates_own_subagent_stop_takes_no_agent_over() {
    if isolated("an_updates_own_subagent_stop_takes_no_agent_over").is_some() {
        return;
    }
    use crate::terminal_ipc::{ClientRequest, ServerResponse};
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    request.prompt = "HOLD_UNTIL_INTERRUPT".into();
    let first = submit(&host, &Authority::default(), request).unwrap();
    eventually(
        || root.join("turn-open").exists(),
        "the provider never began its open turn",
    );
    let agent = first.agent.id;
    let (status, _) = status(&host, &Authority::default(), agent).unwrap();
    let Some(HostedSession::Chat(session)) = status.session else {
        panic!("expected the agent's chat");
    };
    let chat = session.id;
    super::super::chat::process(&host, 17, ClientRequest::ChatAttach { session }).unwrap();
    let stop_subagent = || {
        super::interactive(
            &host,
            17,
            ClientRequest::ChatCommand {
                chat_id: chat,
                command: chat::Command::StopSubagent {
                    id: "background-child".into(),
                },
            },
            |_| Ok(ServerResponse::Accepted),
        )
        .unwrap()
    };
    let interactive = || {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    };

    let drain = crate::instance::UpdateDrain::acquire().unwrap();
    stop_subagent();
    assert!(!interactive(), "the update's stop took the agent over");
    drop(drain);
    stop_subagent();
    assert!(interactive());
}

/// The conversation `agent` runs in.
fn chat_of(host: &SharedHost, agent: AgentId) -> TerminalId {
    let (agent, _) = status(host, &Authority::default(), agent).unwrap();
    let Some(HostedSession::Chat(session)) = agent.session else {
        panic!("expected the agent's chat");
    };
    session.id
}

fn provider_order(root: &Path) -> Vec<usize> {
    std::fs::read_to_string(root.join("order"))
        .unwrap_or_default()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect()
}

/// Each run still waits, accepted and never started: nothing withdrew it,
/// though the conversation may already hold it, unsent, for the update.
fn assert_queued(host: &SharedHost, runs: &[RunId]) {
    let registry = registry(host).unwrap();
    let registry = registry.lock().unwrap();
    for run in runs {
        let run = registry.agent_run(*run).unwrap();
        assert!(
            run.state == State::Accepted && run.started_ms.is_none(),
            "{run:?}"
        );
    }
}

/// An update stops the agent's run without withdrawing what waits behind
/// it, as an owner's interrupt does. When the update then stops, as when it
/// fails or the person cancels it, the same daemon goes on to the queue in
/// order, each once, with no one acknowledging anything.
#[test]
fn an_update_suspension_keeps_the_queue_for_whichever_daemon_serves_next() {
    if isolated("an_update_suspension_keeps_the_queue_for_whichever_daemon_serves_next").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    request.prompt = "HOLD_UNTIL_INTERRUPT".into();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    eventually(
        || root.join("turn-open").exists(),
        "the provider never began its open turn",
    );
    let agent = first.agent.id;
    let queued = queue_in_order(&host, &request, agent, &[1, 2, 3]);
    let chat = chat_of(&host, agent);
    let suspend = || {
        process(
            &host,
            Authority::default(),
            Operation::SuspendForUpdate { chat },
        )
    };

    // Without a confirmed update holding new turns, nothing is stopped.
    let refused = suspend().unwrap_err();
    assert!(refused.contains("No confirmed update"), "{refused}");
    assert!(!root.join("interrupts").exists());

    let drain = crate::instance::UpdateDrain::acquire().unwrap();
    assert!(matches!(suspend().unwrap(), Reply::Requests(requests) if requests.is_empty()));
    let store = registry(&host).unwrap();
    eventually(
        || {
            store
                .lock()
                .unwrap()
                .agent_run_resumes_after_update(first.run.id)
                .unwrap()
        },
        "the stopped run did not go back to carry on",
    );
    let stopped = store.lock().unwrap().agent_run(first.run.id).unwrap();
    assert_eq!(stopped.state, State::Accepted, "{stopped:?}");
    assert!(
        !store
            .lock()
            .unwrap()
            .agent_has_unverified_run(agent)
            .unwrap(),
        "the update's stop needs no acknowledgment"
    );
    assert_queued(&host, &queued);

    // The update holds the run and its queue while it drains. The courier
    // must watch the update's fence, as the daemon's does, to hold them.
    let courier = mailbox::Courier::start_with_update_fence(&host).unwrap();
    courier.wake_and_wait_for_scan();
    assert_eq!(prompts(root), 1);
    assert_eq!(
        store.lock().unwrap().agent_run(first.run.id).unwrap(),
        stopped
    );
    assert_queued(&host, &queued);

    // The update stops short, and this daemon serves on: the run carries on
    // its turn as the same run, then the queue follows.
    drop(drain);
    let carried_on = settled(&host, first.run.id);
    assert_eq!(carried_on.state, State::Succeeded, "{carried_on:?}");
    assert_eq!(carried_on.started_ms, stopped.started_ms);
    for run in &queued {
        let run = settled(&host, *run);
        assert_eq!(run.state, State::Succeeded, "{run:?}");
    }
    courier.wake_and_wait_for_scan();
    assert_eq!(provider_order(root), [0, 1, 2, 3]);
    assert_eq!(
        prompts(root),
        5,
        "the continuation and each queued prompt and message ran once"
    );
    assert_eq!(settled(&host, first.run.id), carried_on);
    drop(courier);
}

/// `stop` asks the agent to stop, which its provider leaves unanswered until an
/// update stops it too. The turn stays stopped once the update is over, and the
/// agent takes its next prompt, after what `stop` had sent as `QUEUE_ORDER_`
/// of `sent`.
fn a_stop_outlives_an_update(stop: impl FnOnce(&SharedHost, &Submit), sent: &[usize]) {
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    request.prompt = "HOLD_UNTIL_INTERRUPT".into();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    let agent = first.agent.id;
    let store = registry(&host).unwrap();
    eventually(
        || {
            root.join("turn-open").exists()
                && store.lock().unwrap().agent_run(first.run.id).unwrap().state == State::Running
        },
        "the provider never began its open turn",
    );
    let chat = chat_of(&host, agent);
    request.destination = Destination::Existing(agent);
    std::fs::write(root.join("withhold-first-interrupt"), "").unwrap();
    stop(&host, &request);
    eventually(
        || root.join("interrupts").exists(),
        "the provider never got the stop",
    );
    assert_eq!(
        store.lock().unwrap().agent_run(first.run.id).unwrap().state,
        State::Running
    );

    let drain = crate::instance::UpdateDrain::acquire().unwrap();
    process(
        &host,
        Authority::default(),
        Operation::SuspendForUpdate { chat },
    )
    .unwrap();
    let ended = settled(&host, first.run.id);
    assert_eq!(ended.state, State::Cancelled, "{ended:?}");
    let courier = mailbox::Courier::start_with_update_fence(&host).unwrap();
    drop(drain);
    courier.wake_and_wait_for_scan();
    let next = submit(
        &host,
        &Authority::default(),
        Submit {
            prompt: "QUEUE_ORDER_1".into(),
            idempotency_key: "after-the-stop".into(),
            ..request
        },
    )
    .unwrap();
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
    assert_eq!(
        provider_order(root),
        [sent, &[1]].concat(),
        "nothing carried the stopped turn on"
    );
    assert_eq!(prompts(root), 2 + sent.len());
    drop(courier);
}

#[test]
fn an_owners_interrupt_outlives_an_update() {
    if isolated("an_owners_interrupt_outlives_an_update").is_some() {
        return;
    }
    let stop = |host: &SharedHost, request: &Submit| {
        let Destination::Existing(agent) = request.destination else {
            unreachable!()
        };
        process(
            host,
            Authority::default(),
            Operation::Control {
                agent,
                command: Control::Interrupt {
                    including_subagents: false,
                },
            },
        )
        .unwrap();
    };
    a_stop_outlives_an_update(stop, &[]);
}

/// It goes in place of the turn it interrupts, not after that went on.
#[test]
fn a_prompt_that_interrupts_outlives_an_update() {
    if isolated("a_prompt_that_interrupts_outlives_an_update").is_some() {
        return;
    }
    let stop = |host: &SharedHost, request: &Submit| {
        let next = Submit {
            prompt: "QUEUE_ORDER_3".into(),
            idempotency_key: "takes-over".into(),
            ..request.clone()
        };
        super::prompt(host, &Authority::default(), next, true).unwrap();
    };
    a_stop_outlives_an_update(stop, &[3]);
}

/// A person takes the agent over while its run waits to carry on the turn
/// an update stopped. Carrying it on is then theirs to decide, so the run
/// ends as the update stopped it, saying why, and the turn stays stopped.
#[test]
fn a_takeover_ends_a_run_waiting_to_carry_on_an_update_stopped_turn() {
    if isolated("a_takeover_ends_a_run_waiting_to_carry_on_an_update_stopped_turn").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    request.prompt = "HOLD_UNTIL_INTERRUPT".into();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    eventually(
        || root.join("turn-open").exists(),
        "the provider never began its open turn",
    );
    let agent = first.agent.id;
    let queued = queue_in_order(&host, &request, agent, &[1]);
    let chat = chat_of(&host, agent);
    let drain = crate::instance::UpdateDrain::acquire().unwrap();
    process(
        &host,
        Authority::default(),
        Operation::SuspendForUpdate { chat },
    )
    .unwrap();
    let store = registry(&host).unwrap();
    eventually(
        || {
            store
                .lock()
                .unwrap()
                .agent_run_resumes_after_update(first.run.id)
                .unwrap()
        },
        "the stopped run did not go back to carry on",
    );
    store
        .lock()
        .unwrap()
        .claim_agent_interaction(agent, None)
        .unwrap();
    let courier = mailbox::Courier::start_with_update_fence(&host).unwrap();
    drop(drain);
    let ended = settled(&host, first.run.id);
    assert_eq!(ended.state, State::Cancelled, "{ended:?}");
    assert_eq!(
        ended.result.diagnostic.as_deref(),
        Some(
            "Stopped by a cagents update, which could not continue it: a person took this agent over. Prompts queued behind it are sent after the update, in order"
        ),
        "{ended:?}"
    );
    settled(&host, queued[0]);
    courier.wake_and_wait_for_scan();
    assert_eq!(
        provider_order(root),
        [1],
        "nothing carried the stopped turn on"
    );
    drop(courier);
}

/// A prompt that interrupts, sent while the agent's run waits to carry on
/// the turn an update stopped, takes over from that turn: the run ends as
/// the update stopped it, and the new prompt goes once the update ends, with
/// nothing carrying the old turn on.
#[test]
fn an_interrupting_prompt_takes_over_from_a_run_waiting_to_carry_on() {
    if isolated("an_interrupting_prompt_takes_over_from_a_run_waiting_to_carry_on").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    request.prompt = "HOLD_UNTIL_INTERRUPT".into();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    eventually(
        || root.join("turn-open").exists(),
        "the provider never began its open turn",
    );
    let agent = first.agent.id;
    let chat = chat_of(&host, agent);
    let drain = crate::instance::UpdateDrain::acquire().unwrap();
    process(
        &host,
        Authority::default(),
        Operation::SuspendForUpdate { chat },
    )
    .unwrap();
    let store = registry(&host).unwrap();
    eventually(
        || {
            store
                .lock()
                .unwrap()
                .agent_run_resumes_after_update(first.run.id)
                .unwrap()
        },
        "the stopped run did not go back to carry on",
    );
    let (next, start) = super::prompt(
        &host,
        &Authority::default(),
        Submit {
            destination: Destination::Existing(agent),
            prompt: "QUEUE_ORDER_5".into(),
            idempotency_key: "takes-over".into(),
            ..request.clone()
        },
        true,
    )
    .unwrap();
    assert!(
        matches!(
            start,
            crate::agent_execution::Start::Queued { behind: None }
        ),
        "{start:?}"
    );
    let ended = settled(&host, first.run.id);
    assert_eq!(ended.state, State::Cancelled, "{ended:?}");
    assert_eq!(
        ended.result.diagnostic.as_deref(),
        Some("Stopped by a cagents update"),
        "{ended:?}"
    );
    let courier = mailbox::Courier::start_with_update_fence(&host).unwrap();
    drop(drain);
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
    courier.wake_and_wait_for_scan();
    assert_eq!(
        provider_order(root),
        [5],
        "nothing carried the stopped turn on"
    );
    drop(courier);
}

/// The daemon is lost after the update stopped the run but before anything
/// recorded how the run ended. The daemon that serves next settles that run
/// as the update's, so the queue behind it goes on in order, each once,
/// with no one acknowledging an interruption.
#[test]
fn a_daemon_lost_before_an_update_suspended_run_ends_still_sends_the_queue() {
    if isolated("a_daemon_lost_before_an_update_suspended_run_ends_still_sends_the_queue").is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = busy_agent(&host, request.clone(), root);
    let agent = first.agent.id;
    let queued = queue_in_order(&host, &request, agent, &[1, 2]);
    let drain = crate::instance::UpdateDrain::acquire().unwrap();
    let chat = chat_of(&host, agent);
    process(
        &host,
        Authority::default(),
        Operation::SuspendForUpdate { chat },
    )
    .unwrap();
    // The provider holds its turn, so nothing records how the run ended.
    let store = registry(&host).unwrap();
    assert_eq!(
        store.lock().unwrap().agent_run(first.run.id).unwrap().state,
        State::Running
    );

    // The next daemon takes back at startup what the last one left running,
    // to carry on its turn.
    Registry::at(&path)
        .unwrap()
        .interrupt_unproven_agent_runs(now())
        .unwrap();
    let stopped = store.lock().unwrap().agent_run(first.run.id).unwrap();
    assert_eq!(stopped.state, State::Accepted, "{stopped:?}");
    assert!(
        store
            .lock()
            .unwrap()
            .agent_run_resumes_after_update(first.run.id)
            .unwrap()
    );
    assert!(
        !Registry::at(&path)
            .unwrap()
            .agent_has_unverified_run(agent)
            .unwrap(),
        "the update's stop needs no acknowledgment"
    );
    assert_queued(&host, &queued);
    // The old turn's late outcome does not finish the run, which carries on
    // its turn once the update no longer holds it; the queue follows.
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    drop(drain);
    let courier = mailbox::Courier::start(&host).unwrap();
    let carried_on = settled(&host, first.run.id);
    assert_eq!(carried_on.state, State::Succeeded, "{carried_on:?}");
    for run in &queued {
        let run = settled(&host, *run);
        assert_eq!(run.state, State::Succeeded, "{run:?}");
    }
    courier.wake_and_wait_for_scan();
    assert_eq!(provider_order(root), [0, 1, 2]);
    assert_eq!(
        store.lock().unwrap().agent_run(first.run.id).unwrap(),
        carried_on
    );
}

/// The update stops an agent whose dispatcher claimed a message's run but
/// had not sent it yet, and the daemon is lost before anything says whether
/// the provider got it. The next daemon puts the run back in its place in
/// the queue, and the message arrives, once, when the update ends (#5760).
#[test]
fn a_message_an_update_stopped_before_it_was_sent_arrives_after_a_restart() {
    use crate::agent_execution::{
        Start,
        mailbox::{Handoff, State as Delivery},
    };
    if isolated("a_message_an_update_stopped_before_it_was_sent_arrives_after_a_restart").is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = busy_agent(&host, request, root);
    let agent = first.agent.id;
    let chat = chat_of(&host, agent);
    let handed = deliver(&host, agent.to_string(), "QUEUE_ORDER_7");
    let Some(Handoff::Run {
        run,
        start: Start::Queued { .. },
        ..
    }) = handed.agent
    else {
        panic!("a busy agent queues the message as a run: {handed:?}");
    };
    let message = handed.delivery.sent.message.id;
    // The update holds new turns, so once the run ahead ends the message's
    // run waits, unsent.
    let drain = crate::instance::UpdateDrain::acquire().unwrap();
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    // A dispatcher claims it, and is lost before it sends anything.
    let store = registry(&host).unwrap();
    {
        let mut store = store.lock().unwrap();
        let claimed = Accepted {
            agent: store.agent(agent).unwrap(),
            run: store.agent_run(run).unwrap(),
            created: true,
        };
        assert!(store.claim_agent_dispatch(&claimed, now()).unwrap());
    }
    process(
        &host,
        Authority::default(),
        Operation::SuspendForUpdate { chat },
    )
    .unwrap();

    // The next daemon settles what the last one left.
    Registry::at(&path)
        .unwrap()
        .interrupt_unproven_agent_runs(now())
        .unwrap();
    let requeued = store.lock().unwrap().agent_run(run).unwrap();
    assert_eq!(requeued.state, State::Accepted, "{requeued:?}");
    assert!(
        store.lock().unwrap().agent_run_is_queued(run).unwrap(),
        "the run waits in its place, unsent"
    );
    assert_eq!(
        store
            .lock()
            .unwrap()
            .message(message)
            .unwrap()
            .unwrap()
            .state,
        Delivery::Delivered,
        "the message stays with its run"
    );
    assert!(
        !store
            .lock()
            .unwrap()
            .agent_has_unverified_run(agent)
            .unwrap(),
        "the update's stop needs no acknowledgment"
    );

    // Once the update ends, the conversation gets the message.
    let courier = mailbox::Courier::start_with_update_fence(&host).unwrap();
    drop(drain);
    eventually(
        || provider_order(root) == [7],
        "the message never reached the conversation after the update",
    );
    assert_eq!(settled(&host, run).state, State::Succeeded);
    courier.wake_and_wait_for_scan();
    assert_eq!(provider_order(root), [7], "it arrived once");
    drop(courier);
}

/// A message left pending behind a steerable running turn when an update stops
/// that turn stays pending across the stop, and reaches the provider once when
/// the next service resumes the turn and drains the mailbox.
#[test]
fn a_pending_message_behind_an_update_stopped_turn_arrives_once_from_the_next_service() {
    use crate::agent_execution::mailbox::State as Delivery;
    if isolated(
        "a_pending_message_behind_an_update_stopped_turn_arrives_once_from_the_next_service",
    )
    .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    std::fs::write(root.join("capture-user-frames"), "").unwrap();
    let first = agent_taking_messages(&host, request, root);
    let agent = first.agent.id;
    let chat = chat_of(&host, agent);
    let body = "QUEUE_ORDER_7 still pending at the update stop";
    let handed = deliver(&host, agent.to_string(), body);
    let message = handed.delivery.sent.message.id;
    assert_eq!(
        handed.agent, None,
        "waits for the turn, not queued as a run: {handed:?}"
    );
    assert_eq!(
        handed.delivery.taken, None,
        "not yet taken into the turn: {handed:?}"
    );
    assert_eq!(message_state(&host, message), Delivery::Pending);
    assert!(steered(root).is_empty());
    assert_eq!(prompts(root), 1);

    let drain = crate::instance::UpdateDrain::acquire().unwrap();
    process(
        &host,
        Authority::default(),
        Operation::SuspendForUpdate { chat },
    )
    .unwrap();
    let store = registry(&host).unwrap();
    eventually(
        || {
            store
                .lock()
                .unwrap()
                .agent_run_resumes_after_update(first.run.id)
                .unwrap()
        },
        "the stopped run did not go back to carry on",
    );
    assert_eq!(
        store.lock().unwrap().agent_run(first.run.id).unwrap().state,
        State::Accepted
    );
    assert_eq!(message_state(&host, message), Delivery::Pending);
    assert_eq!(
        store
            .lock()
            .unwrap()
            .unfinished_agent_runs(agent)
            .unwrap()
            .len(),
        1
    );
    assert!(steered(root).is_empty());
    assert_eq!(prompts(root), 1);

    // Local-transport Claude fixtures run without the retained actor broker
    // that saves the provider's confirmed conversation ID in production; save
    // it on the agent and write Claude's history file before shutdown, as
    // `resume::run_and_stop` does.
    let (named, _) = confirmed_conversation(&host, &path, &first);
    let saved = HostedSession::Chat(resume::session_of(&host, agent));
    store
        .lock()
        .unwrap()
        .bind_agent(agent, Some(&saved), HostedSession::Chat(named))
        .unwrap();

    super::super::finish_chat_shutdown(&host).unwrap();
    drop(store);
    drop(host);
    drop(drain);

    let (next, _, _) = fixture_after_a_restart();
    registry(&next)
        .unwrap()
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs(now())
        .unwrap();
    let courier = mailbox::Courier::start_with_update_fence(&next).unwrap();
    assert_eq!(settled(&next, first.run.id).state, State::Succeeded);
    eventually(
        || message_state(&next, message) == Delivery::Delivered,
        "the pending message never arrived after the restart",
    );
    assert_eq!(
        settled(&next, latest_run(&next, agent)).state,
        State::Succeeded
    );
    let handle = chat_handle(&next, agent);
    eventually(
        || prompts(root) >= 3 && provider_order(root).len() >= 2 && handle.is_idle(),
        "the resumed conversation never finished the pending message",
    );
    courier.wake_and_wait_for_scan();

    let user_frames: Vec<String> = std::fs::read_to_string(root.join("user-frames"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let steered_frames = steered(root);
    let received = user_frames
        .iter()
        .chain(&steered_frames)
        .filter(|frame| frame.contains("still pending at the update stop"))
        .count();
    assert_eq!(
        received, 1,
        "provider received the pending message {received} times: user={user_frames:?} steered={steered_frames:?}"
    );
    assert_eq!(provider_order(root), [0, 7]);
    assert_eq!(prompts(root), 3);
    assert!(steered_frames.is_empty(), "{steered_frames:?}");

    drop(courier);
    super::super::finish_chat_shutdown(&next).unwrap();
}

/// The daemon is lost after the update's stop ended the run, while the
/// conversation already holds the next prompt, unsent, for the update. The
/// daemon that serves next must not take that prompt for lost work.
#[test]
fn a_daemon_lost_while_the_update_holds_the_next_prompt_keeps_the_queue() {
    if isolated("a_daemon_lost_while_the_update_holds_the_next_prompt_keeps_the_queue").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    request.prompt = "HOLD_UNTIL_INTERRUPT".into();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    eventually(
        || root.join("turn-open").exists(),
        "the provider never began its open turn",
    );
    let agent = first.agent.id;
    let queued = queue_in_order(&host, &request, agent, &[1, 2]);
    let chat = chat_of(&host, agent);
    let _drain = crate::instance::UpdateDrain::acquire().unwrap();
    process(
        &host,
        Authority::default(),
        Operation::SuspendForUpdate { chat },
    )
    .unwrap();
    let store = registry(&host).unwrap();
    eventually(
        || {
            store
                .lock()
                .unwrap()
                .agent_run_resumes_after_update(first.run.id)
                .unwrap()
        },
        "the stopped run did not go back to carry on",
    );
    assert_queued(&host, &queued);

    let mut next = Registry::at(&path).unwrap();
    next.interrupt_unproven_agent_runs(now()).unwrap();
    assert!(next.agent_run_resumes_after_update(first.run.id).unwrap());
    assert_eq!(next.agent_run(first.run.id).unwrap().state, State::Accepted);
    for run in &queued {
        let claimed = !next.agent_run_is_queued(*run).unwrap();
        let run = next.agent_run(*run).unwrap();
        assert_eq!(run.state, State::Accepted, "claimed={claimed} {run:?}");
    }
    assert!(
        !next.agent_has_unverified_run(agent).unwrap(),
        "the update's stop needs no acknowledgment"
    );
}

#[test]
fn an_owners_prompt_goes_on_from_an_interrupted_run() {
    if isolated("an_owners_prompt_goes_on_from_an_interrupted_run").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let authority = Authority::default();
    let first = submit(&host, &authority, request.clone()).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);

    let agent = first.agent.id;
    let store = registry(&host).unwrap();
    let interrupted = {
        let mut store = store.lock().unwrap();
        let lost = store
            .submit_agent(
                &crate::agent_execution::Origin::User,
                &Submit {
                    destination: Destination::Existing(agent),
                    prompt: "A prompt whose delivery cannot be proved".into(),
                    idempotency_key: "lost-turn".into(),
                    ..request.clone()
                },
                now(),
            )
            .unwrap();
        assert!(store.claim_agent_dispatch(&lost, now()).unwrap());
        store.interrupt_unproven_agent_runs(now()).unwrap();
        store.agent_run(lost.run.id).unwrap()
    };

    let follow_up = Submit {
        destination: Destination::Existing(agent),
        prompt: "Continue from what I inspected".into(),
        idempotency_key: "acknowledged-follow-up".into(),
        ..request
    };
    let call = |operation| {
        crate::host::client::process_request(
            &host,
            0,
            crate::terminal_ipc::ClientRequest::Agent {
                authority: authority.clone(),
                operation,
            },
        )
        .map(|reply| reply.0)
    };
    let refused = call(Operation::ContinueInterrupted {
        request: follow_up.clone(),
        interrupted: RunId::new(),
    })
    .unwrap_err();
    assert_eq!(
        refused.code,
        crate::terminal_ipc::ProtocolErrorCode::InvalidRequest
    );
    assert!(refused.message.contains(&interrupted.id.to_string()));
    assert_eq!(prompts(path.parent().unwrap()), 1);

    let named = Operation::ContinueInterrupted {
        request: follow_up.clone(),
        interrupted: interrupted.id,
    };
    let plain = Operation::Prompt {
        request: follow_up,
        interrupt: false,
    };
    let crate::terminal_ipc::ServerResponse::Agent(Reply::Prompted { accepted, .. }) =
        call(plain.clone()).unwrap()
    else {
        panic!("expected a tracked prompt receipt");
    };
    assert_eq!(accepted.agent.id, agent);
    let continued = settled(&host, accepted.run.id);
    assert_eq!(continued.state, State::Succeeded);
    assert_ne!(continued.id, interrupted.id);
    // A retry finds that run, whether or not it names the interrupted one.
    for retry in [plain, named] {
        let crate::terminal_ipc::ServerResponse::Agent(Reply::Prompted {
            accepted: retried, ..
        }) = call(retry).unwrap()
        else {
            panic!("expected the original tracked prompt receipt");
        };
        assert!(!retried.created);
        assert_eq!(retried.run, continued);
    }
    let refused = call(Operation::CloseInterrupted {
        agent,
        interrupted: interrupted.id,
    })
    .unwrap_err();
    assert!(refused.message.contains("no longer blocks this agent"));
    let (current, run) = status(&host, &authority, agent).unwrap();
    assert!(!current.closed);
    assert_eq!(run, continued);
    assert_eq!(
        store.lock().unwrap().agent_run(interrupted.id).unwrap(),
        interrupted
    );
    assert_eq!(prompts(path.parent().unwrap()), 2);
}

/// Retrying a follow-up whose run the agent received and that has since
/// ended reports how it ended, rather than that it was sent or never was.
#[test]
fn a_retried_follow_up_says_the_agent_received_it() {
    use crate::agent_execution::{ENDED, ResultSummary, Start};
    if isolated("a_retried_follow_up_says_the_agent_received_it").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let follow_up = Submit {
        destination: Destination::Existing(first.agent.id),
        prompt: "HOLD_CLEANUP_BUSY".into(),
        idempotency_key: "held".into(),
        ..request
    };
    let (held, start) =
        super::prompt(&host, &Authority::default(), follow_up.clone(), false).unwrap();
    assert_eq!(start, Start::Sent { resumed: false });
    let registry = registry(&host).unwrap();
    let run = || registry.lock().unwrap().agent_run(held.run.id).unwrap();
    eventually(
        || run().provider_key.is_some(),
        "the provider never acknowledged its held turn",
    );
    // The provider fails the turn it had begun.
    let current = run();
    registry
        .lock()
        .unwrap()
        .update_agent_run(
            current.id,
            current.revision,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary {
                    diagnostic: Some("The provider reported an API error.".into()),
                    ..Default::default()
                },
            },
            now(),
        )
        .unwrap();

    let error = super::prompt(&host, &Authority::default(), follow_up, false)
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        format!(
            "{ENDED}run {} ended failed after the agent received it. The provider reported an API error.",
            &held.run.id.to_string()[..8]
        )
    );
    std::fs::write(root.join("cleanup-release"), "").unwrap();
}

/// A message for an agent whose process stopped and whose conversation cannot
/// reopen by itself is held, not lost, and says why; it becomes a run once.
#[test]
fn a_message_to_a_stopped_agent_that_cannot_reopen_waits_and_says_why() {
    use crate::agent_execution::mailbox::{Handoff, Reach, State as Delivery};
    if isolated("a_message_to_a_stopped_agent_that_cannot_reopen_waits_and_says_why").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    super::super::finish_chat_shutdown(&host).unwrap();
    drop(host);
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("restarted-delivery-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("restarted-delivery"),
    });
    state.install_model(Registry::at(&path).unwrap());
    let host = Arc::new(crate::host::state::HostLock::new(state));

    // The agent is named though no session of it runs.
    let handed = deliver(&host, accepted.agent.id.to_string(), "Are you there?");
    assert_eq!(handed.delivery.sent.reach, Reach::Offline);
    let Some(Handoff::Held { agent, reason }) = &handed.agent else {
        panic!("{handed:?}");
    };
    assert_eq!(*agent, accepted.agent.id);
    assert!(
        reason.contains("Cannot reopen the agent's conversation"),
        "{reason}"
    );
    let (message, latest) = {
        let registry = registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        (
            registry
                .message(handed.delivery.sent.message.id)
                .unwrap()
                .unwrap(),
            registry.latest_agent_run(accepted.agent.id).unwrap(),
        )
    };
    assert_eq!(message.state, Delivery::Pending, "the message is not lost");
    assert_eq!(latest.state, State::Failed, "{latest:?}");
    // The courier does not try again with every scan.
    let courier = mailbox::Courier::start(&host).unwrap();
    courier.wake_and_wait_for_scan();
    courier.wake_and_wait_for_scan();
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .latest_agent_run(accepted.agent.id)
            .unwrap()
            .id,
        latest.id
    );

    // A follow-up fails the same way, and retrying it reports that failure
    // again rather than that it was sent.
    let follow_up = Submit {
        name: None,
        destination: Destination::Existing(accepted.agent.id),
        prompt: "Carry on".into(),
        idempotency_key: "follow-up".into(),
    };
    for attempt in ["first", "retry"] {
        let error = super::prompt(&host, &Authority::default(), follow_up.clone(), false)
            .expect_err(attempt);
        assert!(
            error
                .to_string()
                .starts_with(crate::agent_execution::NOT_SENT),
            "{attempt}: {error}"
        );
        assert!(
            error
                .to_string()
                .contains("Cannot reopen the agent's conversation"),
            "{attempt}: {error}"
        );
    }
}

/// The parent's provider ended and the person then closed its pane, which leaves
/// its record open.
#[test]
fn a_childs_report_does_not_start_a_parent_the_person_closed() {
    use crate::agent_execution::mailbox::{Handoff, Outgoing, State as Delivery, To};
    if isolated("a_childs_report_does_not_start_a_parent_the_person_closed").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let parent = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let agent = parent.agent.id;
    let session = chat_of(&host, agent);
    let handle = host.lock().unwrap().chats[&session].handle();
    let pid: libc::pid_t = std::fs::read_to_string(root.join("provider-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let child = submit(
        &host,
        &agent_authority(&host, agent),
        Submit {
            idempotency_key: "child".into(),
            ..request
        },
    )
    .unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    // SAFETY: the PID names the parent's own provider, which is still running
    // until this signal ends it.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    eventually(|| handle.is_completed(), "the provider never exited");
    let registry = registry(&host).unwrap();
    registry
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: parent.agent.placement.clone(),
            panes: Vec::new(),
            closed: vec![crate::model::CardId::from_uuid(agent.as_uuid())],
        })
        .unwrap();
    let latest = || registry.lock().unwrap().latest_agent_run(agent).unwrap().id;

    let courier = mailbox::Courier::start(&host).unwrap();
    let Reply::Handed(report) = process(
        &host,
        agent_authority(&host, child.agent.id),
        Operation::Deliver(Outgoing {
            to: To::Session(agent.to_string()),
            body: "The work is done".into(),
            wait_ms: None,
        }),
    )
    .unwrap() else {
        panic!("expected a handed receipt");
    };
    assert!(
        matches!(&report.agent, Some(Handoff::Held { reason, .. }) if reason.contains("closed")),
        "{report:?}"
    );
    courier.wake_and_wait_for_scan();
    let message = registry
        .lock()
        .unwrap()
        .message(report.delivery.sent.message.id)
        .unwrap()
        .unwrap();
    assert_eq!(message.state, Delivery::Pending);
    assert_eq!(latest(), parent.run.id);

    // The person sets it to work again by writing to it.
    deliver(&host, agent.to_string(), "Carry on");
    eventually(
        || latest() != parent.run.id,
        "the person's message never became a run",
    );
    drop(courier);
}

enum MailboxStart {
    CrashBeforePrompt,
    ExitBeforeResult,
}

/// Another starter takes the message's run while Send waits for the agent's
/// start gate. When `read`, the agent reads it with Inbox --all before the
/// competing run ends and Send reports how it was handed over.
fn mailbox_start_receipt(start: MailboxStart, read: bool) -> MailboxStartReceipt {
    use crate::agent_execution::mailbox::{Inbox, Outgoing, To};
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let agent = first.agent.id;
    let session = chat_of(&host, agent);
    let reader = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(session)
        .unwrap();
    // A starter that holds the agent's start gate goes first: the send's own
    // start waits behind it.
    let gate = start_gate(&host, agent);
    let (handed, run, inbox) = std::thread::scope(|scope| {
        let starting = gate.lock().unwrap();
        let sending = scope.spawn(|| {
            let Reply::Handed(handed) = process(
                &host,
                Authority::default(),
                Operation::Deliver(Outgoing {
                    to: To::Session(session.to_string()),
                    body: "The checks passed; tag the release.".into(),
                    wait_ms: None,
                }),
            )
            .unwrap() else {
                panic!("expected a handed receipt");
            };
            handed
        });
        let queued = || {
            registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .queued_agent_runs()
                .unwrap()
                .into_iter()
                .find(|accepted| accepted.agent.id == agent)
        };
        eventually(
            || queued().is_some(),
            "the send never gave the message to a run",
        );
        let accepted = queued().unwrap();
        let mut inbox = None;
        if read {
            let Reply::Inbox(read) = process(
                &host,
                reader.clone(),
                Operation::Inbox(Inbox {
                    all: true,
                    replies_to: None,
                }),
            )
            .unwrap() else {
                panic!("inbox reply");
            };
            assert_eq!(read.len(), 1, "{read:?}");
            inbox = Some(read[0].id);
        }
        match start {
            MailboxStart::CrashBeforePrompt => {
                // Lose the provider before the competing dispatch writes.
                let handle = host.lock().unwrap().chats[&session].handle();
                let pid: libc::pid_t = std::fs::read_to_string(root.join("provider-pid"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                // SAFETY: the PID names the fixture's own provider, which is
                // still running until this signal ends it.
                assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
                eventually(|| handle.is_completed(), "the provider never exited");
            }
            MailboxStart::ExitBeforeResult => {
                std::fs::write(root.join("exit-before-result"), "").unwrap();
            }
        }
        dispatch_accepted(&host, accepted.clone()).unwrap();
        let ended = settled(&host, accepted.run.id);
        let (state, provider_key, prompt_count) = match start {
            MailboxStart::CrashBeforePrompt => (State::Failed, false, 1),
            MailboxStart::ExitBeforeResult => (State::Interrupted, true, 2),
        };
        assert_eq!(
            (ended.state, ended.provider_key.is_some()),
            (state, provider_key),
            "{ended:?}"
        );
        assert_eq!(prompts(root), prompt_count);
        drop(starting);
        (sending.join().unwrap(), accepted.run.id, inbox)
    });
    let stored = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .message(handed.delivery.sent.message.id)
        .unwrap()
        .unwrap();
    close(&host, &Authority::default(), agent).unwrap();
    MailboxStartReceipt {
        handed,
        run,
        session,
        inbox,
        stored,
    }
}

/// What [`mailbox_start_receipt`] observed: the send's receipt, the run it
/// gave the message to, the agent's session, the message its inbox read and
/// the message as stored once the send returned.
struct MailboxStartReceipt {
    handed: crate::agent_execution::mailbox::Handed,
    run: RunId,
    session: TerminalId,
    inbox: Option<crate::model::MessageId>,
    stored: crate::agent_execution::mailbox::Message,
}

/// A message read while the run it was given to failed before reaching the
/// provider is not given back, so the send cannot confirm the run took it;
/// the receipt says the agent read it, where it was given (#5861).
#[test]
fn a_message_read_before_its_run_fails_unsent_is_sent_as_read() {
    use crate::agent_execution::mailbox::{Handoff, State as Delivery};
    if isolated("a_message_read_before_its_run_fails_unsent_is_sent_as_read").is_some() {
        return;
    }
    let MailboxStartReceipt {
        handed,
        run,
        session,
        inbox,
        ..
    } = mailbox_start_receipt(MailboxStart::CrashBeforePrompt, true);
    assert!(
        matches!(&handed.agent, Some(Handoff::Unknown { run: ended, .. }) if *ended == run),
        "{handed:?}"
    );
    let sent = &handed.delivery.sent.message;
    assert_eq!(Some(sent.id), inbox, "the receipt is for the message read");
    assert_eq!(sent.state, Delivery::Read, "{handed:?}");
    assert_eq!(sent.to.session, Some(session));
}

/// Unread, the same failed run gives the message back, to arrive as a
/// message: the read is what leaves its outcome unknown above.
#[test]
fn an_unread_message_whose_run_fails_unsent_is_held_again() {
    use crate::agent_execution::mailbox::{Handoff, State as Delivery};
    if isolated("an_unread_message_whose_run_fails_unsent_is_held_again").is_some() {
        return;
    }
    let MailboxStartReceipt { handed, stored, .. } =
        mailbox_start_receipt(MailboxStart::CrashBeforePrompt, false);
    assert!(
        matches!(&handed.agent, Some(Handoff::Held { .. })),
        "{handed:?}"
    );
    assert_eq!(stored.state, Delivery::Pending, "it waits to arrive again");
}

#[test]
fn a_message_read_before_its_claude_run_is_interrupted_is_sent_as_read() {
    use crate::agent_execution::mailbox::{Handoff, State as Delivery};
    if isolated("a_message_read_before_its_claude_run_is_interrupted_is_sent_as_read").is_some() {
        return;
    }
    let MailboxStartReceipt {
        handed,
        run,
        session,
        inbox,
        stored,
    } = mailbox_start_receipt(MailboxStart::ExitBeforeResult, true);
    assert!(
        matches!(&handed.agent, Some(Handoff::Unknown { run: ended, .. }) if *ended == run),
        "{handed:?}"
    );
    let sent = &handed.delivery.sent.message;
    assert_eq!(Some(sent.id), inbox, "the receipt is for the message read");
    assert_eq!(sent.state, Delivery::Read, "{handed:?}");
    assert_eq!(sent.to.session, Some(session));
    assert_eq!(stored.state, Delivery::Read);
}

#[test]
fn locked_mailbox_requests_are_retryable_without_accepting_or_consuming_mail() {
    use crate::{
        agent_execution::{
            Lineage,
            mailbox::{Inbox, Message, Outgoing, Party, Receipt, State as Delivery, To},
        },
        model::MessageId,
        terminal::ipc::{ClientRequest, ProtocolErrorCode},
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mailbox.sqlite3");
    let host = crate::host::service::test_host();
    host.lock()
        .unwrap()
        .install_model(Registry::at(&path).unwrap());
    let store = registry(&host).unwrap();
    // Each operation meets the rival's lock at once rather than after the
    // store's busy timeout; what it reports is the contract under test.
    store
        .lock()
        .unwrap()
        .set_busy_handler_for_test(Some(|_| false))
        .unwrap();
    let incoming = Message {
        id: MessageId::new(),
        from: Party {
            lineage: Some(Lineage(TerminalId::new())),
            session: None,
            title: None,
            device: None,
        },
        to: Party::user(),
        reply_to: None,
        body: "fixture message".into(),
        wait_until_ms: None,
        state: Delivery::Pending,
        created_ms: now(),
    };
    store.lock().unwrap().post_message(&incoming).unwrap();
    let outgoing = Outgoing {
        to: To::Sender(incoming.id.to_string()),
        body: "fixture reply".into(),
        wait_ms: None,
    };
    let query = Inbox {
        all: false,
        replies_to: None,
    };
    let invoke = |operation| {
        crate::host::client::process_request(
            &host,
            1,
            ClientRequest::Agent {
                authority: Authority::default(),
                operation,
            },
        )
    };
    for operation in [
        Operation::SendMessage(outgoing.clone()),
        Operation::Send(outgoing.clone()),
        Operation::Deliver(outgoing),
        Operation::Inbox(query.clone()),
        Operation::AcknowledgeInbox(Receipt {
            ids: vec![incoming.id],
        }),
    ] {
        let mut rival = rusqlite::Connection::open(&path).unwrap();
        let tx = rival
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let refusal = invoke(operation).unwrap_err();
        tx.rollback().unwrap();
        assert_eq!(refusal.code, ProtocolErrorCode::StoreBusy, "{refusal:?}");
        assert!(refusal.retryable, "{refusal:?}");
        assert_eq!(
            store.lock().unwrap().peek_messages(None, &query).unwrap(),
            vec![incoming.clone()]
        );
        assert!(
            store
                .lock()
                .unwrap()
                .peek_messages(incoming.from.lineage, &query)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn an_acp_agent_s_launch_names_its_mode_in_its_own_words() {
    use crate::agent::Provider;
    use crate::agent_execution::{Spec, Surface, Target};
    let spec = |mode: &str| Spec {
        provider: Provider::Antigravity,
        account: None,
        target: Target {
            repository: "/work".into(),
            directory: "/work".into(),
            placement: None,
        },
        surface: Surface::Chat,
        model: Some("gemini-3.8-flash".into()),
        permission_mode: Some(mode.into()),
        reasoning_effort: Some("low".into()),
    };
    assert_eq!(
        launch_options(&spec("acceptEdits")),
        [
            "--model",
            "gemini-3.8-flash",
            "--mode",
            "accept-edits",
            "--effort",
            "low"
        ]
    );
    // This recipe feeds the native chat adapter, which names the default
    // over ACP even though the stock terminal command cannot take it.
    assert_eq!(
        launch_options(&spec("default")),
        [
            "--model",
            "gemini-3.8-flash",
            "--mode",
            "default",
            "--effort",
            "low"
        ]
    );
}

/// Muse's own `never` keeps its sandbox, so an agent given full access by
/// either name is launched in the mode that has none.
#[test]
fn a_muse_agent_s_full_access_launches_it_without_its_sandbox() {
    use crate::agent::Provider;
    use crate::agent_execution::{Spec, Surface, Target};
    let bypass = crate::chat::ANTIGRAVITY_BYPASS;
    for (named, launched) in [
        (bypass, bypass),
        ("never", bypass),
        ("auto", "on-request"),
        ("manual", "untrusted"),
        ("dontAsk", "dontAsk"),
    ] {
        let spec = Spec {
            provider: Provider::Muse,
            account: None,
            target: Target {
                repository: "/work".into(),
                directory: "/work".into(),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: Some(named.into()),
            reasoning_effort: None,
        };
        let options = launch_options(&spec);
        assert_eq!(options, ["--approval-mode", launched], "{named}");
        let launch = crate::chat::Launch {
            provider: Provider::Muse,
            recipe: crate::model::LaunchRecipe {
                program: "/nonexistent/muse".into(),
                arguments: options,
                working_directory: "/work".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        };
        let (process, _) = crate::chat::protocol::create_for_start(&launch).unwrap();
        assert_eq!(
            crate::agent::muse::disables_sandbox(&process.arguments),
            launched == bypass,
            "{named}: {:?}",
            process.arguments
        );
    }
}

/// Antigravity bypasses through its launch switch, which the launch places
/// in place of a mode value (#7753).
#[test]
fn an_antigravity_agent_bypasses_through_its_launch_switch() {
    use crate::agent::{Provider, antigravity::BYPASS_SWITCH};
    use crate::agent_execution::{Spec, Surface, Target};
    let spec = Spec {
        provider: Provider::Antigravity,
        account: None,
        target: Target {
            repository: "/work".into(),
            directory: "/work".into(),
            placement: None,
        },
        surface: Surface::Chat,
        model: None,
        permission_mode: Some(crate::chat::ANTIGRAVITY_BYPASS.into()),
        reasoning_effort: None,
    };
    assert!(launches_by_switch(&spec));
    assert!(launch_options(&spec).is_empty());
    let mut recipe = crate::model::LaunchRecipe {
        program: "agy".into(),
        arguments: launch_options(&spec),
        working_directory: "/work".into(),
        // Not the person's own settings, which may restrict it.
        environment: [("HOME".into(), "/nonexistent-home".into())].into(),
        unset_environment: Default::default(),
    };
    assert!(crate::chat::apply_native_permission_mode(
        &mut recipe,
        Provider::Antigravity,
        crate::chat::ANTIGRAVITY_BYPASS
    ));
    assert_eq!(recipe.arguments, [BYPASS_SWITCH]);
    assert_eq!(
        crate::agent_execution::permission::Ceiling::launched(&recipe).tier(),
        crate::agent_execution::permission::Tier::Full
    );
}

#[test]
fn a_codex_agent_s_launch_names_its_approval_and_sandbox() {
    use crate::agent::Provider;
    use crate::agent_execution::{Spec, Surface, Target};
    let spec = |mode: &str| Spec {
        provider: Provider::Codex,
        account: None,
        target: Target {
            repository: "/work".into(),
            directory: "/work".into(),
            placement: None,
        },
        surface: Surface::Chat,
        model: None,
        permission_mode: Some(mode.into()),
        reasoning_effort: None,
    };
    assert_eq!(
        launch_options(&spec("untrusted/workspace-write")),
        [
            "--ask-for-approval",
            "untrusted",
            "--sandbox",
            "workspace-write"
        ]
    );
    assert_eq!(
        launch_options(&spec("on-request")),
        ["--ask-for-approval", "on-request"]
    );
}

/// Driving browser panes is a session's own work, which its provider gates:
/// one the person moves to a mode that asks keeps its open CDP connection,
/// and may still mint another (#7855).
#[cfg(target_os = "linux")]
#[test]
fn a_session_that_asks_keeps_driving_its_browser_panes() {
    if isolated("a_session_that_asks_keeps_driving_its_browser_panes").is_some() {
        return;
    }
    use crate::{browser_agent, terminal_ipc::ClientRequest};
    use tungstenite::{Message, client::IntoClientRequest};
    let (host, mut request, _) = fixture();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.permission_mode = Some("bypassPermissions".into());
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let authority = agent_authority(&host, accepted.agent.id);
    let client = 77;
    terminals::authenticate(&host, client, &authority).unwrap();
    let endpoint = ClientRequest::Browser(browser_agent::Request::Endpoint);
    terminals::admit(&host, client, &endpoint).unwrap();
    let browser_agent::Reply::Endpoint(url) =
        crate::host::workspace::browser(&host, client, browser_agent::Request::Endpoint).unwrap()
    else {
        panic!("no endpoint");
    };
    let request = url.as_str().into_client_request().unwrap();
    let address = format!(
        "{}:{}",
        request.uri().host().unwrap(),
        request.uri().port_u16().unwrap()
    );
    let stream = std::net::TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let (mut socket, _) = tungstenite::client(request, stream).unwrap();
    socket
        .send(Message::text(r#"{"id":1,"method":"Target.getTargets"}"#))
        .unwrap();
    assert!(
        socket
            .read()
            .unwrap()
            .to_text()
            .unwrap()
            .contains("targetInfos")
    );

    // The person sets the session's mode as the app does.
    let (agent, _) = status(&host, &Authority::default(), accepted.agent.id).unwrap();
    let handle = host
        .lock()
        .unwrap()
        .chats
        .get(&agent.session.as_ref().unwrap().id())
        .unwrap()
        .handle()
        .clone();
    handle
        .command(Command::SetPermissionMode {
            mode: "manual".into(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle
        .permission_mode()
        .is_none_or(|mode| mode == "bypassPermissions")
    {
        assert!(Instant::now() < deadline, "the mode never changed");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(terminals::may_drive_browsers(&host, &authority));
    terminals::admit(&host, client, &endpoint).unwrap();
    socket
        .send(Message::text(r#"{"id":2,"method":"Target.getTargets"}"#))
        .unwrap();
    let reply = loop {
        match socket.read().unwrap() {
            Message::Text(text) if text.contains(r#""id":2"#) => break text,
            Message::Close(frame) => panic!("the connection closed: {frame:?}"),
            _ => continue,
        }
    };
    assert!(reply.contains("targetInfos"), "{reply}");
}

#[test]
fn saved_command_dispatches_its_rendered_prompt_once_without_a_window() {
    if isolated("saved_command_dispatches_its_rendered_prompt_once_without_a_window").is_some() {
        return;
    }
    use crate::commands::{
        Accepts, Accounts, Definition, Request, Response, RunOutcome, RunRequest, Session, Variant,
    };
    use uuid::Uuid;

    let (host, original, path) = fixture();
    let Destination::New(spec) = original.destination else {
        unreachable!()
    };
    let request = |operation| {
        super::super::client::process_request(
            &host,
            1,
            ClientRequest::Command {
                authority: Authority::default(),
                operation,
            },
        )
        .unwrap()
        .0
    };
    let command = Uuid::new_v4();
    assert!(matches!(
        request(Request::Create {
            request: command,
            definition: Definition {
                name: "Write test marker".into(),
                description: String::new(),
                accepts: Accepts::Nothing,
                prompt: "QUEUE_ORDER_{{input}}".into(),
                input_label: Some("Marker".into()),
                variants: vec![Variant {
                    provider: Provider::Claude,
                    model: None,
                    reasoning_effort: None,
                    permission_mode: None,
                }],
                accounts: Accounts::Auto,
                session: Session::Foreground,
            },
        }),
        ServerResponse::Command(Response::Command(saved)) if saved.revision == 1
    ));
    let run = RunRequest {
        command,
        revision: 1,
        subject: None,
        input: Some("31".into()),
        project: Some(spec.target.repository),
        agent: None,
        idempotency_key: Uuid::new_v4(),
        account: None,
    };
    let ServerResponse::Command(Response::Run(outcome)) = request(Request::Run(run.clone())) else {
        panic!("the command did not return a receipt");
    };
    let RunOutcome::ContinuedInBackground(started) = *outcome else {
        panic!("a foreground command needs to continue without a window");
    };
    let finished = settled(&host, started.id);
    assert_eq!(finished.state, State::Succeeded, "{finished:?}");
    assert_eq!(finished.result.text, "SERVICE_RESULT_1");
    assert!(matches!(
        request(Request::Run(run)),
        ServerResponse::Command(Response::Run(outcome))
            if matches!(outcome.as_ref(), RunOutcome::Replayed(replay)
                if replay.id == started.id && replay.state == State::Succeeded)
    ));
    let root = path.parent().unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("spawns")).unwrap(),
        "spawn\n"
    );
    assert_eq!(std::fs::read_to_string(root.join("order")).unwrap(), "31\n");
    assert!(
        close(&host, &Authority::default(), started.agent)
            .unwrap()
            .closed
    );
}

/// An agent's create becomes a proposal for the person to review. Only the
/// person resolves proposals, removes commands or chooses an account, and a
/// closed session's capability manages nothing.
#[test]
fn only_the_person_approves_removes_or_overrides_an_agents_saved_commands() {
    if isolated("only_the_person_approves_removes_or_overrides_an_agents_saved_commands").is_some()
    {
        return;
    }
    use crate::commands::{
        Accepts, Accounts, CreatedBy, Definition, ProposalState, Request, Response, RunError,
        RunRequest, Session, Variant,
    };
    use uuid::Uuid;

    let (host, mut original, _path) = fixture();
    let Destination::New(spec) = &mut original.destination else {
        unreachable!()
    };
    spec.permission_mode = Some("default".into());
    let project = spec.target.repository.clone();
    let parent = submit(&host, &Authority::default(), original).unwrap();
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let agent = agent_authority(&host, parent.agent.id);
    let person = Authority::default();
    let request = |authority: &Authority, operation| {
        let ServerResponse::Command(response) = super::super::client::process_request(
            &host,
            1,
            ClientRequest::Command {
                authority: authority.clone(),
                operation,
            },
        )
        .unwrap()
        .0
        else {
            panic!("expected a saved command reply");
        };
        response
    };
    let denied = |response: Response| {
        assert!(
            matches!(response, Response::Refused(RunError::PermissionDenied(_))),
            "{response:?}"
        );
    };
    let definition = |mode: Option<&str>| Definition {
        name: "Agent proposal".into(),
        description: String::new(),
        accepts: Accepts::Nothing,
        prompt: "Review {{project}}".into(),
        input_label: None,
        variants: vec![Variant {
            provider: Provider::Claude,
            model: None,
            reasoning_effort: None,
            permission_mode: mode.map(str::to_owned),
        }],
        accounts: Accounts::Auto,
        session: Session::Background,
    };

    // A looser mode than the agent's own is refused, not saved for approval.
    denied(request(
        &agent,
        Request::Create {
            request: Uuid::new_v4(),
            definition: definition(Some("bypassPermissions")),
        },
    ));
    let Response::Proposal(proposal) = request(
        &agent,
        Request::Create {
            request: Uuid::new_v4(),
            definition: definition(None),
        },
    ) else {
        panic!("an agent's create must become a proposal");
    };
    assert_eq!(proposal.state, ProposalState::Pending);
    assert_eq!(
        proposal.definition.variants[0].permission_mode.as_deref(),
        Some("default")
    );
    assert!(matches!(
        request(&person, Request::List { after: None, limit: 10 }),
        Response::Listed(commands) if commands.is_empty()
    ));
    assert!(matches!(
        request(&agent, Request::Proposal { id: proposal.id }),
        Response::Proposal(own) if own.id == proposal.id
    ));

    for operation in [
        Request::ResolveProposal {
            id: proposal.id,
            revision: proposal.revision,
            approved: true,
        },
        Request::Proposals {
            after: None,
            limit: 10,
        },
        Request::PendingRunConfirmations {
            after: None,
            limit: 10,
        },
    ] {
        denied(request(&agent, operation));
    }

    let Response::Proposal(approved) = request(
        &person,
        Request::ResolveProposal {
            id: proposal.id,
            revision: proposal.revision,
            approved: true,
        },
    ) else {
        panic!("the person approves the proposal");
    };
    let ProposalState::Approved {
        target: command,
        revision,
    } = approved.state
    else {
        panic!("{approved:?}");
    };
    let Response::Command(saved) = request(&agent, Request::Show { id: command }) else {
        panic!("an agent can read a saved command");
    };
    assert!(matches!(saved.created_by, CreatedBy::Agent { .. }));
    assert_eq!(saved.definition, approved.definition);

    denied(request(
        &agent,
        Request::Remove {
            id: command,
            revision,
        },
    ));
    // Refused before any account is read.
    denied(request(
        &agent,
        Request::Run(RunRequest {
            command,
            revision,
            subject: None,
            input: None,
            project: Some(project),
            agent: None,
            idempotency_key: Uuid::new_v4(),
            account: Some("claude/system".parse().unwrap()),
        }),
    ));

    assert!(close(&host, &person, parent.agent.id).unwrap().closed);
    denied(request(
        &agent,
        Request::List {
            after: None,
            limit: 10,
        },
    ));
    assert!(matches!(
        request(
            &person,
            Request::Remove {
                id: command,
                revision
            }
        ),
        Response::Removed
    ));
}

#[test]
fn a_linked_computers_daemon_relays_its_sessions_mail_once_and_their_replies() {
    use crate::{
        agent_execution::{
            Lineage,
            mailbox::{Message, Party, State as Delivery},
        },
        device_trust::{
            LinkKey, Relay, RelayReply, RelayedMail, Request, peer_lineage, relay_proof,
        },
        host::{agent_execution::mailbox::relay::serve_at, device_trust},
        model::MessageId,
        terminal_ipc::ProtocolErrorCode,
    };

    if isolated("a_linked_computers_daemon_relays_its_sessions_mail_once_and_their_replies")
        .is_some()
    {
        return;
    }
    let (host, _, registry_path) = fixture();
    let registry = registry(&host).unwrap();
    let trust = registry_path.with_file_name("device-trust.json");
    let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
    device_trust::process_at(
        &trust,
        Request::RegisterPeer {
            peer,
            label: "laptop".into(),
            key: key.clone(),
        },
    )
    .unwrap();
    let client = 51;
    let _delivery = host.lock().unwrap().register_client(client);
    let relay = |request| serve_at(&trust, &host, client, request);
    // A watch in a thread of its own, as the linked computer's daemon waits.
    let watching = || {
        let (trust, host) = (trust.clone(), host.clone());
        std::thread::spawn(move || {
            serve_at(&trust, &host, client, Relay::Watch { refused: vec![] })
        })
    };

    // Nothing is relayed before the connection proves itself, and a
    // session's proof for the same nonce is no relay proof.
    let watch = || relay(Relay::Watch { refused: vec![] });
    let refused = watch().unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::PermissionDenied);
    let nonce = device_trust::challenge(&host, client).unwrap();
    let forged = relay(Relay::Authenticate {
        peer,
        proof: relay_proof(&LinkKey::generate().unwrap(), &nonce, peer),
    })
    .unwrap_err();
    assert_eq!(forged.code, ProtocolErrorCode::PermissionDenied);
    let nonce = device_trust::challenge(&host, client).unwrap();
    assert_eq!(
        relay(Relay::Authenticate {
            peer,
            proof: relay_proof(&key, &nonce, peer),
        })
        .unwrap(),
        RelayReply::Authenticated
    );

    // A session of the linked computer proved itself here; a session here
    // answers what it asked while it waits, and asks it something else.
    let (laptop, device) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
    let linked = peer_lineage(peer, laptop);
    registry
        .lock()
        .unwrap()
        .note_peer_lineage(peer, laptop, linked, 1)
        .unwrap();
    let party = |lineage| Party {
        lineage: Some(lineage),
        session: None,
        title: None,
        device: None,
    };
    let message = |from, to, reply_to, wait_until_ms, body: &str| Message {
        id: MessageId::new(),
        from: party(from),
        to: party(to),
        reply_to,
        body: body.into(),
        wait_until_ms,
        state: Delivery::Pending,
        created_ms: now(),
    };
    let asked = message(linked, device, None, Some(now() + 600_000), "Still there?");
    let held = message(device, linked, Some(asked.id), None, "Yes");
    let answer = message(
        device,
        linked,
        None,
        Some(now() + 60_000),
        "Found it in parse()",
    );
    {
        let mut registry = registry.lock().unwrap();
        for message in [&asked, &held, &answer] {
            registry.post_message(message).unwrap();
        }
    }
    let mail = |reply| match reply {
        Ok(RelayReply::Mail(mail)) => mail,
        other => panic!("{other:?}"),
    };
    // The reply held for an asker waiting here, as `cagents --device`
    // waits, stays here for it.
    let given = mail(watch());
    assert_eq!(
        given
            .iter()
            .map(|mail| (mail.lineage, mail.id))
            .collect::<Vec<_>>(),
        [(laptop, answer.id)]
    );
    assert_eq!(given[0].sender_lineage, Some(device));
    assert!(given[0].waiting_ms.is_some_and(|left| left <= 60_000));
    // Given again until the linked computer says it kept it, unless it
    // refuses mail for the session now.
    let ids = |mail: Vec<RelayedMail>| mail.iter().map(|mail| mail.id).collect::<Vec<_>>();
    assert_eq!(ids(mail(watch())), [answer.id]);
    let other = Lineage(TerminalId::new());
    let desk = peer_lineage(peer, other);
    registry
        .lock()
        .unwrap()
        .note_peer_lineage(peer, other, desk, 1)
        .unwrap();
    let elsewhere = message(device, desk, None, None, "And you?");
    registry.lock().unwrap().post_message(&elsewhere).unwrap();
    let given = mail(relay(Relay::Watch {
        refused: vec![laptop],
    }));
    assert_eq!(
        given
            .iter()
            .map(|mail| (mail.lineage, mail.id))
            .collect::<Vec<_>>(),
        [(other, elsewhere.id)]
    );
    relay(Relay::Acknowledge {
        lineage: other,
        ids: vec![elsewhere.id],
    })
    .unwrap();
    assert_eq!(
        relay(Relay::Acknowledge {
            lineage: laptop,
            ids: vec![answer.id],
        })
        .unwrap(),
        RelayReply::Acknowledged
    );
    // It acknowledges only for its own sessions.
    let foreign = relay(Relay::Acknowledge {
        lineage: Lineage(TerminalId::new()),
        ids: vec![answer.id],
    })
    .unwrap_err();
    assert_eq!(foreign.code, ProtocolErrorCode::PermissionDenied);

    // Once nothing waits, a watch waits, and mail left meanwhile ends it.
    let waiting = watching();
    let later = message(device, linked, None, None, "One more thing");
    registry.lock().unwrap().post_message(&later).unwrap();
    let given = mail(waiting.join().unwrap());
    assert_eq!(
        given.iter().map(|mail| mail.id).collect::<Vec<_>>(),
        [later.id]
    );
    relay(Relay::Acknowledge {
        lineage: laptop,
        ids: vec![later.id],
    })
    .unwrap();

    // The linked computer's session replies through the relay, named by the
    // link's label for that computer.
    let id = MessageId::new();
    let reply_once = || {
        relay(Relay::Reply {
            id,
            lineage: laptop,
            title: Some("Lead".into()),
            reply_to: answer.id,
            body: "Thanks, fixing it".into(),
            wait_ms: Some(60_000),
        })
    };
    let replied = reply_once().unwrap();
    assert!(matches!(replied, RelayReply::Replied { .. }), "{replied:?}");
    // Relayed again after its answer was lost, it is kept once, and held for
    // the session here that waits on it, as a reply from this computer is.
    assert_eq!(reply_once().unwrap(), replied);
    assert!(
        !registry
            .lock()
            .unwrap()
            .deliverable_to(device, now())
            .unwrap()
            .iter()
            .any(|message| message.id == id)
    );
    let reply = registry.lock().unwrap().message(id).unwrap().unwrap();
    assert_eq!(reply.reply_to, Some(answer.id));
    assert_eq!(reply.to.lineage, Some(device));
    assert_eq!(reply.from.lineage, Some(linked));
    assert_eq!(reply.from.title.as_deref(), Some("Lead"));
    assert_eq!(reply.from.device.as_deref(), Some("laptop"));
    let frame = crate::agent_execution::mailbox::frame(&reply, now());
    assert!(frame.contains("; sent from laptop"), "{frame}");
    // An answer to it goes at once, though its sender waits: it waits on its
    // own computer, which holds the answer for it.
    let back = message(device, linked, Some(id), None, "Thanks");
    registry.lock().unwrap().post_message(&back).unwrap();
    assert_eq!(ids(mail(watch())), [back.id]);
    relay(Relay::Acknowledge {
        lineage: laptop,
        ids: vec![back.id],
    })
    .unwrap();
    // It answers only as a session of its computer that proved itself here.
    let stranger = relay(Relay::Reply {
        id: MessageId::new(),
        lineage: Lineage(TerminalId::new()),
        title: None,
        reply_to: answer.id,
        body: "Not mine".into(),
        wait_ms: None,
    })
    .unwrap_err();
    assert_eq!(stranger.code, ProtocolErrorCode::PermissionDenied);

    // The relay's connection may do nothing else.
    let error = crate::host::client::process_request(
        &host,
        client,
        crate::terminal_ipc::ClientRequest::Agent {
            authority: Authority::default(),
            operation: Operation::List,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied, "{error:?}");

    // Forgetting the computer ends its relay at once, and a watch under way.
    let waiting = watching();
    device_trust::process_with(&host, &trust, Request::ForgetPeer { peer }).unwrap();
    let ended = waiting.join().unwrap().unwrap_err();
    assert!(ended.message.contains("capability has ended"), "{ended:?}");
    assert!(registry.lock().unwrap().peer_of(linked).unwrap().is_none());
}

#[test]
fn a_session_connection_cannot_become_a_relay() {
    use crate::{
        device_trust::{LinkKey, Relay, Request, relay_proof},
        host::{agent_execution::mailbox::relay::serve_at, device_trust},
        terminal_ipc::ProtocolErrorCode,
    };

    if isolated("a_session_connection_cannot_become_a_relay").is_some() {
        return;
    }
    let (host, _, registry_path) = fixture();
    let trust = registry_path.with_file_name("device-trust.json");
    let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
    device_trust::process_at(
        &trust,
        Request::RegisterPeer {
            peer,
            label: "laptop".into(),
            key: key.clone(),
        },
    )
    .unwrap();
    let client = 52;
    host.client_standing()
        .lock()
        .agent_clients
        .insert(client, crate::agent_execution::Lineage(TerminalId::new()));
    let nonce = device_trust::challenge(&host, client).unwrap();
    let error = serve_at(
        &trust,
        &host,
        client,
        Relay::Authenticate {
            peer,
            proof: relay_proof(&key, &nonce, peer),
        },
    )
    .unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
}

#[test]
fn answer_fields_resolve_exact_ids_and_unique_short_headers() {
    let field = |id: &str, label: &str| chat::Field {
        id: id.into(),
        label: label.into(),
        description: id.into(),
        choices: Vec::new(),
        multiple: false,
        secret: false,
        initial: String::new(),
        choices_only: false,
    };
    let answer = |field: &str, value: &str| chat::Answer {
        field: field.into(),
        values: vec![value.into()],
    };
    let style_id = "Which style should the How to run it section use?";
    let algo_id = "Which rate limiting algorithm should we implement?";
    let request = chat::Request {
        kind: chat::RequestKind::Question,
        id: "fw-qreq-1".into(),
        title: "Claude questions".into(),
        description: chat::CLAUDE_QUESTION_WAITING.into(),
        fields: vec![field(style_id, "Style"), field(algo_id, "Algorithm")],
        actions: Vec::new(),
        subject: None,
    };

    // Unique short header (exact case and case-insensitive) resolves to canonical field.id.
    assert_eq!(
        resolve_answer_fields(
            &request,
            vec![
                answer("Style", "Brief"),
                answer("algorithm", "Token bucket"),
            ],
        )
        .unwrap(),
        vec![answer(style_id, "Brief"), answer(algo_id, "Token bucket"),]
    );

    // Full question key still matches directly, and repeated answers via alias + full key merge.
    assert_eq!(
        resolve_answer_fields(
            &request,
            vec![answer(style_id, "Brief"), answer("Style", "Detailed")],
        )
        .unwrap(),
        vec![chat::Answer {
            field: style_id.into(),
            values: vec!["Brief".into(), "Detailed".into()],
        }]
    );

    // Unknown field names the accepted fields cleanly.
    let error = resolve_answer_fields(&request, vec![answer("Unknown", "x")]).unwrap_err();
    assert_eq!(
        error,
        "Request fw-qreq-1 has no field Unknown; accepted fields: Style, Algorithm"
    );

    // Duplicate headers are rejected with a clear ambiguity error naming the full keys.
    let ambiguous = chat::Request {
        fields: vec![
            field("Which header style?", "Style"),
            field("Which footer style?", "Style"),
        ],
        ..request.clone()
    };
    let error = resolve_answer_fields(&ambiguous, vec![answer("Style", "Brief")]).unwrap_err();
    assert_eq!(
        error,
        "Request fw-qreq-1 has multiple fields labeled Style; use the full field key: 'Which header style?', 'Which footer style?'"
    );
    let error = resolve_answer_fields(&ambiguous, vec![answer("style", "Brief")]).unwrap_err();
    assert_eq!(
        error,
        "Request fw-qreq-1 has multiple fields labeled style; use the full field key: 'Which header style?', 'Which footer style?'"
    );
    // Unknown field on a request with duplicate headers names the full keys, not the ambiguous label.
    let error = resolve_answer_fields(&ambiguous, vec![answer("Other", "x")]).unwrap_err();
    assert_eq!(
        error,
        "Request fw-qreq-1 has no field Other; accepted fields: 'Which header style?', 'Which footer style?'"
    );
    // Full keys still succeed even when headers collide.
    assert_eq!(
        resolve_answer_fields(&ambiguous, vec![answer("Which header style?", "Brief")]).unwrap(),
        vec![answer("Which header style?", "Brief")]
    );

    // Keys with apostrophes or shell metacharacters are shell-quoted so they can be pasted.
    let metachars = chat::Request {
        fields: vec![field("What's the $target?", "")],
        ..request.clone()
    };
    let error = resolve_answer_fields(&metachars, vec![answer("Other", "x")]).unwrap_err();
    assert_eq!(
        error,
        "Request fw-qreq-1 has no field Other; accepted field: 'What'\\''s the $target?'"
    );

    // Exact field.id always takes precedence over another field's label.
    let precedence = chat::Request {
        fields: vec![field("Style", "Header"), field("Which style?", "Style")],
        ..request.clone()
    };
    assert_eq!(
        resolve_answer_fields(&precedence, vec![answer("Style", "Brief")]).unwrap(),
        vec![answer("Style", "Brief")]
    );

    // A field whose ID contains '=' suggests and resolves via its unique label,
    // even when the label is longer than the ID.
    let with_equals = chat::Request {
        fields: vec![field("a=b", "Equation")],
        ..request.clone()
    };
    assert_eq!(
        resolve_answer_fields(&with_equals, vec![answer("Equation", "1")]).unwrap(),
        vec![answer("a=b", "1")]
    );
    let error = resolve_answer_fields(&with_equals, vec![answer("bogus", "1")]).unwrap_err();
    assert_eq!(
        error,
        "Request fw-qreq-1 has no field bogus; accepted field: Equation"
    );

    // Empty fields list reports that the request takes no fields.
    let empty = chat::Request {
        fields: Vec::new(),
        ..request
    };
    let error = resolve_answer_fields(&empty, vec![answer("reason", "because")]).unwrap_err();
    assert_eq!(
        error,
        "Request fw-qreq-1 has no field reason (this request takes no fields)"
    );
}

#[test]
fn terminal_bound_agent_follow_up_fails_cleanly_instead_of_wedging_accepted() {
    if isolated(
        "host::agent_execution::tests::terminal_bound_agent_follow_up_fails_cleanly_instead_of_wedging_accepted",
    )
    .is_some()
    {
        return;
    }
    let (host, request, _path) = fixture();
    let store = registry(&host).unwrap();
    let initial = {
        let mut store = store.lock().unwrap();
        let accepted = store.submit_agent(&Origin::User, &request, now()).unwrap();
        let proof = host.proof().clone();
        let terminal = crate::model::TerminalSession {
            id: TerminalId::new(),
            launch: crate::model::LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: accepted.agent.spec.target.directory.clone(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            continuity: crate::model::TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id,
                boot_id: proof.boot_id,
                host_incarnation: proof.host_incarnation,
            },
            transcript_path: None,
            resume_hint: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
        };
        store
            .bind_agent(accepted.agent.id, None, HostedSession::Terminal(terminal))
            .unwrap();
        let started = store
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "terminal-turn".into(),
                },
                now(),
            )
            .unwrap();
        store
            .update_agent_run(
                started.id,
                started.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                now(),
            )
            .unwrap();
        accepted
    };
    let follow_up = {
        let mut store = store.lock().unwrap();
        store
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::Existing(initial.agent.id),
                    prompt: "Follow up on terminal agent".into(),
                    idempotency_key: "terminal-follow-up".into(),
                },
                now(),
            )
            .unwrap()
    };
    let claim = store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&follow_up, host.proof(), now())
        .unwrap()
        .expect("staged claim for terminal-bound follow-up");
    let mut active_claim = Some(claim);
    let result = dispatch_with_claim(&host, &follow_up, None, &mut active_claim);
    let (state, diagnostic) =
        result.expect_err("terminal-bound follow-up must fail instead of returning Ok(())");
    assert_eq!(state, State::Failed);
    assert!(
        diagnostic.contains("Agent already has a hosted session"),
        "{diagnostic}"
    );
    let expected = Some((
        follow_up.run.revision,
        active_claim.as_ref().map(|claim| claim.claim_id),
    ));
    fail_dispatch(&host, &follow_up, state, diagnostic, expected);
    let ended = store.lock().unwrap().agent_run(follow_up.run.id).unwrap();
    assert_eq!(ended.state, State::Failed, "{ended:?}");
}

#[test]
fn retained_send_recovery_end_to_end_covers_kill_before_write_late_copy_legacy_ask_again_and_stop()
{
    if isolated(
        "host::agent_execution::tests::retained_send_recovery_end_to_end_covers_kill_before_write_late_copy_legacy_ask_again_and_stop",
    )
    .is_some()
    {
        return;
    }
    let (old_host, request, _path) = fixture();
    let old_proof = old_host.proof().clone();
    let old_store = registry(&old_host).unwrap();
    let initial = old_store
        .lock()
        .unwrap()
        .submit_agent(&Origin::User, &request, 1)
        .unwrap();
    let dir = initial.agent.spec.target.directory.clone();
    let session_id = TerminalId::new();
    let make_session = |proof: HostSessionProof| chat::Session {
        id: session_id,
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: dir.clone(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            draft_model: None,
        },
        proof: Some(proof),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
    };
    let old_session = make_session(old_proof.clone());
    {
        let mut store = old_store.lock().unwrap();
        store
            .bind_agent(
                initial.agent.id,
                None,
                HostedSession::Chat(old_session.clone()),
            )
            .unwrap();
        let started = store
            .update_agent_run(
                initial.run.id,
                initial.run.revision,
                Update::Started {
                    provider_key: "initial-turn".into(),
                },
                2,
            )
            .unwrap();
        store
            .update_agent_run(
                started.id,
                started.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                3,
            )
            .unwrap();
    }

    // Restarted daemon adopts the surviving takes_once ScriptedHelper.
    let (new_host, _, _) = fixture_after_a_restart();
    let new_proof = new_host.proof().clone();
    let new_store = registry(&new_host).unwrap();
    let mut new_session = old_session.clone();
    new_session.proof = Some(new_proof.clone());
    let (handle, helper) =
        chat::runtime::Handle::fixture_scripted(&new_session, Err("fixture has no account".into()));
    let ready_snapshot = chat::Snapshot {
        ready: true,
        session_id: new_session.launch.session_id.clone(),
        native_continuity: new_session.native_continuity.clone(),
        ..Default::default()
    };
    helper.script.lock().unwrap().snapshot = Some(ready_snapshot.clone());
    let actor_a = handle.surviving_once_actor().expect("takes_once helper");
    {
        let mut state = new_host.lock().unwrap();
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle.clone(),
            actor_a,
            &new_session,
            Default::default(),
            Default::default(),
        );
        state.chats.insert(
            session_id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );
    }

    let submit_existing = |store: &SharedRegistry, key: &str, prompt: &str, ack: Option<RunId>| {
        store
            .lock()
            .unwrap()
            .submit_agent_with_spec(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::Existing(initial.agent.id),
                    prompt: prompt.into(),
                    idempotency_key: key.into(),
                },
                Selection::default(),
                ack,
                now(),
            )
            .unwrap()
    };

    // 1. Kill BEFORE the write: old daemon arms SendingRetained, restarts;
    //    surviving helper reports Untaken -> retracted preserving once_name ->
    //    new daemon retries with the EXACT SAME once_name and runs ONCE.
    let before_write = submit_existing(&old_store, "kill-before-write", "Prompt 1", None);
    let mut claim1 = old_store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&before_write, &old_proof, now())
        .unwrap()
        .unwrap();
    let once1 =
        crate::host::chat::retained_actor::run_claim_name(before_write.run.id, claim1.claim_id);
    assert_eq!(
        old_store
            .lock()
            .unwrap()
            .arm_retained_send(before_write.run.id, &mut claim1, actor_a, once1.clone())
            .unwrap(),
        ClaimCas::Applied
    );
    // Simulate daemon restart: adopt session, run retained_runs + startup recovery.
    assert!(
        new_store
            .lock()
            .unwrap()
            .adopt_authenticated_agent_session(
                &[HostedSession::Chat(old_session.clone())],
                &HostedSession::Chat(new_session.clone()),
            )
            .unwrap()
    );
    let load_accepted = |run_id: RunId| {
        let store = new_store.lock().unwrap();
        Accepted {
            agent: store.agent(initial.agent.id).unwrap(),
            run: store.agent_run(run_id).unwrap(),
            created: true,
        }
    };

    // While the helper still decides about it, the start asks once, leaves the
    // run as it is and goes on: nobody is served meanwhile.
    {
        let mut script = helper.script.lock().unwrap();
        script.pending_names = vec![once1.clone()];
        script.calls.clear();
    }
    let retained = crate::host::chat::retained_actor::retained_runs(&new_host);
    {
        let mut script = helper.script.lock().unwrap();
        assert_eq!(script.calls_of("taken_or_pending"), 1);
        script.pending_names.clear();
    }
    {
        let mut store = new_store.lock().unwrap();
        store
            .interrupt_unproven_agent_runs_except(now(), &retained)
            .unwrap();
        let run = store.agent_run(before_write.run.id).unwrap();
        assert_eq!(run.state, State::Accepted);
        assert!(!store.agent_run_is_queued(run.id).unwrap());
        assert_eq!(store.pending_retained_sends(&new_proof).unwrap().len(), 1);
    }

    // Once the helper turned it down, it goes back in the queue.
    let retained = crate::host::chat::retained_actor::retained_runs(&new_host);
    new_store
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs_except(now(), &retained)
        .unwrap();
    assert!(
        new_store
            .lock()
            .unwrap()
            .agent_run_is_queued(before_write.run.id)
            .unwrap()
    );
    let retried1 = load_accepted(before_write.run.id);
    let mut retry_claim1 = new_store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&retried1, &new_proof, now())
        .unwrap();
    dispatch_with_claim(&new_host, &retried1, None, &mut retry_claim1).unwrap();
    assert!(retry_claim1.is_none());
    {
        let script = helper.script.lock().unwrap();
        assert_eq!(script.inputs_executed, 1);
        assert_eq!(script.input_names_received, vec![vec![once1.clone()]]);
        assert!(script.taken_names.contains(&once1));
    }

    // 2. Deliberate continuation / ask-again on the SAME run mints a NEW
    //    once_name so the helper accepts turn 2 instead of returning ALREADY_TAKEN.
    {
        let mut store = new_store.lock().unwrap();
        let started = store
            .update_agent_run(
                retried1.run.id,
                retried1.run.revision,
                Update::Started {
                    provider_key: "turn-1".into(),
                },
                1,
            )
            .unwrap();
        assert_eq!(
            store.mark_update_suspension(initial.agent.id, 2).unwrap(),
            Some(started.id)
        );
        let resumed = store
            .report_agent_run(
                started.id,
                started.revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: Default::default(),
                },
                3,
            )
            .unwrap();
        assert_eq!(resumed.state, State::Accepted);
        assert!(store.agent_run_is_queued(resumed.id).unwrap());
    }
    let cont_accepted = load_accepted(before_write.run.id);
    let mut cont_claim = new_store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&cont_accepted, &new_proof, now())
        .unwrap();
    dispatch_with_claim(&new_host, &cont_accepted, None, &mut cont_claim).unwrap();
    {
        let script = helper.script.lock().unwrap();
        assert_eq!(script.inputs_executed, 2);
        assert_eq!(script.input_names_received.len(), 2);
        assert_eq!(script.input_names_received[1].len(), 1);
        assert_ne!(
            script.input_names_received[1][0], once1,
            "continuation must mint a fresh Once name distinct from turn 1"
        );
    }
    // Finish run 1 so follow-up runs can proceed.
    {
        let mut store = new_store.lock().unwrap();
        let running = store
            .update_agent_run(
                cont_accepted.run.id,
                cont_accepted.run.revision,
                Update::Started {
                    provider_key: "turn-2".into(),
                },
                now(),
            )
            .unwrap();
        store
            .update_agent_run(
                running.id,
                running.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                now(),
            )
            .unwrap();
    }

    // 3. Kill AFTER the write + late first copy:
    //    (3a) Already taken before recovery -> stripped without retracting or resending.
    let after_write = submit_existing(&new_store, "kill-after-write", "Prompt 2", None);
    let mut claim2 = new_store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&after_write, &old_proof, now())
        .unwrap()
        .unwrap();
    let once2 =
        crate::host::chat::retained_actor::run_claim_name(after_write.run.id, claim2.claim_id);
    assert_eq!(
        new_store
            .lock()
            .unwrap()
            .arm_retained_send(after_write.run.id, &mut claim2, actor_a, once2.clone())
            .unwrap(),
        ClaimCas::Applied
    );
    {
        let mut script = helper.script.lock().unwrap();
        script.taken_names.push(once2.clone());
        script.retained_runs.push(after_write.run.id);
    }
    let retained = crate::host::chat::retained_actor::retained_runs(&new_host);
    new_store
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs_except(now(), &retained)
        .unwrap();
    {
        let store = new_store.lock().unwrap();
        assert_eq!(
            store.agent_run(after_write.run.id).unwrap().state,
            State::Accepted
        );
        assert!(!store.agent_run_is_queued(after_write.run.id).unwrap());
        assert!(store.pending_retained_sends(&new_proof).unwrap().is_empty());
    }
    // Settle run 2 as succeeded so we can test (3b) late arrival after Untaken retraction.
    {
        let mut store = new_store.lock().unwrap();
        let started = store
            .update_agent_run(
                after_write.run.id,
                after_write.run.revision,
                Update::Started {
                    provider_key: "after-write-turn".into(),
                },
                now(),
            )
            .unwrap();
        store
            .update_agent_run(
                started.id,
                started.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                now(),
            )
            .unwrap();
    }

    //    (3b) Late first copy arrives AFTER Untaken retraction and BEFORE retry:
    //         retry sends the EXACT SAME once_name -> helper replies ALREADY_TAKEN ->
    //         dispatch_with_claim returns Ok(()), keeps agent_dispatches, zero double-send!
    let late_copy = submit_existing(&new_store, "late-copy", "Prompt 3", None);
    let mut claim3 = new_store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&late_copy, &old_proof, now())
        .unwrap()
        .unwrap();
    let once3 =
        crate::host::chat::retained_actor::run_claim_name(late_copy.run.id, claim3.claim_id);
    assert_eq!(
        new_store
            .lock()
            .unwrap()
            .arm_retained_send(late_copy.run.id, &mut claim3, actor_a, once3.clone())
            .unwrap(),
        ClaimCas::Applied
    );
    let retained = crate::host::chat::retained_actor::retained_runs(&new_host);
    new_store
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs_except(now(), &retained)
        .unwrap();
    assert!(
        new_store
            .lock()
            .unwrap()
            .agent_run_is_queued(late_copy.run.id)
            .unwrap()
    );
    // Simulate late copy from killed daemon arriving at helper before retry executes.
    let executed_before_late = {
        let mut script = helper.script.lock().unwrap();
        script.taken_names.push(once3.clone());
        script.retained_runs.push(late_copy.run.id);
        script.inputs_executed
    };
    let retried3 = load_accepted(late_copy.run.id);
    let mut retry_claim3 = new_store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&retried3, &new_proof, now())
        .unwrap();
    dispatch_with_claim(&new_host, &retried3, None, &mut retry_claim3)
        .expect("ALREADY_TAKEN must settle cleanly without failing the run");
    assert!(retry_claim3.is_none());
    {
        let script = helper.script.lock().unwrap();
        assert_eq!(
            script.inputs_executed, executed_before_late,
            "ALREADY_TAKEN must not execute a second turn"
        );
        assert_eq!(script.input_names_received.last(), Some(&vec![once3]));
    }
    {
        let mut store = new_store.lock().unwrap();
        assert!(!store.agent_run_is_queued(late_copy.run.id).unwrap());
        assert_eq!(store.retained_send_attempt(late_copy.run.id).unwrap(), None);
        let started = store
            .update_agent_run(
                retried3.run.id,
                retried3.run.revision,
                Update::Started {
                    provider_key: "late-turn".into(),
                },
                now(),
            )
            .unwrap();
        store
            .update_agent_run(
                started.id,
                started.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                now(),
            )
            .unwrap();
    }

    //    (3c) If the surviving helper is replaced by a different actor_instance
    //         after retraction to UNSENT, dispatch_with_claim fails closed to
    //         State::Interrupted and never sends to the new helper.
    let replaced_helper = submit_existing(&new_store, "replaced-helper", "Prompt 3c", None);
    let mut claim3c = new_store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&replaced_helper, &old_proof, now())
        .unwrap()
        .unwrap();
    let once3c =
        crate::host::chat::retained_actor::run_claim_name(replaced_helper.run.id, claim3c.claim_id);
    assert_eq!(
        new_store
            .lock()
            .unwrap()
            .arm_retained_send(replaced_helper.run.id, &mut claim3c, actor_a, once3c)
            .unwrap(),
        ClaimCas::Applied
    );
    let retained = crate::host::chat::retained_actor::retained_runs(&new_host);
    new_store
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs_except(now(), &retained)
        .unwrap();
    assert!(
        new_store
            .lock()
            .unwrap()
            .agent_run_is_queued(replaced_helper.run.id)
            .unwrap()
    );
    let (handle_b, helper_b) =
        chat::runtime::Handle::fixture_scripted(&new_session, Err("fixture has no account".into()));
    helper_b.script.lock().unwrap().snapshot = Some(ready_snapshot);
    let actor_b = handle_b.surviving_once_actor().unwrap();
    assert_ne!(actor_b, actor_a);
    let saved_record_a = {
        let mut state = new_host.lock().unwrap();
        let stream_b = crate::host::chat::presentation::ChatStream::shared(
            handle_b,
            actor_b,
            &new_session,
            Default::default(),
            Default::default(),
        );
        state
            .chats
            .insert(
                session_id,
                crate::host::chat::Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: false,
                    stream: stream_b,
                },
            )
            .unwrap()
    };
    let retried3c = load_accepted(replaced_helper.run.id);
    let mut retry_claim3c = new_store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&retried3c, &new_proof, now())
        .unwrap();
    let (err_state, err_diag) =
        dispatch_with_claim(&new_host, &retried3c, None, &mut retry_claim3c)
            .expect_err("retracted retained send must fail closed on a different actor_instance");
    assert_eq!(err_state, State::Interrupted);
    assert_eq!(helper_b.script.lock().unwrap().inputs_executed, 0);
    let expected3c = Some((
        retried3c.run.revision,
        retry_claim3c.as_ref().map(|claim| claim.claim_id),
    ));
    fail_dispatch(&new_host, &retried3c, err_state, err_diag, expected3c);
    assert_eq!(
        new_store
            .lock()
            .unwrap()
            .agent_run(replaced_helper.run.id)
            .unwrap()
            .state,
        State::Interrupted
    );
    new_host
        .lock()
        .unwrap()
        .chats
        .insert(session_id, saved_record_a);

    // 4. Stopped / cancelled meanwhile: cancelled between kill and restart is
    //    never re-sent.
    let cancelled = submit_existing(
        &new_store,
        "cancelled-meanwhile",
        "Prompt 4",
        Some(replaced_helper.run.id),
    );
    let mut claim4 = new_store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&cancelled, &old_proof, now())
        .unwrap()
        .unwrap();
    let once4 =
        crate::host::chat::retained_actor::run_claim_name(cancelled.run.id, claim4.claim_id);
    assert_eq!(
        new_store
            .lock()
            .unwrap()
            .arm_retained_send(cancelled.run.id, &mut claim4, actor_a, once4)
            .unwrap(),
        ClaimCas::Applied
    );
    new_store
        .lock()
        .unwrap()
        .update_agent_run(
            cancelled.run.id,
            cancelled.run.revision,
            Update::Finished {
                state: State::Cancelled,
                result: Default::default(),
            },
            now(),
        )
        .unwrap();
    let executed_before_cancel = helper.script.lock().unwrap().inputs_executed;
    let retained = crate::host::chat::retained_actor::retained_runs(&new_host);
    new_store
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs_except(now(), &retained)
        .unwrap();
    assert_eq!(
        new_store
            .lock()
            .unwrap()
            .agent_run(cancelled.run.id)
            .unwrap()
            .state,
        State::Cancelled
    );
    assert_eq!(
        helper.script.lock().unwrap().inputs_executed,
        executed_before_cancel
    );

    // 5. Helper without takes_once: fails closed to State::Interrupted on
    //    restart, and never arms SendingRetained.
    helper.script.lock().unwrap().predates_takes_once = true;
    handle.refresh_retained_state().unwrap();
    assert_eq!(handle.surviving_once_actor(), None);
    let legacy = submit_existing(&new_store, "legacy-no-takes-once", "Prompt 5", None);
    let mut claim5 = new_store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&legacy, &old_proof, now())
        .unwrap()
        .unwrap();
    let once5 = crate::host::chat::retained_actor::run_claim_name(legacy.run.id, claim5.claim_id);
    assert_eq!(
        new_store
            .lock()
            .unwrap()
            .arm_retained_send(legacy.run.id, &mut claim5, actor_a, once5)
            .unwrap(),
        ClaimCas::Applied
    );
    let retained = crate::host::chat::retained_actor::retained_runs(&new_host);
    assert!(retained.sending_verdicts.is_empty());
    new_store
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs_except(now(), &retained)
        .unwrap();
    assert_eq!(
        new_store
            .lock()
            .unwrap()
            .agent_run(legacy.run.id)
            .unwrap()
            .state,
        State::Interrupted
    );
    assert_eq!(
        helper.script.lock().unwrap().inputs_executed,
        executed_before_cancel
    );
    // Live dispatch on a legacy !takes_once helper sends unwrapped (no Once name)
    // and uses pre-send commit_agent_send.
    let legacy_live = submit_existing(
        &new_store,
        "legacy-live-send",
        "Prompt 6",
        Some(legacy.run.id),
    );
    let mut claim6 = new_store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&legacy_live, &new_proof, now())
        .unwrap();
    dispatch_with_claim(&new_host, &legacy_live, None, &mut claim6).unwrap();
    assert!(claim6.is_none());
    {
        let script = helper.script.lock().unwrap();
        assert_eq!(script.inputs_executed, executed_before_cancel + 1);
        assert_eq!(script.input_names_received.last(), Some(&Vec::new()));
    }
}

/// A message to a pausing chat is answered before this daemon leaves: one not
/// let in yet counts as not done, one already let in says that it wasn't sent,
/// and a run cagents starts by itself keeps waiting.
#[test]
fn a_message_to_a_pausing_chat_is_answered_before_the_next_daemon() {
    use crate::host::{
        chat::{capacity::provider_retirement::Completion, tests::completion_wake_record},
        delivery::DeliveryQueue,
    };
    use std::{
        collections::BTreeMap,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
    };

    let host = crate::host::service::test_host();
    let chat = TerminalId::new();
    let handle = chat::runtime::Handle::fixture_waiting_remote();
    let launch = chat::Launch {
        provider: Provider::Claude,
        recipe: crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: "/fixture".into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    completion_wake_record(&host, chat, uuid::Uuid::new_v4(), handle.clone(), launch);

    // When the pause finishes normally before parting, the message goes on.
    let completion = Arc::new(Completion::default());
    host.lock()
        .unwrap()
        .retiring_providers
        .insert(chat, Arc::clone(&completion));
    let normal_queue = Arc::new(DeliveryQueue::new(1, 8));
    let finish_host = Arc::clone(&host);
    let finish_completion = Arc::clone(&completion);
    let finisher = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        finish_host.lock().unwrap().retiring_providers.remove(&chat);
        finish_completion.finish();
    });
    {
        let _request = parting::carry_out(normal_queue.take().unwrap());
        let _shared = host.control_gate().shared();
        let work = admit_chat_input(&host, chat, &handle).unwrap();
        work.finish(false);
    }
    finisher.join().unwrap();

    // A message already let in that waits on a pausing chat wakes promptly
    // when the service stops letting requests in, and says that it wasn't sent.
    let completion = Arc::new(Completion::default());
    host.lock()
        .unwrap()
        .retiring_providers
        .insert(chat, Arc::clone(&completion));
    let admitted_queue = Arc::new(DeliveryQueue::new(2, 8));
    let (entered_tx, entered_rx) = mpsc::channel();
    let admitted_host = Arc::clone(&host);
    let admitted_handle = handle.clone();
    let admitted_delivery = Arc::clone(&admitted_queue);
    let admitted_worker = thread::spawn(move || {
        let _request = parting::carry_out(admitted_delivery.take().unwrap());
        let _shared = admitted_host.control_gate().shared();
        entered_tx.send(()).unwrap();
        admit_chat_input(&admitted_host, chat, &admitted_handle)
            .map(|work| work.finish(false))
            .map_err(String::from)
    });
    entered_rx.recv().unwrap();
    thread::sleep(Duration::from_millis(20));

    // A message not let in yet waits at the gate and counts as not done once
    // the gate closes.
    let waiting_queue = Arc::new(DeliveryQueue::new(3, 8));
    let (at_gate_tx, at_gate_rx) = mpsc::channel();
    let (enter_gate_tx, enter_gate_rx) = mpsc::channel();
    let waiting_host = Arc::clone(&host);
    let waiting_delivery = Arc::clone(&waiting_queue);
    thread::spawn(move || {
        let _request = parting::carry_out(waiting_delivery.take().unwrap());
        at_gate_tx.send(()).unwrap();
        enter_gate_rx.recv().unwrap();
        let _shared = waiting_host.control_gate().shared();
        unreachable!("the gate is closed");
    });
    at_gate_rx.recv().unwrap();

    let closed = Instant::now();
    assert!(host.control_gate().close(closed, closed, || false));
    completion.wake();
    admitted_queue.part(host.proof());
    enter_gate_tx.send(()).unwrap();
    waiting_queue.part(host.proof());

    assert_eq!(admitted_worker.join().unwrap(), Err(STILL_PAUSING.into()));
    assert!(
        closed.elapsed() < SETTLING,
        "already-admitted message answered at once"
    );
    assert!(
        admitted_queue.is_closed(),
        "already-admitted request settled before the daemon leaves"
    );
    let deadline = Instant::now() + Duration::from_millis(500);
    while !waiting_queue.is_closed() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        waiting_queue.is_closed(),
        "unadmitted request was left undone"
    );

    // Even if nothing wakes the completion directly, an already-closed gate
    // still refuses a client's message at once.
    {
        let late_queue = Arc::new(DeliveryQueue::new(4, 8));
        let _request = parting::carry_out(late_queue.take().unwrap());
        let begun = Instant::now();
        let refused = admit_chat_input(&host, chat, &handle);
        assert_eq!(
            refused.map(|work| work.finish(false)).map_err(String::from),
            Err(STILL_PAUSING.into())
        );
        assert!(begun.elapsed() < SETTLING);
    }

    // A run that cagents starts by itself (no client request on this thread)
    // keeps waiting past `wake` until the pause finishes.
    let finished = Arc::new(AtomicBool::new(false));
    let run_host = Arc::clone(&host);
    let run_completion = Arc::clone(&completion);
    let run_finished = Arc::clone(&finished);
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        run_completion.wake();
        thread::sleep(Duration::from_millis(50));
        run_finished.store(true, Ordering::Release);
        run_host.lock().unwrap().retiring_providers.remove(&chat);
        run_completion.finish();
    });
    let work = admit_chat_input(&host, chat, &handle).unwrap();
    assert!(
        finished.load(Ordering::Acquire),
        "a run keeps waiting while the pause is still under way"
    );
    work.finish(false);
    releaser.join().unwrap();
}

/// Claude Code's read-only mode, in which an agent answers permission prompts,
/// is the launch that confines it: whatever the recipe named before, the last
/// mode is `dontAsk`, only the tools that read exist, and neither MCP servers
/// nor a project's settings come with it.
#[test]
fn a_claude_agent_that_only_reads_is_launched_confined() {
    use crate::agent::{
        Provider,
        claude::{READ_ONLY, READ_ONLY_OPTIONS, READ_ONLY_TOOLS},
    };
    use crate::agent_execution::{Spec, Surface, Target};
    let spec = Spec {
        provider: Provider::Claude,
        account: None,
        target: Target {
            repository: "/work".into(),
            directory: "/work".into(),
            placement: None,
        },
        surface: Surface::Chat,
        model: Some("haiku".into()),
        permission_mode: Some(READ_ONLY.into()),
        reasoning_effort: Some("low".into()),
    };
    let options = launch_options(&spec);
    let mut expected = vec!["--model".to_owned(), "haiku".into()];
    expected.extend(READ_ONLY_OPTIONS.map(str::to_owned));
    expected.extend(["--effort".into(), "low".into()]);
    assert_eq!(options, expected);
    // A fresh recipe can already name the person's default mode.
    let mut arguments = vec!["--permission-mode".to_owned(), "bypassPermissions".into()];
    arguments.extend(options);
    let option = |flag| crate::chat::fresh::claude_option(&arguments, flag);
    assert_eq!(option("--permission-mode"), Some("dontAsk"));
    assert_eq!(option("--setting-sources"), Some("user"));
    let tools = arguments.iter().position(|argument| argument == "--tools");
    assert_eq!(
        tools.map(|at| arguments[at + 1].as_str()),
        Some(READ_ONLY_TOOLS)
    );
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == ["--disallowedTools", "mcp__*"])
    );
    for switch in ["--strict-mcp-config", "--no-chrome"] {
        assert!(
            arguments.iter().any(|argument| argument == switch),
            "{switch}"
        );
    }
    // `dontAsk` alone is no such mode.
    let mut asks = spec.clone();
    asks.permission_mode = Some("dontAsk".into());
    assert!(
        !launch_options(&asks)
            .iter()
            .any(|argument| argument == "--tools")
    );
}

#[test]
fn a_muse_agent_that_only_reads_is_launched_with_deny_unmatched_and_withheld_tools() {
    use crate::agent::{
        Provider,
        muse::{READ_ONLY, READ_ONLY_OPTIONS},
    };
    use crate::agent_execution::{Spec, Surface, Target};
    let spec = Spec {
        provider: Provider::Muse,
        account: None,
        target: Target {
            repository: "/work".into(),
            directory: "/work".into(),
            placement: None,
        },
        surface: Surface::Chat,
        model: Some("muse-spark-1.2".into()),
        permission_mode: Some(READ_ONLY.into()),
        reasoning_effort: Some("high".into()),
    };
    let options = launch_options(&spec);
    let mut expected = vec!["--model".to_owned(), "muse-spark-1.2".into()];
    expected.extend(READ_ONLY_OPTIONS.map(str::to_owned));
    expected.extend(["--reasoning-effort".into(), "high".into()]);
    assert_eq!(options, expected);
}

/// A stop says who asked for it: the person, the agent by its tab's name,
/// a linked computer's agent, or cagents for an automation's own ends.
#[test]
fn a_stop_names_who_asked_for_it() {
    use chat::StopCause;
    let session = TerminalId::new();
    let lead = Origin::Child {
        parent: Lineage(session),
    };
    let named = |id: TerminalId| (id == session).then(|| "lead".to_owned());
    let unnamed = |_: TerminalId| None;
    let computer = |_: Lineage| "laptop".to_owned();
    let unreached = |_: Lineage| -> String { panic!("not a linked computer's") };

    // The person, wherever they ask from, agents' shells included.
    assert_eq!(
        stop_cause(&lead, true, false, Some(session), named, unreached),
        StopCause::Person
    );
    assert_eq!(
        stop_cause(&Origin::User, false, false, None, unnamed, unreached),
        StopCause::Person
    );
    assert_eq!(
        stop_cause(&Origin::Browser, false, false, None, unnamed, unreached),
        StopCause::Person
    );
    // An agent session by the name its tab has, and one with none yet.
    assert_eq!(
        stop_cause(&lead, false, false, Some(session), named, unreached),
        StopCause::agent("lead")
    );
    assert_eq!(
        stop_cause(
            &lead,
            false,
            false,
            Some(TerminalId::new()),
            named,
            unreached
        ),
        StopCause::agent("Another agent")
    );
    assert_eq!(
        stop_cause(&lead, false, false, None, unnamed, unreached),
        StopCause::agent("Another agent")
    );
    // A linked computer's agent, by the computer.
    assert_eq!(
        stop_cause(&lead, false, true, None, unnamed, computer),
        StopCause::agent("An agent on laptop")
    );
    // An automation is cagents, unless it asks from an agent's session.
    let automation = Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    assert_eq!(
        stop_cause(&automation, false, false, None, unnamed, unreached),
        StopCause::Cagents
    );
    assert_eq!(
        stop_cause(&automation, false, false, Some(session), named, unreached),
        StopCause::agent("lead")
    );
}
