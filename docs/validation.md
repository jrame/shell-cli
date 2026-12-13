# Validation

This document describes how shell-cli is validated beyond the automated test
suite, what has been validated against real SSH servers, and what remains
unvalidated. The examples use the placeholder destination `user@test-host`;
replace it with a disposable test account you control.

## Automated checks

```text
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI runs these on `ubuntu-latest` and `windows-latest`. The integration tests
drive the real `shell` binary and session owner against fixture SSH
executables (`tests/fixtures/`) in isolated state directories, so they need no
network access. Two tests are ignored by default:

- `live_shell_commands_return_deltas` needs `SHELL_CLI_TEST_HOST` set to a
  host with working key-based SSH access.
- `posix_shell_quote_roundtrip` needs a POSIX `sh`.

Run them with `cargo test -- --ignored`. Windows ACL tests need permission to change temporary directory security descriptors. Run outside restrictive sandboxes when that is denied.

## Manual procedure

### Prerequisites

- A disposable account on an SSH server (for example a local WSL or Linux
  VM) with key or agent authentication and an already-trusted host key.
- On the server: a POSIX shell, `stty`, `vi` and standard Unix tools, and the
  SFTP subsystem for transfer tests. `atomic_transfers.ps1` also needs GNU
  coreutils (`stat -c`, `truncate`, `sha256sum`) and an OpenSSH SFTP server
  advertising `posix-rename@openssh.com`.
- On Windows: the system OpenSSH client
  (`C:\Windows\System32\OpenSSH\ssh.exe`, the scripts' default `-SshClient`).
- A built binary: `cargo build` (`target\debug\shell.exe`) or
  `cargo build --release` (`target\release\shell.exe`). Pass `-CliPath`
  explicitly when testing a specific build.
- Never point the scripts at a session you use for real work. Each script
  creates uniquely named sessions and closes them in `finally`. Setting
  `SHELL_CLI_STATE_DIR` to a temporary directory keeps test records separate;
  `sync_wait.ps1`, `transfers.ps1`, `ipc_delay.ps1`, `run_wait.ps1` and
  `atomic_transfers.ps1` do this themselves.
- If the server runs under WSL, keep the distribution running for the whole
  procedure (for example with `wsl.exe -e sleep 3600` in another terminal):
  an idle distribution stops, and with it the SSH server.

### Scripts

```powershell
$env:SHELL_CLI_STATE_DIR = Join-Path $env:TEMP 'shell-cli-validation'
.\tests\ssh_smoke.ps1 -SshHost user@test-host -CliPath .\target\release\shell.exe
.\tests\ssh_smoke.ps1 -SshHost user@test-host -CliPath .\target\release\shell.exe -Headed
.\tests\sync_wait.ps1 -SshHost user@test-host -CliPath .\target\release\shell.exe
.\tests\transfers.ps1 -SshHost user@test-host -CliPath .\target\release\shell.exe
.\tests\ipc_delay.ps1 -SshHost user@test-host -CliPath .\target\release\shell.exe
.\tests\run_wait.ps1 -SshHost user@test-host -CliPath .\target\release\shell.exe
.\tests\atomic_transfers.ps1 -SshHost user@test-host -CliPath .\target\release\shell.exe
```

| Script | Checks |
| --- | --- |
| `ssh_smoke.ps1` | `doctor`; failed startup with a missing SSH client; duplicate names on the same and on another host (`conflict`); async `send`/`keys`; synchronous quiet snapshots; resize with and without `--async`; full and delta reads with wrap metadata; `list`; persistent environment and directory; real terminal size via `stty size`; Ctrl-C; editing and saving with `vi`; SSH exit detection (`pane_dead`) and input rejection after disconnect; `close` |
| `ssh_smoke.ps1 -Headed` | Additionally: `open --headed` and `show` launch a display, viewer input reaches the shell, a display stays attached while `vi` runs and after returning to the shell, and terminating displays leaves SSH running |
| `sync_wait.ps1` | Quiet full and delta snapshots; timeout snapshots for silent and continuous output; viewer refresh and async Ctrl-C served while another CLI process waits; the shell survives the timeout |
| `transfers.ps1` | Opens a session from a temporary profile (with `-Port`, optional `-Identity` and an active local tunnel), then deletes the profile and changes directory so transfers must use the saved settings. Uploads and downloads multi-block binary and empty files with literal Unicode and shell metacharacters in names, recursive trees with empty directories, multiple sources, source collisions, symlink rejection, overwrite refusal and replacement, and checks transfer reports, all while `vi` runs in the terminal, which keeps working afterwards |
| `ipc_delay.ps1` | A local request whose bytes arrive 200 ms after connecting is still served (regression test for accepted sockets inheriting nonblocking mode on Windows) |
| `run_wait.ps1` | `run`: completion, exit status, persistent directory and environment, multiline input with quotes, history characters, backslashes, Unicode, a heredoc and CRLF from a PowerShell pipe, a syntax error, a 6,000-character line, output beyond 1 MiB (truncated, marker kept), a background job, a prompt waiting for input (ambiguous timeout), `vi` (timeout, then usable), a concurrent run (`conflict`), Ctrl-C from another process (timeout), and an exiting shell (`closed`). `wait`: visible text, a regex after continuous output, an expensive Unicode regex on a 500 × 200 screen during continuous output while `status` stays responsive, and `--change` after a resize. Independent `read --since` readers and `read --tail` over scrollback. `cleanup` with a live record, a pending wait, a concurrent `open`, and a record whose owner was killed |
| `atomic_transfers.ps1` | Atomic upload of new and empty files (mode 0600, no staging residue); refusal of an existing destination; in-place `--overwrite` (same inode and mode, hard link updated); `--atomic --overwrite` through `posix-rename` (new inode, access bits kept, other hard link keeps the old content); a reader polling the destination never sees a partial 64 MiB replacement; empty downloads; a remote file truncated during download (premature EOF, nothing published); download timeout (no destination or local staging file); atomic upload timeout (destination unchanged, remaining staging file named in the error); direct upload timeout (partial destination reported) |

The automated `-Headed` run sends input through the viewer IPC path and
terminates display processes; check physical keyboard input and the window
close button by hand. With a display attached, the display reapplies its
console size during an agent `resize`, so the script then expects the size
actually in effect rather than the requested one.

### Additional manual checks

- **Tunnels.** Open a session with a profile using an explicit port and a
  `local_forward`, read the remote SSH banner through the forwarded port, then
  check that the port closes after `close`.
- **`exec`.** Run a command that sleeps briefly, writes to both streams and
  exits with a nonzero code (for example 7); check separated `stdout` and
  `stderr`, `exit_code`, `completed`, and that a 300-column line is preserved.
- **PostgreSQL (disposable database only).** In `psql`, record
  `pg_backend_pid()`, run `BEGIN`, check that later calls reach the same
  backend, then `ROLLBACK` explicitly. Do not change server configuration.
- **Docker (test container only).** List and inspect a container, read its
  logs, and open a shell with `docker exec -it`.
- **`attach` (Unix client).** From a Unix terminal, open a session and run
  `shell attach NAME`: type a command, run `vi` and quit it, resize the local
  terminal, then detach with Ctrl-]. Attach again and send SIGTERM to the
  `attach` process from another terminal; check that the local terminal is
  usable (`stty -a` shows `icanon echo`) and that `shell status NAME` still
  reports a live shell. Repeat by closing the terminal window, and by
  dropping an SSH connection to the client machine while attached.

## Validation status

### Validated

- Windows OpenSSH client to a Linux SSH server: `ssh_smoke.ps1` (with and
  without `-Headed`), `sync_wait.ps1`, `transfers.ps1` and `ipc_delay.ps1`
  passed with debug and release builds.
- Profiles with an explicit port and a local tunnel (banner read through the
  tunnel; port closed after `close`).
- `exec` against a real server: separated streams, remote exit code 7, and
  long lines preserved.
- The Windows ACL diagnostic, reproduced by running `open` inside a sandbox
  that denies the permission change.
- The full automated suite on Windows and on Linux (locally under WSL, and in
  CI), including repeated runs of the concurrency-sensitive resize test.
  Restart recovery is covered by tests that release the owner lifetime lock
  while keeping the record on disk.
- With the changes listed under `[Unreleased]` in
  [CHANGELOG.md](../CHANGELOG.md), from a Windows 10 client with the system
  OpenSSH client to OpenSSH 9.6 on Ubuntu 24.04 under WSL, release build:
  `ssh_smoke.ps1` (with and without `-Headed`), `sync_wait.ps1`,
  `transfers.ps1`, `ipc_delay.ps1`, `run_wait.ps1` and `atomic_transfers.ps1`
  passed. During a continuous-output flood on a 500 × 200 screen, an
  expensive Unicode regex `wait` raised the owner's CPU use from about 13 %
  (flood only) to 34 %, against 73 % without scan throttling.
- `attach` on Linux (WSL) against the fixture transport, in a real
  pseudo-terminal: input, Ctrl-] detach, SIGTERM, SIGINT and SIGHUP restore
  canonical mode and leave the session running, and closing the terminal
  ends `attach` without closing the session (automated tests).
- Automated suites after these changes: 118 tests passed on Windows and 121
  on Linux under WSL, 2 ignored on each; `cargo fmt` and Clippy passed on
  both.

### Not yet validated

- PostgreSQL transactions across calls (no suitable test role was available).
- A real Docker container.
- A Unix client end to end against a real SSH server, including `attach`
  through a real SSH connection and a dropped SSH connection to the client
  machine (the Unix owner backend and `attach` are exercised only by the
  automated tests with fixture transports).
- `--atomic --overwrite` against a server without `posix-rename@openssh.com`
  (covered by unit tests: the command fails before any remote change).
- `run` and `wait` with shells other than bash (dash, zsh, BusyBox `sh`).
- Physical keyboard input and the close button of the Windows visible
  terminal.
- An actual PC reboot, and a crash of a real owner process.
- Other Windows and OpenSSH versions.
