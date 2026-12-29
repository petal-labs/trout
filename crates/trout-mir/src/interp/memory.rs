//! Sparse, zero-filled mappings and byte/word access through shared backing stores.
use super::*;
use trout_runtime::pool_table as table;
use zeroize::Zeroizing;

pub(super) struct VirtualMemory {
    bytes: usize,
    words: BTreeMap<usize, MVal>,
}

impl Machine<'_> {
    pub(super) fn new_view(&mut self, root: usize, offset: usize) -> usize {
        let id = self.mem.len();
        self.mem.push(Vec::new());
        self.views.insert(id, (root, offset));
        id
    }

    pub(super) fn word_address(
        &self,
        id: usize,
        index: i64,
    ) -> Result<(usize, usize), InterpError> {
        let (root, start) = self.views.get(&id).copied().unwrap_or((id, 0));
        let n = usize::try_from(index)
            .ok()
            .and_then(|k| k.checked_add(start / 8))
            .filter(|_| start.is_multiple_of(8))
            .ok_or_else(|| ierr("invalid word offset"))?;
        Ok((root, n))
    }

    pub(super) fn read_word(&self, id: usize, i: usize) -> Result<MVal, InterpError> {
        if let Some(m) = self.virtuals.get(&id) {
            if i < m.bytes.div_ceil(8) {
                return Ok(m.words.get(&i).copied().unwrap_or(MVal::I64(0)));
            }
        } else if let Some(v) = self.mem.get(id).and_then(|s| s.get(i)) {
            return Ok(*v);
        }
        Err(ierr("word read out of bounds"))
    }

    pub(super) fn write_word(&mut self, id: usize, i: usize, v: MVal) -> Result<(), InterpError> {
        if let Some(m) = self.virtuals.get_mut(&id) {
            if i < m.bytes.div_ceil(8) {
                m.words.insert(i, v);
                return Ok(());
            }
        } else if let Some(cell) = self.mem.get_mut(id).and_then(|s| s.get_mut(i)) {
            *cell = v;
            return Ok(());
        }
        Err(ierr("word write out of bounds"))
    }

    pub(super) fn byte_address(
        &self,
        id: usize,
        idx: usize,
    ) -> Result<(usize, usize), InterpError> {
        let (root, base) = self.views.get(&id).copied().unwrap_or((id, 0));
        let i = base
            .checked_add(idx)
            .filter(|i| self.virtuals.get(&root).is_none_or(|m| *i < m.bytes))
            .ok_or_else(|| ierr("byte offset out of bounds"))?;
        Ok((root, i))
    }

    pub(super) fn byte_at(&self, id: usize, idx: usize) -> Result<u8, InterpError> {
        let (root, i) = self.byte_address(id, idx)?;
        if let Some(handle) = self.mapped_files.get(&root) {
            return self
                .files
                .mapping_byte(*handle, i)
                .ok_or_else(|| ierr("invalid mapping or byte offset"));
        }
        if let Some(buf) = self.bytes.get(&root) {
            return buf
                .get(i)
                .copied()
                .ok_or_else(|| ierr("literal read out of bounds"));
        }
        Ok(self.read_word(root, i / 8)?.as_i64()?.to_le_bytes()[i % 8])
    }

    pub(super) fn store_byte(&mut self, id: usize, idx: usize, v: u8) -> Result<(), InterpError> {
        let (root, i) = self.byte_address(id, idx)?;
        if self.bytes.contains_key(&root) || self.mapped_files.contains_key(&root) {
            return Err(ierr("literal is immutable"));
        }
        let mut bytes = self.read_word(root, i / 8)?.as_i64()?.to_le_bytes();
        bytes[i % 8] = v;
        self.write_word(root, i / 8, MVal::I64(i64::from_le_bytes(bytes)))
    }

    fn apply_table(
        &mut self,
        id: usize,
        size: i64,
        op: i64,
        a: i64,
        b: i64,
    ) -> Result<i64, InterpError> {
        if size < table::HEADER {
            return Err(ierr("invalid pool table size"));
        }
        let mut header = [0; table::HEADER as usize];
        for (i, v) in header.iter_mut().enumerate() {
            *v = self.read_word(id, i)?.as_i64()?;
        }
        let index = table::slot_index(&header, op, a)
            .and_then(|i| i.checked_mul(2)?.checked_add(table::HEADER))
            .filter(|i| (table::HEADER..size - 1).contains(i))
            .map(|i| i as usize);
        let mut slot = if let Some(i) = index {
            Some([
                self.read_word(id, i)?.as_i64()?,
                self.read_word(id, i + 1)?.as_i64()?,
            ])
        } else {
            None
        };
        let result = table::apply_parts(&mut header, slot.as_mut(), op, a, b);
        for (i, v) in header.into_iter().enumerate() {
            self.write_word(id, i, MVal::I64(v))?;
        }
        if let (Some(i), Some([state, generation])) = (index, slot) {
            self.write_word(id, i, MVal::I64(state))?;
            self.write_word(id, i + 1, MVal::I64(generation))?;
        }
        Ok(result.unwrap_or(-1))
    }

    pub(super) fn memory_call(
        &mut self,
        name: &str,
        args: &[MVal],
    ) -> Result<Option<MVal>, InterpError> {
        // Every subsystem pair reaches the same all-subsystem `FileTable` router here.
        let name = match trout_runtime::standard_io::Subsystem::from_symbol(name) {
            Some((_, false)) => "trout_rt_input",
            Some((_, true)) => "trout_rt_output",
            None => name,
        };
        let v = match (name, args) {
            ("trout_rt_input", [op, ptr, len, arg, owner]) => {
                if op.as_i64()? == trout_runtime::standard_io::Op::MmapAddress as i64 {
                    let root = self.mem.len();
                    self.mem.push(Vec::new());
                    self.mapped_files.insert(root, arg.as_i64()?);
                    return Ok(Some(MVal::Ptr(root)));
                }
                let (id, n) = (
                    ptr.as_ptr()?,
                    usize::try_from(len.as_i64()?).map_err(|_| ierr("invalid buffer length"))?,
                );
                if let Some(op) = trout_runtime::standard_io::vectored::operation(op.as_i64()?) {
                    return Ok(Some(MVal::I64(self.vectored(op, id, n, arg.as_i64()?)?)));
                }
                // Runtime views can carry application keys. Scrub the interpreter's copy.
                let buf = Zeroizing::new(
                    (0..n)
                        .map(|i| self.byte_at(id, i))
                        .collect::<Result<Vec<_>, _>>()?,
                );
                let code = op.as_i64()?;
                use trout_runtime::standard_io::Op;
                if code == Op::Stdout as i64 || code == Op::Stderr as i64 {
                    let dest = if code == Op::Stdout as i64 {
                        &mut self.stdout_bytes
                    } else {
                        &mut self.stderr_bytes
                    };
                    dest.extend_from_slice(&buf);
                    return Ok(Some(MVal::I64(n as i64)));
                }
                let root = if code >= Op::GroupBegin as i64 && code <= Op::GroupReownHandle as i64 {
                    match *owner {
                        MVal::Ptr(p) => p,
                        MVal::I64(n) => n as usize,
                        other => other.as_ptr()?,
                    }
                } else {
                    let owner = owner.as_ptr()?;
                    self.views.get(&owner).map_or(owner, |(root, _)| *root)
                };
                MVal::I64(self.files.input(op.as_i64()?, &buf, arg.as_i64()?, root))
            }
            ("trout_rt_output", [op, ptr, len, arg]) => {
                let (id, n) = (
                    ptr.as_ptr()?,
                    usize::try_from(len.as_i64()?).map_err(|_| ierr("invalid buffer length"))?,
                );
                let code = op.as_i64()?;
                let (buf, count) = if code == trout_runtime::standard_io::Op::FileReadDir as i64 {
                    // Capacity may span a sparse virtual pool. Copy only returned bytes.
                    let entries = match self.files.read_directory(n) {
                        Ok(entries) => entries,
                        Err(code) => return Ok(Some(MVal::I64(code))),
                    };
                    let count = entries.len() as i64;
                    (entries, count)
                } else {
                    let mut buf = (0..n)
                        .map(|i| self.byte_at(id, i))
                        .collect::<Result<Vec<_>, _>>()?;
                    let count = self.files.output(code, &mut buf, arg.as_i64()?);
                    (buf, count)
                };
                let buf = Zeroizing::new(buf);
                // Secure fill clears the entire destination on failure as well.
                let written = if code == trout_runtime::standard_io::Op::RandSecureFill as i64
                    || (count >= 0
                        && trout_runtime::threads::operation(code)
                            .is_some_and(trout_runtime::threads::output_op))
                {
                    buf.len()
                } else {
                    count.max(0) as usize
                };
                for (i, byte) in buf.iter().take(written).enumerate() {
                    self.store_byte(id, i, *byte)?;
                }
                MVal::I64(count)
            }
            ("trout_rt_release_files", [owner, _extent]) => {
                let owner = owner.as_ptr()?;
                let root = self.views.get(&owner).map_or(owner, |(root, _)| *root);
                self.files.release(root, 1);
                MVal::Unit
            }
            ("trout_rt_utf8", [ptr, len]) => {
                let id = ptr.as_ptr()?;
                let n = usize::try_from(len.as_i64()?).map_err(|_| ierr("invalid byte length"))?;
                let data = (0..n)
                    .map(|i| self.byte_at(id, i))
                    .collect::<Result<Vec<_>, _>>()?;
                MVal::I64(std::str::from_utf8(&data).is_ok().into())
            }
            ("trout_rt_pool_op", [p, n, op, a, b]) => MVal::I64(self.apply_table(
                p.as_ptr()?,
                n.as_i64()?,
                op.as_i64()?,
                a.as_i64()?,
                b.as_i64()?,
            )?),
            ("trout_rt_vm_map", [owner, size]) => {
                let size = size.as_i64()?;
                if !(0..=isize::MAX as i64 - 65536).contains(&size) {
                    return Ok(Some(MVal::Ptr(usize::MAX)));
                }
                let id = self.mem.len();
                self.mem.push(Vec::new());
                self.virtuals.insert(
                    id,
                    VirtualMemory {
                        bytes: size as usize,
                        words: BTreeMap::new(),
                    },
                );
                self.mem[owner.as_ptr()?].push(MVal::Ptr(id));
                MVal::Ptr(id)
            }
            ("trout_rt_vm_drop", [owner]) => {
                for p in self.mem[owner.as_ptr()?].split_off(1) {
                    self.files.release(p.as_ptr()?, 1);
                    self.virtuals.remove(&p.as_ptr()?);
                }
                MVal::Unit
            }
            _ => return Ok(None),
        };
        Ok(Some(v))
    }
}
