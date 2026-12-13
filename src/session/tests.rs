use super::*;
use super::{ipc::*, snapshots::*, storage::*};
use crate::reply::{apply_fault, ActionKind};
use std::time::SystemTime;
use std::{
    fs::{self, File},
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::Path,
    thread,
};

fn test_transfer() -> TransferConnection {
    TransferConnection {
        ssh: PathBuf::from("ssh"),
        connection: config::Connection::default(),
    }
}

#[test]
fn stale_cleanup_preserves_a_replacement_generation() {
    let dir = std::env::temp_dir().join(format!("shell-cli-cleanup-{}", Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let path = entry_path(&dir, "lab", "debug");
    let entry = Entry {
        host: "lab".into(),
        session: "debug".into(),
        id: Uuid::new_v4().to_string(),
        token: "test".into(),
        port: 1,
        transfer: test_transfer(),
    };
    let bytes = serde_json::to_vec(&entry).unwrap();
    fs::write(&path, &bytes).unwrap();
    remove_stopped_record(&path, &Uuid::new_v4().to_string()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    remove_stopped_record(&path, &entry.id).unwrap();
    assert!(!path.exists());
    remove_stopped_record(&path, &entry.id).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn screen_wait_requires_reaction_then_quiet_and_is_bounded() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    let mut activity = OutputActivity::default();
    assert_eq!(activity.outcome(0, deadline, start + SCREEN_QUIET), None);
    assert_eq!(
        activity.outcome(0, deadline, deadline),
        Some(WaitStatus::Timeout)
    );

    activity.record(start + Duration::from_millis(100));
    assert_eq!(
        activity.outcome(0, deadline, start + Duration::from_millis(250)),
        None
    );
    assert_eq!(
        activity.outcome(0, deadline, start + Duration::from_millis(300)),
        Some(WaitStatus::Quiet)
    );
    // Output already present before delivery cannot count as a reaction.
    assert_eq!(
        activity.outcome(1, deadline, start + Duration::from_millis(500)),
        None
    );

    for millis in [200, 350, 500, 650, 800, 950] {
        activity.record(start + Duration::from_millis(millis));
        assert_eq!(
            activity.outcome(0, deadline, start + Duration::from_millis(millis)),
            None
        );
    }
    assert_eq!(
        activity.outcome(0, deadline, deadline),
        Some(WaitStatus::Timeout)
    );
    // Even a late poll cannot call quiet reached after the deadline success.
    assert_eq!(
        activity.outcome(0, deadline, deadline + SCREEN_QUIET),
        Some(WaitStatus::Timeout)
    );
}

#[test]
fn sync_transport_allows_owner_to_return_wait_timeout_and_screen() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let entry = Entry {
        host: "lab".into(),
        session: "debug".into(),
        id: Uuid::new_v4().to_string(),
        token: "test".into(),
        port: listener.local_addr().unwrap().port(),
        transfer: test_transfer(),
    };
    let action = Action::Send {
        host: entry.host.clone(),
        session: entry.session.clone(),
        id: Some(entry.id.clone()),
        async_mode: false,
        screen: ScreenMode::Delta,
        text: Some("work".into()),
        stdin: false,
        file: None,
        enter: true,
    };
    let owner = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let req: Request = read_frame(&stream).unwrap();
        assert_eq!(req.timeout, 1);
        thread::sleep(Duration::from_millis(1100));
        let mut reply = Reply::new(ActionKind::Send, "lab", Some("debug"));
        reply.delivery = Delivery::Acknowledged;
        reply.screen = Some("partial output".into());
        reply.screen_mode = Some(ScreenMode::Delta);
        reply.wait_status = Some(WaitStatus::Timeout);
        apply_fault(
            &mut reply,
            fault(ErrorCode::Timeout, "screen wait deadline"),
        );
        write_frame(&mut stream, &reply).unwrap();
    });
    let reply = request(&entry, action, 1).unwrap();
    owner.join().unwrap();
    assert_eq!(reply.delivery, Delivery::Acknowledged);
    assert_eq!(reply.wait_status, Some(WaitStatus::Timeout));
    assert_eq!(reply.screen.as_deref(), Some("partial output"));
    assert_eq!(reply.error.unwrap().code, ErrorCode::Timeout);
}

fn test_screen(height: u16, width: u16) -> TerminalScreen {
    let (sender, _) = mpsc::sync_channel(4);
    TerminalScreen::new(height, width, TerminalReplies(sender))
}

fn read_test_screen(
    cache: &mut ReadCache,
    parser: &mut TerminalScreen,
    since: Option<u64>,
    tail: Option<u16>,
) -> Reply {
    let mut reply = Reply::new(ActionKind::Read, "lab", Some("debug"));
    cache.render(parser, ScreenMode::Delta, 0, since, tail, &mut reply);
    reply
}

fn delta_after(parser: &mut TerminalScreen, bytes: &[u8]) -> Option<(String, Vec<bool>)> {
    let mut cache = ReadCache::default();
    read_test_screen(&mut cache, parser, None, None);
    parser.process(bytes);
    let reply = read_test_screen(&mut cache, parser, None, None);
    (reply.screen_mode == Some(ScreenMode::Delta))
        .then(|| (reply.screen.unwrap(), reply.row_wrapped.unwrap()))
}

#[test]
fn delta_returns_only_appended_cells_and_sgr_does_not_force_full() {
    let mut parser = test_screen(5, 20);
    parser.process(b"prompt$ ");
    let (text, wrapped) = delta_after(&mut parser, b"\x1b[32mhello\x1b[0m").unwrap();
    assert_eq!(text, "hello");
    assert_eq!(wrapped, vec![false]);
    assert_eq!(
        delta_after(&mut parser, b"").unwrap(),
        (String::new(), vec![])
    );
}

#[test]
#[ignore = "requires SHELL_CLI_TEST_HOST with configured SSH access"]
fn live_shell_commands_return_deltas() {
    let host = std::env::var("SHELL_CLI_TEST_HOST").unwrap();
    let config = Startup {
        ssh: std::env::var_os("SHELL_CLI_TEST_SSH")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("ssh")),
        connection: config::Connection::default(),
        host,
        session: "delta-test".into(),
        id: Uuid::new_v4().to_string(),
        width: 80,
        height: 24,
        timeout: 15,
        path: PathBuf::new(),
    };
    let mut terminal = Terminal::open(&config).unwrap();
    thread::sleep(Duration::from_millis(500));
    let mut reply = Reply::new(ActionKind::Read, &config.host, Some(&config.session));
    terminal
        .snapshot(0, Some(ScreenMode::Delta), &mut reply)
        .unwrap();
    assert_eq!(reply.screen_mode, Some(ScreenMode::Full));
    for command in [
        "printf \"quiet_ok\\n\"\r",
        "cd /tmp\r",
        "cd /tmp\r",
        "printf 'delta_ok\\n'\r",
    ]
    .into_iter()
    .cycle()
    .take(12)
    {
        terminal.send(command.as_bytes().to_vec(), 15).unwrap();
        thread::sleep(Duration::from_millis(300));
        terminal
            .snapshot(0, Some(ScreenMode::Delta), &mut reply)
            .unwrap();
        assert_eq!(
            reply.screen_mode,
            Some(ScreenMode::Delta),
            "{:?}",
            reply.screen
        );
        assert!(!reply.screen.as_ref().unwrap().contains("SHELL_CLI_READY_"));
    }
}

#[test]
fn delta_reports_physical_wrapping_separately_from_line_breaks() {
    let mut parser = test_screen(5, 8);
    parser.process(b"123");
    let (text, wrapped) = delta_after(&mut parser, b"456789abc").unwrap();
    assert_eq!(text, "45678\n9abc");
    assert_eq!(wrapped, vec![true, false]);
    let (text, wrapped) = delta_after(&mut parser, b"\r\nnext").unwrap();
    assert_eq!(text, "    \nnext");
    assert_eq!(wrapped, vec![false, false]);
}

#[test]
fn delta_accepts_bash_prompt_controls_and_conpty_line_redraws() {
    let mut parser = test_screen(6, 80);
    parser.process(b"old output\r\nprompt$ ");
    let bytes = b"\x1b[?25l\x1b[?2004lcd /tmp\r\n\x1b[?2004h\x1b[32mtmp$ \x1b[m\x1b]0;host: /tmp\x07\x1b[?25h";
    let (text, _) = delta_after(&mut parser, bytes).unwrap();
    let lines: Vec<_> = text.lines().map(str::trim_end).collect();
    assert_eq!(lines, ["cd /tmp", "tmp$"]);
    // Recorded ConPTY pattern: partially echoed input, then a CR redraw
    // of the unchanged prompt, and ECH to clear padding after output.
    let (text, _) = delta_after(
        &mut parser,
        b"printf '\x1b[?2004l\rtmp$ printf 'ok\\n'\r\nok\x1b[38X\r\n\x1b[?2004htmp$\x1b[K\x1b[1C",
    )
    .unwrap();
    let lines: Vec<_> = text.lines().map(str::trim_end).collect();
    assert_eq!(lines, ["printf 'ok\\n'", "ok", "tmp$"]);
    let (text, _) = delta_after(
        &mut parser,
        b"\x1b[25l\rtmp$ cd /tmp\r\ntmp$        \x1b[6;6H\x1b[?25h",
    )
    .unwrap();
    let lines: Vec<_> = text.lines().map(str::trim_end).collect();
    assert_eq!(lines, ["cd /tmp", "tmp$"]);
}

#[test]
fn delta_rejects_destructive_redraws_and_text_after_final_cursor() {
    for bytes in [
        b"\rOTHER$ command\r\nprompt$ ".as_slice(),
        b"\r\x1b[7X\r\nprompt$ ",
        b"\r\x1b[K\r\nprompt$ ",
        b"\x1b[1;1HOTHER$ command\r\nprompt$ ",
        b"new text\rprompt$ ",
        b"\x1b[2J\x1b[Hprompt$ command\r\nprompt$ ",
    ] {
        let mut parser = test_screen(5, 40);
        parser.process(b"prompt$ ");
        assert!(delta_after(&mut parser, bytes).is_none(), "{bytes:?}");
    }
}

#[test]
fn append_audit_allows_only_complete_known_prompt_controls() {
    for bytes in [
        b"\x1b]0;title\x07".as_slice(),
        b"\x1b]1;icon\x1b\\",
        b"\x1b]2;title\x1b\\",
        b"\x1b[?2004h\x1b[?2004l\x1b[?25l\x1b[?25h",
    ] {
        // Every possible transport split must preserve the control state.
        for split in 1..bytes.len() {
            let mut audit = AppendAudit::default();
            audit.process(&bytes[..split]);
            audit.process(&bytes[split..]);
            assert!(audit.safe(), "{bytes:?} split at {split}");
        }
    }
    for bytes in [
        b"\x1b]0;unfinished".as_slice(),
        b"\x1b]2;unfinished\x1b",
        b"\x1b]52;selection\x07",
        b"\x1b[?1049h\x1b[?1049l",
        b"\x1b[2J",
        b"\x1b[?2004",
        b"\x1b[?25;1049h",
    ] {
        let mut audit = AppendAudit::default();
        audit.process(bytes);
        assert!(!audit.safe(), "{bytes:?}");
    }
}

#[test]
fn delta_keeps_repeated_scrolled_lines_without_suffix_guessing() {
    let mut parser = test_screen(3, 8);
    parser.process(b"same\r\nsame\r\nsame\r\n");
    let (text, wrapped) = delta_after(&mut parser, b"same\r\nsame\r\n").unwrap();
    assert_eq!(text, "same    \nsame    \n");
    assert_eq!(wrapped, vec![false, false, false]);
}

#[test]
fn delta_falls_back_for_rewrites_editor_output_resize_and_history_overflow() {
    let mut parser = test_screen(3, 8);
    parser.process(b"hello");
    assert!(delta_after(&mut parser, b"\rHELLO").is_none());
    assert!(delta_after(&mut parser, b"\x1b[?1049h\x1b[Heditor").is_none());
    parser.process(b"\x1b[?1049l");
    let mut cache = ReadCache::default();
    read_test_screen(&mut cache, &mut parser, None, None);
    parser.screen_mut().set_size(4, 12);
    assert_eq!(
        read_test_screen(&mut cache, &mut parser, None, None).screen_mode,
        Some(ScreenMode::Full)
    );
    let repeated = b"same\r\n".repeat(HISTORY + 10);
    parser.process(&repeated);
    // At saturation the viewport is identical after a single line scroll,
    // but that line must still be reported. A lost anchor needs a full read.
    assert_eq!(
        delta_after(&mut parser, b"same\r\n").unwrap().0,
        "same        \n"
    );
    assert_eq!(delta_after(&mut parser, b"").unwrap().0, "");
    assert!(delta_after(&mut parser, &repeated).is_none());
}

#[test]
fn revision_reads_are_independent_and_resync_after_expiry_or_repaint() {
    let mut parser = test_screen(5, 80);
    let mut cache = ReadCache::default();
    parser.process("é雪$ ".as_bytes());
    let start = read_test_screen(&mut cache, &mut parser, Some(0), None);
    assert_eq!(start.screen_mode, Some(ScreenMode::Full));
    let token = start.screen_revision;
    assert!(token.is_some_and(|r| r > 0));
    let shared = read_test_screen(&mut cache, &mut parser, None, None);
    assert_eq!(shared.screen_mode, Some(ScreenMode::Full));
    assert_eq!(token, shared.screen_revision);
    parser.process("好".as_bytes());
    let reader = read_test_screen(&mut cache, &mut parser, token, None);
    assert_eq!(reader.screen.as_deref(), Some("好"));
    assert_eq!(reader.screen_mode, Some(ScreenMode::Delta));
    parser.process(b"!");
    let shared = read_test_screen(&mut cache, &mut parser, None, None);
    assert_eq!(shared.screen.as_deref(), Some("好!"));
    let other = read_test_screen(&mut cache, &mut parser, reader.screen_revision, None);
    assert_eq!(other.screen.as_deref(), Some("!"));
    let idle = read_test_screen(&mut cache, &mut parser, other.screen_revision, None);
    assert_eq!(idle.screen.as_deref(), Some(""));
    assert_eq!(idle.row_wrapped, Some(vec![]));
    assert_eq!(idle.screen_revision, other.screen_revision);
    for _ in 0..8 {
        parser.process(b"x");
        read_test_screen(&mut cache, &mut parser, Some(0), None);
    }
    let old = read_test_screen(&mut cache, &mut parser, token, None);
    assert_eq!(old.screen_mode, Some(ScreenMode::Full));
    let shared = read_test_screen(&mut cache, &mut parser, None, None);
    assert_eq!(shared.screen.as_deref(), Some("xxxxxxxx"));
    parser.process(b"\x1b[2J\x1b[Hnew");
    let repaint = read_test_screen(&mut cache, &mut parser, shared.screen_revision, None);
    assert_eq!(repaint.screen_mode, Some(ScreenMode::Full));
    assert_eq!(
        read_test_screen(&mut cache, &mut parser, None, None).screen_mode,
        Some(ScreenMode::Full)
    );
}

#[test]
fn tail_includes_scrollback_preserves_wraps_and_leaves_shared_baseline() {
    let mut parser = test_screen(3, 5);
    let mut cache = ReadCache::default();
    parser.process(b"old\r\nabcdefg\r\nhi\r\n");
    read_test_screen(&mut cache, &mut parser, None, None);
    parser.process(b"ok");
    let tail = read_test_screen(&mut cache, &mut parser, None, Some(4));
    assert_eq!(tail.screen_mode, Some(ScreenMode::Full));
    assert_eq!(tail.screen.as_deref(), Some("abcde\nfg   \nhi   \nok   "));
    assert_eq!(tail.row_wrapped, Some(vec![true, false, false, false]));
    assert!(tail.truncated);
    assert_eq!(parser.screen().scrollback(), 0);
    assert_eq!(
        read_test_screen(&mut cache, &mut parser, None, None)
            .screen
            .as_deref(),
        Some("ok")
    );
    let all = read_test_screen(&mut cache, &mut parser, None, Some(2000));
    assert!(!all.truncated);
    assert_eq!(all.screen.unwrap().lines().count(), 5);
    let mut with_history = Reply::new(ActionKind::Read, "lab", Some("debug"));
    cache.render(
        &mut parser,
        ScreenMode::Delta,
        2,
        None,
        None,
        &mut with_history,
    );
    assert_eq!(with_history.history.as_deref(), Some("old  \nabcde"));
    assert!(!with_history.truncated);
    assert_eq!(parser.screen().scrollback(), 0);

    let mut parser = test_screen(8, 8);
    let mut cache = ReadCache::default();
    parser.process(b"one\r\ntwo\r\nthree");
    let tail = read_test_screen(&mut cache, &mut parser, None, Some(2));
    assert_eq!(tail.screen.as_deref(), Some("two     \nthree   "));
    parser.process(b"\r\n");
    let tail = read_test_screen(&mut cache, &mut parser, None, Some(2));
    assert_eq!(tail.screen.as_deref(), Some("three   \n        "));
}

#[test]
fn history_byte_budget_keeps_whole_recent_rows_across_pages() {
    let mut parser = test_screen(2, 4);
    parser.process("a\r\nb\r\nc\r\nd\r\né\r\nf\r\ng".as_bytes());
    let (text, wraps, clipped) = bounded_history(parser.parser.screen_mut(), HISTORY, 15);
    assert_eq!(text, "c   \nd   \né   ");
    assert_eq!(wraps, vec![false; 3]);
    assert!(clipped);
    assert_eq!(parser.screen().scrollback(), 0);
    let (text, _, clipped) = bounded_history(parser.parser.screen_mut(), HISTORY, 14);
    assert_eq!(text, "d   \né   ");
    assert!(clipped);
    assert_eq!(parser.screen().scrollback(), 0);
}

#[test]
fn saturated_history_handles_multiple_reads_and_hidden_rewrites() {
    let mut parser = test_screen(4, 8);
    let mut cache = ReadCache::default();
    parser.process(&b"same\r\n".repeat(HISTORY + 6));
    let first = read_test_screen(&mut cache, &mut parser, None, None);
    parser.process(b"same\r");
    parser.process(b"\nsame\r\n");
    let next = read_test_screen(&mut cache, &mut parser, first.screen_revision, None);
    assert_eq!(next.screen.as_deref(), Some("same    \nsame    \n"));
    parser.process(b"\x1b[1;1Hdiff\x1b[4;1Hsame\r\n");
    let changed = read_test_screen(&mut cache, &mut parser, next.screen_revision, None);
    assert_eq!(changed.screen_mode, Some(ScreenMode::Full));
    assert_eq!(parser.screen().scrollback(), 0);
}

#[test]
fn append_audit_handles_control_sequences_split_across_reads() {
    let mut audit = AppendAudit::default();
    audit.process(b"hello\r");
    assert!(!audit.safe());
    audit.process(b"\n\x1b[");
    assert!(!audit.safe());
    audit.process(b"32mworld");
    assert!(audit.safe());
    audit.process(b"\x1b[2");
    audit.process(b"J");
    assert!(!audit.safe());
}

#[test]
fn open_lock_serializes_different_hosts_and_releases_after_drop() {
    let dir = std::env::temp_dir().join(format!("shell-cli-open-lock-{}", Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("open-global");
    let first = lock(&path).unwrap();
    let contender = path.clone();
    assert_eq!(
        thread::spawn(move || {
            lock_within(&contender, Duration::from_millis(50))
                .err()
                .unwrap()
                .code
        })
        .join()
        .unwrap(),
        ErrorCode::Conflict
    );
    // A short-lived holder delays a waiting contender instead of failing it.
    let contender = path.clone();
    let waiter = thread::spawn(move || lock(&contender).map(drop).map_err(|e| e.code));
    thread::sleep(Duration::from_millis(200));
    drop(first);
    assert_eq!(waiter.join().unwrap(), Ok(()));
    drop(lock(&path).unwrap());
    fs::remove_file(path.with_extension("lock")).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn alternate_screen_unicode_and_cursor() {
    let mut parser = vt100::Parser::new(10, 40, HISTORY);
    parser.process(b"shell\x1b[?1049h\x1b[H");
    parser.process("édition 雪".as_bytes());
    assert!(parser.screen().alternate_screen());
    assert!(grid(parser.screen()).starts_with("édition 雪"));
    assert_eq!(parser.screen().cursor_position(), (0, 10));
    parser.process(b"\x1b[?1049l");
    assert!(!parser.screen().alternate_screen());
    assert!(grid(parser.screen()).starts_with("shell"));
}
#[test]
fn formatted_view_preserves_grid_colors_and_cursor() {
    let mut source = vt100::Parser::new(10, 40, 0);
    source.process(b"\x1b[31mred\x1b[0m\x1b[4;8Hcursor");
    let mut viewer = vt100::Parser::new(10, 40, 0);
    viewer.process(&source.screen().state_formatted());
    assert_eq!(grid(viewer.screen()), grid(source.screen()));
    assert_eq!(
        viewer.screen().cursor_position(),
        source.screen().cursor_position()
    );
    assert_eq!(
        viewer.screen().cell(0, 0).unwrap().fgcolor(),
        source.screen().cell(0, 0).unwrap().fgcolor()
    );
}

#[test]
fn viewer_protocol_roundtrip() {
    let req = br#"{"token":"test","timeout":2,"action":{"View":{"host":"user@example","session":"debug","id":"742e3019-1f56-43ef-913e-876231b1f556","bytes":[101,13],"width":90,"height":28}}}
"#;
    let parsed = read_frame::<Request>(&req[..]).unwrap();
    assert!(matches!(
        parsed.action,
        Action::View {
            width: 90,
            screen_revision: None,
            ..
        }
    ));
    let req = br#"{"token":"test","timeout":2,"action":{"View":{"host":"user@example","session":"debug","id":"742e3019-1f56-43ef-913e-876231b1f556","bytes":[],"width":90,"height":28,"screen_revision":7}}}
"#;
    let parsed = read_frame::<Request>(&req[..]).unwrap();
    assert!(matches!(
        parsed.action,
        Action::View {
            screen_revision: Some(7),
            ..
        }
    ));
}

#[test]
fn slow_clients_do_not_delay_requests_reaching_the_owner_loop() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (acceptor, requests) = accept_requests(listener).unwrap();
    // One idle connection and one stalled inside its request frame.
    let _idle = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    let mut stalled = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stalled.write_all(br#"{"token":"#).unwrap();
    thread::sleep(Duration::from_millis(100));
    let entry = Entry {
        host: "lab".into(),
        session: "debug".into(),
        id: Uuid::new_v4().to_string(),
        token: "test".into(),
        port,
        transfer: test_transfer(),
    };
    let started = Instant::now();
    let client = thread::spawn(move || {
        request(
            &entry,
            Action::Status {
                host: entry.host.clone(),
                session: entry.session.clone(),
            },
            5,
        )
    });
    let (req, responder) = requests
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    assert!(started.elapsed() < Duration::from_millis(500));
    assert!(matches!(req.action, Action::Status { .. }));
    let mut reply = Reply::new(ActionKind::Status, "lab", Some("debug"));
    reply.id = Some("owner".into());
    responder
        .send(reply)
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert_eq!(client.join().unwrap().unwrap().id.as_deref(), Some("owner"));
    // After its read timeout the stalled client is dropped without a request.
    stalled
        .set_read_timeout(Some(IO_TIMEOUT + Duration::from_secs(3)))
        .unwrap();
    let mut byte = [0; 1];
    assert!(!matches!(stalled.read(&mut byte), Ok(n) if n > 0));
    assert!(requests.try_recv().is_err());
    // Dropping the acceptor closes the listener.
    drop(acceptor);
    let deadline = Instant::now() + Duration::from_secs(2);
    while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok() {
        assert!(Instant::now() < deadline, "listener stayed open");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn orphan_cleanup_removes_stale_sidecars_and_keeps_live_ones() {
    let dir = std::env::temp_dir().join(format!("shell-cli-orphans-{}", Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let live = entry_path(&dir, "lab", "live");
    let stale = entry_path(&dir, "lab", "stale");
    let starting = entry_path(&dir, "lab", "starting");
    let busy = entry_path(&dir, "lab", "busy");
    fs::write(&live, b"{}").unwrap();
    for path in [&live, &stale] {
        drop(lock(path).unwrap());
        assert!(owner_stopped(path).unwrap());
    }
    // Held without a record: an owner before publication, an active operation.
    let owner = hold_owner_lock(&starting).unwrap();
    let operation = lock(&busy).unwrap();
    let global = dir.join("open-global");
    drop(lock(&global).unwrap());
    let old = SystemTime::now() - Duration::from_secs(3600);
    let temp = |path: &Path, suffix: &str, modified: SystemTime| {
        let path = path.with_extension(format!("{}.{suffix}", Uuid::new_v4()));
        File::create(&path).unwrap().set_modified(modified).unwrap();
        path
    };
    let old_ready = temp(&stale, "ready", old);
    let old_writing = temp(&live, "writing", old);
    let fresh_startup = temp(&stale, "startup", SystemTime::now());
    let unrelated = dir.join("notes.txt");
    fs::write(&unrelated, b"keep").unwrap();

    remove_orphans(&dir);
    for kept in [
        live.clone(),
        live.with_extension("lock"),
        live.with_extension("owner"),
        starting.with_extension("owner"),
        busy.with_extension("lock"),
        global.with_extension("lock"),
        fresh_startup.clone(),
        unrelated.clone(),
    ] {
        assert!(kept.exists(), "{}", kept.display());
    }
    for removed in [
        stale.with_extension("lock"),
        stale.with_extension("owner"),
        old_ready,
        old_writing,
    ] {
        assert!(!removed.exists(), "{}", removed.display());
    }
    // Sidecars of the active operation and owner remain usable locks.
    assert!(!owner_stopped(&starting).unwrap());
    assert_eq!(
        lock_within(&busy, Duration::ZERO).err().unwrap().code,
        ErrorCode::Conflict
    );

    // Once released without a record, they are orphans too.
    drop(owner);
    drop(operation);
    remove_orphans(&dir);
    assert!(!starting.with_extension("owner").exists());
    assert!(!busy.with_extension("lock").exists());
    assert!(global.with_extension("lock").exists());
    fs::remove_dir_all(dir).unwrap();
}
#[test]
fn protocol_rejects_incomplete_frames() {
    assert!(read_frame::<Reply>(&b"{}"[..]).is_err());
}

#[test]
fn close_without_id_keeps_delivery_unknown_when_reply_is_lost() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let entry = Entry {
        host: "example".into(),
        session: "debug".into(),
        id: Uuid::new_v4().to_string(),
        token: "test".into(),
        port: listener.local_addr().unwrap().port(),
        transfer: test_transfer(),
    };
    let owner = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let req = read_frame::<Request>(&stream).unwrap();
        assert!(matches!(req.action, Action::Close { id: None, .. }));
        // The owner received close, but drops the connection before replying.
    });
    let error = request(
        &entry,
        Action::Close {
            host: entry.host.clone(),
            session: entry.session.clone(),
            id: None,
        },
        2,
    )
    .err()
    .unwrap();
    owner.join().unwrap();
    assert!(error.unknown);
    let mut reply = Reply::new(ActionKind::Close, &entry.host, Some(&entry.session));
    apply_fault(&mut reply, error);
    assert_eq!(reply.delivery, Delivery::Unknown);
}

#[test]
fn cursor_reports_unblock_console_startup() {
    let (tx, rx) = mpsc::sync_channel(4);
    let mut parser = vt100::Parser::new_with_callbacks(10, 40, 0, TerminalReplies(tx));
    parser.process(b"\x1b[3;7H\x1b[6");
    assert!(rx.try_recv().is_err());
    parser.process(b"n\x1b[5n");
    assert_eq!(rx.recv().unwrap().0, b"\x1b[3;7R");
    assert_eq!(rx.recv().unwrap().0, b"\x1b[0n");
}

#[test]
fn owner_status_obeys_residual_transfer_budget() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let entry = Entry {
        host: "lab".into(),
        session: "debug".into(),
        id: Uuid::new_v4().to_string(),
        token: "test".into(),
        port: listener.local_addr().unwrap().port(),
        transfer: test_transfer(),
    };
    let worker = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _: Request = read_frame(&stream).unwrap();
        for _ in 0..30 {
            if stream.write_all(b" ").is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    });
    let started = Instant::now();
    let fault = request_until(
        &entry,
        Action::Status {
            host: "lab".into(),
            session: "debug".into(),
        },
        5,
        Some(started + Duration::from_millis(150)),
    )
    .err()
    .unwrap();
    assert_eq!(fault.code, ErrorCode::Timeout);
    assert!(!fault.unknown);
    assert!(started.elapsed() < Duration::from_secs(1));
    worker.join().unwrap();
}
