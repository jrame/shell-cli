//! Launch an owner and publish its startup result.
use super::{
    fault,
    ipc::{read_frame, write_frame},
    local, ErrorCode, Fault, Reply, Startup,
};
use crate::reply::{apply_fault, ActionKind};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

pub(super) fn start(config: Startup) -> Result<Reply, Fault> {
    let startup_path = config.path.with_extension(format!("{}.startup", config.id));
    let ready_path = config.path.with_extension(format!("{}.ready", config.id));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&startup_path)
        .map_err(local)?;
    write_frame(&mut file, &config)?;
    drop(file);
    let mut child = match crate::background::Background::start(
        &std::env::current_exe().map_err(local)?,
        &startup_path,
    ) {
        Ok(child) => child,
        Err(e) => {
            let _ = fs::remove_file(&startup_path);
            return Err(local(e));
        }
    };
    let deadline = Instant::now() + Duration::from_secs(config.timeout + 5);
    let result = loop {
        if ready_path.exists() {
            break File::open(&ready_path).map_err(local).and_then(read_frame);
        }
        if child.exited().map_err(local)? {
            if ready_path.exists() {
                break File::open(&ready_path).map_err(local).and_then(read_frame);
            }
            break Err(local("local session owner exited during startup"));
        }
        if Instant::now() >= deadline {
            child.terminate();
            break Err(fault(
                ErrorCode::Timeout,
                "local session startup exceeded its deadline",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    };
    let _ = fs::remove_file(startup_path);
    let _ = fs::remove_file(ready_path);
    result
}

pub(super) fn publish_ready(path: &Path, reply: &Reply) -> Result<(), Fault> {
    let temp = path.with_extension("writing");
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)
        .map_err(local)?;
    write_frame(&mut file, reply)?;
    drop(file);
    fs::rename(&temp, path).map_err(local)
}

pub(crate) fn serve() {
    let Some(path) = std::env::args_os().nth(2).map(PathBuf::from) else {
        return;
    };
    let config = File::open(&path)
        .map_err(local)
        .and_then(read_frame::<Startup>);
    let _ = fs::remove_file(path);
    let Ok(config) = config else {
        return;
    };
    let ready_path = config.path.with_extension(format!("{}.ready", config.id));
    let mut reply = Reply::new(ActionKind::Open, &config.host, Some(&config.session));
    reply.id = Some(config.id.clone());
    let mut started = false;
    if let Err(e) = super::owner::serve_inner(config, &ready_path, &mut started) {
        // Startup errors are delivered through an atomic file. The background
        // process owns no pipe back to the invoking shell after it starts.
        if !started {
            apply_fault(&mut reply, e);
            let _ = publish_ready(&ready_path, &reply);
        }
    }
}
