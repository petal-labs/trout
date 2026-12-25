//! SIGPIPE setup shared by scalar console output and the byte I/O runtime.
use signal_hook::SigId;
use std::io;
use std::sync::{OnceLock, atomic::AtomicBool};

// A Trout executable enters through C main, bypassing Rust's SIGPIPE setup.
// Catch SIGPIPE before the first pipe write so the syscall can return EPIPE.
// A caught disposition resets to the child's default at exec.
pub(crate) fn catch_sigpipe() -> io::Result<()> {
    static SEEN: AtomicBool = AtomicBool::new(false);
    static INSTALL: OnceLock<Result<SigId, io::ErrorKind>> = OnceLock::new();
    INSTALL
        .get_or_init(|| {
            signal_hook::flag::register(signal_hook::consts::SIGPIPE, &SEEN).map_err(|e| e.kind())
        })
        .map(|_| ())
        .map_err(Into::into)
}
