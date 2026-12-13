//! Download in order to a private sibling, then publish the complete file.
use super::protocol::{string, u32_bytes, Client, Decoder, Packet, READ};
use super::{check_deadline, check_destination, conflict, local, transport, Fault, CHUNK, WINDOW};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Smallest READ length used after a server returns short reads.
const MIN_READ: u32 = 512;
/// An outstanding READ request for `len` bytes at `offset`.
#[derive(Clone, Copy)]
struct ReadRequest {
    id: u32,
    offset: u64,
    len: u32,
}

/// A command stages one file at a time. The timeout handler can remove the
/// current sibling even when the worker is still blocked on a pipe.
#[derive(Clone, Default)]
pub(super) struct Temporary(Arc<Mutex<Option<PathBuf>>>);

impl Temporary {
    pub(super) fn cleanup(&self) {
        let path = self.0.lock().unwrap().take();
        if let Some(path) = path {
            let _ = fs::remove_file(path);
        }
    }
}

impl<R: Read, W: Write> Client<R, W> {
    pub(super) fn download(
        &mut self,
        local_path: &Path,
        remote: &str,
        overwrite: bool,
        changed: &AtomicBool,
    ) -> Result<u64, Fault> {
        let handle = self.open(remote, READ)?;
        let size = self.stat(8, &handle)?.regular()?;
        check_destination(local_path, overwrite)?;
        check_deadline(self.deadline)?;

        let staged =
            local_path.with_file_name(format!(".shell-cli-{}.part", Uuid::new_v4().simple()));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&staged).map_err(local)?;
        *self.temporary.0.lock().unwrap() = Some(staged.clone());
        let result = (|| {
            let bytes = self.download_data(&mut file, &handle, size)?;
            self.stat(4, &handle)?.ok("close")?;
            file.sync_all().map_err(local)?;
            drop(file);
            check_destination(local_path, overwrite)?;
            check_deadline(self.deadline)?;

            // Reserve the mutation before crossing the OS boundary: a timeout
            // during publication cannot prove whether the destination changed.
            let previous = changed.swap(true, Ordering::SeqCst);
            let publish = if overwrite {
                fs::rename(&staged, local_path)
            } else {
                // A link never replaces a competing creator's destination.
                fs::hard_link(&staged, local_path)
            };
            if let Err(e) = publish {
                changed.store(previous, Ordering::SeqCst);
                return Err(if e.kind() == io::ErrorKind::AlreadyExists {
                    conflict()
                } else {
                    local(e)
                });
            }
            if overwrite {
                self.temporary.0.lock().unwrap().take();
            }
            Ok(bytes)
        })();
        self.temporary.cleanup();
        result
    }

    fn read_request(&mut self, handle: &[u8], offset: u64, len: u32) -> Result<ReadRequest, Fault> {
        let mut data = Vec::new();
        string(&mut data, handle);
        data.extend(offset.to_be_bytes());
        u32_bytes(&mut data, len);
        let id = self.send_request(5, &data)?;
        Ok(ReadRequest { id, offset, len })
    }

    /// Buffers one response, which must answer an outstanding READ.
    fn buffer_reply(
        &mut self,
        queue: &VecDeque<ReadRequest>,
        replies: &mut HashMap<u32, Packet>,
    ) -> Result<(), Fault> {
        let (id, packet) = self.reply()?;
        if !queue.iter().any(|r| r.id == id) || replies.insert(id, packet).is_some() {
            return Err(transport("response ID mismatch"));
        }
        Ok(())
    }

    /// Pipelines READs while writing local data strictly sequentially.
    /// `queue` is ordered by offset and only its front is consumed; replies
    /// that arrive early are buffered (at most `WINDOW` packets). A short
    /// read re-requests the remainder in place at the front. The window
    /// starts at one request and grows with each data reply; past the size
    /// reported by FSTAT, one request at a time probes for EOF.
    fn download_data(
        &mut self,
        file: &mut File,
        handle: &[u8],
        size: Option<u64>,
    ) -> Result<u64, Fault> {
        let mut queue = VecDeque::new();
        let mut replies = HashMap::new();
        let (mut next, mut written, mut window, mut chunk) = (0u64, 0u64, 1, CHUNK as u32);
        loop {
            while queue.len() < window && (queue.is_empty() || size.is_none_or(|s| next < s)) {
                queue.push_back(self.read_request(handle, next, chunk)?);
                next = next
                    .checked_add(chunk.into())
                    .ok_or_else(|| transport("file offset overflow"))?;
            }
            let front: ReadRequest = queue[0];
            let Some(packet) = replies.remove(&front.id) else {
                self.buffer_reply(&queue, &mut replies)?;
                continue;
            };
            if packet.kind == 101 && packet.status()?.0 == 1 {
                if let Some(expected) = size {
                    if written != expected {
                        return Err(transport(format!(
                            "premature EOF: expected {expected} bytes, received {written}"
                        )));
                    }
                }
                // EOF at the lowest outstanding offset ends the file. Drain
                // the later requests so the next request ID stays in sync.
                queue.pop_front();
                while queue.iter().any(|r| !replies.contains_key(&r.id)) {
                    self.buffer_reply(&queue, &mut replies)?;
                }
                return Ok(written);
            }
            if packet.kind != 103 {
                return Err(packet.error("read"));
            }
            let bytes = Decoder(&packet.body).string()?;
            let n = bytes.len() as u32;
            if bytes.is_empty() || bytes.len() > front.len as usize {
                return Err(transport("invalid data length"));
            }
            if size.is_some_and(|expected| written + u64::from(n) > expected) {
                return Err(transport("remote file grew beyond its reported size"));
            }
            file.write_all(bytes).map_err(local)?;
            written += u64::from(n);
            window = (window + 1).min(WINDOW);
            if n < front.len {
                let offset = front.offset + u64::from(n);
                if size.is_none_or(|s| offset < s) {
                    // The server limits reads; avoid a remainder per request.
                    chunk = chunk.min(n.max(MIN_READ));
                }
                queue[0] = self.read_request(handle, offset, front.len - n)?;
            } else {
                queue.pop_front();
            }
        }
    }
}
