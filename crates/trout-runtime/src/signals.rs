//! Async-signal-safe notifications for the native reactor. The signal handler
//! only writes a byte. Registration, polling and cleanup run on the Trout thread.
use crate::reactor::Reactor;
use mio::{Interest, unix::SourceFd};
use signal_hook::{
    SigId,
    consts::{SIGHUP, SIGINT, SIGTERM, SIGWINCH},
    low_level,
};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::{fd::AsRawFd, unix::net::UnixStream};

#[derive(Debug)]
struct Listener {
    read: UnixStream,
    registration: SigId,
}

impl Drop for Listener {
    fn drop(&mut self) {
        low_level::unregister(self.registration);
    }
}

#[derive(Debug, Default)]
pub(crate) struct Signals(BTreeMap<i64, Listener>);

impl Signals {
    pub fn listen(&mut self, id: i64) -> io::Result<()> {
        let std::collections::btree_map::Entry::Vacant(entry) = self.0.entry(id) else {
            return Ok(());
        };
        let sig = match id {
            0 => SIGINT,
            1 => SIGTERM,
            2 => SIGHUP,
            3 => SIGWINCH,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        crate::tty::note_listener(id);
        let (read, write) = UnixStream::pair()?;
        read.set_nonblocking(true)?;
        write.set_nonblocking(true)?;
        let registration = low_level::pipe::register(sig, write)?;
        entry.insert(Listener { read, registration });
        Ok(())
    }

    pub fn receive(&self, id: i64) -> io::Result<()> {
        (&self.0[&id].read).read_exact(&mut [0])
    }

    pub fn register(&self, reactor: &Reactor, id: i64) -> io::Result<()> {
        let fd = self.0[&id].read.as_raw_fd();
        reactor.register(
            &mut SourceFd(&fd),
            usize::MAX - id as usize,
            Interest::READABLE,
        )
    }
}
