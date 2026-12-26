use super::*;
use std::io::{IoSlice, IoSliceMut};
use trout_runtime::standard_io::{Op, vectored};

impl Machine<'_> {
    pub(super) fn vectored(
        &mut self,
        op: Op,
        table: usize,
        size: usize,
        handle: i64,
    ) -> Result<i64, InterpError> {
        if !size.is_multiple_of(16) || size / 16 > vectored::MAX_VECTORS {
            return Ok(-5);
        }
        let mut extents = Vec::new();
        for index in 0..size / 16 {
            let (base, i) = self.word_address(table, (2 * index) as i64)?;
            let ptr = self.read_word(base, i)?.as_ptr()?;
            let len = usize::try_from(self.read_word(base, i + 1)?.as_i64()?)
                .map_err(|_| ierr("negative view length"))?;
            if len > 0 {
                extents.push((ptr, len));
            }
        }
        if vectored::reading(op) {
            let mut ranges = Vec::new();
            for &(ptr, len) in &extents {
                let (root, start) = self.byte_address(ptr, 0)?;
                let end = start
                    .checked_add(len)
                    .ok_or_else(|| ierr("view length overflow"))?;
                ranges.push((root, start, end));
            }
            ranges.sort_unstable();
            if ranges
                .windows(2)
                .any(|r| r[0].0 == r[1].0 && r[0].2 > r[1].1)
            {
                return Ok(-5);
            }
        }
        // Sparse interpreter views can span gigabytes. Stage only the prefix the
        // current interpreter budget can visit, just as a kernel can return a short I/O.
        let mut budget = self.max_steps.saturating_sub(self.steps).max(1);
        for (_, len) in &mut extents {
            *len = (*len).min(budget);
            budget -= *len;
        }
        extents.retain(|&(_, len)| len != 0);
        if vectored::reading(op) {
            let mut data = Vec::new();
            for &(_, len) in &extents {
                let mut buf = Vec::new();
                if buf.try_reserve_exact(len).is_err() {
                    return Ok(-24);
                }
                buf.resize(len, 0);
                data.push(buf);
            }
            let mut views: Vec<_> = data.iter_mut().map(|v| IoSliceMut::new(v)).collect();
            let result = self.files.read_vectors(op, handle, &mut views);
            let mut remaining = result.max(0) as usize;
            for ((ptr, len), buf) in extents.into_iter().zip(data) {
                let n = remaining.min(len);
                for (i, byte) in buf.into_iter().take(n).enumerate() {
                    self.store_byte(ptr, i, byte)?;
                }
                remaining -= n;
            }
            Ok(result)
        } else {
            let data: Vec<Vec<_>> = extents
                .into_iter()
                .map(|(p, n)| (0..n).map(|i| self.byte_at(p, i)).collect())
                .collect::<Result<_, _>>()?;
            let views: Vec<_> = data.iter().map(|v| IoSlice::new(v)).collect();
            Ok(self.files.write_vectors(op, handle, &views))
        }
    }
}
