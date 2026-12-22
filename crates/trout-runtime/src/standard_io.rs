//! Scalar and byte-buffer operations shared by both native backends and MIR.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
enum OpenFile {
    Host(File),
    Virtual {
        path: PathBuf,
        offset: usize,
        writable: bool,
    },
}
#[derive(Debug, Default)]
pub struct FileTable {
    files: BTreeMap<i64, (usize, OpenFile)>,
    next: i64,
    events: Vec<(i64, i64)>,
    /// A simulated process has its own directory tree and handle namespace.
    virtual_files: Option<BTreeMap<PathBuf, Vec<u8>>>,
}
impl FileTable {
    pub fn simulated() -> Self {
        Self {
            virtual_files: Some(BTreeMap::new()),
            ..Self::default()
        }
    }
    pub fn simulated_files(&self) -> Option<&BTreeMap<PathBuf, Vec<u8>>> {
        self.virtual_files.as_ref()
    }
    pub fn active(&self) -> usize {
        self.files.len()
    }
    fn path(bytes: &[u8]) -> Option<&Path> {
        let text = std::str::from_utf8(bytes).ok()?;
        (!text.is_empty() && !text.contains('\0')).then_some(Path::new(text))
    }
    fn virtual_path(path: &Path) -> PathBuf {
        let mut out = PathBuf::from("/");
        for part in path.components() {
            match part {
                Component::Normal(s) => out.push(s),
                Component::ParentDir => {
                    out.pop();
                }
                _ => {}
            }
        }
        out
    }
    pub fn open(&mut self, bytes: &[u8], write: bool, owner: usize) -> Option<i64> {
        let path = Self::path(bytes)?;
        let id = self.next.checked_add(1)?;
        let file = if let Some(fs) = &mut self.virtual_files {
            let path = Self::virtual_path(path);
            if write {
                fs.insert(path.clone(), Vec::new());
            } else if !fs.contains_key(&path) {
                return None;
            }
            OpenFile::Virtual {
                path,
                offset: 0,
                writable: write,
            }
        } else {
            OpenFile::Host(
                if write {
                    File::create(path)
                } else {
                    File::open(path)
                }
                .ok()?,
            )
        };
        self.next = id;
        if self.virtual_files.is_some() {
            self.events.push((if write { 1 } else { 0 }, id));
        }
        self.files.insert(id, (owner, file));
        Some(id)
    }
    pub fn release(&mut self, start: usize, extent: usize) {
        while let Some(id) = self
            .files
            .iter()
            .rev()
            .find(|(_, (source, _))| {
                source
                    .checked_sub(start)
                    .is_some_and(|delta| delta < extent)
            })
            .map(|(id, _)| *id)
        {
            self.close(id);
        }
    }
    pub fn close(&mut self, id: i64) -> bool {
        let ok = self.files.remove(&id).is_some();
        if ok && self.virtual_files.is_some() {
            self.events.push((2, id));
        }
        ok
    }
    fn read(&mut self, id: i64, buf: &mut [u8]) -> Option<usize> {
        match &mut self.files.get_mut(&id)?.1 {
            OpenFile::Host(f) => f.read(buf).ok(),
            OpenFile::Virtual {
                path,
                offset,
                writable: false,
            } => {
                let data = self
                    .virtual_files
                    .as_ref()?
                    .get(path)?
                    .get(*offset..)
                    .unwrap_or_default();
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                *offset += n;
                Some(n)
            }
            _ => None,
        }
    }
    fn write(&mut self, id: i64, buf: &[u8]) -> Option<usize> {
        match &mut self.files.get_mut(&id)?.1 {
            OpenFile::Host(f) => f.write_all(buf).ok().map(|()| buf.len()),
            OpenFile::Virtual {
                path,
                offset,
                writable: true,
            } => {
                let data = self.virtual_files.as_mut()?.get_mut(path)?;
                let end = offset.checked_add(buf.len())?;
                if end > data.len() {
                    data.resize(end, 0);
                }
                data[*offset..end].copy_from_slice(buf);
                *offset = end;
                Some(buf.len())
            }
            _ => None,
        }
    }
    fn size(&self, id: i64) -> Option<usize> {
        match &self.files.get(&id)?.1 {
            OpenFile::Host(f) => usize::try_from(f.metadata().ok()?.len()).ok(),
            OpenFile::Virtual { path, .. } => Some(self.virtual_files.as_ref()?.get(path)?.len()),
        }
    }
}
#[repr(i64)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Op {
    ParseDecimal,
    WriteDecimal,
    Stdout,
    Stderr,
    Stdin,
    ArgCount,
    Arg,
    CurrentDir,
    Var,
    FileOpen,
    FileCreate,
    FileRead,
    FileWrite,
    FileSize,
    FileClose,
}
impl Op {
    pub fn named(s: &str) -> Option<Self> {
        Some(match s {
            "core::parse_decimal" => Self::ParseDecimal,
            "core::write_decimal" => Self::WriteDecimal,
            "core::io_stdout" => Self::Stdout,
            "core::io_stderr" => Self::Stderr,
            "core::io_stdin" => Self::Stdin,
            "core::env_arg_count" => Self::ArgCount,
            "core::env_arg" => Self::Arg,
            "core::env_cwd" => Self::CurrentDir,
            "core::env_var" => Self::Var,
            "core::fs_open" => Self::FileOpen,
            "core::fs_create" => Self::FileCreate,
            "core::fs_read" => Self::FileRead,
            "core::fs_write" => Self::FileWrite,
            "core::fs_size" => Self::FileSize,
            "core::fs_close" => Self::FileClose,
            _ => return None,
        })
    }
    pub fn writes(self) -> bool {
        matches!(
            self,
            Self::WriteDecimal
                | Self::Stdin
                | Self::Arg
                | Self::CurrentDir
                | Self::Var
                | Self::FileRead
        )
    }
}
fn decimal(text: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(text).ok()?;
    let v = s.parse::<f64>().ok()?;
    if v.is_infinite() && !matches!(s, "inf" | "+inf" | "-inf") {
        return None;
    }
    Some(if v.is_nan() { f64::NAN } else { v }.to_bits() as i64)
}
fn decimal_text(buf: &mut [u8], bits: i64) -> Option<usize> {
    let v = f64::from_bits(bits as u64);
    let mut dest = std::io::Cursor::new(buf);
    if v != 0.0 && v.is_finite() && !(1e-6..1e21).contains(&v.abs()) {
        write!(dest, "{v:e}").ok()?;
    } else {
        write!(dest, "{v}").ok()?;
    }
    usize::try_from(dest.position()).ok()
}
fn copy_text(buf: &mut [u8], text: &str) -> Option<usize> {
    let dest = buf.get_mut(..text.len())?;
    dest.copy_from_slice(text.as_bytes());
    Some(text.len())
}
impl FileTable {
    pub fn input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if op == Op::ParseDecimal as i64 {
            return decimal(buf).unwrap_or(0x7ff8000000000001);
        }
        let n = match op {
            x if x == Op::FileOpen as i64 || x == Op::FileCreate as i64 => {
                return self
                    .open(buf, x == Op::FileCreate as i64, owner)
                    .unwrap_or(-1);
            }
            x if x == Op::FileWrite as i64 => self.write(arg, buf),
            x if x == Op::FileSize as i64 => self.size(arg),
            x if x == Op::FileClose as i64 => return if self.close(arg) { 0 } else { -1 },
            _ if self.virtual_files.is_some() => None,
            x if x == Op::Stdout as i64 => {
                let mut out = std::io::stdout().lock();
                out.write_all(buf)
                    .and_then(|()| out.flush())
                    .ok()
                    .map(|()| buf.len())
            }
            x if x == Op::Stderr as i64 => std::io::stderr()
                .lock()
                .write_all(buf)
                .ok()
                .map(|()| buf.len()),
            x if x == Op::ArgCount as i64 => Some(std::env::args_os().count()),
            _ => None,
        };
        n.and_then(|x| i64::try_from(x).ok()).unwrap_or(-1)
    }
    pub fn output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        let n = match op {
            x if x == Op::WriteDecimal as i64 => decimal_text(buf, arg),
            x if x == Op::FileRead as i64 => self.read(arg, buf),
            _ if self.virtual_files.is_some() => None,
            x if x == Op::Stdin as i64 => std::io::stdin().lock().read(buf).ok(),
            x if x == Op::Arg as i64 => usize::try_from(arg)
                .ok()
                .and_then(|i| std::env::args_os().nth(i))
                .and_then(|s| copy_text(buf, s.to_str()?)),
            x if x == Op::CurrentDir as i64 => std::env::current_dir()
                .ok()
                .and_then(|p| copy_text(buf, p.to_str()?)),
            x if x == Op::Var as i64 => usize::try_from(arg)
                .ok()
                .and_then(|n| std::str::from_utf8(buf.get(..n)?).ok())
                .filter(|s| !s.is_empty() && !s.contains(['=', '\0']))
                .and_then(|s| std::env::var(s).ok())
                .and_then(|s| copy_text(buf, &s)),
            _ => None,
        };
        n.and_then(|x| i64::try_from(x).ok()).unwrap_or(-1)
    }
}
enum Process {
    Host(FileTable),
    Sim(crate::SimRuntime),
}
impl Process {
    fn files(&mut self) -> &mut FileTable {
        match self {
            Self::Host(f) => f,
            Self::Sim(s) => s.files_mut(),
        }
    }
}
thread_local! {static PROCESS:std::cell::RefCell<Process>=std::cell::RefCell::new(Process::Host(FileTable::default()));}
pub fn process<T>(f: impl FnOnce(&mut FileTable) -> T) -> T {
    PROCESS.with_borrow_mut(|p| f(p.files()))
}
#[repr(C)]
pub struct ReplayResult {
    pub passed: i64,
    pub deterministic: i64,
    pub elapsed_ms: u64,
}

pub fn replay(seed: u64, test: extern "C" fn() -> i64) -> ReplayResult {
    let run = || {
        let previous = PROCESS.replace(Process::Sim(crate::SimRuntime::seeded(seed)));
        let result = test();
        let Process::Sim(mut sim) = PROCESS.replace(previous) else {
            unreachable!()
        };
        (result, sim.now_ms(), std::mem::take(sim.files_mut()))
    };
    let (a, elapsed_ms, first) = run();
    let (b, second_ms, second) = run();
    let deterministic = a == b
        && elapsed_ms == second_ms
        && first.virtual_files == second.virtual_files
        && first.events == second.events;
    ReplayResult {
        passed: (deterministic && a == 0 && first.active() == 0 && second.active() == 0).into(),
        deterministic: deterministic.into(),
        elapsed_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_cursors_survive_truncation_and_pool_cleanup_is_lifo() {
        let mut files = FileTable::simulated();
        let a = files.open(b"notes", true, 100).unwrap();
        assert_eq!(files.write(a, b"abc"), Some(3));
        let reader = files.open(b"/d/../notes", false, 102).unwrap();
        let mut buf = [0; 2];
        assert_eq!(files.read(reader, &mut buf), Some(2));
        assert_eq!(&buf, b"ab");
        let other = files.open(b"notes", true, 200).unwrap();
        assert_eq!(files.read(reader, &mut buf), Some(0));
        files.release(100, 3);
        assert_eq!(&files.events[3..], &[(2, reader), (2, a)]);
        assert_eq!(files.active(), 1);
        assert_eq!(files.read(reader, &mut buf), None);
        assert!(files.close(other));
    }
}
