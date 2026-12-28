//! Lazily created per-subsystem state. A slot exists only once its subsystem's own entry point
//! has run, and core code reaches slots only through this trait's vtable, so a program that
//! never calls a subsystem links none of its code.
use super::Subsystem;
use crate::services::Services;

/// The core state a slot may touch while it closes a handle.
pub(crate) struct CoreCtx<'a> {
    pub(crate) services: &'a mut Services,
}

impl CoreCtx<'_> {
    /// Scope bookkeeping for a handle a slot has just dropped.
    pub(crate) fn released(&mut self, id: i64) {
        if let Some(scope) = &mut self.services.scope {
            scope.released(id);
        }
    }
}

pub(crate) trait SubsystemState: std::any::Any + std::fmt::Debug {
    /// The subsystem whose entry point created this slot.
    fn subsystem(&self) -> Subsystem;
    /// The highest handle id owned by `[start, start + extent)`.
    fn last_owned(&self, start: usize, extent: usize) -> Option<i64>;
    /// Closes `id` if this slot holds it.
    fn close(&mut self, core: &mut CoreCtx<'_>, id: i64) -> bool;
    /// Live handles, for `FileTable::active`.
    fn active(&self) -> usize;
    /// Runs before the highest-id-first release loop. Only threads override it.
    fn release_first(&mut self, _start: usize, _extent: usize) {}
    // Only the mapping slot is read by shared reference, and Wasm has no mappings.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    fn as_any(&self) -> &dyn std::any::Any;
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
}

/// Present slots, in creation order.
#[derive(Debug, Default)]
pub(super) struct Slots(Vec<Box<dyn SubsystemState>>);

impl Slots {
    pub(super) fn get_or_insert<T: SubsystemState + Default>(&mut self) -> &mut T {
        let index = match self.0.iter_mut().position(|s| s.as_any_mut().is::<T>()) {
            Some(index) => index,
            None => {
                self.0.push(Box::new(T::default()));
                self.0.len() - 1
            }
        };
        match self.0[index].as_any_mut().downcast_mut::<T>() {
            Some(slot) => slot,
            None => unreachable!("slot {index} holds a {}", std::any::type_name::<T>()),
        }
    }

    /// The slot of type `T`, if its subsystem has run.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    pub(super) fn get<T: SubsystemState>(&self) -> Option<&T> {
        self.0.iter().find_map(|s| s.as_any().downcast_ref::<T>())
    }

    pub(super) fn last_owned(&self, start: usize, extent: usize) -> Option<i64> {
        self.0
            .iter()
            .filter_map(|s| s.last_owned(start, extent))
            .max()
    }

    pub(super) fn active(&self) -> usize {
        self.0.iter().map(|s| s.active()).sum()
    }

    pub(super) fn release_first(&mut self, start: usize, extent: usize) {
        for slot in &mut self.0 {
            slot.release_first(start, extent);
        }
    }

    /// Closes `id` in the present slot of `sub`, if there is one.
    pub(super) fn close(&mut self, sub: Subsystem, services: &mut Services, id: i64) -> bool {
        self.0
            .iter_mut()
            .find(|s| s.subsystem() == sub)
            .is_some_and(|s| s.close(&mut CoreCtx { services }, id))
    }
}

/// Whether `sub`'s entry point may serve `op`. Lowering never sends an op to another
/// subsystem's entry point, so debug builds stop on one; unit tests probe it on purpose.
pub(super) fn admit(sub: Subsystem, op: i64) -> bool {
    let ok = sub.admits(op);
    #[cfg(not(test))]
    debug_assert!(ok, "op {op} is not routed to {sub:?}");
    ok
}
