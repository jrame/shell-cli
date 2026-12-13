//! Direct uploads and per-file atomic publication over SFTP v3.
use super::protocol::{string, u32_bytes, Client, CREATE, EXCLUSIVE, POSIX_RENAME, WRITE};
use super::{
    check_deadline, conflict, fault, local, remote_join, transport, ErrorCode, Fault, CHUNK, WINDOW,
};
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

impl<R: Read, W: Write> Client<R, W> {
    pub(super) fn require_posix_rename(&self) -> Result<(), Fault> {
        if self.posix_rename {
            Ok(())
        } else {
            Err(fault(
                ErrorCode::Remote,
                "atomic replacement requires posix-rename@openssh.com version 1",
            ))
        }
    }

    pub(super) fn upload(
        &mut self,
        local_path: &Path,
        remote: &str,
        overwrite: bool,
        changed: &AtomicBool,
        atomic: bool,
    ) -> Result<u64, Fault> {
        let mut file = File::open(local_path).map_err(local)?;
        let metadata = file.metadata().map_err(local)?;
        if !metadata.is_file() {
            return Err(local("source is not a regular file"));
        }
        let existing = self.stat(7, remote.as_bytes())?; // LSTAT does not follow symlinks.
        if existing.kind == 105 {
            if !overwrite {
                return Err(conflict());
            }
            existing.regular()?;
        } else if existing.status()?.0 != 2 {
            return Err(existing.error("destination stat"));
        }

        if atomic && overwrite {
            self.require_posix_rename()?;
        }
        let staged = atomic.then(|| {
            let parent = remote.rsplit_once('/').unwrap().0;
            remote_join(
                parent,
                &format!(".shell-cli-{}.part", Uuid::new_v4().simple()),
            )
        });
        let path = staged.as_deref().unwrap_or(remote);
        let replace_in_place = overwrite && !atomic;
        check_deadline(self.deadline)?;
        // OPEN may create a file even if its response is lost. Never delete
        // a staging path unless exclusive creation was acknowledged.
        changed.store(true, Ordering::SeqCst);
        let flags = WRITE | CREATE | if replace_in_place { 0 } else { EXCLUSIVE };
        let handle = self.open(path, flags)?;
        let result = (|| {
            self.stat(8, &handle)?.regular()?;
            if replace_in_place {
                let mut data = Vec::new();
                string(&mut data, &handle);
                u32_bytes(&mut data, 1);
                data.extend(0u64.to_be_bytes());
                self.request(10, &data)?.ok("truncate")?;
            }
            let bytes = self.upload_data(&mut file, &handle)?;
            if staged.is_some() && existing.kind == 105 {
                // A replacement keeps the destination's access bits, as an
                // in-place overwrite would. Ownership is the SSH account's.
                if let Some(permissions) = existing.permissions()? {
                    let mut data = Vec::new();
                    string(&mut data, &handle);
                    u32_bytes(&mut data, 4);
                    u32_bytes(&mut data, permissions);
                    self.request(10, &data)?.ok("set permissions")?;
                }
            }
            self.stat(4, &handle)?.ok("close")?;
            if let Some(staged) = &staged {
                if bytes != metadata.len() {
                    return Err(local("source size changed during atomic upload"));
                }
                self.publish(staged, remote, overwrite)?;
            }
            Ok(bytes)
        })();

        result.map_err(|mut error| {
            if let Some(staged) = staged {
                if self.remove_temporary(&staged).is_err() {
                    error
                        .message
                        .push_str(&format!("; temporary file may remain at {staged}"));
                }
            }
            error
        })
    }

    fn publish(&mut self, staged: &str, remote: &str, overwrite: bool) -> Result<(), Fault> {
        let mut body = Vec::new();
        // Standard v3 RENAME refuses an existing target. For replacement,
        // never emulate rename with REMOVE followed by a second request.
        let kind = if overwrite {
            string(&mut body, POSIX_RENAME);
            200 // EXTENDED
        } else {
            18 // RENAME
        };
        string(&mut body, staged.as_bytes());
        string(&mut body, remote.as_bytes());
        self.request(kind, &body)?.ok("atomic rename")
    }

    fn remove_temporary(&mut self, path: &str) -> Result<(), Fault> {
        let mut body = Vec::new();
        string(&mut body, path.as_bytes());
        let remove = self.send_request(13, &body)?;
        // A WRITE failure can leave other statuses in flight. We are
        // abandoning the connection, but still want the REMOVE outcome.
        for _ in 0..=WINDOW {
            let (id, reply) = self.reply()?;
            if id == remove {
                return reply.ok("remove temporary file");
            }
        }
        Err(transport("missing temporary file removal response"))
    }

    /// Sends WRITEs at increasing offsets, keeping up to `WINDOW` statuses
    /// outstanding. Statuses may arrive in any order; the first failure stops
    /// the file (remaining replies are abandoned with the connection).
    fn upload_data(&mut self, file: &mut File, handle: &[u8]) -> Result<u64, Fault> {
        let mut pending = HashSet::new();
        let (mut offset, mut end) = (0u64, false);
        let mut buffer = vec![0; CHUNK];
        loop {
            while !end && pending.len() < WINDOW {
                let n = file.read(&mut buffer).map_err(local)?;
                if n == 0 {
                    end = true;
                    break;
                }
                let mut data = Vec::new();
                string(&mut data, handle);
                data.extend(offset.to_be_bytes());
                string(&mut data, &buffer[..n]);
                pending.insert(self.send_request(6, &data)?);
                offset = offset
                    .checked_add(n as u64)
                    .ok_or_else(|| transport("file offset overflow"))?;
            }
            if pending.is_empty() {
                return Ok(offset);
            }
            let (id, packet) = self.reply()?;
            if !pending.remove(&id) {
                return Err(transport("response ID mismatch"));
            }
            packet.ok("write")?;
        }
    }
}
