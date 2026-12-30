mod common;
use common::TerminalFixture;

#[test]
fn wait_and_independent_readers_observe_one_owner() {
    let terminal = TerminalFixture::new();
    terminal.invoke(&["open", "debug", "lab"], 0);
    let status = terminal.invoke(&["status", "debug"], 0);
    assert!(status["screen"].is_null());
    let first = terminal.invoke(&["read", "debug", "--since", "0"], 0);
    assert_eq!(first["screen_mode"], "full");
    let before = first["screen_revision"].to_string();
    terminal.control("draw Ready 42");
    let found = terminal.invoke(&["wait", "debug", "--regex", r"Ready \d+"], 0);
    assert_eq!(found["wait_status"], "matched");
    assert!(found["screen"].as_str().unwrap().contains("Ready 42"));
    let changed = terminal.invoke(&["wait", "debug", "--change", "--since", &before], 0);
    assert_eq!(changed["wait_status"], "changed");
    let tail = terminal.invoke(&["read", "debug", "--tail", "1"], 0);
    assert_eq!(tail["row_wrapped"].as_array().unwrap().len(), 1);
    let read = terminal.invoke(&["read", "debug"], 0);
    assert_eq!(read["screen_mode"], "full");
    let revision = read["screen_revision"].to_string();
    let delta = terminal.invoke(&["read", "debug", "--since", &revision], 0);
    assert_eq!(delta["screen"], "");
    let timed = terminal.invoke(&["wait", "debug", "--text", "absent", "--timeout", "1"], 6);
    assert_eq!(timed["wait_status"], "timeout");
    assert_eq!(timed["pane_dead"], false);
    assert!(terminal.invoke(&["wait", "debug", "--regex", "("], 2)["error"].is_object());
    terminal.invoke(&["wait", "debug"], 2);
    terminal.invoke(&["read", "debug", "--tail", "1", "--since", "0"], 2);
    terminal.invoke(&["read", "debug", "--tail", "0"], 2);
}

#[test]
fn cleanup_ignores_live_owner_and_isolates_broken_records() {
    let terminal = TerminalFixture::new();
    let opened = terminal.invoke(&["open", "debug", "lab"], 0);
    let dir = terminal.root.join("state");
    let corrupt = dir.join("aaaaaaaaaaaaaaaa.json");
    std::fs::write(&corrupt, b"{").unwrap();
    let unrelated = dir.join("other.json");
    std::fs::write(&unrelated, b"{}").unwrap();
    assert_eq!(terminal.invoke(&["status", "debug"], 0)["id"], opened["id"]);
    assert_eq!(
        terminal.invoke(&["list"], 0)["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let result = terminal.invoke(&["cleanup"], 0);
    assert!(result["screen"].as_str().unwrap().contains("quarantined 1"));
    assert!(!corrupt.exists());
    assert!(unrelated.exists());
    assert_eq!(terminal.invoke(&["status", "debug"], 0)["id"], opened["id"]);
}

#[test]
fn run_waits_for_the_marker_and_returns_the_shell_status() {
    let terminal = TerminalFixture::new();
    terminal.invoke(&["open", "debug", "fixture-markers"], 0);
    let report = terminal.invoke(&["run", "debug", "--text", "example"], 3);
    assert_eq!(report["completed"], true);
    assert_eq!(report["exit_code"], 7);
    assert!(
        report["output"]
            .as_str()
            .unwrap()
            .contains("fixture output"),
        "{report}"
    );
    assert!(report["duration_ms"].is_number());
}

#[test]
fn run_timeout_is_ambiguous_and_keeps_owner_alive() {
    let terminal = TerminalFixture::new();
    terminal.invoke(&["open", "debug", "lab"], 0);
    let report = terminal.invoke(&["run", "debug", "--text", "example", "--timeout", "1"], 6);
    assert_eq!(report["completed"], false);
    assert_eq!(report["delivery"], "unknown");
    assert_eq!(report["exit_code"], serde_json::Value::Null);
    assert_eq!(terminal.invoke(&["status", "debug"], 0)["pane_dead"], false);
}

#[cfg(unix)]
#[test]
fn run_preserves_a_real_interactive_shell() {
    let terminal = TerminalFixture::new();
    terminal.invoke(&["open", "debug", "fixture-posix"], 0);
    let report = terminal.invoke(
        &[
            "run",
            "debug",
            "--text",
            "export DEMO='ready now'\nprintf '%s' \"$DEMO\"",
        ],
        0,
    );
    assert_eq!(report["output"], "ready now");
    let again = terminal.invoke(
        &["run", "debug", "--text", r#"printf '%s' "$DEMO"; false"#],
        3,
    );
    assert_eq!(again["completed"], true);
    assert_eq!(again["exit_code"], 1);
    assert_eq!(again["output"], "ready now");
}

#[cfg(unix)]
#[test]
fn session_survives_a_kill_of_the_process_group_that_opened_it() {
    use std::os::unix::process::CommandExt;
    let terminal = TerminalFixture::new();
    let mut open = terminal
        .command(&["open", "debug", "lab"], true)
        .process_group(0)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let group = open.id() as libc::pid_t;
    assert!(open.wait().unwrap().success());
    // SAFETY: signals only the group created for this test's open command. It
    // no longer exists (ESRCH) when the owner has left it.
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(terminal.invoke(&["status", "debug"], 0)["pane_dead"], false);
}

#[cfg(unix)]
#[test]
fn session_survives_the_terminal_that_opened_it() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    let terminal = TerminalFixture::new();
    let pty = native_pty_system().openpty(PtySize::default()).unwrap();
    // `open` leads the terminal's session: its exit hangs up that terminal's
    // foreground process group.
    let open = terminal.command(&["open", "debug", "lab"], true);
    let mut cmd = CommandBuilder::new(open.get_program());
    cmd.args(open.get_args());
    for (key, value) in open.get_envs() {
        cmd.env(key, value.unwrap());
    }
    let mut child = pty.slave.spawn_command(cmd).unwrap();
    drop(pty.slave);
    assert!(wait_exit(&mut child).success());
    drop(pty.master);
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(terminal.invoke(&["status", "debug"], 0)["pane_dead"], false);
}

#[cfg(unix)]
#[test]
fn attach_sends_input_and_detaches_without_closing_the_shell() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::{
        io::Write,
        thread,
        time::{Duration, Instant},
    };
    let terminal = TerminalFixture::new();
    terminal.invoke(&["open", "debug", "fixture-posix"], 0);
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_shell"));
    cmd.env("SHELL_CLI_STATE_DIR", terminal.root.join("state"));
    cmd.arg("--config");
    cmd.arg(terminal.root.join("config.json"));
    cmd.args(["attach", "debug"]);
    let mut child = pty.slave.spawn_command(cmd).unwrap();
    drop(pty.slave);
    let mut writer = pty.master.take_writer().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while terminal.invoke(&["status", "debug"], 0)["size"]["width"] != 80 {
        assert!(Instant::now() < deadline, "attach failed to resize");
        thread::sleep(Duration::from_millis(40));
    }
    writer.write_all(b"export ANSWER=attached\r").unwrap();
    terminal.invoke(&["wait", "debug", "--text", "ANSWER=attached"], 0);
    writer.write_all(&[0x1d]).unwrap();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("did not detach");
        }
        thread::sleep(Duration::from_millis(40));
    }
    assert_eq!(
        terminal.invoke(&["run", "debug", "--text", r#"printf '%s' "$ANSWER""#], 0)["output"],
        "attached"
    );
}

#[cfg(unix)]
fn spawn_attach(
    terminal: &TerminalFixture,
) -> (
    Box<dyn portable_pty::MasterPty + Send>,
    Box<dyn portable_pty::Child + Send + Sync>,
) {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::{
        thread,
        time::{Duration, Instant},
    };
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_shell"));
    cmd.env("SHELL_CLI_STATE_DIR", terminal.root.join("state"));
    cmd.arg("--config");
    cmd.arg(terminal.root.join("config.json"));
    cmd.args(["attach", "debug"]);
    let child = pty.slave.spawn_command(cmd).unwrap();
    drop(pty.slave);
    // Raw mode precedes the first view request, which applies the size.
    let deadline = Instant::now() + Duration::from_secs(5);
    while canonical(&*pty.master) {
        assert!(Instant::now() < deadline, "attach did not enter raw mode");
        thread::sleep(Duration::from_millis(10));
    }
    while terminal.invoke(&["status", "debug"], 0)["size"]["width"] != 100 {
        assert!(Instant::now() < deadline, "attach failed to resize");
        thread::sleep(Duration::from_millis(40));
    }
    (pty.master, child)
}

#[cfg(unix)]
fn canonical(master: &dyn portable_pty::MasterPty) -> bool {
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: on Linux the master shares the slave's terminal settings.
    unsafe {
        assert_eq!(
            libc::tcgetattr(master.as_raw_fd().unwrap(), settings.as_mut_ptr()),
            0
        );
        settings.assume_init().c_lflag & libc::ICANON != 0
    }
}

#[cfg(unix)]
fn wait_exit(child: &mut Box<dyn portable_pty::Child + Send + Sync>) -> portable_pty::ExitStatus {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("attach did not exit");
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

#[cfg(unix)]
#[test]
fn attach_restores_the_terminal_on_termination_signals() {
    let terminal = TerminalFixture::new();
    terminal.invoke(&["open", "debug", "fixture-posix"], 0);
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let (master, mut child) = spawn_attach(&terminal);
        // SAFETY: signals the attach process started by this test.
        assert_eq!(
            unsafe { libc::kill(child.process_id().unwrap() as libc::pid_t, signal) },
            0
        );
        assert!(wait_exit(&mut child).success(), "signal {signal}");
        assert!(canonical(&*master), "signal {signal} left raw mode");
        assert_eq!(terminal.invoke(&["status", "debug"], 0)["pane_dead"], false);
    }
}

#[cfg(unix)]
#[test]
fn attach_exits_when_its_terminal_closes_and_keeps_the_session() {
    let terminal = TerminalFixture::new();
    terminal.invoke(&["open", "debug", "fixture-posix"], 0);
    let (master, mut child) = spawn_attach(&terminal);
    drop(master);
    wait_exit(&mut child);
    assert_eq!(terminal.invoke(&["status", "debug"], 0)["pane_dead"], false);
    assert_eq!(
        terminal.invoke(&["run", "debug", "--text", "printf '%s' still"], 0)["output"],
        "still"
    );
}
