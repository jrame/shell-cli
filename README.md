# shell-cli

`shell-cli` provides the `shell` command (`shell.exe` on Windows): persistent
interactive SSH terminals for agents and scripts, plus one-shot SSH commands
and SFTP transfers.

A hidden local *session owner* keeps OpenSSH and its terminal open between CLI
calls, so the remote shell keeps its directory, environment and foreground
program. Output is Markdown by default and a single JSON object with
`--format json`. The remote host needs only an SSH server, a POSIX shell and
standard `stty`; nothing is installed remotely.

## Contents

- [Install](#install)
- [Quick start](#quick-start)
- [Sessions](#sessions)
- [Command runs and waits](#command-runs-and-waits)
- [Attach and cleanup](#attach-and-cleanup)
- [Input and screen output](#input-and-screen-output)
- [Output formats](#output-formats)
- [One-shot commands: `exec`](#one-shot-commands-exec)
- [Configuration and profiles](#configuration-and-profiles)
- [SSH tunnels](#ssh-tunnels)
- [File transfers](#file-transfers)
- [Visible terminal (Windows)](#visible-terminal-windows)
- [Local storage and security](#local-storage-and-security)
- [Exit codes and reply values](#exit-codes-and-reply-values)
- [Troubleshooting](#troubleshooting)
- [Validation and testing](#validation-and-testing)

## Install

Build from source with `cargo build --release`, or install the command with:

```text
cargo install --path .
shell --version
```

Prebuilt binaries are attached to GitHub releases by the
[release workflow](.github/workflows/release.yml), which tests and builds the
tag when a release (or pre-release) is published:

- Windows x64: `shell.exe` and `shell.exe.sha256`.
- Linux x64 (including WSL): `shell-linux-x86_64` and
  `shell-linux-x86_64.sha256`, a statically linked (musl) executable with no
  glibc requirement. Rename it to `shell` and make it executable
  (`chmod +x`).

Commit and push the workflow before creating the tag. To rebuild an existing
release, use **Actions → Release → Run workflow** with its tag (for example
`v0.1.0`); a rerun replaces assets with the same names.

### Requirements

- A real OpenSSH client. On Windows, pass
  `--ssh C:\Windows\System32\OpenSSH\ssh.exe` if `ssh` resolves to a wrapper.
- Windows 10 version 1809 or later (ConPTY), or a Unix system with PTY support.
- Key or agent authentication and a host key already verified through your
  trusted SSH setup. OpenSSH aliases, ports and jump hosts from
  `~/.ssh/config` work.
- Access to the remote tools you intend to use. Docker debugging uses the
  remote account's existing Docker permissions.
- Rust, only to build from source (`cargo build --release --offline` works
  with cached dependencies).

Every SSH connection uses `BatchMode=yes` (noninteractive authentication),
`StrictHostKeyChecking=yes` and `ConnectTimeout=10`. `doctor` checks that SSH
can run a simple command; `open` additionally checks that an interactive
terminal can be allocated.

## Quick start

Follow the [getting started guide](GETTING_STARTED.md) for a first session.
A typical sequence:

```text
shell doctor lab
shell open debug lab
shell send debug --text "cd /srv/app && ls -la" --enter
shell read debug
shell keys debug Ctrl-C
shell close debug
```

## Sessions

```text
shell open debug lab --width 120 --height 35
shell list
shell list lab
shell status debug
shell read debug --history 100
shell resize debug 140 40
shell close debug
```

### Opening and naming

- `open SESSION HOST` starts one background owner on this machine and one
  persistent SSH connection. A failed initial connection is cleaned up.
- Session names contain 1–64 ASCII letters, digits, `_` or `-`, do not start
  with `-`, and are unique across all hosts on this client. Opening a name
  held by a running owner returns `conflict` before starting SSH; close it first.
- Hosts are OpenSSH aliases or `user@host`. Use `--port` or an alias for a
  nondefault port, and an alias for IPv6 addresses.
- The terminal defaults to 120 columns × 40 rows. Override with `--width` and
  `--height` (20–500 columns, 5–200 rows), or use `resize` later. Programs can
  still truncate their own tabular output to the terminal width.

### Targeting a session

- After `open`, `show`, `status`, `read`, `send`, `keys`, `resize`, `upload`,
  `download` and `close` take the session name alone. The client resolves the
  host from its local session records and contacts the owner; it never starts
  another terminal connection.
- `--host HOST` names the host explicitly; it is required if records for the
  same name exist on several hosts.
- The client pins the session's internal instance identifier in every
  mutation, so a session replaced under the same name during a request rejects
  it.
- `list` shows all local sessions with their hosts and IDs; `list HOST`
  filters by host. With `--profile`, an omitted `list` host uses the profile's
  host.
- A session whose owner does not answer within `--timeout` stays in the list.
  A paragraph under the table gives the reason; in JSON, that entry of `sessions`
  has an `error` with `code` and `message`. `list` still exits 0.
- `doctor` and `exec` take a host or profile, not a session name.

### Lifetime

- Persistence holds between CLI calls while the owner and its SSH connection
  stay alive. A lost SSH connection or stopped owner cannot be restored; there
  is no automatic reconnection or replay. SSH keepalives
  (`ServerAliveInterval=15`, `ServerAliveCountMax=3`) detect an unresponsive
  connection.
- The owner is detached from the terminal and process group that ran `open`:
  closing that terminal, or pressing Ctrl-C in the calling script, does not end
  the session. On Linux, a service manager can still stop all of a user's
  processes at logout (`KillUserProcesses` in systemd-logind).
- An exited SSH process is reported as `pane_dead: true`; its final screen
  remains readable for up to five minutes or until `close`.
- `close` terminates SSH and removes the local session record.
- Sessions do not survive a PC restart. Each owner holds an OS lifetime lock,
  which is released even after a crash or reboot, independently of port reuse.
  Records whose owner has stopped are removed automatically by the next `open`
  of that name, by `list`, and by commands targeting the session, so the name
  can be reused. A running owner must be closed explicitly before its name can
  be reused.
- A running owner keeps executing the binary it was started with. After
  upgrading shell-cli, close sessions opened by the previous version and open
  them again; records and owners of other versions are not supported.

### Concurrent commands

- Each session record has a lock. Commands on the same session queue on it
  briefly: an ordinary command holds it only while loading and validating the
  record, then releases it before talking to the owner.
- `open` holds the record lock until the new owner is published, and `close`
  holds it until the owner has terminated SSH. A command that cannot take the
  lock within 2 seconds returns `conflict` ("another operation is active for
  this session").
- Concurrent `open` calls (for any host) are serialized by a global open lock
  with the same 2-second bound.
- The owner serializes input from all clients and viewers. This is not a
  command scheduler: use one controller per session.

### Resize

`resize SESSION WIDTH HEIGHT` applies the new dimensions, waits for terminal
output followed by 200 ms without further output, and returns a **full**
screen with `size`, `cursor` and `wait_status`.

- An unchanged size returns a full screen immediately with
  `wait_status: unchanged`, since no redraw is required.
- `--async` returns the applied `size` immediately with
  `delivery: acknowledged`, `wait_status: skipped` and no screen.
- A wait timeout returns exit 6 with the current full screen and its size; it
  does not undo the resize or close the session.
- The quiet interval is a heuristic, not proof that a remote application
  finished redrawing. An attached viewer reapplies its own dimensions.

## Input and screen output

```text
shell send debug --text "pwd; ls -la; ps aux" --enter
shell send debug --stdin --enter
shell send debug --async --text "sleep 30" --enter
shell keys debug Escape
shell read debug --screen full
shell read debug --history 200
```

### Sending text

- `send` takes exactly one of `--text`, `--stdin` or `--file PATH`, up to
  16 KiB of UTF-8. `--file` types a file's contents into the terminal; it is
  not a file upload.
- Text is written directly to the terminal. `--enter` appends Enter; embedded
  newlines can also submit commands. NUL and other control characters are
  rejected except tab, LF and CR; use `keys` for control keys.
- Command-line `--text` arguments can be visible in local process listings;
  `--stdin` keeps input out of the arguments.

### Command runs and waits

`run` submits a command to the current shell and waits for a unique completion marker. It preserves the session directory, environment, and shell state.

```text
shell run debug --text "cd /srv/app && cargo test"
shell run debug --stdin --timeout 120 --format json
```

The reply includes `output`, `completed`, `exit_code`, and `duration_ms`. A timeout, disconnected shell, unsupported interactive prompt, or missing marker leaves the result unknown. Inspect the session before retrying. `run` requires an idle POSIX shell prompt and may not work inside nested tools, password prompts, or full-screen programs. `--text` can appear in process listings, so use `--stdin` for sensitive input.

- CRLF line endings in the input (for example from a PowerShell pipe) are converted to LF before the shell reads them.
- `output` is the text the terminal displayed, capped at 1 MiB: carriage returns, backspaces and line erases are applied, other terminal control sequences such as colors are removed, and trailing spaces are trimmed. Shell notices such as background job numbers appear in it.
- On Windows the stream is re-rendered by the console host (ConPTY): tabs become spaces and lines longer than the terminal width are split. Use `exec` when exact bytes matter.
- Interrupting the command with Ctrl-C usually cancels its completion marker too; the pending `run` then reports a timeout. Commands started in the background (`cmd &`) do not delay completion.

Wait for matching text, a regular expression, or a screen revision change:

```text
shell wait debug --text "Build succeeded"
shell wait debug --regex "tests? passed"
shell wait debug --change --since 123456789
```

`wait` returns a screen on success or timeout. Regexes are bounded to 4 KiB and a 1 MiB compiled size limit. `--since` for a change wait uses `screen_revision` returned by `status` or `read`.

- Text and regex waits check the visible screen only, and match at once if the text is already shown: clear the screen or use a unique marker. Output that scrolls past between checks can be missed; use `run` to wait for a command to finish.
- The screen is checked after each change. An expensive regex on a large screen is checked less often (at most a fifth of the session's time), and once more at the deadline.

### Attach and cleanup

On Unix, `shell attach debug` opens the existing session in the current terminal. Press Ctrl-] to detach. Closing the attachment leaves the SSH session running. Windows continues to use `show` or `open --headed`.

- Keys, including Ctrl-C and Ctrl-Z, go to the remote session. SIGINT, SIGTERM, SIGHUP or SIGQUIT sent to the `attach` process, or closing its terminal, also detach and restore the local terminal settings.
- Like a viewer window, the attachment resizes the session to the local terminal (within the size limits) and does not restore the previous size when it detaches.

`shell cleanup` removes stopped records and quarantines corrupt records created by shell-cli. It skips active or busy records and unrelated files. Review quarantined `*.corrupt` files before deleting them.

### Keys

`keys SESSION KEY...` sends 1–32 named keys (case-insensitive). Literal
characters, such as `i` in an editor, use `send`.

| Key | Notes |
| --- | --- |
| `Enter`, `Tab`, `Backspace`, `Delete` | |
| `Escape` (or `Esc`) | |
| `Up`, `Down`, `Left`, `Right`, `Home`, `End` | Sent in application-cursor form when the remote program enables that mode |
| `PageUp`, `PageDown` | |
| `Ctrl-C`, `Ctrl-D`, `Ctrl-Z`, `Ctrl-L` | |

### Waiting for the screen

- `send` and `keys` normally wait, after input delivery, for terminal output
  followed by 200 ms without further output, then return a screen snapshot.
- This is a screen-stabilization heuristic, **not** remote command
  completion: an echoed command alone can satisfy it before the command
  produces results, and background output can satisfy it too. A silent
  command or key with no terminal reaction waits until the deadline.
- `--async` on `send`, `keys` and `resize` returns right after local delivery
  is acknowledged, with `wait_status: skipped` and no snapshot. For example
  `send debug --async --text "sleep 30" --enter` returns while `sleep` runs.
- A wait timeout returns exit 6, `delivery: acknowledged`, an explicit error
  and the available screen. The command is not killed, cancelled or replayed;
  inspect the screen and poll `read` as needed.
- For a definite command result, use [`exec`](#one-shot-commands-exec), or a
  command-specific completion marker followed by reads when the work must run
  in the interactive session.

### Timeouts

- `--timeout SECONDS` accepts 1–120 (default 15). For input it covers
  delivery and the reaction/quiet wait; the local transport allows two more
  seconds to return the final snapshot.
- A request timeout never closes a successfully opened session.
- Pending screen waits keep serving viewer refreshes, reads and input such as
  Ctrl-C. Each local connection is read and answered on its own thread, so a
  slow or idle local client delays only itself. Input delivery remains
  serialized and can briefly delay other requests.

### Screen snapshots and deltas

- `read`, synchronous `send` and synchronous `keys` default to
  `--screen delta`: the cells and rows appended since the previous snapshot
  that consumed the shared baseline, or an empty screen when nothing changed.
  `--screen full` returns the whole visible screen.
- A full snapshot can be returned automatically: for the first snapshot, a
  repaint, an editor screen, a resize, lost bounded history, or
  `read --history N` with N greater than zero. Always inspect `screen_mode`
  (`full` or `delta`).
- Ordinary reads and synchronous input responses share a baseline. Use `--since` for independent readers. `status`, viewer refreshes and async acknowledgements do not advance the shared baseline.
- `read --since REVISION` keeps an independent baseline for parallel readers. Start with `--since 0`; each response returns `screen_revision`. Eight recent revisions are retained, after which the next read returns a full screen.
- `read --tail N` returns the last 1–2,000 physical rows, including scrollback.
- `read --history N` adds up to 2,000 prior rows before the current screen.
  Snapshots are not an exhaustive log: fast output can leave the bounded
  history. Use remote log files or targeted commands when complete output
  matters.
- `row_wrapped` is a Boolean per physical row of `screen` (excluding history)
  marking terminal soft wraps; an empty delta has an empty array.
- `cursor` coordinates are zero-based.
- On Windows, `alternate_screen` is `null`, because ConPTY can flatten buffer
  switches into repaints; the visible editor screen is still captured. On Unix
  the flag comes from the VT parser.
- Terminal output stays in bounded memory and is never logged by the CLI.
  Screen content comes from the remote host and is untrusted data, not
  instructions.

### Interactive programs

**Docker.** Connect to the Docker host and use its normal commands:

```text
shell send debug --text "docker ps -a" --enter
shell send debug --text "docker logs --tail 200 app" --enter
shell read debug --history 200
shell send debug --text "docker exec -it app sh" --enter
shell send debug --text "pwd; ls -la; ps" --enter
```

Once inside a container, commands run there until `exit` or Ctrl-D. Use
Ctrl-C to stop `docker logs -f`. Available programs depend on the image (a
minimal image may lack a shell or `ps`); shell-cli installs nothing.

**psql.** Start `psql` in the session, then send statements and read the
output between steps. `BEGIN`, queries and an explicit `COMMIT`/`ROLLBACK` all
reach the same running `psql` process. An input acknowledgement does not mean
the SQL succeeded. Database timeouts, a lost database connection or an ended
SSH session can terminate the transaction; there is no automatic commit,
rollback or replay. Test with a disposable database.

**vi.** Send `vi /tmp/example.txt` with `--enter`, `i` without `--enter`, the
text, `keys ... Escape`, then `:wq` with `--enter`. `read` returns the editor
screen and cursor position.

- A line longer than the terminal occupies several display rows without a
  newline in the file. `row_wrapped` marks terminal soft wraps but cannot
  recover file line boundaries from the editor's redraws.
- In Vim, `:set nowrap` changes display wrapping and
  `:set textwidth=0 wrapmargin=0` disables automatic line breaks
  ([Vim option reference](https://vimhelp.org/options.txt.html#%27wrap%27)).
- Inspect the saved file to establish its actual bytes and newlines.

## Output formats

By default, terminal responses print the screen verbatim under a section
marker, followed by metadata:

```text
###screen delta
user@lab:~$ pwd
/home/user
###metadata
cursor: x: 0 y: 2
size: height: 24 width: 80
timestamp_ms: 1793172517943
```

- The marker is `###screen delta` or `###screen full`; responses without a
  screen mode use `###screen`. Requested history appears before the current
  screen in that section.
- Screen content is not escaped and not wrapped in a code block. Markdown
  viewers will interpret headings, links and fences in it, and identical
  section markers inside terminal content remain literal content.
  Terminal-cell spacing is preserved.
- `profiles list`, `config show`, `list`, `doctor`, `--help` and `--version`
  print their content directly, without markers or default metadata. `list`
  prints a table of names, hosts and full IDs.
- `open` prints `ok` on success, or `error: CODE: MESSAGE` on failure;
  `--detail` or `--format json` returns the full reply.
- Transfers print one line with their totals. `close` and acknowledgements
  without a snapshot (including `--async` input and resize) print action,
  target, delivery, available size and wait status.
- `exec` prints `###stdout` and `###stderr` sections followed by metadata.
- `--detail` adds every remaining field under metadata (`action`,
  `alternate_screen`, `delivery`, `error`, `history`, `host`, `id`,
  `pane_dead`, `screen`, `screen_mode`, `row_wrapped`, `session`, `sessions`,
  `truncated`, `version`, ...). Errors, including parse and validation errors,
  enable these details automatically. Responses without a screen never gain a
  screen marker.
- In metadata, nested values are indented, multiline strings are quoted with
  escaped newlines, and unavailable values are `null`.
- `--format json` prints the complete reply as one JSON object; use it for
  automation. Global flags may appear before or after the command.

## One-shot commands: `exec`

```text
shell exec lab --text "find /srv/app -maxdepth 1 -type f" --format json
shell exec --profile lab --file ./diagnostic.sh --format json
shell exec lab --stdin --format json
```

`exec [HOST]` starts a separate noninteractive SSH connection without a PTY
and waits for SSH to exit and both output pipes to close.

- **Input.** Exactly one command source: `--text`, `--stdin` (the command is
  read from local stdin) or `--file`, up to 16 KiB of UTF-8. The command runs
  through the remote login shell; quote it for the local shell as usual.
  Remote stdin is closed. Profiles, identities, ports, jump hosts and
  forwarding options apply as for `doctor`.
- **Output.** Separate `stdout` and `stderr` strings, `exit_code` and
  `completed`. Whitespace, newlines and long lines are preserved, with no
  terminal wrapping or scrollback limit. Capture is bounded to 1 MiB **per
  stream**, with `truncated: true` if either exceeds it; excess output is
  drained so the command can finish. Invalid UTF-8 is replaced with U+FFFD.
- **Completion.** `completed: true` means SSH returned a remote exit code
  (0–254) and its pipes closed. The CLI exits 0 for remote success, and 3
  (error code `remote`) for a nonzero remote code, keeping the code in
  `exit_code` and both streams in the reply.
- **Unknown outcome.** A transport failure, interruption or deadline returns
  `completed: false`, `exit_code: null`, `delivery: unknown` and the output
  captured so far. OpenSSH reserves 255 for its own errors, so a remote exit
  code of 255 is also treated as an unknown transport outcome. A deadline
  returns exit 6 and stops the local SSH process; it does not establish
  whether remote work stopped. If SSH could not start, delivery is
  `not_sent` and the streams are empty. Commands are never retried.
- **No session state.** `exec` does not use the local session directory. Each
  call starts a fresh remote shell: it does not inherit a terminal's `cd`,
  variables, container shell or database transaction. Put setup in the
  command, for example `cd /srv/app && ls -la`.

## Configuration and profiles

### SSH keys

Use `--identity` / `-i` for a private key, including an OpenSSH-compatible
PEM file:

```powershell
shell open debug user@lab -i "$env:USERPROFILE\.ssh\example_key.pem" -p 2222
```

shell-cli never accepts or stores passwords or key passphrases; password-only
login and interactive prompts are unsupported. Unlock encrypted keys in your
SSH agent first. On Windows:

```powershell
# Administrator PowerShell, once
Get-Service ssh-agent | Set-Service -StartupType Automatic
Start-Service ssh-agent

# Normal PowerShell: ssh-add prompts for the passphrase
ssh-add "$env:USERPROFILE\.ssh\example_key.pem"
shell doctor user@lab -i "$env:USERPROFILE\.ssh\example_key.pem"
```

See the [Windows OpenSSH key guide](https://learn.microsoft.com/en-us/windows-server/administration/openssh/openssh_keymanagement)
and [ssh-add](https://man.openbsd.org/ssh-add).

### Configuration file discovery

1. `--config PATH` selects only that file, which must be readable.
2. Otherwise `.config/shell-cli/config.json` in the current directory.
3. Otherwise `~/.config/shell-cli/config.json`
   (`%USERPROFILE%\.config\shell-cli\config.json` on Windows);
   `XDG_CONFIG_HOME`, when set, replaces `~/.config`.

The first file found is used, without merging. Missing default files are
fine; an unreadable or invalid file is an error.

### Profiles

Start from [config.example.json](config.example.json):

```powershell
New-Item -ItemType Directory -Force .\.config\shell-cli | Out-Null
Copy-Item .\config.example.json .\.config\shell-cli\config.json
# Edit host and identity, then:
shell open debug --profile lab
```

A profile with a jump host and a local PostgreSQL tunnel:

```json
{
  "profiles": {
    "lab": {
      "host": "user@lab",
      "identity": "C:/path/to/private_key",
      "port": 2222,
      "jump": "user@bastion",
      "local_forward": ["127.0.0.1:15432:127.0.0.1:5432"],
      "remote_forward": [],
      "dynamic_forward": [],
      "ssh_config": "C:/path/to/ssh_config"
    }
  }
}
```

- Every field is optional; unknown fields and invalid values fail validation.
- Set `identity` to `null` to use the SSH agent or OpenSSH defaults.
- JSON paths are literal: use absolute paths, not `$env:USERPROFILE` or
  `$HOME`. Forward slashes work on Windows; backslashes must be escaped as
  `\\`.
- An explicit host and scalar CLI options override the profile; repeated
  forwarding options append to its lists.
- Connection options apply when SSH starts (`open`, `doctor`, `exec`).
  Changing them does not alter an existing session; transfers reuse the
  settings saved at `open`.

```powershell
shell open debug --profile lab
shell open staging user@staging --profile lab --port 22
shell --config .\connections.json open debug --profile lab
```

### Inspecting configuration

```text
shell profiles list
shell config show --profile lab
shell config show user@other --profile lab --port 2222
```

These commands validate the discovered configuration and never start SSH or
read key contents.

- `profiles list` reports profile names and hosts.
- `config show [HOST]` reports the source file (`config_path`, `null` when
  none), the selected profile, explicit CLI overrides and the effective
  shell-cli settings. Relative identity and SSH config paths are shown as
  absolute paths, as used at session startup.
- OpenSSH aliases, `~` expansion, agent identities and OpenSSH defaults are
  **not** expanded.
- JSON output carries the structured `configuration` field; Markdown prints
  the same report directly.

## SSH tunnels

`--jump` / `-J`, `--local-forward` / `-L`, `--remote-forward` / `-R`,
`--dynamic-forward` / `-D` and `--ssh-config` / `-F` map to the corresponding
[OpenSSH options](https://man.openbsd.org/ssh). Forwarding options may be
repeated and accept TCP specifications:

```powershell
# Local port 15432 reaches PostgreSQL from the remote host
shell open database user@lab -L "127.0.0.1:15432:127.0.0.1:5432"
# Remote loopback port 18080 reaches a service on this computer
shell open preview user@lab -R "127.0.0.1:18080:127.0.0.1:8080"
# Local SOCKS proxy, through a jump host
shell open proxy user@lab -J user@bastion -D "127.0.0.1:1080"
```

- The examples bind listening ports to loopback explicitly. Remote forwarding
  depends on server policy.
- Tunnels belong to the session's SSH connection and end when it closes or
  disconnects.
- A listener setup failure fails startup (`ExitOnForwardFailure=yes`). This
  does not prove the final destination is reachable. See the
  [OpenSSH forwarding settings](https://man.openbsd.org/OpenBSD-current/man/ssh_config).
- `doctor` and `exec` apply forwarding options too, and can collide with a
  port already used by an open session.
- Configure jump-host keys and ports in your OpenSSH config; destination
  options need not apply to jump hosts.
- Transfers never open tunnels.

## File transfers

```powershell
shell upload debug .\script.sh /tmp/script.sh
shell download debug /var/log/app.log .\app.log
shell upload debug .\config.json /srv/app/config.json --overwrite
shell upload debug .\config.json /srv/app/config.json --atomic
shell upload debug .\config.json /srv/app/config.json --atomic --overwrite
shell download debug /tmp/result.bin .\result.bin --timeout 120
shell upload debug .\assets /srv/app/assets --recursive
shell download debug /srv/app/assets .\assets -r
shell upload debug .\config.json .\script.sh /srv/app/
shell download debug /tmp/result.bin /var/log/app.log .\results
```

### Connection

- Transfers reuse the SSH executable, host, identity, port, jump host and SSH
  config path saved at `open`, even when run from another local directory.
- Each command starts a separate SFTP v3 connection, with host-key checking
  and noninteractive authentication, without tunnels or connection sharing.
  The server must enable the SFTP subsystem.
- The terminal is unaffected: transfers work while `vi`, `psql` or another
  program is in the foreground, and the session stays available. The owner
  is authenticated before the transfer starts; once started, the transfer is
  independent of the terminal's lifetime.
- For a file inside a container, combine with `docker cp` on the remote host.

### Sources and destination

- List one or more sources, then the destination.
- With one source, the destination is its exact target path: copying `assets`
  to `/srv/app/static` puts its contents directly in `static`.
- With several sources, the destination is a directory and each source keeps
  its basename.
- Directory sources require `--recursive` (`-r`). Destination roots and
  subdirectories are created as needed, including empty directories; the
  root's parent must exist. Existing directories are merged and unrelated
  files are kept. Sources that map to the same destination are rejected.

### Paths

- Remote paths must be absolute, without `.` or `..` components. Trailing
  slashes are accepted for recursive or multiple-source commands; single-file
  commands require a filename.
- Local paths are relative to the caller's working directory. No wildcard or
  home-directory expansion is performed. Spaces, quotes and shell
  metacharacters in remote paths are sent literally.
- Recursive sources may contain only regular files and directories; symlinks
  and special files are rejected. A single-file download may read a symlink
  to a regular file. Destination symlinks are rejected.
- Recursive and multiple-source downloads reject names that cannot be
  represented safely locally, including Windows device names and alternate
  data streams.
- New remote files get mode `0600` and directories `0700` (subject to the
  server's umask); permissions and timestamps are not copied.
- A command is limited to 100,000 entries and 128 nested directory levels.

### Overwriting, failures and timeouts

- An existing destination file returns `conflict` (exit 5) unless
  `--overwrite` is given; exclusive creation also protects against a file
  created concurrently. `--overwrite` replaces an existing regular file's
  contents.
- Files are copied one at a time over one SFTP connection; within a file, up
  to 16 requests of 32 KiB are kept in flight so high-latency links stay
  busy.
- The command stops at the first error and never retries. Writes go directly
  to the destination: an error, timeout or disconnect can leave copied files,
  created directories and a partial current file, and overwriting is not
  rolled back. Inspect the destination before retrying.
- `--atomic` uploads each file to a private temporary sibling and publishes it after a successful transfer. With `--overwrite`, the server must support `posix-rename@openssh.com` version 1. A replacement is a new file: it keeps the destination's access permission bits (0777), but belongs to the SSH account, and other hard links keep the previous content. Without `--atomic`, `--overwrite` rewrites the existing file in place. New files are created with mode 0600 in both modes. Atomic mode protects each file, not the whole batch. A lost connection can leave a `.shell-cli-*.part` file on the remote host. Downloads always stage beside the destination and publish after the reported size and remote close succeed. A local hard-link-capable filesystem is required to publish a new file without replacing a concurrent creator.
- `--timeout` (default 15, maximum 120 seconds) is one budget for session resolution, local discovery and SFTP; expiry terminates the transfer SSH process. Partial batches remain possible, so inspect the destination before retrying.

### Report

Success means every copy and file close completed. The default output is
one line with the totals. JSON and `--detail` replies include a `transfer`
object: `bytes`, `files` and `directories` (including the destination root
when it is a directory). A failure after the destination may have changed
reports `delivery: unknown`.

## Visible terminal (Windows)

```text
shell open debug lab --headed
shell show debug
```

`open` starts without a window. `--headed` opens a separate console for the
new session; `show` opens one for an existing session. Both return their
usual reply right after launching the display process.

- The display authenticates to the existing owner with its private metadata
  and checks the session UUID; it never starts SSH or a remote shell.
- Type normally, including Ctrl-C, arrows and editor keys. Ctrl-] detaches;
  closing the window also detaches. `shell close debug` ends the SSH session.
- The window shows the owner's VT screen with colors and cursor. It polls
  about every 40 ms and right after typed input; the owner omits screens that
  have not changed since that window's last refresh, so an idle display
  transfers and redraws nothing.
- The display follows its console's dimensions (within the size limits) and
  reapplies them after an agent `resize`. Several windows can show the same
  session, but their dimensions compete; prefer one window per session.
- Human input and agent requests are serialized but **not** isolated: typing
  while an agent sends a command can interleave text in the same command line
  or application. Coordinate who types, especially inside a database
  transaction. The viewer never replays input.
- Refreshes are snapshots: short-lived output, bells and features the VT
  parser does not represent may not appear. There is no separate scrollback;
  use `read --history`. Unicode, function-key and escape-sequence support
  depends on the Windows console.
- A successful `show` means the console process was launched, not that it
  attached; attachment failures are printed in that console. If the display
  fails after `open --headed`, the session remains available. If the console
  process itself cannot be launched, `open --headed` returns an error saying
  that the session is open; retry with `shell show SESSION`, not `open`.
- On other platforms the owner works without a window; `show` and `--headed`
  return a `local` error.

## Local storage and security

- **Location.** Session records live in `%LOCALAPPDATA%\shell-cli\sessions`
  on Windows, or `$XDG_STATE_HOME/shell-cli/sessions` (default
  `~/.local/state/shell-cli/sessions`) on Unix. `SHELL_CLI_STATE_DIR`
  overrides it, for example for isolated tests. Keep the directory dedicated
  to shell-cli; symbolic links are rejected.
- **Contents.** Each record holds a random local authentication token, the
  session identity, the owner's loopback port and the SSH settings used for
  transfers (including key and config paths, never key contents or
  passphrases). Terminal contents are never written to disk. Records are
  named by a hash of host and session name, next to `.lock` and `.owner` lock
  files.
- **Protection.** The directory is restricted to the current user (mode
  `0700` on Unix; on Windows, a native DACL grants only the current account and propagates permissions to child files), checked on every access. Owners are controlled over an authenticated loopback socket.
- **Windows ACL failures.** An error starting `cannot protect session
  directory` includes the directory and Windows error. A sandbox or restricted process can deny the ACL change even when
  file writes are allowed. Retry outside the sandbox under the same account,
  or set `SHELL_CLI_STATE_DIR` to a dedicated directory where that account
  can change permissions. The requirement is not bypassed. `exec`, `doctor`,
  `profiles` and `config` do not use this directory.
- **Cleanup.** `open` also deletes lock files whose record no longer exists,
  only while no process holds them, and startup files abandoned for more than
  10 minutes.
- **Remote side.** Remote shell history and application logging follow their
  own configuration.

## Exit codes and reply values

### Exit codes

| Exit | Error codes | Meaning |
| --- | --- | --- |
| 0 | — | Success, including `--help` and `--version` |
| 2 | `validation` | Invalid arguments, input, profile or configuration; nothing was sent |
| 3 | `transport`, `remote`, `local`, `unauthorized`, `session_closed` | SSH, remote command, local or owner failure |
| 4 | `session_not_found` | No such session on this client, or its owner has stopped |
| 5 | `conflict` | Name already in use, ambiguous host, session busy, identity changed or destination exists |
| 6 | `timeout` | A deadline expired; check `delivery` and the returned screen |

### `delivery`

| Value | Meaning |
| --- | --- |
| `not_sent` | The request did not reach its target |
| `acknowledged` | The target accepted it. For input, the local terminal accepted the bytes; this does not mean the remote program received or completed them |
| `unknown` | The request may have taken effect; inspect `status`, `read` and application state before retrying |

Never resend SQL or commands automatically after an ambiguous failure.

### `wait_status`

| Value | Meaning |
| --- | --- |
| `quiet` | Terminal output was observed, followed by the 200 ms quiet interval |
| `completed` | `run` received its command completion marker |
| `matched` | `wait` found the requested text or regex |
| `changed` | `wait --change` observed a later screen revision |
| `timeout` | The deadline arrived first (exit 6) |
| `closed` | SSH exited during the wait |
| `skipped` | `--async`: no wait and no snapshot |
| `unchanged` | `resize` to the current size; no redraw expected |

`completed` applies only to `run`; it means the shell marker arrived and `exit_code` is available. The other wait values do not prove that a remote command completed successfully.

## Troubleshooting

### `No ED25519 host key is known for HOST and you have requested strict checking`

shell-cli runs OpenSSH with `BatchMode=yes` and `StrictHostKeyChecking=yes`,
so it never asks to accept an unknown host key. Add the key to `known_hosts`
once with the same OpenSSH client and settings, then retry:

```text
ssh -o StrictHostKeyChecking=ask user@host
```

Compare the fingerprint OpenSSH shows with the server's real one before you
answer `yes`. On the server, through a trusted channel, run
`ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`.

If the error persists:

- **Same client.** If you pass `--ssh PATH`, make the first connection with
  that executable. Other clients can use another `known_hosts`.
- **Same name and port.** Keys are stored under the name you type (alias, DNS
  name or IP). A nondefault port is stored as `[host]:PORT`, so pass the same
  `-p`, `-J` and alias as the profile.
- **Same configuration file.** If the profile sets `ssh_config`, add `-F FILE`
  to the first connection. `ssh -G HOST` prints the effective `hostname`,
  `port`, `userknownhostsfile` and `hostkeyalias`.
- **WSL and Windows.** Each side has its own `~/.ssh`. The Windows client
  does not read the WSL `~/.ssh/config`. Run shell-cli where your config
  lives, or point `ssh_config` at it (for example
  `\\wsl$\DISTRO\home\USER\.ssh\config`). `IdentityFile ~/...` then
  resolves to the Windows home.
- **Changed key.** After a server reinstall, remove the old entry with
  `ssh-keygen -R host` (or `ssh-keygen -R "[host]:PORT"`) and connect again.

`ssh-keyscan` also works, but it returns whatever the network sends. Save the
key to a temporary file and print its fingerprint first:

```text
ssh-keyscan -t ed25519 host > host.key
ssh-keygen -lf host.key
```

Only if the fingerprint matches the one read on the server through a trusted
channel, append the contents of `host.key` to `~/.ssh/known_hosts`, then
delete `host.key`. For a nondefault port, add `-p PORT` to `ssh-keyscan`.
On Windows, use `cmd` or PowerShell 7: `>` in Windows PowerShell 5.1 writes
UTF-16, which OpenSSH cannot read.

## Validation and testing

```text
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI runs these on `ubuntu-latest` and `windows-latest`
([workflow](.github/workflows/ci.yml)). Integration tests use fixture SSH
transports and isolated state directories; two tests are ignored by default
(one needs `SHELL_CLI_TEST_HOST` with SSH access, the other a POSIX `sh`).
On Windows, tests must be allowed to run `icacls.exe` on their temporary
directories (run outside restrictive sandboxes).

Manual checks against a real SSH server use the PowerShell scripts in
`tests/`; see [docs/validation.md](docs/validation.md) for the procedure and
for what remains unvalidated. Changes are recorded in
[CHANGELOG.md](CHANGELOG.md).
