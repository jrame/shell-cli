//! Local session records, directory protection, locks and stale-owner cleanup.
use super::{fault, local, ErrorCode, Fault};
use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
#[cfg(windows)]
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
mod records;
pub(super) use records::{
    cleanup_records, clear_corrupt_record, load, publish_entry, scan_entries,
};

#[cfg(windows)]
mod windows;

pub(super) fn state_dir() -> Result<PathBuf, Fault> {
    let dir = if let Some(p) = std::env::var_os("SHELL_CLI_STATE_DIR") {
        PathBuf::from(p)
    } else {
        #[cfg(windows)]
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        #[cfg(not(windows))]
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/state")));
        base.ok_or_else(|| local("cannot locate the user's local state directory"))?
            .join("shell-cli/sessions")
    };
    protected_dir(dir)
}

/// Check the actual directory on every access. Another process can replace it
/// between calls, even if the configured path stays the same.
fn protected_dir(dir: PathBuf) -> Result<PathBuf, Fault> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir).map_err(|e| {
        local(format!("cannot create session directory '{}': {e}; choose a writable directory with SHELL_CLI_STATE_DIR", dir.display()))
    })?;
    let metadata = fs::symlink_metadata(&dir).map_err(local)?;
    if metadata.is_symlink() || !metadata.is_dir() {
        return Err(local("session directory must not be a symbolic link"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid takes no arguments and cannot fail.
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(local("session directory belongs to another account"));
        }
        if metadata.mode() & 0o7777 != 0o700 {
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(local)?;
        }
    }
    #[cfg(windows)]
    windows::protect(&dir).map_err(|e| directory_protection_error(&dir, &e))?;
    fs::canonicalize(&dir).map_err(local)
}

#[cfg(windows)]
fn directory_protection_error(dir: &Path, detail: &io::Error) -> Fault {
    local(format!(
        "cannot protect session directory '{}': {detail}. The Windows ACL must restrict access to the current account. A sandbox may block ACL changes even when the directory is writable. Retry outside the sandbox under the same Windows account, or set SHELL_CLI_STATE_DIR to a dedicated directory where that account can change permissions",
        dir.display()
    ))
}

/// Name a session record by the 64-bit FNV-1a hash of (host, session).
///
/// The hash is fixed so binaries built with any toolchain agree on the path.
/// Each field is prefixed by its byte length as a little-endian `u64`, so no
/// two distinct pairs share an encoding. `entry_path_is_stable` pins a value.
pub(super) fn entry_path(dir: &Path, host: &str, session: &str) -> PathBuf {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for field in [host, session] {
        let len = (field.len() as u64).to_le_bytes();
        for byte in len.iter().chain(field.as_bytes()) {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
    }
    dir.join(format!("{hash:016x}.json"))
}

/// Open a lock sidecar (`.lock` or `.owner`). On Windows it is shared without
/// `FILE_SHARE_DELETE`, so orphan cleanup cannot unlink a file that any
/// process holds open.
fn open_sidecar(path: &Path, create: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .create(create)
        .truncate(false)
        .read(true)
        .write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x1;
        const FILE_SHARE_WRITE: u32 = 0x2;
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }
    options.open(path)
}

/// Lock a sidecar exclusively without waiting; `Ok(None)` means it is held.
///
/// On Unix, orphan cleanup can unlink an unheld sidecar between this open and
/// the lock. A lock on an unlinked file excludes nobody, so the path must
/// still name the locked file; otherwise reopen and retry.
pub(super) fn try_lock_sidecar(path: &Path, create: bool) -> std::io::Result<Option<File>> {
    for _ in 0..16 {
        let file = open_sidecar(path, create)?;
        match file.try_lock_exclusive() {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                return Ok(None)
            }
            Err(e) => return Err(e),
        }
        if names_file(path, &file)? {
            return Ok(Some(file));
        }
        if !create {
            return Ok(None);
        }
    }
    Err(std::io::Error::other(
        "session lock file was repeatedly replaced",
    ))
}

#[cfg(unix)]
fn names_file(path: &Path, file: &File) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(current) => Ok(current.dev() == held.dev() && current.ino() == held.ino()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Windows cannot delete a sidecar while it is open (see `open_sidecar`).
#[cfg(not(unix))]
fn names_file(_: &Path, _: &File) -> std::io::Result<bool> {
    Ok(true)
}

/// How long a command waits for a record lock held by another command.
///
/// Most holders only load and validate a record, so concurrent commands on
/// one session briefly queue instead of failing. Opens and closes hold the
/// lock for their whole lifecycle step; a command still blocked after this
/// wait reports `conflict`.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// Take a record (or the global open) lock, waiting up to [`LOCK_WAIT`].
pub(super) fn lock(path: &Path) -> Result<File, Fault> {
    lock_within(path, LOCK_WAIT)
}

/// Take a `.lock` sidecar, polling until `wait` has elapsed; contention past
/// the wait is reported as `conflict`.
pub(super) fn lock_within(path: &Path, wait: Duration) -> Result<File, Fault> {
    let sidecar = path.with_extension("lock");
    let deadline = Instant::now() + wait;
    loop {
        if let Some(file) = try_lock_sidecar(&sidecar, true).map_err(local)? {
            return Ok(file);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(fault(
                ErrorCode::Conflict,
                "another operation is active for this session",
            ));
        }
        thread::sleep(Duration::from_millis(10).min(deadline - now));
    }
}

/// Take the owner's lifetime lock. A concurrent `owner_stopped` probe holds
/// it only momentarily, so contention is retried briefly.
pub(super) fn hold_owner_lock(path: &Path) -> Result<File, Fault> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if let Some(file) = try_lock_sidecar(&path.with_extension("owner"), true).map_err(local)? {
            return Ok(file);
        }
        if Instant::now() >= deadline {
            return Err(local("session owner lock is held by another process"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

// The owner holds this OS lock for its whole lifetime. Unlike metadata, the
// lock cannot survive a crash or a reboot, independently of port reuse.
pub(super) fn owner_stopped(path: &Path) -> Result<bool, Fault> {
    Ok(try_lock_sidecar(&path.with_extension("owner"), true)
        .map_err(local)?
        .is_some())
}

/// Minimum age of an abandoned startup file. An open in progress removes its
/// own files within its timeout (at most 125 seconds).
const STALE_STARTUP: Duration = Duration::from_secs(600);

/// Best-effort removal of sidecars whose session record no longer exists and
/// of abandoned startup files. Callers hold the global open lock, so no other
/// open (and thus no owner publication) runs concurrently.
pub(super) fn remove_orphans(dir: &Path) {
    let Ok(files) = fs::read_dir(dir) else {
        return;
    };
    for file in files.flatten() {
        let path = file.path();
        let Some((base, rest)) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.split_once('.'))
        else {
            continue;
        };
        // Only names derived from a record hash. This excludes
        // `open-global.lock`, which is never unlinked, and unrelated files.
        if base.len() != 16
            || !base.bytes().all(|b| b.is_ascii_hexdigit())
            || !file.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        let record = dir.join(format!("{base}.json"));
        if matches!(rest, "lock" | "owner") {
            if !record.exists() {
                remove_unheld(&path, &record);
            }
        } else if rest.split_once('.').is_some_and(|(id, ext)| {
            matches!(ext, "startup" | "ready" | "writing") && uuid::Uuid::parse_str(id).is_ok()
        }) && file
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= STALE_STARTUP)
        {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Remove an existing lock sidecar only if nobody holds it.
fn remove_unheld(path: &Path, record: &Path) {
    let Ok(Some(held)) = try_lock_sidecar(path, false) else {
        return;
    };
    if record.exists() {
        return;
    }
    // Unix: unlink while holding the lock; late openers detect the
    // replacement in `try_lock_sidecar`. Windows: release first, since an open
    // sidecar cannot be deleted; failure means it is in use again.
    #[cfg(unix)]
    let _ = fs::remove_file(path);
    drop(held);
    #[cfg(not(unix))]
    let _ = fs::remove_file(path);
}

pub(super) fn stopped_owner() -> Fault {
    fault(
        ErrorCode::SessionNotFound,
        "local session owner is no longer running; open a new session",
    )
}

pub(super) fn remove_stopped_record(path: &Path, id: &str) -> Result<(), Fault> {
    let _lock = lock(path)?;
    match load(path) {
        Ok(entry) if entry.id == id && owner_stopped(path)? => fs::remove_file(path).map_err(local),
        Ok(_) => Ok(()),
        Err(e) if e.code == ErrorCode::SessionNotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn entry_path_is_stable() {
        let dir = Path::new("sessions");
        assert_eq!(
            entry_path(dir, "user@example", "debug"),
            dir.join("0f8e181c97110994.json")
        );
        // Field boundaries are part of the encoding.
        assert_ne!(entry_path(dir, "ab", "c"), entry_path(dir, "a", "bc"));
    }

    #[test]
    fn directory_protection_survives_external_recreation() {
        let dir = std::env::temp_dir().join(format!("shell-cli-state-{}", Uuid::new_v4()));
        let canonical = protected_dir(dir.clone()).unwrap();
        assert_eq!(protected_dir(dir.clone()).unwrap(), canonical);
        fs::remove_dir(&dir).unwrap();
        fs::create_dir(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(protected_dir(dir.clone()).unwrap(), canonical);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        }
        fs::remove_dir(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn acl_failure_explains_the_path_operation_and_sandbox_remedy() {
        let error = directory_protection_error(
            Path::new(r"C:\state with spaces\sessions"),
            &io::Error::other("Accès refusé"),
        );
        for expected in [
            r"C:\state with spaces\sessions",
            "Accès refusé",
            "ACL",
            "outside the sandbox",
            "SHELL_CLI_STATE_DIR",
        ] {
            assert!(error.message.contains(expected), "{}", error.message);
        }
        assert_eq!(error.code.exit(), 3);
    }
}
