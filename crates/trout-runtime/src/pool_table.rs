//! Metadata shared by native and interpreted typed pools. Payload words follow this table.
//! Slots use a free list; a generation that reaches u32::MAX is never reused.
use std::alloc::Layout;
use std::sync::atomic::{AtomicI64, Ordering};

pub const HEADER: i64 = 6;
pub const INIT: i64 = 0;
pub const PUSH: i64 = 1;
pub const INSERT: i64 = 2;
pub const GET: i64 = 3;
pub const REMOVE: i64 = 4;
pub const ROLLBACK: i64 = 5;
pub const CLAIM: i64 = 6;
pub const GENERATION: i64 = 7;
pub const LENGTH: i64 = 8;
const LIVE: i64 = -2;
const RETIRED: i64 = -3;
static NEXT_ID: AtomicI64 = AtomicI64::new(1);

/// Layout of a mapping and its ownership header, including optional guard pages.
pub fn mapping_layout(bytes: i64, header: Layout, guard: usize) -> Option<Layout> {
    let inner = usize::try_from(bytes)
        .ok()?
        .checked_add(header.size())?
        .checked_next_multiple_of(guard.max(1))?;
    Layout::from_size_align(inner.checked_add(guard.checked_mul(2)?)?, header.align()).ok()
}

/// Header words: identity, capacity, live length, high-water mark, free head, retired count.
pub fn apply(table: &mut [i64], op: i64, a: i64, b: i64) -> Option<i64> {
    let (head, slots) = table.split_at_mut_checked(HEADER as usize)?;
    let header: &mut [i64; HEADER as usize] = head.try_into().ok()?;
    let cell = slot_index(header, op, a).and_then(|i| slot(slots, i));
    apply_parts(header, cell, op, a, b)
}

/// The slot a metadata operation reads or updates. This also lets the interpreter
/// touch one slot of a sparse virtual mapping independently of its capacity.
pub fn slot_index(header: &[i64; HEADER as usize], op: i64, a: i64) -> Option<i64> {
    match op {
        INSERT => Some(if header[4] >= 0 { header[4] } else { header[3] }),
        GET | REMOVE | GENERATION => Some(a),
        _ => None,
    }
}

pub fn apply_parts(
    header: &mut [i64; HEADER as usize],
    cell: Option<&mut [i64; 2]>,
    op: i64,
    a: i64,
    b: i64,
) -> Option<i64> {
    let [id, cap, live, next, free, retired] = header;
    if op == INIT {
        *id = NEXT_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .ok()?;
        *cap = a;
        *live = 0;
        *next = 0;
        *free = -1;
        *retired = 0;
        return Some(*id);
    }
    match op {
        LENGTH => Some(*live),
        PUSH | CLAIM => {
            let count = if op == PUSH { 1 } else { a };
            let mut cursor = usize::try_from(*live).ok()?;
            let start = crate::shared_pool::claim(
                &mut cursor,
                usize::try_from(*cap).ok()?,
                usize::try_from(count).ok()?,
            )?;
            *live = i64::try_from(cursor).ok()?;
            i64::try_from(start).ok()
        }
        ROLLBACK if a == *id && (0..=*live).contains(&b) => {
            *live = b;
            Some(b)
        }
        INSERT => {
            let index = if *free >= 0 { *free } else { *next };
            if index >= *cap {
                return None;
            }
            let [state, generation] = cell?;
            if *free >= 0 {
                *free = *state;
            } else {
                *next += 1;
                *generation = 1;
            }
            *state = LIVE;
            *live += 1;
            Some(index)
        }
        GET | REMOVE | GENERATION if (0..*next).contains(&a) => {
            let [state, generation] = cell?;
            if *state != LIVE {
                return None;
            }
            if op == GENERATION {
                return Some(*generation);
            }
            if *generation != b {
                return None;
            }
            if op == REMOVE {
                *live -= 1;
                if *generation == i64::from(u32::MAX) {
                    *state = RETIRED;
                    *retired += 1;
                } else {
                    *generation += 1;
                    *state = *free;
                    *free = a;
                }
            }
            Some(a)
        }
        _ => None,
    }
}

/// Reads the current live generation of slot `index` without mutating the table.
pub fn generation_of(table: &[i64], index: i64) -> Option<i64> {
    let (head, slots) = table.split_at_checked(HEADER as usize)?;
    if !(0..head[3]).contains(&index) {
        return None;
    }
    let offset = usize::try_from(index).ok()?.checked_mul(2)?;
    let pair = slots.get(offset..offset + 2)?;
    (pair[0] == LIVE).then_some(pair[1])
}

/// Returns the number of permanently retired slots whose generation reached `u32::MAX`.
pub fn retired_count(table: &[i64]) -> Option<i64> {
    table.get(5).copied()
}

fn slot(slots: &mut [i64], index: i64) -> Option<&mut [i64; 2]> {
    let offset = usize::try_from(index).ok()?.checked_mul(2)?;
    slots.get_mut(offset..)?.first_chunk_mut()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retires_the_last_generation_and_rejects_stale_inputs() {
        let mut table = [0; 8];
        assert!(apply(&mut table, INIT, 1, 0).is_some());
        assert_eq!(apply(&mut table, INSERT, 0, 0), Some(0));
        assert_eq!(generation_of(&table, 0), Some(1));
        table[7] = u32::MAX.into();
        assert_eq!(generation_of(&table, 0), Some(u32::MAX.into()));
        assert_eq!(apply(&mut table, REMOVE, 0, 0), None);
        assert_eq!(apply(&mut table, REMOVE, 0, u32::MAX.into()), Some(0));
        assert_eq!(retired_count(&table), Some(1));
        assert_eq!(generation_of(&table, 0), None);
        assert_eq!(generation_of(&table, 99), None);
        assert_eq!(apply(&mut table, INSERT, 0, 0), None);
        assert_eq!(apply(&mut table, GET, 0, u32::MAX.into()), None);
        assert_eq!(apply(&mut [], INIT, 1, 0), None);
        assert_eq!(retired_count(&[]), None);
    }
}
