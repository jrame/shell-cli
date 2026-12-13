#[cfg(windows)]
use super::plan::component;
use super::plan::{unique_destinations, upload_tree};
use super::protocol::{string, u32_bytes, Decoder, CREATE, EXCLUSIVE, POSIX_RENAME, READ, WRITE};
use super::*;
use crate::{cli::validate_action, reply::ActionKind};
use clap::Parser;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Cursor};
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use uuid::Uuid;

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn frame(kind: u8, id: u32, payload: &[u8]) -> Vec<u8> {
    let mut bytes = ((payload.len() + 5) as u32).to_be_bytes().to_vec();
    bytes.push(kind);
    bytes.extend(id.to_be_bytes());
    bytes.extend(payload);
    bytes
}
fn status(id: u32, code: u32) -> Vec<u8> {
    let mut payload = code.to_be_bytes().to_vec();
    string(&mut payload, b"test status");
    string(&mut payload, b"");
    frame(101, id, &payload)
}
fn attrs(id: u32, mode: u32) -> Vec<u8> {
    let mut payload = 4u32.to_be_bytes().to_vec();
    payload.extend(mode.to_be_bytes());
    frame(105, id, &payload)
}
fn sized(id: u32, size: u64) -> Vec<u8> {
    let mut payload = 5u32.to_be_bytes().to_vec();
    payload.extend(size.to_be_bytes());
    payload.extend(0o100600u32.to_be_bytes());
    frame(105, id, &payload)
}
fn handle(id: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    string(&mut payload, b"handle");
    frame(102, id, &payload)
}
fn client(frames: Vec<Vec<u8>>) -> Client<Cursor<Vec<u8>>, Vec<u8>> {
    let mut bytes = frame(2, 3, b""); // VERSION has no request ID.
    for frame in frames {
        bytes.extend(frame);
    }
    Client::connect(Vec::new(), Cursor::new(bytes), deadline()).unwrap()
}
fn temp() -> PathBuf {
    std::env::temp_dir().join(format!("shell-cli-transfer-{}", Uuid::new_v4()))
}

fn names(id: u32, names: &[&str]) -> Vec<u8> {
    let mut payload = (names.len() as u32).to_be_bytes().to_vec();
    for name in names {
        string(&mut payload, name.as_bytes());
        string(&mut payload, b"ignored longname");
        u32_bytes(&mut payload, 0); // Attributes may be absent in READDIR.
    }
    frame(104, id, &payload)
}

/// An in-memory SFTP server that answers the requests the client really
/// sends. Replies are held until the client blocks on a read, then
/// released together (reversed when `reverse`), so every pipelined
/// request is outstanding at once and replies can arrive out of order.
#[derive(Default)]
struct Server {
    file: Vec<u8>,
    sized: bool,
    max_read: Option<usize>,
    fail_at: Option<u64>,
    reverse: bool,
    incoming: Vec<u8>,
    held: Vec<Vec<u8>>,
    released: VecDeque<u8>,
    most_outstanding: usize,
    log: Vec<(u8, u64)>,
}
impl Server {
    fn handle(&mut self, packet: &[u8]) {
        if packet[0] == 1 {
            self.held.push(frame(2, 3, b"")); // VERSION
            return;
        }
        let mut request = Decoder(&packet[1..]);
        let id = request.number().unwrap();
        let mut offset = 0;
        if matches!(packet[0], 5 | 6) {
            request.string().unwrap();
            offset = u64::from_be_bytes(request.take(8).unwrap().try_into().unwrap());
        }
        self.log.push((packet[0], offset));
        let failed = self.fail_at == Some(offset) && matches!(packet[0], 5 | 6);
        let reply = match packet[0] {
            3 => handle(id),
            7 => status(id, 2),
            8 if self.sized => sized(id, self.file.len() as u64),
            8 => attrs(id, 0o100600),
            4 | 10 => status(id, 0),
            _ if failed => status(id, 4),
            5 => {
                let start = offset as usize;
                let len = request.number().unwrap() as usize;
                if start >= self.file.len() {
                    status(id, 1)
                } else {
                    let n = len
                        .min(self.max_read.unwrap_or(len))
                        .min(self.file.len() - start);
                    let mut payload = Vec::new();
                    string(&mut payload, &self.file[start..start + n]);
                    frame(103, id, &payload)
                }
            }
            6 => {
                let data = request.string().unwrap();
                let start = offset as usize;
                if self.file.len() < start + data.len() {
                    self.file.resize(start + data.len(), 0);
                }
                self.file[start..start + data.len()].copy_from_slice(data);
                status(id, 0)
            }
            kind => panic!("unexpected request {kind}"),
        };
        self.held.push(reply);
        self.most_outstanding = self.most_outstanding.max(self.held.len());
    }
}
#[derive(Clone)]
struct Fake(Rc<RefCell<Server>>);
impl Write for Fake {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut server = self.0.borrow_mut();
        server.incoming.extend_from_slice(buf);
        while server.incoming.len() >= 4 {
            let n = u32::from_be_bytes(server.incoming[..4].try_into().unwrap()) as usize;
            if server.incoming.len() < 4 + n {
                break;
            }
            let packet: Vec<u8> = server.incoming.drain(..4 + n).skip(4).collect();
            server.handle(&packet);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Read for Fake {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut server = self.0.borrow_mut();
        if server.released.is_empty() {
            let mut held = std::mem::take(&mut server.held);
            if server.reverse {
                held.reverse();
            }
            server.released.extend(held.into_iter().flatten());
        }
        let n = buf.len().min(server.released.len());
        for (byte, value) in buf.iter_mut().zip(server.released.drain(..n)) {
            *byte = value;
        }
        Ok(n)
    }
}
fn serve(server: Server) -> (Client<Fake, Fake>, Rc<RefCell<Server>>) {
    let fake = Fake(Rc::new(RefCell::new(server)));
    let state = fake.0.clone();
    (
        Client::connect(fake.clone(), fake, deadline()).unwrap(),
        state,
    )
}
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|n| (n * 7 + n / 251) as u8).collect()
}

#[test]
fn pipelined_upload_keeps_window_full_and_accepts_out_of_order_statuses() {
    let path = temp();
    let content = pattern(40 * CHUNK + 123);
    fs::write(&path, &content).unwrap();
    let changed = AtomicBool::new(false);
    let (mut upload, server) = serve(Server {
        reverse: true,
        ..Server::default()
    });
    assert_eq!(
        upload
            .upload(&path, "/file", false, &changed, false)
            .unwrap(),
        content.len() as u64
    );
    let server = server.borrow();
    assert_eq!(server.file, content);
    assert_eq!(server.most_outstanding, WINDOW);
    let writes: Vec<u64> = server
        .log
        .iter()
        .filter(|(kind, _)| *kind == 6)
        .map(|(_, offset)| *offset)
        .collect();
    assert_eq!(writes.len(), 41);
    assert!(writes
        .iter()
        .enumerate()
        .all(|(i, offset)| *offset == (i * CHUNK) as u64));
    assert_eq!(server.log.last().unwrap().0, 4); // CLOSE after every status.
    assert!(changed.load(Ordering::SeqCst));
    fs::remove_file(path).unwrap();
}

#[test]
fn pipelined_download_writes_sequentially_from_out_of_order_replies() {
    for (sized, reverse) in [(true, true), (false, true), (true, false), (false, false)] {
        let path = temp();
        let content = pattern(40 * CHUNK + 123);
        let changed = AtomicBool::new(false);
        let (mut download, server) = serve(Server {
            file: content.clone(),
            sized,
            reverse,
            ..Server::default()
        });
        assert_eq!(
            download.download(&path, "/file", false, &changed).unwrap(),
            content.len() as u64
        );
        assert_eq!(fs::read(&path).unwrap(), content);
        let server = server.borrow();
        assert_eq!(server.most_outstanding, WINDOW);
        let reads = server.log.iter().filter(|(kind, _)| *kind == 5).count();
        if sized {
            // One EOF probe after the reported size.
            assert_eq!(reads, 42);
        } else {
            // Unsized files drain the EOF replies of the full window.
            assert!((42..42 + WINDOW).contains(&reads), "{reads}");
        }
        assert_eq!(server.log.last().unwrap().0, 4);
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn short_reads_rerequest_the_remainder_and_keep_pipelining() {
    // Reads capped at or above MIN_READ shrink later requests so they
    // return in full and the window fills; tinier caps stay correct.
    for (sized, max_read, len, outstanding) in [
        (true, 10_000, 40 * CHUNK + 77, WINDOW),
        (false, 10_000, 40 * CHUNK + 77, WINDOW),
        (true, 100, 3 * CHUNK + 77, 2),
        (false, 1, CHUNK + 77, 2),
    ] {
        let path = temp();
        let content = pattern(len);
        let changed = AtomicBool::new(false);
        let (mut download, server) = serve(Server {
            file: content.clone(),
            sized,
            max_read: Some(max_read),
            reverse: true,
            ..Server::default()
        });
        assert_eq!(
            download.download(&path, "/file", false, &changed).unwrap(),
            content.len() as u64
        );
        assert_eq!(fs::read(&path).unwrap(), content);
        let most = server.borrow().most_outstanding;
        assert!(most >= outstanding, "{max_read}: {most}");
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn error_status_inside_the_window_stops_the_file_without_close() {
    let failure = (5 * CHUNK) as u64;
    let path = temp();
    let content = pattern(40 * CHUNK);
    fs::write(&path, &content).unwrap();
    let changed = AtomicBool::new(false);
    let (mut upload, server) = serve(Server {
        reverse: true,
        fail_at: Some(failure),
        ..Server::default()
    });
    let error = upload
        .upload(&path, "/file", false, &changed, false)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Remote, "{error:?}");
    assert!(changed.load(Ordering::SeqCst));
    let log = server.borrow().log.clone();
    assert!(!log.iter().any(|(kind, _)| *kind == 4));
    // Each success before the failure refilled the window; the rest of
    // the file was never sent.
    let writes = log.iter().filter(|(kind, _)| *kind == 6).count();
    assert!((WINDOW..40).contains(&writes), "{writes}");
    fs::remove_file(&path).unwrap();

    for reverse in [true, false] {
        let changed = AtomicBool::new(false);
        let (mut download, server) = serve(Server {
            file: content.clone(),
            sized: true,
            reverse,
            fail_at: Some(failure),
            ..Server::default()
        });
        let error = download
            .download(&path, "/file", false, &changed)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Remote, "{error:?}");
        assert!(!changed.load(Ordering::SeqCst));
        assert!(!path.exists());
        assert!(!server.borrow().log.iter().any(|(kind, _)| *kind == 4));
    }
}

#[test]
fn unknown_reply_ids_and_oversized_reads_fail_pipelined_transfers() {
    let path = temp();
    let changed = AtomicBool::new(false);
    let mut data = Vec::new();
    string(&mut data, b"abc");
    // READ 3 is the only outstanding request; a reply for ID 4 is invalid.
    let mut download = client(vec![handle(1), sized(2, 3), frame(103, 4, &data)]);
    assert_eq!(
        download
            .download(&path, "/file", false, &changed)
            .unwrap_err()
            .code,
        ErrorCode::Transport
    );
    // A READ reply longer than requested is rejected.
    let mut long = Vec::new();
    string(&mut long, &vec![0; CHUNK + 1]);
    let mut oversized = client(vec![handle(1), sized(2, 3), frame(103, 3, &long)]);
    assert_eq!(
        oversized
            .download(&path, "/file", true, &changed)
            .unwrap_err()
            .code,
        ErrorCode::Transport
    );
    fs::write(&path, b"abc").unwrap();
    let mut upload = client(vec![status(1, 2), handle(2), sized(3, 0), status(5, 0)]);
    assert_eq!(
        upload
            .upload(&path, "/file", false, &changed, false)
            .unwrap_err()
            .code,
        ErrorCode::Transport
    );
    fs::remove_file(path).unwrap();
}

#[test]
fn transfer_cli_selects_multiple_sources_and_preserves_single_file_syntax() {
    for (args, count, recursive) in [
        (vec!["upload", "debug", "a.bin", "/dest"], 1, false),
        (
            vec!["upload", "debug", "a.bin", "b.bin", "/dest/"],
            2,
            false,
        ),
        (
            vec!["upload", "debug", "a", "b.bin", "/dest/", "-r"],
            2,
            true,
        ),
        (
            vec!["download", "debug", "/a", "/b", "dest", "--recursive"],
            2,
            true,
        ),
        (vec!["download", "debug", "/tree/", "dest", "-r"], 1, true),
    ] {
        let cli = Cli::try_parse_from(std::iter::once("shell").chain(args)).unwrap();
        validate_action(&cli.command).unwrap();
        match cli.command {
            Action::Upload {
                local,
                remote,
                recursive: r,
                ..
            } => {
                assert_eq!(local.len(), count);
                assert!(remote.starts_with("/dest"));
                assert_eq!(r, recursive);
            }
            Action::Download {
                remote,
                local,
                recursive: r,
                ..
            } => {
                assert_eq!(remote.len(), count);
                assert_eq!(local, PathBuf::from("dest"));
                assert_eq!(r, recursive);
            }
            _ => unreachable!(),
        }
    }
    for args in [
        vec!["upload", "debug", "a"],
        vec!["download", "debug", "/a"],
    ] {
        assert!(Cli::try_parse_from(std::iter::once("shell").chain(args)).is_err());
    }
}

#[test]
fn recursive_upload_preserves_tree_and_empty_directories_with_sequential_files() {
    let root = temp();
    fs::create_dir(&root).unwrap();
    fs::create_dir(root.join("empty")).unwrap();
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(root.join("nested/a.bin"), b"abc").unwrap();
    fs::write(root.join("z.bin"), b"12345").unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    assert_eq!(
        upload_tree(&mut Vec::new(), &root, "/tree", false, 0, deadline)
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    let mut plan = Vec::new();
    upload_tree(&mut plan, &root, "/tree", true, 0, deadline).unwrap();
    assert_eq!(
        plan.iter().map(|e| e.remote.as_str()).collect::<Vec<_>>(),
        [
            "/tree",
            "/tree/empty",
            "/tree/nested",
            "/tree/nested/a.bin",
            "/tree/z.bin"
        ]
    );
    let mut frames = Vec::new();
    let mut id = 1;
    for entry in &plan {
        frames.push(status(id, 2));
        id += 1;
        if entry.directory {
            frames.push(status(id, 0));
            id += 1;
        } else {
            frames.extend([
                handle(id),
                attrs(id + 1, 0o100600),
                status(id + 2, 0),
                status(id + 3, 0),
            ]);
            id += 4;
        }
    }
    let changed = AtomicBool::new(false);
    let mut upload = client(frames);
    assert_eq!(
        upload
            .copy_plan(plan, Direction::Upload { atomic: false }, false, &changed)
            .unwrap(),
        (8, 2, 3)
    );
    // Every file is closed before the next OPEN; no file transfers overlap.
    let mut sent = Decoder(&upload.input);
    let mut open = false;
    while !sent.0.is_empty() {
        let n = sent.number().unwrap() as usize;
        let packet = sent.take(n).unwrap();
        match packet[0] {
            3 => {
                assert!(!open);
                open = true;
            }
            4 => {
                assert!(open);
                open = false;
            }
            _ => {}
        }
    }
    assert!(!open);
    assert!(changed.load(Ordering::SeqCst));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recursive_download_reads_paginated_names_and_copies_nested_files() {
    let root = temp();
    let mut download = client(vec![
        attrs(1, 0o040700),
        handle(2),
        names(3, &[".", "..", "nested", "empty"]),
        names(4, &["z.bin"]),
        status(5, 1),
        status(6, 0),
        attrs(7, 0o040700),
        handle(8),
        status(9, 1),
        status(10, 0),
        attrs(11, 0o040700),
        handle(12),
        names(13, &["a.bin"]),
        status(14, 1),
        status(15, 0),
        attrs(16, 0o100600),
        attrs(17, 0o100600),
        handle(18),
        sized(19, 3),
        {
            let mut p = Vec::new();
            string(&mut p, b"abc");
            frame(103, 20, &p)
        },
        status(21, 1),
        status(22, 0),
        handle(23),
        sized(24, 5),
        {
            let mut p = Vec::new();
            string(&mut p, b"12345");
            frame(103, 25, &p)
        },
        status(26, 1),
        status(27, 0),
    ]);
    let mut plan = Vec::new();
    download
        .download_tree(&mut plan, &root, "/tree", 0)
        .unwrap();
    assert!(!root.exists()); // Discovery completes before any destination mutation.
    unique_destinations(&plan, false).unwrap();
    let changed = AtomicBool::new(false);
    assert_eq!(
        download
            .copy_plan(plan, Direction::Download, false, &changed)
            .unwrap(),
        (8, 2, 3)
    );
    assert!(root.join("empty").is_dir());
    assert_eq!(fs::read(root.join("nested/a.bin")).unwrap(), b"abc");
    assert_eq!(fs::read(root.join("z.bin")).unwrap(), b"12345");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recursive_download_rejects_unsafe_names_symlinks_and_duplicate_targets() {
    for name in ["../escape", "/absolute", "a/b", "a\\b", "bad\nname"] {
        let root = temp();
        let mut download = client(vec![attrs(1, 0o040700), handle(2), names(3, &[name])]);
        assert_eq!(
            download
                .download_tree(&mut Vec::new(), &root, "/tree", 0)
                .unwrap_err()
                .code,
            ErrorCode::Validation
        );
        assert!(!root.exists());
    }
    let root = temp();
    let mut symlink = client(vec![attrs(1, 0o120777)]);
    assert_eq!(
        symlink
            .download_tree(&mut Vec::new(), &root, "/link", 0)
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    let mut duplicate = client(vec![
        attrs(1, 0o040700),
        handle(2),
        names(3, &["a", "a"]),
        status(4, 1),
        status(5, 0),
        attrs(6, 0o100600),
        attrs(7, 0o100600),
    ]);
    let mut plan = Vec::new();
    duplicate
        .download_tree(&mut plan, &root, "/tree", 0)
        .unwrap();
    assert_eq!(
        unique_destinations(&plan, false).unwrap_err().code,
        ErrorCode::Validation
    );
    assert!(!root.exists());
    #[cfg(windows)]
    for name in ["NUL.txt", "COM1", "LPT¹", "file:stream", "name.", "name "] {
        assert!(component(name).is_err(), "{name}");
    }
}

#[test]
fn batch_stops_on_conflict_and_reports_completed_files() {
    let root = temp();
    fs::create_dir(&root).unwrap();
    let paths = [root.join("a"), root.join("b"), root.join("c")];
    for path in &paths {
        fs::write(path, b"abc").unwrap();
    }
    let plan = paths
        .iter()
        .map(|p| Entry {
            local: p.clone(),
            remote: format!("/{}", p.file_name().unwrap().to_str().unwrap()),
            directory: false,
        })
        .collect();
    let mut upload = client(vec![
        status(1, 2),
        handle(2),
        attrs(3, 0o100600),
        status(4, 0),
        status(5, 0),
        attrs(6, 0o100600),
    ]);
    let changed = AtomicBool::new(false);
    let error = upload
        .copy_plan(plan, Direction::Upload { atomic: false }, false, &changed)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert!(error.message.contains("completed 1 files, 3 bytes"));
    assert!(changed.load(Ordering::SeqCst));
    assert_eq!(upload.id, 6); // The third source was never attempted.
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn destination_directories_never_replace_files_or_symlinks() {
    let path = temp();
    fs::write(&path, b"keep").unwrap();
    let changed = AtomicBool::new(false);
    assert_eq!(
        local_directory(&path, &changed).unwrap_err().code,
        ErrorCode::Validation
    );
    for mode in [0o100600, 0o120777] {
        assert_eq!(
            client(vec![attrs(1, mode)])
                .directory("/dest", &changed)
                .unwrap_err()
                .code,
            ErrorCode::Validation
        );
    }
    assert!(!changed.load(Ordering::SeqCst));
    assert_eq!(fs::read(&path).unwrap(), b"keep");
    fs::remove_file(path).unwrap();
}

#[test]
fn deadline_also_bounds_local_discovery_and_empty_directory_downloads() {
    let root = temp();
    let deadline = Instant::now();
    assert_eq!(
        upload_tree(&mut Vec::new(), &root, "/tree", true, 0, deadline)
            .unwrap_err()
            .code,
        ErrorCode::Timeout
    );
    let plan = vec![Entry {
        local: root.clone(),
        remote: "/tree".into(),
        directory: true,
    }];
    let changed = AtomicBool::new(false);
    let mut download = client(vec![]);
    download.deadline = deadline;
    assert_eq!(
        download
            .copy_plan(plan, Direction::Download, false, &changed)
            .unwrap_err()
            .code,
        ErrorCode::Timeout
    );
    assert!(!root.exists());
    assert!(!changed.load(Ordering::SeqCst));
}

#[test]
fn binary_download_overwrites_only_when_requested_and_truncates_old_tail() {
    let path = temp();
    fs::write(&path, vec![42; CHUNK * 2]).unwrap();
    let content = b"\0\xff\r\n\x1b binary";
    let mut data = Vec::new();
    string(&mut data, content);
    let changed = AtomicBool::new(false);
    let mut refused = client(vec![handle(1), attrs(2, 0o100600)]);
    assert_eq!(
        refused
            .download(&path, "/file", false, &changed)
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert!(!changed.load(Ordering::SeqCst));
    assert_eq!(fs::metadata(&path).unwrap().len(), (CHUNK * 2) as u64);
    let mut download = client(vec![
        handle(1),
        sized(2, content.len() as u64),
        frame(103, 3, &data),
        status(4, 1),
        status(5, 0),
    ]);
    assert_eq!(
        download.download(&path, "/file", true, &changed).unwrap(),
        content.len() as u64
    );
    assert_eq!(fs::read(&path).unwrap(), content);
    fs::remove_file(path).unwrap();
}

#[test]
fn upload_uses_exclusive_creation_and_literal_paths_and_handles_multiple_chunks() {
    let path = temp();
    let content: Vec<u8> = (0..CHUNK + 13).map(|n| n as u8).collect();
    fs::write(&path, &content).unwrap();
    let remote = "/tmp/a b'\";$[]雪";
    let changed = AtomicBool::new(false);
    let mut upload = client(vec![
        status(1, 2),
        handle(2),
        attrs(3, 0o100600),
        status(4, 0),
        status(5, 0),
        status(6, 0),
    ]);
    assert_eq!(
        upload
            .upload(&path, remote, false, &changed, false)
            .unwrap(),
        content.len() as u64
    );
    // Decode the actual OPEN request to verify race-safe no-clobber flags.
    let mut sent = Decoder(&upload.input);
    for _ in 0..2 {
        let n = sent.number().unwrap() as usize;
        sent.take(n).unwrap();
    }
    let n = sent.number().unwrap() as usize;
    let mut open = Decoder(sent.take(n).unwrap());
    assert_eq!(open.take(1).unwrap(), &[3]);
    assert_eq!(open.number().unwrap(), 2);
    assert_eq!(open.string().unwrap(), remote.as_bytes());
    assert_eq!(open.number().unwrap(), WRITE | CREATE | EXCLUSIVE);
    assert!(changed.load(Ordering::SeqCst));
    fs::remove_file(path).unwrap();
}

#[test]
fn existing_remote_file_is_preserved_and_failed_close_is_reported() {
    let path = temp();
    fs::write(&path, b"").unwrap();
    let changed = AtomicBool::new(false);
    let mut existing = client(vec![attrs(1, 0o100600)]);
    assert_eq!(
        existing
            .upload(&path, "/file", false, &changed, false)
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert!(!changed.load(Ordering::SeqCst));
    let mut failed = client(vec![
        status(1, 2),
        handle(2),
        attrs(3, 0o100600),
        status(4, 4),
    ]);
    assert_eq!(
        failed
            .upload(&path, "/file", false, &changed, false)
            .unwrap_err()
            .code,
        ErrorCode::Remote
    );
    assert!(changed.load(Ordering::SeqCst));
    fs::remove_file(path).unwrap();
}

#[test]
fn nonregular_remote_sources_do_not_create_local_files() {
    let path = temp();
    let changed = AtomicBool::new(false);
    let mut download = client(vec![handle(1), attrs(2, 0o040755)]);
    assert_eq!(
        download
            .download(&path, "/directory", false, &changed)
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    assert!(!path.exists());
}

#[test]
fn corrupt_and_oversized_packets_fail_without_panicking() {
    for bytes in [
        vec![0, 0, 0, 0],
        u32::MAX.to_be_bytes().to_vec(),
        frame(2, 4, b""),
        vec![0, 0, 0, 5, 2, 0],
    ] {
        assert!(Client::connect(Vec::new(), Cursor::new(bytes), deadline()).is_err());
    }
    let mut mismatched = client(vec![handle(99)]);
    assert_eq!(
        mismatched.open("/file", READ).unwrap_err().code,
        ErrorCode::Transport
    );
    let path = temp();
    let changed = AtomicBool::new(false);
    let mut empty = client(vec![
        handle(1),
        attrs(2, 0o100600),
        frame(103, 3, &[0, 0, 0, 0]),
    ]);
    assert_eq!(
        empty
            .download(&path, "/file", false, &changed)
            .unwrap_err()
            .code,
        ErrorCode::Transport
    );
    assert!(!path.exists());
}

#[test]
fn incomplete_download_never_replaces_the_destination_or_leaks_staging_files() {
    let dir = temp();
    fs::create_dir(&dir).unwrap();
    let path = dir.join("report");
    fs::write(&path, b"old content").unwrap();
    let mut data = Vec::new();
    string(&mut data, b"new");
    for (size, responses, diagnostic) in [
        (1024, vec![status(3, 1)], "premature EOF"),
        (
            1024,
            vec![frame(103, 3, &data), status(4, 1)],
            "premature EOF",
        ),
        (2, vec![frame(103, 3, &data)], "grew"),
        (
            3,
            vec![frame(103, 3, &data), status(4, 1), status(5, 4)],
            "close",
        ),
    ] {
        let changed = AtomicBool::new(false);
        let mut frames = vec![handle(1), sized(2, size)];
        frames.extend(responses);
        let err = client(frames)
            .download(&path, "/report", true, &changed)
            .unwrap_err();
        assert!(err.message.contains(diagnostic), "{err:?}");
        assert_eq!(fs::read(&path).unwrap(), b"old content");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert!(!changed.load(Ordering::SeqCst));
    }
    fs::remove_dir_all(dir).unwrap();
}

fn sent_packets(mut input: &[u8]) -> Vec<&[u8]> {
    let mut packets = Vec::new();
    while !input.is_empty() {
        let length = u32::from_be_bytes(input[..4].try_into().unwrap()) as usize;
        packets.push(&input[4..4 + length]);
        input = &input[4 + length..];
    }
    packets
}

#[test]
fn atomic_upload_renames_only_after_close_and_negotiates_replacement() {
    let path = temp();
    fs::write(&path, b"complete").unwrap();
    for overwrite in [false, true] {
        let changed = AtomicBool::new(false);
        let mut extensions = Vec::new();
        if overwrite {
            string(&mut extensions, POSIX_RENAME);
            string(&mut extensions, b"1");
        }
        let replies = [
            frame(2, 3, &extensions),
            if overwrite {
                attrs(1, 0o100755)
            } else {
                status(1, 2)
            },
            handle(2),
            attrs(3, 0o100600),
            status(4, 0),
            status(5, 0),
            status(6, 0),
            status(7, 0),
        ]
        .concat();
        let mut upload = Client::connect(Vec::new(), Cursor::new(replies), deadline()).unwrap();
        assert_eq!(
            upload
                .upload(&path, "/tree/result", overwrite, &changed, true)
                .unwrap(),
            8
        );
        let packets = sent_packets(&upload.input);
        let kinds = packets.iter().map(|packet| packet[0]).collect::<Vec<_>>();
        if overwrite {
            assert_eq!(kinds, [1, 7, 3, 8, 6, 10, 4, 200]);
            // The replacement keeps the destination's 0755 access bits.
            let mut setstat = Decoder(&packets[5][5..]);
            assert_eq!(setstat.string().unwrap(), b"handle");
            assert_eq!(setstat.number().unwrap(), 4);
            assert_eq!(setstat.number().unwrap(), 0o755);
        } else {
            assert_eq!(kinds, [1, 7, 3, 8, 6, 4, 18]);
        }
        let mut open = Decoder(&packets[2][5..]);
        let staging = open.string().unwrap();
        assert!(staging.starts_with(b"/tree/.shell-cli-") && staging.ends_with(b".part"));
        assert_eq!(open.number().unwrap(), WRITE | CREATE | EXCLUSIVE);
        let mut rename = Decoder(packets.last().unwrap().get(5..).unwrap());
        if overwrite {
            assert_eq!(rename.string().unwrap(), POSIX_RENAME);
        }
        assert_eq!(rename.string().unwrap(), staging);
        assert_eq!(rename.string().unwrap(), b"/tree/result");
        assert!(changed.load(Ordering::SeqCst));
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn atomic_upload_removes_only_its_staging_path_on_failure() {
    let path = temp();
    fs::write(&path, b"new").unwrap();
    for failure in 4..=6 {
        let mut frames = vec![status(1, 2), handle(2), attrs(3, 0o100600)];
        frames.extend((4..failure).map(|id| status(id, 0)));
        frames.extend([status(failure, 4), status(failure + 1, 0)]);
        let mut upload = client(frames);
        let changed = AtomicBool::new(false);
        let err = upload
            .upload(&path, "/result", false, &changed, true)
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Remote);
        let packets = sent_packets(&upload.input);
        let staging = Decoder(&packets[2][5..]).string().unwrap();
        assert_ne!(staging, b"/result");
        let remove = packets.last().unwrap();
        assert_eq!(remove[0], 13);
        assert_eq!(Decoder(&remove[5..]).string().unwrap(), staging);
        assert_eq!(packets.iter().any(|packet| packet[0] == 18), failure == 6);
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn atomic_overwrite_without_extension_fails_before_any_destination_change() {
    let changed = AtomicBool::new(false);
    let mut upload = client(vec![]);
    let plan = vec![Entry {
        local: temp(),
        remote: "/tree".into(),
        directory: true,
    }];
    let error = upload
        .copy_plan(plan, Direction::Upload { atomic: true }, true, &changed)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Remote);
    assert!(error.message.contains("posix-rename"));
    assert_eq!(upload.id, 0);
    assert!(!changed.load(Ordering::SeqCst));
}

#[test]
fn blocking_local_discovery_respects_the_remaining_budget() {
    let (release, blocked) = mpsc::channel::<()>();
    let error = bounded(Instant::now() + Duration::from_millis(50), move || {
        let _ = blocked.recv_timeout(Duration::from_secs(5));
        Ok(())
    })
    .unwrap_err();
    drop(release);
    assert_eq!(error.code, ErrorCode::Timeout);
    assert!(!error.unknown);
}

#[test]
fn expired_transfer_budget_never_starts_ssh_or_refreshes_timeout() {
    let cli =
        Cli::try_parse_from(["shell", "upload", "session", "input", "/file", "--atomic"]).unwrap();
    assert!(matches!(cli.command, Action::Upload { atomic: true, .. }));
    let mut reply = Reply::new(ActionKind::Upload, "host", Some("session"));
    let error = execute(
        &temp(),
        &config::Connection::default(),
        &cli,
        &mut reply,
        Instant::now(),
    )
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout);
    assert!(!error.unknown);
}

#[test]
fn transport_deadline_kills_ssh_and_reports_ambiguous_creation_and_diagnostics() {
    let dir = temp();
    fs::create_dir(&dir).unwrap();
    let source = dir.join("mock.rs");
    let exe = dir.join(format!("mock{}", std::env::consts::EXE_SUFFIX));
    fs::write(
        &source,
        include_str!("../../tests/fixtures/sftp_transport.rs"),
    )
    .unwrap();
    assert!(Command::new("rustc")
        .args(["--edition", "2021"])
        .arg(&source)
        .arg("-o")
        .arg(&exe)
        .status()
        .unwrap()
        .success());
    let local_path = dir.join("source.bin");
    fs::write(&local_path, b"payload").unwrap();
    let connection: config::Connection =
        serde_json::from_str(r#"{"local_forward":["8080:host:80"]}"#).unwrap();
    for (host, code, ambiguous) in [
        ("before", ErrorCode::Timeout, false),
        ("after-open", ErrorCode::Timeout, true),
        ("denied", ErrorCode::Transport, false),
    ] {
        let cli = Cli::try_parse_from([
            "shell-cli",
            "--timeout",
            "1",
            "upload",
            "debug",
            local_path.to_str().unwrap(),
            "/tmp/file",
        ])
        .unwrap();
        let mut reply = Reply::new(ActionKind::Upload, host, Some("debug"));
        let started = Instant::now();
        let error = execute(
            &exe,
            &connection,
            &cli,
            &mut reply,
            started + Duration::from_secs(cli.timeout),
        )
        .unwrap_err();
        assert_eq!(error.code, code, "{error:?}");
        assert_eq!(error.unknown, ambiguous);
        assert!(reply.transfer.is_none());
        assert!(started.elapsed() < Duration::from_secs(4));
        if host == "denied" {
            assert!(error.message.contains("Permission denied (publickey)."));
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
