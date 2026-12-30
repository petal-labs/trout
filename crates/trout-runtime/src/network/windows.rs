//! Mio associates a Windows socket with one selector for its lifetime. Keep
//! that selector with the network table, including across task handoffs.
use super::{Entry, Socket};
use crate::{reactor::Reactor, telemetry::ReactorWaitStats};
use mio::{Interest, event::Source};
use std::{collections::BTreeMap, io, time::Instant};

#[derive(Debug)]
pub(super) struct Selector {
    reactor: Reactor,
    waker: std::sync::Arc<mio::Waker>,
    // None means an edge was delivered and the next wait must rearm it.
    registered: BTreeMap<i64, Option<Interest>>,
    tokens: Vec<usize>,
}

fn source(entry: &mut Entry) -> io::Result<&mut dyn Source> {
    match &mut entry.socket {
        Socket::Listener(s) => Ok(s),
        Socket::Stream(s) => Ok(s),
        Socket::Udp(s) => Ok(s),
        Socket::Tls(t) => t.source(),
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}

impl Selector {
    pub(super) fn new(capacity: usize) -> io::Result<Self> {
        let reactor = Reactor::with_capacity(capacity)?;
        let waker = std::sync::Arc::new(reactor.waker()?);
        Ok(Self {
            reactor,
            waker,
            registered: BTreeMap::new(),
            tokens: Vec::new(),
        })
    }

    /// A poll returning at the deadline need not have delivered this socket.
    pub(super) fn delivered(&self, id: i64) -> bool {
        matches!(self.registered.get(&id), Some(None))
    }

    pub(super) fn wait(
        &mut self,
        entries: &mut BTreeMap<i64, Entry>,
        interests: &BTreeMap<i64, Interest>,
        end: Option<Instant>,
        mut ready_out: Option<&mut Vec<usize>>,
        wake_sinks: &[std::sync::Arc<dyn crate::services::WakeSink>],
    ) -> io::Result<ReactorWaitStats> {
        // A cancelled waiter can leave its socket open. Remove its interest
        // before polling for another task. Closed sockets deregister on drop.
        let retired: Vec<_> = self
            .registered
            .keys()
            .copied()
            .filter(|id| !interests.contains_key(id))
            .collect();
        for id in retired {
            if let Some(entry) = entries.get_mut(&id) {
                self.reactor.deregister(source(entry)?)?;
            }
            self.registered.remove(&id);
        }
        for (&id, &interest) in interests {
            let entry = entries.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
            match self.registered.get(&id) {
                Some(Some(previous)) if *previous == interest => continue,
                Some(_) => self
                    .reactor
                    .reregister(source(entry)?, id as usize, interest)?,
                None => self
                    .reactor
                    .register(source(entry)?, id as usize, interest)?,
            }
            self.registered.insert(id, Some(interest));
        }
        let mut armed = 0usize;
        if !wake_sinks.is_empty() {
            let waker = std::sync::Arc::clone(&self.waker);
            let trigger: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
                let _ = waker.wake();
            });
            for sink in wake_sinks {
                if sink.arm(std::sync::Arc::clone(&trigger)) {
                    for prev in &wake_sinks[..armed] {
                        prev.disarm();
                    }
                    return Ok(self.reactor.take_stats());
                }
                armed += 1;
            }
        }
        let loop_res = loop {
            if let Err(e) = self.reactor.poll_until(end) {
                break Err(e);
            }
            self.tokens.clear();
            self.reactor.ready_tokens(&mut self.tokens);
            let mut ready = self.reactor.has_waker() || wake_sinks.iter().any(|s| s.has_pending());
            for &token in &self.tokens {
                // Tokens are monotone resource IDs, never raw socket values
                // or task slots that Windows/the scheduler can reuse.
                if let Some(state) = self.registered.get_mut(&(token as i64)) {
                    *state = None;
                    ready = true;
                    if let Some(out) = &mut ready_out {
                        out.push(token);
                    }
                }
            }
            if ready || end.is_some_and(|deadline| Instant::now() >= deadline) {
                break Ok(self.reactor.take_stats());
            }
        };
        for sink in &wake_sinks[..armed] {
            sink.disarm();
        }
        loop_res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::Network;
    use crate::services::NetSlot;
    use mio::net::UdpSocket;
    use std::time::Duration;

    #[test]
    fn idle_registrations_survive_timeout_without_duplicates_and_ignore_retired_tokens() {
        let mut net = Network::default();
        let mut endpoints = Vec::new();
        for id in 1..=64 {
            let udp = UdpSocket::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            endpoints.push(udp.local_addr().unwrap());
            net.insert(id, 0, Socket::Udp(udp));
        }
        let all: Vec<_> = (1..=64).map(|id| (id, false)).collect();
        for expected in [64, 0] {
            let stats = net
                .wait(
                    &all,
                    Some(Instant::now() + Duration::from_millis(10)),
                    None,
                    &[],
                )
                .unwrap();
            assert_eq!(stats.registrations, expected);
            assert_eq!(stats.events, 0);
            assert!(!net.selector.as_ref().unwrap().delivered(64));
        }
        // A packet queued for an old scope cannot wake the next one.
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.send_to(b"retired", endpoints[0]).unwrap();
        sender.send_to(b"current", endpoints[63]).unwrap();
        let mut tokens = Vec::new();
        net.wait(
            &[(64, false)],
            Some(Instant::now() + Duration::from_secs(5)),
            Some(&mut tokens),
            &[],
        )
        .unwrap();
        assert_eq!(tokens, [64]);
        let selector = net.selector.as_ref().unwrap();
        assert!(selector.delivered(64));
        assert!(!selector.delivered(1));
        for id in 1..=64 {
            assert!(net.close(id));
        }
        assert!(net.selector.is_none());
    }
}
