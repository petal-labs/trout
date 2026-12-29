//! Lexically owned mappings: guarded pages on Unix and Windows, zeroed linear memory on Wasm.
use std::{alloc::Layout, ptr};
use trout_runtime::pool_table::mapping_layout;

#[cfg(windows)]
#[path = "memory/windows.rs"]
mod windows;

#[cfg(unix)]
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
    #[cfg(unix)]
    let page = unsafe { getpagesize() } as usize;
    #[cfg(windows)]
    let Some(page) = windows::page_size() else {
        return ptr::null_mut();
    };
    #[cfg(target_family = "wasm")]
    let page = 0;
    let Some(layout) = mapping_layout(bytes, Layout::new::<Map>(), page) else {
        return ptr::null_mut();
    };
    let total = layout.size();
    // SAFETY: layout covers the header and payload. Only the interior is writable on Unix and Windows.
    unsafe {
        #[cfg(unix)]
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
        #[cfg(windows)]
        let base = windows::allocate(total, page);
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
            #[cfg(windows)]
            windows::release(node.base);
            #[cfg(unix)]
            if munmap(node.base, node.total) != 0 {
                super::trout_rt_trap(106);
            }
        }
    }
}
