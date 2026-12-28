//! A Trout Bytes header is two eight-byte words, including on wasm32. Only
//! descriptors are allocated here. Native file and socket calls borrow the payloads.
use super::{FileTable, Op, OpenFile, io_error_code};
use std::io::{self, ErrorKind, IoSlice, IoSliceMut, Read, Write};

pub const MAX_VECTORS: usize = 1024;

pub fn operation(code: i64) -> Option<Op> {
    [Op::FileReadv, Op::FileWritev, Op::NetReadv, Op::NetWritev]
        .into_iter()
        .find(|&op| op as i64 == code)
}

pub fn reading(op: Op) -> bool {
    matches!(op, Op::FileReadv | Op::NetReadv)
}

// A virtual pipe or file consumes buffers in order, and returns the prefix
// already transferred if a later buffer is short or would block.
pub(crate) fn transfer<I>(buffers: I) -> io::Result<usize>
where
    I: IntoIterator<Item = (usize, io::Result<usize>)>,
{
    let mut total = 0;
    for (len, result) in buffers {
        let n = match result {
            Ok(n) => n,
            Err(_) if total != 0 => break,
            Err(e) => return Err(e),
        };
        total += n;
        if n < len {
            break;
        }
    }
    Ok(total)
}

/// The borrowing callbacks the ABI supplies for the payloads of compiler-built Bytes headers.
pub trait Lend<'a> {
    fn borrow(&self, addr: usize, len: usize) -> &'a [u8];
    fn borrow_mut(&self, addr: usize, len: usize) -> &'a mut [u8];
}

impl<'a, B, M> Lend<'a> for (B, M)
where
    B: Fn(usize, usize) -> &'a [u8],
    M: Fn(usize, usize) -> &'a mut [u8],
{
    fn borrow(&self, addr: usize, len: usize) -> &'a [u8] {
        (self.0)(addr, len)
    }
    fn borrow_mut(&self, addr: usize, len: usize) -> &'a mut [u8] {
        (self.1)(addr, len)
    }
}

impl FileTable {
    /// A file vectored op from the Fs entry point. It never reaches socket code.
    pub(super) fn fs_vectored_headers<'a>(
        &mut self,
        op: Op,
        id: i64,
        headers: &[u8],
        lend: impl Lend<'a>,
    ) -> i64 {
        self.vectored_headers(
            op,
            id,
            headers,
            lend,
            Self::fs_read_vectors,
            Self::fs_write_vectors,
        )
    }

    /// A socket vectored op from the Net entry point.
    pub(super) fn net_vectored_headers<'a>(
        &mut self,
        op: Op,
        id: i64,
        headers: &[u8],
        lend: impl Lend<'a>,
    ) -> i64 {
        self.vectored_headers(
            op,
            id,
            headers,
            lend,
            |p, _, id, views| p.services.read_vectors(id, views),
            |p, _, id, views| p.services.write_vectors(id, views),
        )
    }

    /// No callback is invoked until every range is validated. Mutable ranges
    /// must also be disjoint from the descriptor table and each other.
    fn vectored_headers<'a>(
        &mut self,
        op: Op,
        id: i64,
        headers: &[u8],
        lend: impl Lend<'a>,
        read: impl FnOnce(&mut Self, Op, i64, &mut [IoSliceMut<'a>]) -> i64,
        write: impl FnOnce(&mut Self, Op, i64, &[IoSlice<'a>]) -> i64,
    ) -> i64 {
        if cfg!(target_family = "wasm") {
            return io_error_code(ErrorKind::Unsupported);
        }
        let invalid = io_error_code(ErrorKind::InvalidInput);
        if !headers.len().is_multiple_of(16) || headers.len() / 16 > MAX_VECTORS {
            return invalid;
        }
        let mut spans = Vec::with_capacity(headers.len() / 16);
        let mut total = 0usize;
        for pair in headers.as_chunks::<16>().0 {
            let addr = u64::from_ne_bytes(pair[..8].try_into().unwrap());
            let len = i64::from_ne_bytes(pair[8..].try_into().unwrap());
            let (Ok(addr), Ok(len)) = (usize::try_from(addr), usize::try_from(len)) else {
                return invalid;
            };
            if len == 0 {
                continue;
            }
            if addr == 0 || addr.checked_add(len).is_none() || len > isize::MAX as usize - total {
                return invalid;
            }
            total += len;
            spans.push((addr, len));
        }
        if reading(op) {
            let mut exclusive = spans.clone();
            exclusive.push((headers.as_ptr().addr(), headers.len()));
            exclusive.sort_unstable();
            if exclusive.windows(2).any(|p| p[0].0 + p[0].1 > p[1].0) {
                return invalid;
            }
            let mut views: Vec<_> = spans
                .into_iter()
                .map(|(p, n)| IoSliceMut::new(lend.borrow_mut(p, n)))
                .collect();
            read(self, op, id, &mut views)
        } else {
            let views: Vec<_> = spans
                .into_iter()
                .map(|(p, n)| IoSlice::new(lend.borrow(p, n)))
                .collect();
            write(self, op, id, &views)
        }
    }

    /// Either subsystem's vectored read, for the interpreter.
    pub fn read_vectors(&mut self, op: Op, id: i64, views: &mut [IoSliceMut<'_>]) -> i64 {
        if cfg!(target_family = "wasm") {
            return io_error_code(ErrorKind::Unsupported);
        }
        if op == Op::NetReadv {
            return self.services.read_vectors(id, views);
        }
        self.fs_read_vectors(op, id, views)
    }

    fn fs_read_vectors(&mut self, _op: Op, id: i64, views: &mut [IoSliceMut<'_>]) -> i64 {
        if cfg!(target_family = "wasm") {
            return io_error_code(ErrorKind::Unsupported);
        }
        let result = match self.files.get_mut(&id) {
            Some((_, OpenFile::Host(f))) => f.read_vectored(views),
            Some((_, OpenFile::Virtual { .. })) => {
                transfer(views.iter_mut().map(|b| (b.len(), self.read_io(id, b))))
            }
            None => Err(ErrorKind::NotFound.into()),
        };
        let count = result.map_or_else(|e| io_error_code(e.kind()), |n| n as i64);
        self.services.record(|| format!("fs.readv {id} {count}"));
        count
    }

    /// Either subsystem's vectored write, for the interpreter.
    pub fn write_vectors(&mut self, op: Op, id: i64, views: &[IoSlice<'_>]) -> i64 {
        if cfg!(target_family = "wasm") {
            return io_error_code(ErrorKind::Unsupported);
        }
        if op == Op::NetWritev {
            return self.services.write_vectors(id, views);
        }
        self.fs_write_vectors(op, id, views)
    }

    fn fs_write_vectors(&mut self, _op: Op, id: i64, views: &[IoSlice<'_>]) -> i64 {
        if cfg!(target_family = "wasm") {
            return io_error_code(ErrorKind::Unsupported);
        }
        let result = match self.files.get_mut(&id) {
            Some((_, OpenFile::Host(f))) => f.write_vectored(views),
            Some((_, OpenFile::Virtual { .. })) => {
                transfer(views.iter().map(|b| (b.len(), self.write_io(id, b))))
            }
            None => Err(ErrorKind::NotFound.into()),
        };
        let count = result.map_or_else(|e| io_error_code(e.kind()), |n| n as i64);
        self.services.record(|| format!("fs.writev {id} {count}"));
        count
    }
}
