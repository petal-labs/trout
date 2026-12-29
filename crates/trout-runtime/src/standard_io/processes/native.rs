use super::super::{FileTable, Op, last_owned};
#[cfg(unix)]
use mio::net::UnixStream;
#[cfg(unix)]
use mio::{Events, Interest, Poll, Token};
use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};

#[derive(Debug, Default)]
pub(in super::super) struct Subprocesses {
    preparing: Option<Prepared>,
    resources: BTreeMap<i64, (usize, Resource)>,
}

#[derive(Debug)]
struct Prepared {
    command: Command,
    key: Option<String>,
    capture: Capture,
}

#[derive(Debug)]
enum Resource {
    Child(OwnedChild),
    In(ChildStdin),
    Out(ChildStdout),
    Err(ChildStderr),
}

#[derive(Debug)]
struct OwnedChild {
    os: Child,
    capture: Capture,
    stderr_len: usize,
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if !matches!(self.os.try_wait(), Ok(Some(_))) {
            let _ = self.os.kill();
            let _ = self.os.wait();
        }
    }
}

/// The caller supplies the entire byte budget. Drain both streams concurrently so
/// neither can block the other. Stderr grows backward and is compacted once at EOF.
#[derive(Debug, Default)]
struct Capture {
    #[cfg(unix)]
    streams: [Option<UnixStream>; 2],
    #[cfg(windows)]
    streams: [Option<io::PipeReader>; 2],
}

#[cfg(unix)]
impl Capture {
    fn pipe(&mut self, index: usize) -> io::Result<Stdio> {
        let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        self.streams[index] = Some(UnixStream::from_std(reader));
        Ok(Stdio::from(OwnedFd::from(writer)))
    }

    fn collect(&mut self, buf: &mut [u8], _child: &mut Child) -> io::Result<(usize, usize)> {
        let mut poll = Poll::new()?;
        let mut events = Events::with_capacity(2);
        for (i, stream) in self.streams.iter_mut().enumerate() {
            if let Some(stream) = stream {
                poll.registry()
                    .register(stream, Token(i), Interest::READABLE)?;
            }
        }
        let (mut front, mut back) = (0, buf.len());
        let mut chunk = [0; 8192];
        while self.streams.iter().any(Option::is_some) {
            match poll.poll(&mut events, None) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                result => result?,
            }
            for event in &events {
                let i = event.token().0;
                let Some(stream) = self.streams[i].as_mut() else {
                    continue;
                };
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => {
                            self.streams[i] = None;
                            break;
                        }
                        Ok(n) if n > back - front => return Err(ErrorKind::OutOfMemory.into()),
                        Ok(n) if i == 0 => {
                            buf[front..front + n].copy_from_slice(&chunk[..n]);
                            front += n;
                        }
                        Ok(n) => {
                            chunk[..n].reverse();
                            buf[back - n..back].copy_from_slice(&chunk[..n]);
                            back -= n;
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        let stderr_len = buf.len() - back;
        buf[back..].reverse();
        buf.copy_within(back.., front);
        Ok((front + stderr_len, stderr_len))
    }
}

#[cfg(windows)]
mod windows;

fn text(buf: &[u8]) -> io::Result<&str> {
    let s = std::str::from_utf8(buf).map_err(|_| ErrorKind::InvalidData)?;
    if s.contains('\0') {
        Err(ErrorKind::InvalidInput.into())
    } else {
        Ok(s)
    }
}
fn key(buf: &[u8]) -> io::Result<&str> {
    let s = text(buf)?;
    if s.is_empty() || s.contains('=') {
        Err(ErrorKind::InvalidInput.into())
    } else {
        Ok(s)
    }
}
fn status(s: ExitStatus) -> i64 {
    #[cfg(unix)]
    return i64::from(s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0)));
    // Keep Win32 exception codes out of the negative Trout error range.
    #[cfg(windows)]
    return i64::from(s.code().expect("Windows exit code") as u32);
}

impl Prepared {
    fn new(mut command: Command, modes: i64) -> io::Result<Self> {
        let capture_mode = modes & 64 != 0;
        let status_mode = modes & 128 != 0;
        let mut capture = Capture::default();
        for i in 0..3 {
            // 0 = unspecified, 1 = inherit, 2 = piped, 3 = null.
            let mode = (modes >> (2 * i)) & 3;
            let stream = match (mode, i) {
                (0 | 2, 1 | 2) if capture_mode => capture.pipe(i - 1)?,
                (0 | 2, 0) if capture_mode => Stdio::null(),
                (2, _) if status_mode => Stdio::null(),
                (2, _) => Stdio::piped(),
                (3, _) => Stdio::null(),
                _ => Stdio::inherit(),
            };
            match i {
                0 => command.stdin(stream),
                1 => command.stdout(stream),
                _ => command.stderr(stream),
            };
        }
        Ok(Self {
            command,
            key: None,
            capture,
        })
    }
    fn setting(&mut self, op: Op, buf: &[u8]) -> io::Result<()> {
        match op {
            Op::ProcessArg => {
                self.command.arg(text(buf)?);
            }
            Op::ProcessCwd => {
                self.command.current_dir(text(buf)?);
            }
            Op::ProcessEnvClear => {
                self.command.env_clear();
            }
            Op::ProcessEnvRemove => {
                self.command.env_remove(key(buf)?);
            }
            Op::ProcessEnvKey => self.key = Some(key(buf)?.to_owned()),
            Op::ProcessEnvValue => {
                self.command
                    .env(self.key.take().ok_or(ErrorKind::InvalidInput)?, text(buf)?);
            }
            _ => return Err(ErrorKind::InvalidInput.into()),
        }
        Ok(())
    }
}

impl Subprocesses {
    pub(in super::super) fn close(&mut self, id: i64) -> bool {
        self.resources.remove(&id).is_some()
    }
    pub(in super::super) fn len(&self) -> usize {
        self.resources.len()
    }
    pub(in super::super) fn last_owned(&self, start: usize, extent: usize) -> Option<i64> {
        last_owned(&self.resources, start, extent)
    }
    fn resource(&mut self, id: i64) -> io::Result<&mut Resource> {
        self.resources
            .get_mut(&id)
            .map(|(_, r)| r)
            .ok_or_else(|| ErrorKind::InvalidInput.into())
    }
    fn child(&mut self, id: i64) -> io::Result<&mut OwnedChild> {
        if let Resource::Child(c) = self.resource(id)? {
            Ok(c)
        } else {
            Err(ErrorKind::InvalidInput.into())
        }
    }
    pub(super) fn output(&mut self, op: Op, buf: &mut [u8], id: i64) -> io::Result<i64> {
        let n = match (op, self.resource(id)?) {
            (Op::ProcessPipeRead, Resource::Out(r)) => r.read(buf)?,
            (Op::ProcessPipeRead, Resource::Err(r)) => r.read(buf)?,
            (Op::ProcessCapture, Resource::Child(c)) => {
                let (n, stderr_len) = c.capture.collect(buf, &mut c.os)?;
                c.stderr_len = stderr_len;
                n
            }
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        Ok(n as i64)
    }
}

impl FileTable {
    fn register_process(&mut self, r: Resource, owner: usize) -> io::Result<i64> {
        let id = self.services.new_id().ok_or(ErrorKind::OutOfMemory)?;
        self.subprocesses().resources.insert(id, (owner, r));
        if let Some(scope) = &mut self.services.scope {
            scope.acquired(id);
        }
        Ok(id)
    }
    pub(super) fn native_process_input(
        &mut self,
        op: Op,
        buf: &[u8],
        arg: i64,
        owner: usize,
    ) -> io::Result<i64> {
        match op {
            Op::ProcessBegin => {
                self.subprocesses().preparing = None;
                let program = text(buf)?;
                #[cfg(windows)]
                if std::path::Path::new(program)
                    .extension()
                    .is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
                    })
                {
                    // These invoke a command interpreter with different quoting rules.
                    return Err(ErrorKind::Unsupported.into());
                }
                let mut command = Command::new(program);
                self.environment.apply(&mut command);
                self.subprocesses().preparing = Some(Prepared::new(command, arg)?);
                Ok(0)
            }
            Op::ProcessArg
            | Op::ProcessCwd
            | Op::ProcessEnvKey
            | Op::ProcessEnvValue
            | Op::ProcessEnvRemove
            | Op::ProcessEnvClear => {
                let mut p = self
                    .subprocesses()
                    .preparing
                    .take()
                    .ok_or(ErrorKind::InvalidInput)?;
                p.setting(op, buf)?;
                self.subprocesses().preparing = Some(p);
                Ok(0)
            }
            Op::ProcessSpawn => {
                let mut p = self
                    .subprocesses()
                    .preparing
                    .take()
                    .ok_or(ErrorKind::InvalidInput)?;
                let os = p.command.spawn()?;
                self.register_process(
                    Resource::Child(OwnedChild {
                        os,
                        capture: p.capture,
                        stderr_len: 0,
                    }),
                    owner,
                )
            }
            Op::ProcessId => Ok(i64::from(std::process::id())),
            Op::ProcessChildId => Ok(i64::from(self.subprocesses().child(arg)?.os.id())),
            Op::ProcessWait => self.subprocesses().child(arg)?.os.wait().map(status),
            Op::ProcessTryWait => Ok(self
                .subprocesses()
                .child(arg)?
                .os
                .try_wait()?
                .map_or(super::super::IO_PENDING, status)),
            Op::ProcessKill => self.subprocesses().child(arg)?.os.kill().map(|()| 0),
            Op::ProcessTakeStdin | Op::ProcessTakeStdout | Op::ProcessTakeStderr => {
                let Some((owner, Resource::Child(child))) =
                    self.subprocesses().resources.get_mut(&arg)
                else {
                    return Err(ErrorKind::InvalidInput.into());
                };
                let owner = *owner;
                let pipe = match op {
                    Op::ProcessTakeStdin => child.os.stdin.take().map(Resource::In),
                    Op::ProcessTakeStdout => child.os.stdout.take().map(Resource::Out),
                    _ => child.os.stderr.take().map(Resource::Err),
                }
                .ok_or(ErrorKind::InvalidInput)?;
                self.register_process(pipe, owner)
            }
            Op::ProcessPipeWrite => match self.subprocesses().resource(arg)? {
                Resource::In(w) => w.write(buf).map(|n| n as i64),
                _ => Err(ErrorKind::InvalidInput.into()),
            },
            Op::ProcessPipeClose => {
                if !self.subprocesses().close(arg) {
                    return Err(ErrorKind::InvalidInput.into());
                }
                if let Some(scope) = &mut self.services.scope {
                    scope.released(arg);
                }
                Ok(0)
            }
            Op::ProcessCaptureStderrLen => Ok(self.subprocesses().child(arg)?.stderr_len as i64),
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }
}
