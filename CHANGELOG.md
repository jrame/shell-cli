# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2026-12-31

### Fixed

- On Unix, the session owner runs in its own process session. Closing the terminal that ran `open`, or interrupting or killing the process group of the calling script, no longer ends the SSH session.
- `list` no longer fails when one session owner does not answer. That session stays listed with the reason (an `error` object on its `sessions` entry in JSON; a separate paragraph under the table in Markdown), and `list` exits 0.
- When `open --headed` starts the session but cannot launch its window, the error now says that the session is open and gives the `shell show` command to retry.
- On Windows, `exec`, `doctor`, `upload` and `download` no longer pass their own output handles to SSH. A process started by SSH that outlived a timeout could keep the output open and block a caller reading it to the end.

### Security

- Update `serde_json` to 1.0.158 for RUSTSEC-2026-0649, RUSTSEC-2026-0650 and RUSTSEC-2026-0659, and replace yanked `serde` and `pin-project-lite` versions.

### Changed

- `open` rejects session names that start with `-`, which other commands would read as options. A session already open under such a name can still be closed with `shell close -- NAME`.
- `open` prints `ok`, or `error: CODE: MESSAGE`, instead of an empty screen and metadata. `--detail` and `--format json` still return the full reply.
- The `transfer` report no longer repeats the command's arguments: `source`, `sources` and `destination` are removed, leaving `bytes`, `files` and `directories`.
- `upload` and `download` print only their totals line by default; the `transfer` object remains in `--format json` and `--detail`.

### Documentation

- Add a troubleshooting section for unknown host keys, including WSL and Windows OpenSSH configurations. Its `ssh-keyscan` procedure checks the fingerprint before the key is added to `known_hosts`.

## [0.3.0] - 2026-12-13

### Fixed

- Pin the session generation at name resolution, publish records atomically, isolate corrupt records, enforce a single transfer deadline, and restrict Windows session ACLs to the current account.
- `run` returns the displayed text without terminal control sequences (Windows ConPTY output included) and converts CRLF input to LF; `wait` throttles expensive regex scans; `attach` restores the terminal on termination signals; `upload --atomic --overwrite` keeps the destination's permission bits.

### Added

- `run` and `wait` commands for completion markers and screen conditions in persistent sessions, independent screen revisions and bounded tail reads, Unix `attach`, and `cleanup` for stopped or corrupt records.
- Per-file atomic uploads and staged downloads, with checks for reported file size and remote close.
- Linux x64 release asset (`shell-linux-x86_64`, statically linked with musl,
  usable under WSL) and its SHA-256 checksum, built by the release workflow
  alongside `shell.exe`. The workflow is renamed from "Windows release" to
  "Release".

## [0.2.0] - 2026-11-28

### Removed

- Legacy positional `COMMAND HOST SESSION ...` syntax for session commands.
  Use `COMMAND SESSION` and, when needed, `--host HOST`.
- Protocol fallbacks for owners started by older binaries, including the
  `wait_status: unsupported` value.
- Support for session records without an owner lifetime lock or saved
  transfer settings.

### Changed

- Session records are named by a fixed 64-bit FNV-1a hash of host and session
  name, so every build agrees on the path. Sessions opened by earlier versions
  are not found: close and reopen them.
- Detection of value-taking options (used to honour `--format` when argument
  parsing fails) is derived from the clap definition instead of a hand-kept
  list.
- The state directory is created, checked and protected once per process
  instead of on every call (on Windows, `icacls.exe` no longer runs for each
  command).
- A single SSH argument builder serves terminals, `exec`, `doctor` and SFTP,
  with the safety options (`BatchMode`, `StrictHostKeyChecking`,
  `ConnectTimeout`) always first. `doctor` reuses the `exec` runner and
  bounded output capture.
- Reply fields `action`, `delivery`, `wait_status` and error codes are typed
  enums; exit statuses are derived from error codes in one place.
- Source layout: command-line definitions moved to `src/cli.rs`, the reply
  shape and faults to `src/reply.rs`, and SSH command building and output
  capture to `src/ssh.rs`.
- SFTP transfers keep up to 16 requests of 32 KiB in flight per file instead
  of one, which speeds up high-latency links.
- The owner accepts local connections on a separate thread and reads each
  request and writes each reply on its own thread, so a slow or idle client no
  longer delays other requests.
- Visible terminals send the revision of the last screen they received; the
  owner omits an unchanged screen, so idle displays transfer and redraw
  nothing.
- README restructured as a reference; validation notes moved to
  `docs/validation.md`.

### Added

- `open` removes orphaned `.lock`/`.owner` sidecar files whose record no
  longer exists (only while unheld) and startup files abandoned for more than
  10 minutes. On Windows, sidecars are opened without delete sharing; on Unix,
  a lock taken on a sidecar that was concurrently unlinked is detected by
  inode and retried.
- CI workflow running `cargo fmt`, `cargo clippy -D warnings` and `cargo test`
  on `ubuntu-latest` and `windows-latest`.

### Fixed

- Concurrent commands on the same session no longer fail immediately with
  `conflict` ("another operation is active for this session") when another
  command briefly holds the record lock. Record and global open locks are now
  awaited for up to 2 seconds before reporting `conflict`; `open` and `close`
  keep their lifecycle exclusivity, and opening a name held by a running owner
  still returns `conflict`. This removes intermittent failures, notably in the
  resize integration test on Linux.

## [0.1.0]

Initial feature set.

### Added

- Persistent interactive SSH terminals owned by a hidden local session owner
  (ConPTY on Windows, PTY on Unix) with a VT parser, bounded history and
  authenticated loopback control: `open`, `list`, `status`, `read`, `send`,
  `keys`, `resize` and `close`.
- Session names unique across hosts on one client, host resolution from local
  records, and pinning of the session instance identifier in mutations.
- Synchronous `send`, `keys` and `resize` that wait for terminal output
  followed by a 200 ms quiet interval and return a snapshot, with `--async`
  for immediate acknowledgement and `wait_status` reporting. `resize` returns
  a full screen, or `wait_status: unchanged` for the current size.
- Delta and full screen snapshots (`--screen delta|full`), `screen_mode`,
  `row_wrapped`, and `read --history` up to 2,000 rows.
- Markdown output by default with `###screen` / `###metadata` sections,
  `--detail`, and `--format json`.
- `exec` for one-shot commands without a PTY, with separate `stdout` and
  `stderr` (1 MiB each), `exit_code` and `completed`; `doctor` to check SSH
  access.
- Connection profiles in JSON with discovery (`--config`, local and user
  files), `--profile`, identity, port, jump host, SSH config and TCP
  forwarding options; `profiles list` and `config show`.
- `upload` and `download` over a separate SFTP connection using the settings
  saved at `open`, with multiple sources, `--recursive`, `--overwrite` and a
  structured transfer report.
- Windows visible terminal (`open --headed`, `show`) attached to an existing
  owner, with Ctrl-] to detach.
- Automatic removal of records whose owner stopped, based on an OS lifetime
  lock held by each owner.
- Private state directory (mode `0700` on Unix, restricted ACL on Windows)
  with detailed diagnostics when the Windows ACL change is denied.
- Windows release workflow attaching `shell.exe` and its SHA-256 checksum.
