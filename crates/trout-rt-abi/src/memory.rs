//! Guarded POSIX mappings. Each root owns a LIFO list of mappings for lexical cleanup.
use std::{ffi::c_void, ptr, sync::Mutex};
use trout_runtime::pool_table;

unsafe extern "C" {
    fn getpagesize() -> i32;
    fn mmap(a: *mut c_void, n: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn mprotect(a: *mut u8, n: usize, prot: i32) -> i32;
    fn munmap(a: *mut u8, n: usize) -> i32;
}

#[cfg(target_os = "linux")]
const ANON: i32 = 0x20;
#[cfg(target_os = "macos")]
const ANON: i32 = 0x1000;

#[repr(C)]
pub struct Map {
    previous: *mut Map,
    base: *mut u8,
    total: usize,
}

/// # Safety
/// Owner is an exclusively borrowed, initialized mapping-list head.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_vm_map(owner: *mut *mut Map, bytes: i64) -> *mut u8 {
    if owner.is_null() || bytes < 0 {
        return ptr::null_mut();
    }
    // SAFETY: getpagesize takes no arguments; all mapping extents are checked before use.
    let page = unsafe { getpagesize() } as usize;
    let Some(inner) = (bytes as usize)
        .checked_add(size_of::<Map>())
        .and_then(|n| n.checked_next_multiple_of(page))
    else {
        return ptr::null_mut();
    };
    let Some(total) = inner
        .checked_add(2 * page)
        .filter(|n| *n <= isize::MAX as usize)
    else {
        return ptr::null_mut();
    };
    // SAFETY: reserve an anonymous region and enable only its page-aligned interior.
    unsafe {
        let base = mmap(ptr::null_mut(), total, 0, 2 | ANON, -1, 0);
        if base.addr() == usize::MAX {
            return ptr::null_mut();
        }
        let data = base.add(page);
        if mprotect(data, inner, 3) != 0 {
            munmap(base, total);
            return ptr::null_mut();
        }
        let node = data.cast::<Map>();
        node.write(Map {
            previous: *owner,
            base,
            total,
        });
        *owner = node;
        node.add(1).cast()
    }
}

/// # Safety
/// Owner and every mapping it contains belong to the exiting scope.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_vm_drop(owner: *mut *mut Map) {
    // SAFETY: unlink each live node before unmapping its exact recorded extent.
    unsafe {
        while !(*owner).is_null() {
            let node = (*owner).read();
            *owner = node.previous;
            super::trout_rt_release_files(node.base, node.total);
            if munmap(node.base, node.total) != 0 {
                super::trout_rt_trap(106);
            }
        }
    }
}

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
