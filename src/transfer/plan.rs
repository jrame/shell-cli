//! Build a bounded, collision-free plan before touching destinations.
use super::protocol::{string, u32_bytes, Client, Decoder};
use super::{conflict, fault, invalid, local, transport, validate_paths, ErrorCode, Fault};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

const MAX_ENTRIES: usize = 100_000;
const MAX_DEPTH: usize = 128;

pub(super) struct Entry {
    pub(super) local: PathBuf,
    pub(super) remote: String,
    pub(super) directory: bool,
}

pub(super) fn remote_path(path: &str) -> String {
    format!(
        "/{}",
        path.split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("/")
    )
}

pub(super) fn remote_join(parent: &str, name: &str) -> String {
    format!("{}/{name}", parent.trim_end_matches('/'))
}

pub(super) fn component(name: &str) -> Result<(), Fault> {
    if name.is_empty()
        || matches!(name, "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(invalid("unsafe filename in directory or source selection"));
    }
    #[cfg(windows)]
    {
        let stem = name.split('.').next().unwrap().to_ascii_uppercase();
        if name.contains([':', '*', '?', '"', '<', '>', '|'])
            || name.ends_with(['.', ' '])
            || matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || (stem.starts_with("COM") || stem.starts_with("LPT"))
                && matches!(
                    &stem[3..],
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
        {
            return Err(invalid(
                "remote filename cannot be represented safely on Windows",
            ));
        }
    }
    Ok(())
}

pub(super) fn add_entry(plan: &mut Vec<Entry>, entry: Entry, depth: usize) -> Result<(), Fault> {
    if depth > MAX_DEPTH || plan.len() >= MAX_ENTRIES {
        return Err(invalid(
            "transfer exceeds 128 directory levels or 100000 entries",
        ));
    }
    validate_paths(&entry.local, &entry.remote)?;
    plan.push(entry);
    Ok(())
}

pub(super) fn upload_tree(
    plan: &mut Vec<Entry>,
    path: &Path,
    remote: &str,
    recursive: bool,
    depth: usize,
    deadline: Instant,
) -> Result<(), Fault> {
    if Instant::now() >= deadline {
        return Err(fault(
            ErrorCode::Timeout,
            "transfer deadline exceeded while inspecting local sources",
        ));
    }
    let metadata = fs::symlink_metadata(path).map_err(local)?;
    if metadata.file_type().is_symlink() || !(metadata.is_file() || metadata.is_dir()) {
        return Err(invalid(format!(
            "source must be a regular file or directory: {}",
            path.display()
        )));
    }
    let directory = metadata.is_dir();
    if directory && !recursive {
        return Err(invalid("directory sources require --recursive"));
    }
    add_entry(
        plan,
        Entry {
            local: path.into(),
            remote: remote.into(),
            directory,
        },
        depth,
    )?;
    if directory {
        let mut children = fs::read_dir(path)
            .map_err(local)?
            .take(MAX_ENTRIES + 1)
            .collect::<Result<Vec<_>, _>>()
            .map_err(local)?;
        if children.len() + plan.len() > MAX_ENTRIES {
            return Err(invalid("transfer exceeds 100000 entries"));
        }
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let name = child.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| invalid("source filename must be UTF-8"))?;
            component(name)?;
            upload_tree(
                plan,
                &child.path(),
                &remote_join(remote, name),
                recursive,
                depth + 1,
                deadline,
            )?;
        }
    }
    Ok(())
}

pub(super) fn unique_destinations(plan: &[Entry], upload: bool) -> Result<(), Fault> {
    let mut seen = std::collections::HashSet::new();
    for entry in plan {
        let key = if upload {
            entry.remote.clone()
        } else {
            entry.local.to_string_lossy().into_owned()
        };
        #[cfg(windows)]
        let key = if upload { key } else { key.to_lowercase() };
        if !seen.insert(key) {
            return Err(invalid(
                "selected sources have overlapping destination paths",
            ));
        }
    }
    Ok(())
}

pub(super) fn local_directory(path: &Path, changed: &AtomicBool) -> Result<(), Fault> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() && !m.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(invalid(format!(
            "destination must be a directory, not a file or symlink: {}",
            path.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A deadline while the filesystem call is pending leaves its
            // outcome ambiguous. Restore the prior state on a definite error.
            let previous = changed.swap(true, Ordering::SeqCst);
            if let Err(e) = fs::create_dir(path) {
                changed.store(previous, Ordering::SeqCst);
                return Err(local(e));
            }
            Ok(())
        }
        Err(e) => Err(local(e)),
    }
}

pub(super) fn check_destination(path: &Path, overwrite: bool) -> Result<(), Fault> {
    match fs::symlink_metadata(path) {
        Ok(_) if !overwrite => Err(conflict()),
        Ok(m) if !m.is_file() => Err(fault(
            ErrorCode::Validation,
            "destination must be a regular file, not a directory or symlink",
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(local(e)),
    }
}

impl<R: Read, W: Write> Client<R, W> {
    pub(super) fn directory(&mut self, path: &str, changed: &AtomicBool) -> Result<(), Fault> {
        let existing = self.stat(7, path.as_bytes())?;
        if existing.kind == 105 {
            return if existing.file_type()? == 0o040000 {
                Ok(())
            } else {
                Err(invalid(
                    "destination must be a directory, not a file or symlink",
                ))
            };
        }
        if existing.status()?.0 != 2 {
            return Err(existing.error("directory stat"));
        }
        let mut data = Vec::new();
        string(&mut data, path.as_bytes());
        u32_bytes(&mut data, 4);
        u32_bytes(&mut data, 0o700);
        changed.store(true, Ordering::SeqCst);
        self.request(14, &data)?.ok("mkdir")
    }

    pub(super) fn download_tree(
        &mut self,
        plan: &mut Vec<Entry>,
        path: &Path,
        remote: &str,
        depth: usize,
    ) -> Result<(), Fault> {
        let kind = self.stat(7, remote.as_bytes())?.file_type()?;
        if !matches!(kind, 0o100000 | 0o040000) {
            return Err(invalid(format!(
                "recursive source must be a regular file or directory, not a symlink: {remote}"
            )));
        }
        let directory = kind == 0o040000;
        add_entry(
            plan,
            Entry {
                local: path.into(),
                remote: remote.into(),
                directory,
            },
            depth,
        )?;
        if !directory {
            return Ok(());
        }
        let packet = self.stat(11, remote.as_bytes())?; // OPENDIR
        if packet.kind != 102 {
            return Err(packet.error("opendir"));
        }
        let handle = Decoder(&packet.body).string()?.to_vec();
        let mut children = Vec::new();
        loop {
            let packet = self.stat(12, &handle)?; // READDIR
            if packet.kind == 101 && packet.status()?.0 == 1 {
                break;
            }
            if packet.kind != 104 {
                return Err(packet.error("readdir"));
            }
            let mut data = Decoder(&packet.body);
            let count = data.number()?;
            if count == 0 {
                return Err(transport("empty directory listing without EOF"));
            }
            for _ in 0..count {
                let name = std::str::from_utf8(data.string()?)
                    .map_err(|_| invalid("remote filename must be UTF-8"))?
                    .to_owned();
                data.string()?; // SFTP v3 longname is presentation text only.
                data.attributes()?;
                if matches!(name.as_str(), "." | "..") {
                    continue;
                }
                component(&name)?;
                if children.len() + plan.len() >= MAX_ENTRIES {
                    return Err(invalid("transfer exceeds 100000 entries"));
                }
                children.push(name);
            }
        }
        self.stat(4, &handle)?.ok("closedir")?;
        children.sort();
        for name in children {
            self.download_tree(
                plan,
                &path.join(&name),
                &remote_join(remote, &name),
                depth + 1,
            )?;
        }
        Ok(())
    }
}

pub(super) fn upload_plan(
    locals: &[PathBuf],
    destination: &str,
    recursive: bool,
    deadline: Instant,
) -> Result<Vec<Entry>, Fault> {
    let mut plan = Vec::new();
    if locals.len() > 1 {
        add_entry(
            &mut plan,
            Entry {
                local: locals[0].clone(),
                remote: destination.to_owned(),
                directory: true,
            },
            0,
        )?;
    }
    for path in locals {
        let remote = if locals.len() > 1 {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| invalid("source must have a UTF-8 basename"))?;
            component(name)?;
            remote_join(destination, name)
        } else {
            destination.to_owned()
        };
        upload_tree(&mut plan, path, &remote, recursive, 0, deadline)?;
    }
    unique_destinations(&plan, true)?;
    Ok(plan)
}

impl<R: Read, W: Write> Client<R, W> {
    pub(super) fn download_plan(
        &mut self,
        remotes: &[String],
        destination: &Path,
        recursive: bool,
    ) -> Result<Vec<Entry>, Fault> {
        let mut plan = Vec::new();
        if remotes.len() > 1 {
            add_entry(
                &mut plan,
                Entry {
                    local: destination.to_owned(),
                    remote: remotes[0].clone(),
                    directory: true,
                },
                0,
            )?;
        }
        for remote in remotes {
            let path = if remotes.len() > 1 {
                let name = remote.rsplit('/').next().unwrap();
                component(name)?;
                destination.join(name)
            } else {
                destination.to_owned()
            };
            if recursive {
                self.download_tree(&mut plan, &path, remote, 0)?;
            } else {
                add_entry(
                    &mut plan,
                    Entry {
                        local: path,
                        remote: remote.clone(),
                        directory: false,
                    },
                    0,
                )?;
            }
        }
        unique_destinations(&plan, false)?;
        Ok(plan)
    }
}
