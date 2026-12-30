//! The only readiness adapter. Mio owns the epoll, kqueue or Windows completion port and registrations.
use crate::telemetry::ReactorWaitStats;
use mio::{Events, Interest, Poll, Token, Waker, event::Source};
use std::cell::Cell;
use std::io;
use std::time::Instant;

/// Reserved reactor token used by `mio::Waker` to interrupt idle OS polls when
/// background executor workers complete jobs.
pub(crate) const WAKER_TOKEN: usize = usize::MAX - 1;

#[derive(Debug)]
pub(crate) struct Reactor {
    poll: Poll,
    events: Events,
    registrations: Cell<u64>,
    polls: u64,
    event_count: u64,
}

impl Reactor {
    pub fn new() -> io::Result<Self> {
        Self::with_capacity(16)
    }
    pub fn with_capacity(capacity: usize) -> io::Result<Self> {
        Ok(Self {
            poll: Poll::new()?,
            events: Events::with_capacity(capacity.clamp(16, 256)),
            registrations: Cell::new(0),
            polls: 0,
            event_count: 0,
        })
    }
    pub fn waker(&self) -> io::Result<Waker> {
        Waker::new(self.poll.registry(), Token(WAKER_TOKEN))
    }
    pub fn register(
        &self,
        source: &mut (impl Source + ?Sized),
        token: usize,
        interest: Interest,
    ) -> io::Result<()> {
        self.poll
            .registry()
            .register(source, Token(token), interest)?;
        self.registrations
            .set(self.registrations.get().saturating_add(1));
        Ok(())
    }
    #[cfg(windows)]
    pub fn reregister(
        &self,
        source: &mut dyn Source,
        token: usize,
        interest: Interest,
    ) -> io::Result<()> {
        self.poll
            .registry()
            .reregister(source, Token(token), interest)?;
        self.registrations
            .set(self.registrations.get().saturating_add(1));
        Ok(())
    }
    #[cfg(windows)]
    pub fn deregister(&self, source: &mut dyn Source) -> io::Result<()> {
        self.poll.registry().deregister(source)
    }
    #[cfg(windows)]
    pub fn take_stats(&mut self) -> ReactorWaitStats {
        let stats = self.stats();
        self.registrations.set(0);
        self.polls = 0;
        self.event_count = 0;
        stats
    }

    pub fn wait(&mut self, deadline: Instant) -> io::Result<()> {
        self.poll_until(Some(deadline))
    }
    pub fn poll_until(&mut self, deadline: Option<Instant>) -> io::Result<()> {
        loop {
            let timeout = deadline.map(|d| d.saturating_duration_since(Instant::now()));
            match self.poll.poll(&mut self.events, timeout) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(()) => {
                    self.polls = self.polls.saturating_add(1);
                    self.event_count = self
                        .event_count
                        .saturating_add(self.events.iter().count() as u64);
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
    }
    pub fn ready(&self, token: usize) -> bool {
        self.events
            .iter()
            .any(|event| event.token() == Token(token))
    }
    #[cfg(windows)]
    pub fn has_waker(&self) -> bool {
        self.events
            .iter()
            .any(|event| event.token() == Token(WAKER_TOKEN))
    }
    pub fn ready_tokens(&self, out: &mut Vec<usize>) {
        for event in &self.events {
            let tok = event.token().0;
            if tok != WAKER_TOKEN {
                out.push(tok);
            }
        }
    }
    pub fn stats(&self) -> ReactorWaitStats {
        ReactorWaitStats {
            registrations: self.registrations.get(),
            polls: self.polls,
            events: self.event_count,
        }
    }
}
