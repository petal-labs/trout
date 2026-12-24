//! Synchronized, ordered chunk handoff. A worker mutates only its own chunk.
use crate::PoolFull;
use std::sync::Mutex;

#[derive(Debug)]
pub struct SharedPool {
    capacity: usize,
    used: Mutex<usize>,
}

#[derive(Debug)]
pub struct SharedChunk {
    start: usize,
    len: usize,
    used: usize,
}

impl SharedPool {
    pub fn fixed(capacity: usize) -> Self {
        Self {
            capacity,
            used: Mutex::new(0),
        }
    }

    pub fn try_chunk(&self, len: usize) -> Result<SharedChunk, PoolFull> {
        let mut cursor = self.used.lock().map_err(|_| PoolFull)?;
        let start = claim(&mut cursor, self.capacity, len).ok_or(PoolFull)?;
        Ok(SharedChunk {
            start,
            len,
            used: 0,
        })
    }
}

impl SharedChunk {
    pub fn remaining(&self) -> usize {
        self.len - self.used
    }

    pub fn try_alloc(&mut self, len: usize) -> Result<usize, PoolFull> {
        let offset = claim(&mut self.used, self.len, len).ok_or(PoolFull)?;
        Ok(self.start + offset)
    }
}

pub(crate) fn claim(cursor: &mut usize, capacity: usize, len: usize) -> Option<usize> {
    let next = cursor.checked_add(len).filter(|end| *end <= capacity)?;
    Some(std::mem::replace(cursor, next))
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    #[test]
    fn concurrent_handoffs_are_disjoint_and_failures_leave_capacity_available() {
        let pool = SharedPool::fixed(64);
        assert!(pool.try_chunk(usize::MAX).is_err());
        let mut offsets = std::thread::scope(|s| {
            (0..8)
                .map(|_| {
                    s.spawn(|| {
                        let mut chunk = pool.try_chunk(8).unwrap();
                        assert_eq!(chunk.remaining(), 8);
                        assert!(chunk.try_alloc(9).is_err());
                        chunk.try_alloc(8).unwrap()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        offsets.sort_unstable();
        assert_eq!(offsets, (0..64).step_by(8).collect::<Vec<_>>());
        assert!(pool.try_chunk(1).is_err());
    }
}
