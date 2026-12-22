//! Zero-GC Trout Core Pool Primitives (Spec v0.1 §§4.2–4.3):
//! - `StackPool` + disjoint child subpools (`try_split`) + LIFO linear cleanup before O(1) rollback
//! - `ArenaPool<T>` (monotonic append-only + per-instance `pool_id`)
//! - `SlotPool<T>` (O(1) insert/remove + `pool_id` + slot retirement at `gen == u32::MAX`)
//! - `SlicePool<T>` (contiguous variable slices + `mark()`/`rollback_to(mark)` atomic transactions)

use std::marker::PhantomData;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolFull;

/// Deterministic monotonic per-runtime pool identity allocator (no global RNG/nondeterminism).
#[derive(Debug, Clone)]
pub struct PoolIdGen {
    next_id: u64,
}

impl Default for PoolIdGen {
    fn default() -> Self {
        Self::new()
    }
}

impl PoolIdGen {
    pub const fn new() -> Self {
        Self { next_id: 1 }
    }

    pub fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).expect("pool_id exhaustion");
        id
    }
}

/// Bounded bump-allocated `@stack` pool with explicit LIFO linear resource cleanup hooks.
#[derive(Debug)]
pub struct StackPool {
    capacity: usize,
    used: usize,
    cleanup_log: Vec<String>,
    linear_cleanups: Vec<String>,
}

/// Disjoint child subpool carved from a parent `StackPool` via `try_split`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubPool {
    pub id: &'static str,
    pub capacity: usize,
    pub used: usize,
}

impl SubPool {
    pub fn remaining(&self) -> usize {
        self.capacity.saturating_sub(self.used)
    }

    pub fn try_alloc(&mut self, bytes: usize) -> Result<usize, PoolFull> {
        if self.remaining() < bytes {
            return Err(PoolFull);
        }
        let off = self.used;
        self.used += bytes;
        Ok(off)
    }
}

impl StackPool {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            used: 0,
            cleanup_log: Vec::new(),
            linear_cleanups: Vec::new(),
        }
    }

    pub fn remaining(&self) -> usize {
        self.capacity.saturating_sub(self.used)
    }

    pub fn try_alloc(&mut self, bytes: usize) -> Result<usize, PoolFull> {
        if self.remaining() < bytes {
            return Err(PoolFull);
        }
        let off = self.used;
        self.used += bytes;
        Ok(off)
    }

    /// Register a linear resource (e.g., `Socket` or `File` inside `Box[dyn Spec] @p`)
    /// that must run deterministic LIFO cleanup BEFORE O(1) arena pointer rollback.
    pub fn register_linear_cleanup(&mut self, resource_name: impl Into<String>) {
        self.linear_cleanups.push(resource_name.into());
    }

    /// Partition remaining capacity into two strictly disjoint child subpools (Spec §7.1).
    /// Leaves cursor unchanged on `Err(PoolFull)`.
    pub fn try_split(
        &mut self,
        id_a: &'static str,
        cap_a: usize,
        id_b: &'static str,
        cap_b: usize,
    ) -> Result<(SubPool, SubPool), PoolFull> {
        let total = cap_a.checked_add(cap_b).ok_or(PoolFull)?;
        if self.remaining() < total {
            return Err(PoolFull);
        }
        self.used += total;
        Ok((
            SubPool {
                id: id_a,
                capacity: cap_a,
                used: 0,
            },
            SubPool {
                id: id_b,
                capacity: cap_b,
                used: 0,
            },
        ))
    }

    /// Deterministic scope exit: executes linear cleanups in LIFO order BEFORE O(1) cursor reset.
    pub fn exit_scope(&mut self) -> Vec<String> {
        self.cleanup_log.clear();
        while let Some(res) = self.linear_cleanups.pop() {
            self.cleanup_log.push(format!("cleanup:{res}"));
        }
        self.used = 0;
        self.cleanup_log.push("arena:rollback_o1".to_string());
        self.cleanup_log.clone()
    }
}

/// Detached index into an `ArenaPool<T>` carrying per-instance `pool_id` (Spec §4.3).
#[derive(Debug)]
pub struct DetachedIdx<T> {
    pub pool_id: u64,
    pub idx: u32,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Clone for DetachedIdx<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for DetachedIdx<T> {}
impl<T> PartialEq for DetachedIdx<T> {
    fn eq(&self, other: &Self) -> bool {
        self.pool_id == other.pool_id && self.idx == other.idx
    }
}
impl<T> Eq for DetachedIdx<T> {}
impl<T> std::hash::Hash for DetachedIdx<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.pool_id.hash(state);
        self.idx.hash(state);
    }
}

/// Append-only monotonic pool with per-instance `pool_id`.
#[derive(Debug)]
pub struct ArenaPool<T> {
    pool_id: u64,
    cap: usize,
    items: Vec<T>,
}

impl<T> ArenaPool<T> {
    pub fn try_reserve(ids: &mut PoolIdGen, cap: usize) -> Result<Self, PoolFull> {
        Ok(Self {
            pool_id: ids.next_id(),
            cap,
            items: Vec::with_capacity(cap.min(1024)),
        })
    }

    pub fn pool_id(&self) -> u64 {
        self.pool_id
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn try_push(&mut self, val: T) -> Result<DetachedIdx<T>, PoolFull> {
        if self.items.len() >= self.cap {
            return Err(PoolFull);
        }
        let idx = u32::try_from(self.items.len()).map_err(|_| PoolFull)?;
        self.items.push(val);
        Ok(DetachedIdx {
            pool_id: self.pool_id,
            idx,
            _marker: PhantomData,
        })
    }

    pub fn get_detached(&self, h: DetachedIdx<T>) -> Option<&T> {
        if h.pool_id != self.pool_id {
            return None;
        }
        self.items.get(h.idx as usize)
    }
}

/// Detached handle into a `SlotPool<T>` carrying per-instance `pool_id`, index, and generation.
#[derive(Debug)]
pub struct DetachedHandle<T> {
    pub pool_id: u64,
    pub idx: u32,
    pub gen_num: u32,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Clone for DetachedHandle<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for DetachedHandle<T> {}
impl<T> PartialEq for DetachedHandle<T> {
    fn eq(&self, other: &Self) -> bool {
        self.pool_id == other.pool_id && self.idx == other.idx && self.gen_num == other.gen_num
    }
}
impl<T> Eq for DetachedHandle<T> {}
impl<T> std::hash::Hash for DetachedHandle<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.pool_id.hash(state);
        self.idx.hash(state);
        self.gen_num.hash(state);
    }
}

#[derive(Debug)]
struct Slot<T> {
    gen_num: u32,
    retired: bool,
    value: Option<T>,
}

/// Reusable O(1) insert/remove pool with per-instance `pool_id` and `u32::MAX` generation
/// retirement preventing ABA wraparound (Spec v0.1 §4.3).
#[derive(Debug)]
pub struct SlotPool<T> {
    pool_id: u64,
    cap: usize,
    live_count: usize,
    retired_count: usize,
    slots: Vec<Slot<T>>,
    free_list: Vec<u32>,
}

impl<T> SlotPool<T> {
    pub fn try_reserve(ids: &mut PoolIdGen, cap: usize) -> Result<Self, PoolFull> {
        Ok(Self {
            pool_id: ids.next_id(),
            cap,
            live_count: 0,
            retired_count: 0,
            slots: Vec::with_capacity(cap.min(1024)),
            free_list: Vec::new(),
        })
    }

    pub fn pool_id(&self) -> u64 {
        self.pool_id
    }

    pub fn len(&self) -> usize {
        self.live_count
    }

    pub fn is_empty(&self) -> bool {
        self.live_count == 0
    }

    pub fn retired_count(&self) -> usize {
        self.retired_count
    }

    pub fn has_free_slot(&self) -> bool {
        !self.free_list.is_empty() || self.slots.len() < self.cap
    }

    pub fn try_insert(&mut self, value: T) -> Result<DetachedHandle<T>, PoolFull> {
        if let Some(idx) = self.free_list.pop() {
            let slot = &mut self.slots[idx as usize];
            debug_assert!(!slot.retired && slot.value.is_none());
            slot.value = Some(value);
            self.live_count += 1;
            return Ok(DetachedHandle {
                pool_id: self.pool_id,
                idx,
                gen_num: slot.gen_num,
                _marker: PhantomData,
            });
        }
        if self.slots.len() >= self.cap {
            return Err(PoolFull);
        }
        let idx = u32::try_from(self.slots.len()).map_err(|_| PoolFull)?;
        self.slots.push(Slot {
            gen_num: 1,
            retired: false,
            value: Some(value),
        });
        self.live_count += 1;
        Ok(DetachedHandle {
            pool_id: self.pool_id,
            idx,
            gen_num: 1,
            _marker: PhantomData,
        })
    }

    /// Test helper to position a slot at `gen_num = u32::MAX` to verify ABA retirement.
    pub fn set_slot_generation_for_test(
        &mut self,
        h: DetachedHandle<T>,
        gen_num: u32,
    ) -> Option<DetachedHandle<T>> {
        if h.pool_id != self.pool_id {
            return None;
        }
        let slot = self.slots.get_mut(h.idx as usize)?;
        if slot.value.is_some() && !slot.retired {
            slot.gen_num = gen_num;
            Some(DetachedHandle {
                pool_id: self.pool_id,
                idx: h.idx,
                gen_num,
                _marker: PhantomData,
            })
        } else {
            None
        }
    }

    pub fn remove(&mut self, h: DetachedHandle<T>) -> Option<T> {
        if h.pool_id != self.pool_id {
            return None;
        }
        let slot = self.slots.get_mut(h.idx as usize)?;
        if slot.retired || slot.gen_num != h.gen_num {
            return None;
        }
        let val = slot.value.take()?;
        self.live_count -= 1;

        // Spec v0.1 §4.3: permanently retire slot if generation reaches u32::MAX (zero ABA wrap!).
        if slot.gen_num == u32::MAX {
            slot.retired = true;
            self.retired_count += 1;
        } else {
            slot.gen_num += 1;
            self.free_list.push(h.idx);
        }
        Some(val)
    }

    pub fn get_detached(&self, h: DetachedHandle<T>) -> Option<&T> {
        if h.pool_id != self.pool_id {
            return None;
        }
        let slot = self.slots.get(h.idx as usize)?;
        if slot.retired || slot.gen_num != h.gen_num {
            return None;
        }
        slot.value.as_ref()
    }
}

/// Detached variable-length slice span inside a `SlicePool<T>` carrying per-instance `pool_id`.
#[derive(Debug)]
pub struct DetachedSpan<T> {
    pub pool_id: u64,
    pub offset: u32,
    pub len: u32,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Clone for DetachedSpan<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for DetachedSpan<T> {}
impl<T> PartialEq for DetachedSpan<T> {
    fn eq(&self, other: &Self) -> bool {
        self.pool_id == other.pool_id && self.offset == other.offset && self.len == other.len
    }
}
impl<T> Eq for DetachedSpan<T> {}
impl<T> std::hash::Hash for DetachedSpan<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.pool_id.hash(state);
        self.offset.hash(state);
        self.len.hash(state);
    }
}

/// Checkpoint marker supporting atomic `rollback_to(mark)` on multi-pool insert failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlicePoolMark {
    pool_id: u64,
    len: usize,
}

/// Append-only contiguous variable-length slice pool with per-instance `pool_id` and rollback.
#[derive(Debug)]
pub struct SlicePool<T> {
    pool_id: u64,
    cap: usize,
    data: Vec<T>,
}

impl<T: Copy> SlicePool<T> {
    pub fn try_reserve(ids: &mut PoolIdGen, cap: usize) -> Result<Self, PoolFull> {
        Ok(Self {
            pool_id: ids.next_id(),
            cap,
            data: Vec::with_capacity(cap.min(1024)),
        })
    }

    pub fn pool_id(&self) -> u64 {
        self.pool_id
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn remaining(&self) -> usize {
        self.cap.saturating_sub(self.data.len())
    }

    pub fn mark(&self) -> SlicePoolMark {
        SlicePoolMark {
            pool_id: self.pool_id,
            len: self.data.len(),
        }
    }

    pub fn rollback_to(&mut self, mark: SlicePoolMark) {
        assert_eq!(
            mark.pool_id, self.pool_id,
            "cannot rollback SlicePool with mark from a different pool instance"
        );
        self.data.truncate(mark.len);
    }

    pub fn try_push_slice(&mut self, elems: &[T]) -> Result<DetachedSpan<T>, PoolFull> {
        if self.remaining() < elems.len() {
            return Err(PoolFull);
        }
        let offset = u32::try_from(self.data.len()).map_err(|_| PoolFull)?;
        let len = u32::try_from(elems.len()).map_err(|_| PoolFull)?;
        self.data.extend_from_slice(elems);
        Ok(DetachedSpan {
            pool_id: self.pool_id,
            offset,
            len,
            _marker: PhantomData,
        })
    }

    pub fn get_detached(&self, span: DetachedSpan<T>) -> Option<&[T]> {
        if span.pool_id != self.pool_id {
            return None;
        }
        let start = span.offset as usize;
        let end = start.checked_add(span.len as usize)?;
        self.data.get(start..end)
    }
}
