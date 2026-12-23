//! A nonblocking connect, partial request write, and response read share one registration.
use crate::reactor::Reactor;
use mio::{Interest, net::TcpStream};
use std::{
    io::{self, ErrorKind, Read, Write},
    net::SocketAddr,
};

#[derive(Debug)]
pub(super) struct Exchange {
    stream: TcpStream,
    request: Vec<u8>,
    sent: usize,
    response: Vec<u8>,
    max_response: usize,
}
impl Exchange {
    pub fn start(
        reactor: &Reactor,
        addr: SocketAddr,
        token: usize,
        path: &str,
        max_body: usize,
    ) -> io::Result<Self> {
        let mut stream = TcpStream::connect(addr)?;
        reactor.register(&mut stream, token, Interest::READABLE | Interest::WRITABLE)?;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .into_bytes();
        // Bound protocol overhead separately from the caller's body budget.
        const MAX_HEADER: usize = 64 * 1024;
        Ok(Self {
            stream,
            request,
            sent: 0,
            response: Vec::new(),
            max_response: max_body.saturating_add(MAX_HEADER),
        })
    }
    pub fn advance(&mut self) -> io::Result<Option<Vec<u8>>> {
        if let Some(error) = self.stream.take_error()? {
            return Err(error);
        }
        while self.sent < self.request.len() {
            match self.stream.write(&self.request[self.sent..]) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => self.sent += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        let mut buffer = [0; 4096];
        loop {
            match self.stream.read(&mut buffer) {
                Ok(0) => return Ok(Some(std::mem::take(&mut self.response))),
                Ok(n) if n <= self.max_response.saturating_sub(self.response.len()) => {
                    self.response.extend_from_slice(&buffer[..n])
                }
                Ok(_) => return Err(ErrorKind::OutOfMemory.into()),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }
}
