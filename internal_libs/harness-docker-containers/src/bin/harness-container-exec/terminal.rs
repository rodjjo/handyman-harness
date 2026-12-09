//! The pty an interactive `exec` gets, and the relay that drives it.
//!
//! Child of the `harness-container-exec` binary; the invariants each `unsafe` call
//! depends on are documented beside it.

/// A pty of the container's own: the master this process relays, and the slave the command runs on.
#[cfg(target_os = "linux")]
pub(crate) struct Terminal {
    master: std::fs::File,
    /// The command's side of the pty. An `Option` because **exactly one** process holds it: the child takes
    /// it for the command (and closes its extra copy after `dup2`), and the parent closes its own before it
    /// starts relaying — a parent that kept it open would keep the terminal alive after the command ended,
    /// and the relay would never reach its end.
    pub(crate) slave: Option<std::fs::File>,
}

#[cfg(target_os = "linux")]
impl Terminal {
    /// The master, for a caller that has to **hand it to somebody else** (a container's own process
    /// reports it to the manager, which then owns the terminal for the container's lifetime).
    pub(crate) fn master(&self) -> &std::fs::File {
        &self.master
    }
}

/// Allocate a pty inside the container (`posix_openpt` + `grantpt` + `unlockpt`), with a default window
/// size the client may change through the API's `resize`.
#[cfg(target_os = "linux")]
pub(crate) fn open_terminal() -> Result<Terminal, String> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if master < 0 {
        return Err(format!(
            "cannot open a pty inside the container ({})",
            std::io::Error::last_os_error()
        ));
    }
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    if unsafe { libc::grantpt(master.as_raw_fd()) } != 0 {
        return Err(format!(
            "cannot grant the pty ({})",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::unlockpt(master.as_raw_fd()) } != 0 {
        return Err(format!(
            "cannot unlock the pty ({})",
            std::io::Error::last_os_error()
        ));
    }
    let name = unsafe { libc::ptsname(master.as_raw_fd()) };
    if name.is_null() {
        return Err(format!(
            "cannot name the pty ({})",
            std::io::Error::last_os_error()
        ));
    }
    let path = unsafe { std::ffi::CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned();
    let slave = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|err| format!("cannot open the pty's slave '{path}' ({err})"))?;
    // A default window: 80x24, which is what a client that never resizes expects.
    let size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
    Ok(Terminal {
        master: std::fs::File::from(master),
        slave: Some(slave),
    })
}

/// Relay the pty to this process's own stdin/stdout until the command's end.
///
/// The client is on the other side of the harness's socket, so what this process reads on stdin is what
/// the operator typed and what it writes on stdout is what the terminal printed. The loop ends when the
/// master reports the last slave closed (`EIO` on Linux, which is the terminal's own way of saying
/// "nobody is on the pty any more"), which is also when the command has finished.
#[cfg(target_os = "linux")]
pub(crate) fn relay_terminal(terminal: &Terminal, size_file: &std::path::Path) {
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsRawFd as _;

    let mut master = match terminal.master.try_clone() {
        Ok(master) => master,
        Err(_) => return,
    };
    let mut input = std::io::stdin();
    let mut output = std::io::stdout();
    let mut buffer = [0u8; 8192];
    let mut open_stdin = true;
    let mut applied_size = String::new();
    loop {
        // The terminal's size, when the client has changed it. `SIGWINCH` interrupts the poll below (its
        // default action is to be ignored), so this runs on every wake-up — and a size that has not
        // changed is read once and then left alone.
        if let Ok(wanted) = std::fs::read_to_string(size_file) {
            let wanted = wanted.trim().to_string();
            if wanted != applied_size {
                let mut parts = wanted.split_whitespace();
                let rows = parts
                    .next()
                    .and_then(|value| value.parse::<u16>().ok())
                    .unwrap_or(24);
                let columns = parts
                    .next()
                    .and_then(|value| value.parse::<u16>().ok())
                    .unwrap_or(80);
                let size = libc::winsize {
                    ws_row: rows,
                    ws_col: columns,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                };
                unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
                applied_size = wanted;
            }
        }
        let mut fds = [
            libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: if open_stdin { libc::POLLIN } else { 0 },
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, 200) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            match master.read(&mut buffer) {
                // EIO: the last slave is closed and the command has nothing more to say.
                Ok(0) | Err(_) => return,
                Ok(read) => {
                    if output.write_all(&buffer[..read]).is_err() || output.flush().is_err() {
                        return;
                    }
                }
            }
        }
        if open_stdin && fds[1].revents & libc::POLLIN != 0 {
            match input.read(&mut buffer) {
                Ok(0) => open_stdin = false,
                Ok(read) => {
                    if master.write_all(&buffer[..read]).is_err() {
                        return;
                    }
                    let _ = master.flush();
                }
                Err(_) => open_stdin = false,
            }
        }
        // stdin that has ended: stop asking for it, but keep relaying the terminal's output.
        if open_stdin && fds[1].revents & libc::POLLHUP != 0 {
            open_stdin = false;
        }
    }
}
