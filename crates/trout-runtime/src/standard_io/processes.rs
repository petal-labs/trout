//! Subprocess dispatch. Only the standard module can stage a command. Its setup
//! and spawn run synchronously, with no user callbacks or scheduling points.
#[cfg(any(unix, windows))]
use super::{CoreCtx, Subsystem, SubsystemState};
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

#[cfg(any(unix, windows))]
mod native;
#[cfg(any(unix, windows))]
pub(super) use native::Subprocesses;

// Native process handles are released with their owner.
#[cfg(any(unix, windows))]
impl SubsystemState for Subprocesses {
    fn subsystem(&self) -> Subsystem {
        Subsystem::Process
    }
    fn last_owned(&self, start: usize, extent: usize) -> Option<i64> {
        Subprocesses::last_owned(self, start, extent)
    }
    fn close(&mut self, core: &mut CoreCtx<'_>, id: i64) -> bool {
        if !Subprocesses::close(self, id) {
            return false;
        }
        core.released(id);
        true
    }
    fn active(&self) -> usize {
        self.len()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

impl FileTable {
    /// The subprocess slot, created by the first process op.
    #[cfg(any(unix, windows))]
    fn subprocesses(&mut self) -> &mut Subprocesses {
        self.slots.get_or_insert()
    }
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
        if op == Op::ProcessExit && cfg!(any(unix, windows, target_os = "wasi")) {
            let code = u8::try_from(arg).unwrap_or(1);
            std::process::exit(i32::from(code));
        }
        #[cfg(any(unix, windows))]
        return self.native_process_input(op, buf, arg, owner);
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (buf, owner);
            Err(ErrorKind::Unsupported.into())
        }
    }
    pub(super) fn process_output(&mut self, op: Op, buf: &mut [u8], arg: i64) -> io::Result<i64> {
        if self.virtual_fs.is_some() {
            return Err(ErrorKind::Unsupported.into());
        }
        #[cfg(any(unix, windows))]
        return self.subprocesses().output(op, buf, arg);
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (op, buf, arg);
            Err(ErrorKind::Unsupported.into())
        }
    }
}
