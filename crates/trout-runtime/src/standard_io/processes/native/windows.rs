//! Anonymous Windows pipes cannot be polled by Mio. Bound the queue as well as
//! the caller's buffer, and reap on errors before joining any blocked reader.
use super::{Capture, Child, ErrorKind, Read, Stdio, io};
use std::{sync::mpsc, thread};

impl Capture {
    pub(super) fn pipe(&mut self, index: usize) -> io::Result<Stdio> {
        let (reader, writer) = io::pipe()?;
        self.streams[index] = Some(reader);
        Ok(writer.into())
    }

    pub(super) fn collect(
        &mut self,
        buf: &mut [u8],
        child: &mut Child,
    ) -> io::Result<(usize, usize)> {
        thread::scope(|scope| {
            let result = (|| {
                let (tx, rx) = mpsc::sync_channel(2);
                for (index, reader) in self.streams.iter_mut().enumerate() {
                    let Some(mut reader) = reader.take() else {
                        continue;
                    };
                    let tx = tx.clone();
                    thread::Builder::new().spawn_scoped(scope, move || {
                        let mut bytes = [0; 8192];
                        loop {
                            match reader.read(&mut bytes) {
                                Ok(0) => break,
                                Ok(n) => {
                                    if tx.send(Ok((index, bytes, n))).is_err() {
                                        break;
                                    }
                                }
                                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                                Err(e) => {
                                    let _ = tx.send(Err(e));
                                    break;
                                }
                            }
                        }
                    })?;
                }
                drop(tx);
                let (mut front, mut back) = (0, buf.len());
                for message in rx {
                    let (index, mut bytes, n) = message?;
                    if n > back - front {
                        return Err(ErrorKind::OutOfMemory.into());
                    }
                    if index == 0 {
                        buf[front..front + n].copy_from_slice(&bytes[..n]);
                        front += n;
                    } else {
                        bytes[..n].reverse();
                        buf[back - n..back].copy_from_slice(&bytes[..n]);
                        back -= n;
                    }
                }
                let stderr_len = buf.len() - back;
                buf[back..].reverse();
                buf.copy_within(back.., front);
                Ok((front + stderr_len, stderr_len))
            })();
            if result.is_err() {
                let _ = child.kill();
                let _ = child.wait();
            }
            result
        })
    }
}
