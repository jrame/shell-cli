//! Interactive Unix viewer. Keep terminal settings scoped to this process.
use super::{local, Entry, Fault, Reply};

#[cfg(not(unix))]
pub(super) fn attach(_: &Entry, _: Reply) -> Result<Reply, Fault> {
    Err(local(
        "attach requires a Unix terminal; use show on Windows",
    ))
}

#[cfg(unix)]
pub(super) fn attach(entry: &Entry, mut reply: Reply) -> Result<Reply, Fault> {
    use super::{request, Action, Delivery};
    use std::io::{self, IsTerminal, Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn check(result: libc::c_int) -> Result<libc::c_int, Fault> {
        if result < 0 {
            Err(local(io::Error::last_os_error()))
        } else {
            Ok(result)
        }
    }
    // Termination signals detach so the saved terminal settings are restored.
    // Without SA_RESTART, poll returns EINTR and the loop sees the flag.
    static STOP: AtomicBool = AtomicBool::new(false);
    extern "C" fn stop(_: libc::c_int) {
        STOP.store(true, Ordering::SeqCst);
    }
    struct Handlers(Vec<(libc::c_int, libc::sigaction)>);
    impl Drop for Handlers {
        fn drop(&mut self) {
            for (signal, previous) in &self.0 {
                // SAFETY: restores a disposition returned by sigaction.
                unsafe {
                    libc::sigaction(*signal, previous, std::ptr::null_mut());
                }
            }
        }
    }
    struct Restore(libc::termios);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the saved settings came from this terminal.
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &self.0);
            }
            let _ = io::stdout().write_all(b"\x1b[0m\x1b[?25h\x1b[?1l\x1b[?2004l\x1b[?1049l");
            let _ = io::stdout().flush();
        }
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    if !input.is_terminal() || !output.is_terminal() {
        return Err(local("attach requires a terminal on stdin and stdout"));
    }
    // SAFETY: tcgetattr initializes the supplied termios on success.
    let _restore = unsafe {
        let mut settings = std::mem::MaybeUninit::uninit();
        check(libc::tcgetattr(0, settings.as_mut_ptr()))?;
        let original = settings.assume_init();
        let mut raw = original;
        libc::cfmakeraw(&mut raw);
        check(libc::tcsetattr(0, libc::TCSANOW, &raw))?;
        Restore(original)
    };
    STOP.store(false, Ordering::SeqCst);
    let mut handlers = Handlers(Vec::new());
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
        // SAFETY: the handler only stores to an atomic flag.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            let mut previous = std::mem::zeroed();
            check(libc::sigaction(signal, &action, &mut previous))?;
            handlers.0.push((signal, previous));
        }
    }
    output
        .write_all(b"\x1b[?1049h\x1b[2J\x1b[H")
        .map_err(local)?;
    let mut revision = None;
    let mut buf = [0; 1024];
    let mut detach = false;
    while !detach && !STOP.load(Ordering::SeqCst) {
        let mut size = std::mem::MaybeUninit::<libc::winsize>::uninit();
        // SAFETY: ioctl fills one winsize, poll receives one valid descriptor.
        let mut fd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        let (size, ready) = unsafe {
            check(libc::ioctl(1, libc::TIOCGWINSZ, size.as_mut_ptr()))?;
            (size.assume_init(), libc::poll(&mut fd, 1, 40))
        };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(local(error));
        }
        let mut bytes = Vec::new();
        if ready > 0 {
            if fd.revents & libc::POLLIN == 0 {
                break;
            }
            let n = match input.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(local(e)),
            };
            if n == 0 {
                break;
            }
            // Deliver keys typed before Ctrl-] in the same read, then detach.
            let end = buf[..n].iter().position(|&b| b == 0x1d);
            detach = end.is_some();
            bytes.extend_from_slice(&buf[..end.unwrap_or(n)]);
            if detach && bytes.is_empty() {
                break;
            }
        }
        let view = request(
            entry,
            Action::View {
                host: entry.host.clone(),
                session: entry.session.clone(),
                id: entry.id.clone(),
                width: size.ws_col.clamp(20, 500),
                height: size.ws_row.clamp(5, 200),
                screen_revision: revision,
                bytes,
            },
            2,
        )?;
        if let Some(error) = view.error {
            return Err(local(error.message));
        }
        if let Some(screen) = view.screen {
            output.write_all(screen.as_bytes()).map_err(local)?;
            output.flush().map_err(local)?;
        }
        revision = view.screen_revision;
        if view.pane_dead == Some(true) {
            reply.pane_dead = Some(true);
            break;
        }
    }
    drop(_restore);
    drop(handlers);
    reply.id = Some(entry.id.clone());
    reply.delivery = Delivery::Acknowledged;
    Ok(reply)
}
