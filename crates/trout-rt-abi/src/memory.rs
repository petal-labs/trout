//! Lexically owned mappings: guarded pages on POSIX, zeroed linear memory on Wasm.
use std::{alloc::Layout, ptr, sync::Mutex};
use trout_runtime::{compiled_abi::mapping_layout, pool_table};

#[cfg(not(target_family = "wasm"))]
unsafe extern "C" {
    fn getpagesize() -> i32;
    fn mmap(a: *mut u8, n: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn mprotect(a: *mut u8, n: usize, prot: i32) -> i32;
    fn munmap(a: *mut u8, n: usize) -> i32;
}

#[cfg(target_os = "linux")]
const ANON: i32 = 0x20;
#[cfg(target_os = "macos")]
const ANON: i32 = 0x1000;

#[repr(C, align(8))]
pub struct Map {
    previous: *mut Map,
    base: *mut u8,
    total: usize,
}

/// # Safety
/// Owner is an exclusively borrowed, initialized mapping-list head.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_vm_map(owner: *mut *mut Map, bytes: i64) -> *mut u8 {
    if owner.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: getpagesize takes no arguments; all mapping extents are checked before use.
    #[cfg(not(target_family = "wasm"))]
    let page = unsafe { getpagesize() } as usize;
    #[cfg(target_family = "wasm")]
    let page = 0;
    let Some(layout) = mapping_layout(bytes, Layout::new::<Map>(), page) else {
        return ptr::null_mut();
    };
    let total = layout.size();
    // SAFETY: layout covers the header and payload. Only the interior is writable on POSIX.
    unsafe {
        #[cfg(not(target_family = "wasm"))]
        let base = {
            let base = mmap(ptr::null_mut(), total, 0, 2 | ANON, -1, 0);
            if base.addr() == usize::MAX {
                return ptr::null_mut();
            }
            if mprotect(base.add(page), total - 2 * page, 3) != 0 {
                munmap(base, total);
                return ptr::null_mut();
            }
            base
        };
        #[cfg(target_family = "wasm")]
        let base = std::alloc::alloc_zeroed(layout);
        if base.is_null() {
            return ptr::null_mut();
        }
        let node = base.add(page).cast::<Map>();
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
            trout_runtime::release_hook::release(node.base as usize, node.total);
            #[cfg(target_family = "wasm")]
            {
                let layout = Layout::from_size_align(node.total, align_of::<Map>()).unwrap();
                std::alloc::dealloc(node.base, layout);
            }
            #[cfg(not(target_family = "wasm"))]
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
