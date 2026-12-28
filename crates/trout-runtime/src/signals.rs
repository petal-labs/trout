//! Async-signal-safe notifications for the native reactor. The signal handler
//! only writes a byte. Registration, polling and cleanup run on the Trout thread.
use signal_hook::{
    SigId,
    consts::{SIGHUP, SIGINT, SIGTERM},
    low_level,
};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::{
    fd::{AsRawFd, RawFd},
    unix::net::UnixStream,
};
use std::time::Instant;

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
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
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

    /// The descriptor a listened signal makes readable, for the network reactor.
    pub fn fd(&self, id: i64) -> RawFd {
        self.0[&id].read.as_raw_fd()
    }

    /// Blocks until one of `ids` has a pending notification or `end` passes. Without the
    /// network, signals are the only descriptors a wait can be on, so this needs no reactor.
    pub fn wait(&self, ids: &[i64], end: Option<Instant>) -> io::Result<()> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let mut fds: Vec<_> = ids
            .iter()
            .map(|id| PollFd::new(&self.0[id].read, PollFlags::IN))
            .collect();
        // poll(2) takes whole milliseconds in a C int. A longer wait returns early, and every
        // caller retries its operation and waits again.
        let longest = std::time::Duration::from_millis(i32::MAX as u64);
        loop {
            let timeout = end
                .map(|end| {
                    Timespec::try_from(end.saturating_duration_since(Instant::now()).min(longest))
                })
                .transpose()
                .map_err(|_| io::ErrorKind::InvalidInput)?;
            match poll(&mut fds, timeout.as_ref()) {
                Err(rustix::io::Errno::INTR) => continue,
                result => return result.map(drop).map_err(io::Error::from),
            }
        }
    }
}
