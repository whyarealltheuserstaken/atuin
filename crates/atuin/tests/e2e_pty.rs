//! Interactive shell tests against a rendered PTY screen.

#![cfg(unix)]

mod common;

#[path = "common/pty.rs"]
mod pty;
#[path = "common/shell.rs"]
mod shell;
#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "shared with the other e2e test binaries")]
#[path = "common/x11.rs"]
mod x11;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use atuin_common::path::AbsPathBuf;
use common::{FreshEnv, SESSION, marker, output, wait_until};
use pty::PtyShell;
use rstest::rstest;
use shell::{PROMPT, Shell};

fn run_echo_marker(pty: &PtyShell, marker: &str) {
    pty.send_line(&format!("echo {marker}"));
    pty.wait_for_line(marker);
}

fn search_for_marker(pty: &PtyShell, marker: &str, open_key: &[u8]) {
    pty.send_line("clear");
    open_search_for(pty, marker, open_key);
}

/// Unlike `search_for_marker`, runs no command first: ble.sh drops keys typed right after the
/// first command.
fn open_search_for(pty: &PtyShell, marker: &str, open_key: &[u8]) {
    pty.send(open_key);
    pty.wait_for(": exit");
    // Search a suffix so the full command can only match a result.
    pty.send_str(&marker[marker.len() - 12..]);
    pty.wait_for(&format!("echo {marker}"));
}

fn executed_line(screen: &str, marker: &str) -> bool {
    screen.lines().any(|l| l.trim() == marker)
}

fn history_command_count(env: &FreshEnv, command: &str) -> usize {
    let mut list = env.atuin(&["history", "list", "--format", "{command}<END>"]);
    list.env("ATUIN_SESSION", SESSION);
    output(list).matches(&format!("{command}<END>")).count()
}

fn wait_for_history_command(env: &FreshEnv, command: &str) {
    wait_until(&format!("history entry {command:?}"), || history_command_count(env, command) == 1);
}

fn history_duration_ns(env: &FreshEnv, command: &str) -> Option<i64> {
    let mut list = env.atuin(&["history", "list", "--style", "ndjson"]);
    list.env("ATUIN_SESSION", SESSION);
    output(list)
        .lines()
        .filter_map(|line| {
            let entry: serde_json::Value = serde_json::from_str(line).ok()?;
            if entry["command"].as_str() != Some(command) {
                return None;
            }
            entry["duration_ns"].as_i64().filter(|duration| *duration >= 0)
        })
        .max()
}

fn write_fc_editor(home: &Path) -> PathBuf {
    let editor = home.join("edit-history");
    std::fs::write(
        &editor,
        r#"#!/bin/bash
if [[ -f $HOME/editor.interrupt ]]; then
    echo ready > "$HOME/editor.ready"
    sleep 30
    exit 130
fi
cat "$HOME/editor.next" > "$1"
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    editor
}

fn wait_for_prompt_after_interrupt(pty: &PtyShell) {
    pty.wait_for_screen("prompt after interrupt", |screen| {
        screen.lines().any(|line| {
            let line = line.trim();
            line == PROMPT || line == format!("^C{PROMPT}")
        })
    });
}

/// Bash runs edit-and-execute and `fc` without the usual history hooks. The next
/// command after each of those paths still has to be stored once.
#[rstest]
fn bash_edit_and_fc_record_history(#[files("tests/shells/bash-*.toml")] setup: PathBuf) {
    let Some(found) = shell::Setup::find(&setup) else {
        return;
    };
    let env = FreshEnv::new();
    env.run(&["store", "status"]);
    let editor = write_fc_editor(env.home());
    let editor = editor.display().to_string();
    let vars = BTreeMap::from([
        ("EDITOR".to_owned(), editor.clone()),
        ("VISUAL".to_owned(), editor.clone()),
        ("FCEDIT".to_owned(), editor.clone()),
    ]);
    let (pty, _) = found.spawn(&env, vars, "");

    let marker = marker();
    pty.send_line(
        "trap -p DEBUG > \"$HOME/debug.before\"; trap -p RETURN > \"$HOME/return.before\"",
    );
    wait_until("trap snapshot", || env.home().join("debug.before").is_file());

    let initial = format!("echo initial-{marker}");
    let edited = format!("echo edited-{marker}");
    std::fs::write(env.home().join("editor.next"), format!("{edited}\n")).unwrap();
    pty.send_str(&initial);
    pty.send(b"\x18\x05");
    pty.wait_for_line(&format!("edited-{marker}"));
    pty.wait_for_prompt();
    let after_edit = format!("echo after-edit-{marker}");
    pty.send_line(&after_edit);
    wait_for_history_command(&env, &edited);
    wait_for_history_command(&env, &after_edit);
    assert_eq!(history_command_count(&env, &initial), 0);

    let fc_edited = format!("echo fc-edited-{marker}");
    std::fs::write(env.home().join("editor.next"), format!("{fc_edited}\n")).unwrap();
    pty.send_line("fc");
    pty.wait_for_line(&format!("fc-edited-{marker}"));
    pty.wait_for_prompt();
    let after_fc = format!("echo after-fc-{marker}");
    pty.send_line(&after_fc);
    wait_for_history_command(&env, &fc_edited);
    wait_for_history_command(&env, &after_fc);

    let multi = format!("echo multi-one-{marker}\necho multi-two-{marker}");
    std::fs::write(env.home().join("editor.next"), format!("{multi}\n")).unwrap();
    pty.send_line("fc");
    pty.wait_for_line(&format!("multi-two-{marker}"));
    pty.wait_for_prompt();
    wait_for_history_command(&env, &multi);

    std::fs::write(
        env.home().join("editor.next"),
        format!("trap 'echo edited-return-{marker}' RETURN\necho trap-edited-{marker}\n"),
    )
    .unwrap();
    pty.send_line("fc");
    pty.wait_for_line(&format!("trap-edited-{marker}"));
    pty.wait_for_prompt();
    pty.send_line("trap -p RETURN > \"$HOME/return.after\"; trap -p DEBUG > \"$HOME/debug.after\"");
    wait_until("trap output", || env.home().join("debug.after").is_file());
    let return_after = std::fs::read_to_string(env.home().join("return.after")).unwrap();
    let debug_before = std::fs::read_to_string(env.home().join("debug.before")).unwrap();
    let debug_after = std::fs::read_to_string(env.home().join("debug.after")).unwrap();
    assert!(
        return_after.contains(&format!("edited-return-{marker}")),
        "RETURN trap from the edited command was replaced: {return_after}"
    );
    assert_eq!(debug_after, debug_before, "DEBUG trap changed across fc");
    assert!(
        !debug_after.contains("trap -- ':' DEBUG"),
        "a DEBUG trap appeared where the snapshot had none: {debug_after}"
    );
    wait_for_history_command(&env, &format!("echo trap-edited-{marker}"));

    let interrupted = format!("echo interrupted-{marker}");
    std::fs::write(env.home().join("editor.interrupt"), "").unwrap();
    let _ = std::fs::remove_file(env.home().join("editor.ready"));
    pty.send_str(&interrupted);
    pty.send(b"\x18\x05");
    wait_until("editor waiting for interrupt", || env.home().join("editor.ready").is_file());
    pty.send(b"\x03");
    wait_for_prompt_after_interrupt(&pty);
    let after_interrupt = format!(
        "echo after-interrupt-{marker}; printf 'FCEDIT=%s\\n' \"${{FCEDIT-unset}}\" > \
         \"$HOME/fcedit.after\""
    );
    pty.send_line(&after_interrupt);
    wait_for_history_command(&env, &after_interrupt);
    wait_until("FCEDIT snapshot", || env.home().join("fcedit.after").is_file());
    assert_eq!(history_command_count(&env, &interrupted), 0);
    std::fs::remove_file(env.home().join("editor.interrupt")).unwrap();
    let fcedit = std::fs::read_to_string(env.home().join("fcedit.after")).unwrap();
    assert_eq!(fcedit.trim(), format!("FCEDIT={editor}"));

    pty.send_line("eval \"$(atuin init bash)\"");

    let ignored = format!("echo secret-{marker}");
    pty.send_line("HISTIGNORE='echo secret*'");
    std::fs::write(env.home().join("editor.next"), format!("{ignored}\n")).unwrap();
    pty.send_line("fc");
    pty.wait_for_line(&format!("secret-{marker}"));
    pty.wait_for_prompt();
    let typed_ignored = format!("echo secret-typed-{marker}");
    pty.send_line(&typed_ignored);

    // The editor is instant here, so a duration near one second is the command.
    let slept = format!("sleep 1 # {marker}");
    std::fs::write(env.home().join("editor.next"), format!("{slept}\n")).unwrap();
    pty.send_line("fc");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut slept_ns = None;
    while std::time::Instant::now() < deadline {
        slept_ns = history_duration_ns(&env, &slept);
        if slept_ns.is_some_and(|duration| duration >= 900_000_000) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        slept_ns.is_some_and(|duration| duration >= 900_000_000),
        "edited sleep duration was {slept_ns:?}"
    );
    let ble =
        setup.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.contains("blesh"));
    let expected = usize::from(ble);
    assert_eq!(history_command_count(&env, &ignored), expected);
    assert_eq!(history_command_count(&env, &typed_ignored), expected);

    let debug_marker = format!("edited-debug-{marker}");
    std::fs::write(
        env.home().join("editor.next"),
        format!("trap ': {debug_marker}' DEBUG\necho debug-edited-{marker}\n"),
    )
    .unwrap();
    pty.send_line("fc");
    pty.wait_for_line(&format!("debug-edited-{marker}"));
    pty.wait_for_prompt();
    pty.send_line("trap -p DEBUG > \"$HOME/debug.edited\"");
    wait_until("edited DEBUG trap", || env.home().join("debug.edited").is_file());
    let debug_edited = std::fs::read_to_string(env.home().join("debug.edited")).unwrap();
    assert!(
        debug_edited.contains(&debug_marker),
        "DEBUG trap from the edited command was replaced: {debug_edited}"
    );
}

/// The edited command runs while `fc` is still active, so assignments to names
/// the wrapper uses must land in the caller's variables.
#[rstest]
fn bash_edited_command_keeps_caller_variables(#[files("tests/shells/bash-*.toml")] setup: PathBuf) {
    let Some(found) = shell::Setup::find(&setup) else {
        return;
    };
    let env = FreshEnv::new();
    env.run(&["store", "status"]);
    let editor = write_fc_editor(env.home());
    let editor = editor.display().to_string();
    let vars = BTreeMap::from([
        ("EDITOR".to_owned(), editor.clone()),
        ("VISUAL".to_owned(), editor.clone()),
        ("FCEDIT".to_owned(), editor),
    ]);
    let (pty, _) = found.spawn(&env, vars, "");
    let marker = marker();
    // ble.sh can leave the first command unfinished, so run one command before the edit.
    pty.send_line(&format!("echo ready-{marker}"));
    pty.wait_for_line(&format!("ready-{marker}"));
    std::fs::write(env.home().join("editor.next"), "status=foo; id=bar\n").unwrap();
    pty.send_str(&format!("echo initial-{marker}"));
    pty.send(b"\x18\x05");
    pty.wait_for_prompt();
    pty.send_line(&format!(
        "printf 'status=%s id=%s\\n' \"$status\" \"$id\" > \"$HOME/vars.after\"; echo vars-{marker}"
    ));
    wait_until("variable snapshot", || env.home().join("vars.after").is_file());
    let vars_after = std::fs::read_to_string(env.home().join("vars.after")).unwrap();
    assert_eq!(vars_after.trim(), "status=foo id=bar");
    wait_for_history_command(&env, "status=foo; id=bar");
}

/// With bash-preexec disabled, edit-and-execute must not install a DEBUG trap.
#[rstest]
fn bash_edit_and_execute_leaves_debug_trap_unset(
    #[files("tests/shells/bash-preexec.toml")] setup: PathBuf,
) {
    let Some(found) = shell::Setup::find(&setup) else {
        return;
    };
    let env = FreshEnv::new();
    env.run(&["store", "status"]);
    let editor = write_fc_editor(env.home());
    let editor = editor.display().to_string();
    let vars = BTreeMap::from([
        ("EDITOR".to_owned(), editor.clone()),
        ("VISUAL".to_owned(), editor.clone()),
        ("FCEDIT".to_owned(), editor),
        ("ATUIN_NO_BUILTIN_PREEXEC".to_owned(), "1".to_owned()),
    ]);
    let (pty, _) = found.spawn(&env, vars, "");
    let marker = marker();
    let edited = format!("echo edited-{marker}");
    std::fs::write(env.home().join("editor.next"), format!("{edited}\n")).unwrap();
    pty.send_str(&format!("echo initial-{marker}"));
    pty.send(b"\x18\x05");
    pty.wait_for_line(&format!("edited-{marker}"));
    pty.wait_for_prompt();
    pty.send_line("trap -p DEBUG > \"$HOME/debug.none\"");
    wait_until("DEBUG trap snapshot", || env.home().join("debug.none").is_file());
    let debug = std::fs::read_to_string(env.home().join("debug.none")).unwrap();
    assert!(debug.trim().is_empty(), "DEBUG trap was installed: {debug}");
    wait_for_history_command(&env, &edited);

    let rerun_log = env.home().join("rerun.count");
    pty.send_line(&format!("echo rerun-{marker} >> \"$HOME/rerun.count\""));
    wait_until("first rerun line", || {
        std::fs::read_to_string(&rerun_log).is_ok_and(|text| text.lines().count() == 1)
    });
    std::fs::write(env.home().join("editor.next"), format!("echo editor-ran-{marker}\n")).unwrap();
    pty.send_line("fc -e-");
    wait_until("fc -e- reran the last command", || {
        std::fs::read_to_string(&rerun_log).is_ok_and(|text| text.lines().count() == 2)
    });
}

#[rstest]
fn shell_hooks_record_history(#[files("tests/shells/*.toml")] setup: PathBuf) {
    let Some(shell) = Shell::start(&setup, None) else {
        return;
    };
    let (env, pty) = (&shell.env, &shell.pty);

    let marker = marker();
    run_echo_marker(pty, &marker);

    let command = format!("sh -c 'exit 7' # {marker}");
    pty.send_line(&command);
    let cwd = AbsPathBuf::canonicalize(env.home()).unwrap();
    let expected = format!("7\t{}\t{command}", cwd.display());
    // Fish and zsh finish history entries asynchronously.
    wait_until("completed history entry with exit status and cwd", || {
        let mut command =
            env.atuin(&["history", "list", "--format", "{exit}\t{directory}\t{command}"]);
        command.env("ATUIN_SESSION", SESSION);
        output(command).lines().any(|l| l == expected)
    });
}

#[rstest]
fn selection_returns_for_editing(
    #[files("tests/shells/*.toml")] setup: PathBuf,
    #[values((true, b'\t'), (false, b'\r'))] acceptance: (bool, u8),
) {
    let (enter_accept, key) = acceptance;
    let config = format!("enter_accept = {enter_accept}\n");
    let Some(shell) = Shell::start(&setup, Some(&config)) else {
        return;
    };
    let pty = &shell.pty;

    let marker = marker();
    run_echo_marker(pty, &marker);
    search_for_marker(pty, &marker, b"\x12");

    pty.send(&[key]);
    pty.wait_for_screen("selected command inserted at prompt", |s| {
        !s.contains(": exit")
            && !executed_line(s, &marker)
            && s.lines().any(|l| l.contains(PROMPT) && l.contains(&format!("echo {marker}")))
    });

    pty.send_str("-edited");
    pty.wait_for(&format!("echo {marker}-edited"));
    pty.send_enter();
    pty.wait_for_line(&format!("{marker}-edited"));
    assert!(!executed_line(&pty.screen(), &marker), "selection executed before editing");
}

#[rstest]
fn search_enter_accepts_and_runs(
    #[files("tests/shells/*.toml")] setup: PathBuf,
    #[values(b"\x12", b"\x1b[A")] open_key: &[u8],
) {
    let Some(shell) = Shell::start(&setup, Some("enter_accept = true\n")) else {
        return;
    };
    let pty = &shell.pty;

    let marker = marker();
    run_echo_marker(pty, &marker);
    search_for_marker(pty, &marker, open_key);

    pty.send_enter();
    pty.wait_for_screen("selected command executed", |s| {
        !s.contains(": exit") && executed_line(s, &marker)
    });
}

#[rstest]
fn empty_history_search_can_be_cancelled(#[files("tests/shells/*.toml")] setup: PathBuf) {
    let Some(shell) = Shell::start(&setup, None) else {
        return;
    };
    let pty = &shell.pty;
    pty.send_ctrl_r();
    pty.wait_for(": exit");
    pty.send(&[0x03]);
    // Wait for the line editor to actually resume (cursor back on the prompt, raw
    // mode) before typing. The search UI draws inline *below* the original prompt,
    // so a screen-only check for a prompt line can match that leftover prompt while
    // atuin is still tearing down and swallow the next command's keystrokes.
    pty.wait_for_prompt();
    assert!(!pty.screen().contains(": exit"), "search UI still visible after cancel");
    run_echo_marker(pty, &marker());
}

#[rstest]
fn selection_preserves_multiline_and_shell_quoting(
    #[files("tests/shells/*.toml")] setup: PathBuf,
    #[values(false, true)] enter_accept: bool,
) {
    let config = format!("enter_accept = {enter_accept}\n");
    let Some(shell) = Shell::start(&setup, Some(&config)) else {
        return;
    };
    let (env, pty) = (&shell.env, &shell.pty);
    let marker = marker();
    let expected = format!("{marker} café $HOME; \"quoted\"\nsecond line");
    let command = format!("printf '%s' '{expected}' > result.txt");
    env.record(&command, SESSION, env.home());

    pty.send_ctrl_r();
    pty.wait_for(": exit");
    pty.send_str(&marker[marker.len() - 12..]);
    pty.wait_for("printf");
    pty.send_enter();
    if !enter_accept {
        pty.wait_for_screen("multiline selection at prompt", |s| {
            !s.contains(": exit") && s.contains("printf") && s.contains("result.txt")
        });
        assert!(!env.home().join("result.txt").exists());
        pty.send(shell.config.multiline_accept.as_bytes());
    }
    wait_until("selected command's exact output", || {
        std::fs::read_to_string(env.home().join("result.txt")).is_ok_and(|s| s == expected)
    });
}

#[rstest]
fn search_survives_terminal_resize(#[files("tests/shells/*.toml")] setup: PathBuf) {
    let Some(shell) = Shell::start(&setup, Some("enter_accept = true\n")) else {
        return;
    };
    let pty = &shell.pty;
    let marker = marker();
    run_echo_marker(pty, &marker);
    pty.send_line("clear");
    pty.send_ctrl_r();
    pty.wait_for(": exit");
    pty.resize(12, 60);
    pty.send_str(&marker[marker.len() - 12..]);
    pty.wait_for(&format!("echo {marker}"));
    pty.send_enter();
    pty.wait_for_screen("selected command executed after resize", |s| {
        !s.contains(": exit") && executed_line(s, &marker)
    });
}

#[rstest]
fn filter_switching_changes_results(#[files("tests/shells/*.toml")] setup: PathBuf) {
    assert_filters_switch(&setup, true);
}

/// The search picks the filters that it switches between in the same way for every shell, so one
/// shell setup is enough here.
#[rstest]
fn filter_switching_skips_workspace_outside_a_repository(
    #[files("tests/shells/bash-preexec.toml")] setup: PathBuf,
) {
    assert_filters_switch(&setup, false);
}

fn assert_filters_switch(setup: &Path, workspace: bool) {
    let Some(shell) = Shell::start(
        setup,
        Some(
            "filter_mode = 'global'\nworkspaces = true\n[search]\nfilters = ['global', 'host', \
             'session', 'workspace', 'directory']\n",
        ),
    ) else {
        return;
    };
    let (env, pty) = (&shell.env, &shell.pty);
    let root = env.home().join("project");
    let cwd = root.join("current");
    let sibling = root.join("sibling");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    if workspace {
        let mut git = std::process::Command::new("git");
        git.env_clear().envs(env.env_vars());
        git.args(["init", "--quiet"]).arg(&root);
        output(git);
    }
    pty.send_line("cd project/current");
    pty.send_line("echo $ATUIN_SESSION > session.txt");
    let session_file = cwd.join("session.txt");
    wait_until("shell session ID", || {
        std::fs::read_to_string(&session_file).is_ok_and(|s| !s.trim().is_empty())
    });
    let session = std::fs::read_to_string(session_file).unwrap();
    let marker = marker();
    let names = ["current", "directory", "workspace", "host", "global"];
    let commands = names.map(|name| format!("echo {marker}-{name}"));
    env.record(&commands[0], session.trim(), &cwd);
    env.record(&commands[1], SESSION, &cwd);
    env.record(&commands[2], SESSION, &sibling);
    env.record(&commands[3], SESSION, env.home());
    let mut remote = env.atuin(&["history", "start", "--", &commands[4]]);
    remote.env("ATUIN_SESSION", SESSION).env("ATUIN_HOST_NAME", "e2e-other-host");
    let id = output(remote);
    env.run(&["history", "end", "--exit", "0", id.trim()]);

    pty.send_line("clear");
    pty.send_ctrl_r();
    pty.wait_for(": exit");
    let query = &marker[marker.len() - 12..];
    pty.send_str(query);
    let mut modes = vec![("GLOBAL", 5), ("HOST", 4), ("SESSION", 1)];
    if workspace {
        modes.push(("WORKSPACE", 3));
    }
    modes.extend([("DIRECTORY", 2), ("GLOBAL", 5)]);
    for (index, (mode, count)) in modes.into_iter().enumerate() {
        if index > 0 {
            pty.send_ctrl_r();
        }
        pty.wait_for_screen(&format!("{mode} filter results"), |screen| {
            screen.lines().any(|line| line.contains(mode) && line.contains(query))
                && commands
                    .iter()
                    .enumerate()
                    .all(|(i, command)| screen.contains(command) == (i < count))
        });
    }
    pty.send(&[0x03]);
    pty.wait_for_screen("filter search closed", |s| !s.contains(": exit"));
    run_echo_marker(pty, &format!("{marker}-resumed"));
}

/// The `atuin threads resume` widget hands its pick back through a pipe, as the history widgets do,
/// and must not hand that pipe down: a process `atuin` leaves running (one an import started)
/// would hold it open, and the prompt would hang until it exited. Stands in for `atuin` with a
/// function that leaves one behind, with its standard error elsewhere.
#[rstest]
fn ai_resume_widget_returns_while_a_process_it_left_runs(
    #[files("tests/shells/*.toml")] setup: PathBuf,
) {
    let Some(shell) = Shell::start(&setup, None) else {
        return;
    };
    let pty = &shell.pty;
    let bind = match shell.config.shell.as_str() {
        "bash" => r"atuin-bind '\C-t' atuin-ai-resume",
        "zsh" => "bindkey '^T' atuin-ai-resume",
        // Fish's widget closes the descriptor itself (`3>&-`), and the stand-in below is a
        // POSIX function fish can't run.
        _ => return,
    };

    let marker = marker();
    // The process left behind is a program, as `atuin`'s are: `env sleep`, not `sleep`, which
    // ble.sh makes a shell function. A subshell left running that function would keep the
    // function's saved copies of the pipe (close-on-exec, but never exec'd), which `atuin`
    // itself, a program, never has.
    pty.send_line(&format!(
        "atuin() {{ if [ \"$1\" = threads ]; then (env sleep 60 2>/dev/null &); echo \
         \"__atuin_accept__:echo {marker}-resumed\" >&2; else command atuin \"$@\"; fi; }}"
    ));
    pty.send_line(bind);
    pty.send_line("clear");
    pty.send(&[0x14]);
    // Within the wait's timeout, well before the process left behind exits.
    pty.wait_for_line(&format!("{marker}-resumed"));
}

const CTRL_A: &[u8] = b"\x01";
const CTRL_O: &[u8] = b"\x0f";
const CTRL_T: &[u8] = b"\x14";

/// Binds `ctrl-t` in every mode a shell setup can start the TUI in, and in the inspector.
fn bind_ctrl_t(action: &str) -> String {
    ["emacs", "vim-insert", "inspector"]
        .map(|keymap| format!("[keymap.{keymap}]\n\"ctrl-t\" = \"{action}\"\n"))
        .concat()
}

/// `directory<TAB>command` for every history entry.
fn history_lines(env: &FreshEnv) -> String {
    let mut command = env.atuin(&["history", "list", "--format", "{directory}\t{command}"]);
    command.env("ATUIN_SESSION", SESSION);
    output(command)
}

#[rstest]
#[case::accept("accept-cd", false)]
#[case::return_from_inspector("return-cd", true)]
fn cd_action_changes_to_entry_directory(
    #[files("tests/shells/*.toml")] setup: PathBuf,
    #[case] action: &str,
    #[case] inspect: bool,
) {
    let Some(shell) = Shell::start(&setup, Some(&bind_ctrl_t(action))) else {
        return;
    };
    let (env, pty) = (&shell.env, &shell.pty);
    let marker = marker();
    // The trailing `\` quotes differently in POSIX shells and fish.
    let dir = env.home().join(r#"a b'c"d\e!$x\"#);
    std::fs::create_dir(&dir).unwrap();
    env.record(&format!("echo {marker}"), SESSION, &dir);

    open_search_for(pty, &marker, b"\x12");
    if inspect {
        pty.send(CTRL_O);
        pty.wait_for("[r] Runs");
    }
    pty.send(CTRL_T);
    if action == "return-cd" {
        pty.wait_for_screen("cd inserted at prompt", |s| {
            !s.contains(": exit") && s.lines().any(|l| l.contains(PROMPT) && l.contains("cd "))
        });
        // A line starting with `&&` is a syntax error, so this runs only if the `cd` is still
        // on the command line.
        pty.send_str(" && pwd > cwd.txt");
        pty.send_enter();
    } else {
        pty.wait_for_prompt();
        pty.send_line("pwd > cwd.txt");
    }
    // Relative path: the file lands in the entry's directory only if the `cd` ran.
    wait_until("shell moved to the entry's directory", || dir.join("cwd.txt").exists());
    wait_until("cd recorded in history", || {
        history_lines(env).lines().any(|l| l.contains("\tcd -- "))
    });
}

#[rstest]
#[case::accept_from_inspector(b'g', true)]
#[case::return_cd(b'G', false)]
fn cd_default_prefix_bindings(
    #[files("tests/shells/*.toml")] setup: PathBuf,
    #[case] key: u8,
    #[case] inspect: bool,
) {
    let Some(shell) = Shell::start(&setup, None) else {
        return;
    };
    let (env, pty) = (&shell.env, &shell.pty);
    let marker = marker();
    let dir = env.home().join("prefixed");
    std::fs::create_dir(&dir).unwrap();
    env.record(&format!("echo {marker}"), SESSION, &dir);

    open_search_for(pty, &marker, b"\x12");
    if inspect {
        pty.send(CTRL_O);
        pty.wait_for("[r] Runs");
    }
    pty.send(CTRL_A);
    pty.send(&[key]);
    if key == b'G' {
        pty.wait_for_screen("cd inserted at prompt", |s| {
            !s.contains(": exit") && s.lines().any(|l| l.contains(PROMPT) && l.contains("cd "))
        });
        pty.send_str(" && pwd > cwd.txt");
        pty.send_enter();
    } else {
        pty.wait_for_prompt();
        pty.send_line("pwd > cwd.txt");
    }
    wait_until("shell moved to the entry's directory", || dir.join("cwd.txt").exists());
}

#[rstest]
fn cd_action_extends_command_chain(#[files("tests/shells/*.toml")] setup: PathBuf) {
    let config = format!("command_chaining = true\n{}", bind_ctrl_t("accept-cd"));
    let Some(shell) = Shell::start(&setup, Some(&config)) else {
        return;
    };
    let (env, pty) = (&shell.env, &shell.pty);
    let marker = marker();
    let dir = env.home().join("chained");
    std::fs::create_dir(&dir).unwrap();
    env.record(&format!("echo {marker}"), SESSION, &dir);

    pty.send_str("true &&");
    open_search_for(pty, &marker, b"\x12");
    pty.send(CTRL_T);
    // Chaining returns the extended line for editing instead of running it.
    pty.wait_for_screen("cd appended to the chain", |s| {
        !s.contains(": exit")
            && s.lines().any(|l| l.contains(PROMPT) && l.contains("true && cd -- "))
    });
    pty.send_str(" && pwd > cwd.txt");
    pty.send_enter();
    wait_until("chained cd ran", || dir.join("cwd.txt").exists());
}

#[rstest]
fn cd_action_without_directory_returns_original(#[files("tests/shells/*.toml")] setup: PathBuf) {
    // Imported entries are tagged `zsh`; `shells = "all"` keeps them visible from every shell.
    let config = format!("[search]\nshells = \"all\"\n{}", bind_ctrl_t("accept-cd"));
    let Some(shell) = Shell::start(&setup, Some(&config)) else {
        return;
    };
    let (env, pty) = (&shell.env, &shell.pty);
    let marker = marker();
    // Imported entries have no directory; atuin stores `unknown`.
    let histfile = env.home().join("imported_history");
    std::fs::write(&histfile, format!(": 1700000000:0;echo {marker}\n")).unwrap();
    let mut import = env.atuin(&["import", "zsh"]);
    import.env("HISTFILE", &histfile);
    output(import);

    open_search_for(pty, &marker, b"\x12");
    pty.send(CTRL_T);
    pty.wait_for_prompt();
    // Text left on the command line would prefix this command and break the exact match below.
    run_echo_marker(pty, &format!("{marker}-after"));
    wait_until("follow-up command recorded", || {
        history_lines(env).lines().any(|l| l.ends_with(&format!("\techo {marker}-after")))
    });
    let commands = history_lines(env);
    assert!(!commands.contains("\tcd "), "cd recorded:\n{commands}");
    // The imported entry is the only one without a directory; a run would record the shell's cwd.
    let ran = format!("\techo {marker}");
    assert!(
        !commands.lines().any(|l| l.ends_with(&ran) && !l.starts_with("unknown\t")),
        "entry ran:\n{commands}"
    );
}

/// A command copied in search stays on the clipboard after search exits.
#[cfg(target_os = "linux")]
#[rstest]
fn a_copy_stays_on_the_clipboard_after_search_exits(
    #[files("tests/shells/*.toml")] setup: PathBuf,
    #[from(x11::x_server)] x_server: Option<x11::XServer>,
) {
    let Some(setup) = shell::Setup::find(&setup) else {
        return;
    };
    let Some(x) = x_server else {
        return;
    };
    let env = FreshEnv::new();
    env.run(&["store", "status"]);
    let vars = BTreeMap::from([("DISPLAY".to_owned(), x.display.clone())]);
    let (pty, _) = setup.spawn(&env, vars, "");

    let marker = marker();
    run_echo_marker(&pty, &marker);
    search_for_marker(&pty, &marker, b"\x12");
    // ctrl-y
    pty.send(b"\x19");
    pty.wait_for_prompt();

    assert_eq!(x.clipboard(), Some(format!("echo {marker}")));
}

/// Over SSH, search copies with OSC 52, which reaches the clipboard of the machine that the
/// terminal is running on.
#[rstest]
fn over_ssh_a_copy_in_search_reaches_the_terminal(#[files("tests/shells/*.toml")] setup: PathBuf) {
    let vars =
        BTreeMap::from([("SSH_CONNECTION".to_owned(), "192.0.2.1 50000 192.0.2.2 22".to_owned())]);
    assert_search_copies_with_osc52(&setup, vars);
}

/// On Linux without X11 or Wayland, search copies with OSC 52.
#[cfg(target_os = "linux")]
#[rstest]
fn without_a_display_server_a_copy_in_search_reaches_the_terminal(
    #[files("tests/shells/*.toml")] setup: PathBuf,
) {
    assert_search_copies_with_osc52(&setup, BTreeMap::new());
}

fn assert_search_copies_with_osc52(setup: &Path, vars: BTreeMap<String, String>) {
    let Some(setup) = shell::Setup::find(setup) else {
        return;
    };
    let env = FreshEnv::new();
    env.run(&["store", "status"]);
    let (pty, _) = setup.spawn(&env, vars, "");

    let marker = marker();
    run_echo_marker(&pty, &marker);
    search_for_marker(&pty, &marker, b"\x12");
    // ctrl-y
    pty.send(b"\x19");

    assert_eq!(pty.wait_for_osc52_copy(), format!("echo {marker}"));
}
