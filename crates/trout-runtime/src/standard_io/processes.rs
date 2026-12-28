//! Subprocess dispatch. Only the standard module can stage a command. Its setup
//! and spawn run synchronously, with no user callbacks or scheduling points.
use super::{FileTable, Op};
use std::io::{self, ErrorKind};

const OPS: &[(Op, &str)] = &[
    (Op::ProcessBegin, "begin"),
    (Op::ProcessArg, "arg"),
    (Op::ProcessEnvKey, "env_key"),
    (Op::ProcessEnvValue, "env_value"),
    (Op::ProcessEnvRemove, "env_remove"),
    (Op::ProcessEnvClear, "env_clear"),
    (Op::ProcessCwd, "cwd"),
    (Op::ProcessSpawn, "spawn"),
    (Op::ProcessId, "id"),
    (Op::ProcessExit, "exit"),
    (Op::ProcessChildId, "child_id"),
    (Op::ProcessWait, "wait"),
    (Op::ProcessTryWait, "try_wait"),
    (Op::ProcessKill, "kill"),
    (Op::ProcessTakeStdin, "take_stdin"),
    (Op::ProcessTakeStdout, "take_stdout"),
    (Op::ProcessTakeStderr, "take_stderr"),
    (Op::ProcessPipeRead, "pipe_read"),
    (Op::ProcessPipeWrite, "pipe_write"),
    (Op::ProcessPipeClose, "pipe_close"),
    (Op::ProcessCapture, "capture"),
    (Op::ProcessCaptureStderrLen, "capture_stderr_len"),
];

pub(super) fn named(name: &str) -> Option<Op> {
    let suffix = name.strip_prefix("core::process_")?;
    OPS.iter().find(|(_, s)| *s == suffix).map(|(op, _)| *op)
}

pub(super) fn operation(code: i64) -> Option<Op> {
    let index = code.checked_sub(Op::ProcessBegin as i64)?;
    OPS.get(usize::try_from(index).ok()?).map(|(op, _)| *op)
}

#[cfg(unix)]
mod native;
#[cfg(unix)]
pub(super) use native::Subprocesses;

#[cfg(not(unix))]
#[derive(Debug, Default)]
pub(super) struct Subprocesses;
#[cfg(not(unix))]
impl Subprocesses {
    pub(super) fn close(&mut self, _: i64) -> bool {
        false
    }
    pub(super) fn len(&self) -> usize {
        0
    }
    pub(super) fn last_owned(&self, _: usize, _: usize) -> Option<i64> {
        None
    }
}

impl FileTable {
    pub(super) fn process_input(
        &mut self,
        op: Op,
        buf: &[u8],
        arg: i64,
        owner: usize,
    ) -> io::Result<i64> {
        if self.virtual_fs.is_some() {
            return Err(ErrorKind::Unsupported.into());
        }
        if op == Op::ProcessExit && cfg!(any(unix, target_os = "wasi")) {
            let code = u8::try_from(arg).unwrap_or(1);
            crate::tty::restore_on_exit();
            std::process::exit(i32::from(code));
        }
        #[cfg(unix)]
        return self.native_process_input(op, buf, arg, owner);
        #[cfg(not(unix))]
        {
            let _ = (buf, owner);
            Err(ErrorKind::Unsupported.into())
        }
    }
    pub(super) fn process_output(&mut self, op: Op, buf: &mut [u8], arg: i64) -> io::Result<i64> {
        if self.virtual_fs.is_some() {
            return Err(ErrorKind::Unsupported.into());
        }
        #[cfg(unix)]
        return self.subprocesses.output(op, buf, arg);
        #[cfg(not(unix))]
        {
            let _ = (op, buf, arg);
            Err(ErrorKind::Unsupported.into())
        }
    }
}
