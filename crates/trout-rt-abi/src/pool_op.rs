//! Typed-pool table operations. These live apart from the mapping entry points in
//! `memory` because the claim/length lock pulls in std's mutex and panic-count code,
//! and an ELF linker extracts whole archive members: sharing a codegen unit would
//! link that code into every program that merely maps pool memory.
use std::sync::Mutex;
use trout_runtime::pool_table;

/// # Safety
/// Table addresses n writable words. INIT initializes fixed storage; mapped storage is zero-filled.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_pool_op(table: *mut i64, n: i64, op: i64, a: i64, b: i64) -> i64 {
    static LOCK: Mutex<()> = Mutex::new(());
    if table.is_null()
        || !table.is_aligned()
        || !(pool_table::HEADER..=isize::MAX as i64 / 8).contains(&n)
    {
        return -1;
    }
    let _guard = matches!(op, pool_table::CLAIM | pool_table::LENGTH)
        .then(|| LOCK.lock().unwrap_or_else(|e| e.into_inner()));
    // SAFETY: caller supplies this extent; take the synchronization lock before borrowing the table.
    unsafe {
        if op == pool_table::INIT && b == 0 {
            table.write_bytes(0, n as usize);
        }
        pool_table::apply(std::slice::from_raw_parts_mut(table, n as usize), op, a, b).unwrap_or(-1)
    }
}
