//! Interactive terminal primitives: raw mode, window size and polled stdin.
//! Raw mode is process-global. The original settings are restored by an explicit
//! leave, pool release, trap, `process::exit`, or a terminating signal that the
//! program does not itself listen for.
#[cfg(unix)]
pub(crate) use unix::*;

#[cfg(not(unix))]
pub(crate) use other::*;

/// Packs a terminal size into the non-negative status returned by the size op.
pub(crate) fn pack_size(cols: u16, rows: u16) -> i64 {
    (i64::from(cols) << 16) | i64::from(rows)
}

static EXIT_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Restores the terminal before the process exits. Reached through a hook set
/// by `enter_raw` so programs that never use the terminal don't link its code.
pub(crate) fn restore_on_exit() {
    if let Some(hook) = EXIT_HOOK.get() {
        hook();
    }
}

#[cfg(not(unix))]
mod other {
    use std::io;

    pub fn enter_raw(_: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn leave_raw() {}
    pub fn size() -> io::Result<(u16, u16)> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn read_ready(_: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn stdin_is_tty() -> bool {
        false
    }
}

#[cfg(unix)]
mod unix {
    use rustix::{
        event::{PollFd, PollFlags, Timespec, poll},
        io::Errno,
        stdio::{stderr, stdin, stdout},
        termios::{OptionalActions, Termios, isatty, tcgetattr, tcgetwinsize, tcsetattr},
    };
    use signal_hook::{
        SigId,
        consts::{SIGHUP, SIGINT, SIGTERM},
        low_level::{self, emulate_default_handler},
    };
    use std::io::{self, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::{
        Mutex, MutexGuard,
        atomic::{AtomicU8, Ordering},
    };

    struct Active {
        original: Termios,
        // Writing here wakes the watcher thread so it can exit.
        stop: UnixStream,
        // Written to stdout on restore, e.g. to leave the alternate screen.
        reset: Vec<u8>,
        registrations: Vec<SigId>,
    }

    static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);
    // Bit n is set once the program has called `signal::listen` for signal id n.
    static LISTENING: AtomicU8 = AtomicU8::new(0);

    fn active() -> MutexGuard<'static, Option<Active>> {
        ACTIVE.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn errno(e: Errno) -> io::Error {
        io::Error::from_raw_os_error(e.raw_os_error())
    }

    pub fn note_listener(id: i64) {
        if let Ok(bit @ 0..=7) = u8::try_from(id) {
            LISTENING.fetch_or(1 << bit, Ordering::SeqCst);
        }
    }

    pub fn stdin_is_tty() -> bool {
        isatty(stdin())
    }

    pub fn enter_raw(reset: &[u8]) -> io::Result<()> {
        if !stdin_is_tty() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let _ = super::EXIT_HOOK.set(leave_raw);
        let mut state = active();
        if state.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let original = tcgetattr(stdin()).map_err(errno)?;
        let mut raw = original.clone();
        raw.make_raw();
        // Pipes rather than an iterator backend keep this off the always-linked path.
        let stop = UnixStream::pair()?;
        let mut watched = Vec::new();
        let mut registrations = Vec::new();
        for (id, sig) in [SIGINT, SIGTERM, SIGHUP].into_iter().enumerate() {
            let (read, write) = UnixStream::pair()?;
            read.set_nonblocking(true)?;
            write.set_nonblocking(true)?;
            registrations.push(low_level::pipe::register(sig, write)?);
            watched.push((id as u8, sig, read));
        }
        tcsetattr(stdin(), OptionalActions::Now, &raw).map_err(errno)?;
        let stop_read = stop.0;
        std::thread::Builder::new()
            .name("trout-tty-restore".into())
            .spawn(move || watch(&stop_read, &watched))?;
        *state = Some(Active {
            original,
            stop: stop.1,
            registrations,
            reset: reset.to_vec(),
        });
        Ok(())
    }

    /// Idempotent and callable from any thread.
    pub fn leave_raw() {
        if let Some(active) = active().take() {
            let _ = tcsetattr(stdin(), OptionalActions::Now, &active.original);
            let mut rest = active.reset.as_slice();
            while !rest.is_empty() {
                match rustix::io::write(stdout(), rest) {
                    Ok(n) if n > 0 => rest = &rest[n..],
                    Err(Errno::INTR) => {}
                    _ => break,
                }
            }
            let _ = (&active.stop).write_all(&[0]);
            for id in active.registrations {
                low_level::unregister(id);
            }
        }
    }

    fn watch(stop: &UnixStream, watched: &[(u8, i32, UnixStream)]) {
        loop {
            let mut fds = vec![PollFd::new(stop, PollFlags::IN)];
            fds.extend(
                watched
                    .iter()
                    .map(|(_, _, r)| PollFd::new(r, PollFlags::IN)),
            );
            match poll(&mut fds, None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(_) => return,
            }
            if !fds[0].revents().is_empty() {
                return;
            }
            for (fd, (id, sig, read)) in fds[1..].iter().zip(watched) {
                if !fd.revents().contains(PollFlags::IN) {
                    continue;
                }
                let _ = (&*read).read(&mut [0; 16]);
                leave_raw();
                // A program that listens for the signal restores the terminal itself.
                if LISTENING.load(Ordering::SeqCst) & (1 << id) == 0 {
                    let _ = emulate_default_handler(*sig);
                }
            }
        }
    }

    pub fn size() -> io::Result<(u16, u16)> {
        let fd = [stdout(), stderr(), stdin()]
            .into_iter()
            .find(|fd| isatty(fd))
            .ok_or(io::ErrorKind::Unsupported)?;
        let size = tcgetwinsize(fd).map_err(errno)?;
        Ok((size.ws_col, size.ws_row))
    }

    /// Reads at least one byte, or fails with `WouldBlock` when none is ready.
    pub fn read_ready(buf: &mut [u8]) -> io::Result<usize> {
        if !stdin_is_tty() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let fd = stdin();
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        match poll(&mut fds, Some(&zero)) {
            Ok(0) => return Err(io::ErrorKind::WouldBlock.into()),
            Ok(_) => {}
            Err(Errno::INTR) => return Err(io::ErrorKind::Interrupted.into()),
            Err(e) => return Err(errno(e)),
        }
        rustix::io::read(fd, buf).map_err(errno)
    }
}
