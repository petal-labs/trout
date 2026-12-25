//! The only readiness adapter. Mio owns the epoll/kqueue descriptor and registrations.
use mio::{Events, Interest, Poll, Token, event::Source};
use std::io;
use std::time::Instant;

pub(crate) struct Reactor {
    poll: Poll,
    events: Events,
}

impl Reactor {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            poll: Poll::new()?,
            events: Events::with_capacity(16),
        })
    }
    pub fn register(
        &self,
        source: &mut impl Source,
        token: usize,
        interest: Interest,
    ) -> io::Result<()> {
        self.poll
            .registry()
            .register(source, Token(token), interest)
    }
    pub fn wait(&mut self, deadline: Instant) -> io::Result<()> {
        self.poll_until(Some(deadline))
    }
    pub fn poll_until(&mut self, deadline: Option<Instant>) -> io::Result<()> {
        loop {
            let timeout = deadline.map(|d| d.saturating_duration_since(Instant::now()));
            match self.poll.poll(&mut self.events, timeout) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
    pub fn ready(&self, token: usize) -> bool {
        self.events
            .iter()
            .any(|event| event.token() == Token(token))
    }
}
