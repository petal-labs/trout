//! Windows reserves at allocation granularity and commits at page granularity.
//! The two boundary pages stay reserved and inaccessible for the entire lifetime.
use std::{mem::MaybeUninit, ptr};

#[repr(C)]
struct SystemInfo {
    processor: u32, // dwOemId union
    page_size: u32,
    min_address: *mut u8,
    max_address: *mut u8,
    processor_mask: usize,
    processors: u32,
    processor_type: u32,
    allocation_granularity: u32,
    level: u16,
    revision: u16,
}

const MEM_RESERVE: u32 = 0x2000;
const MEM_COMMIT: u32 = 0x1000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_NOACCESS: u32 = 1;
const PAGE_READWRITE: u32 = 4;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemInfo(info: *mut SystemInfo);
    fn VirtualAlloc(addr: *mut u8, size: usize, kind: u32, protection: u32) -> *mut u8;
    fn VirtualFree(addr: *mut u8, size: usize, kind: u32) -> i32;
}

pub(super) fn page_size() -> Option<usize> {
    let mut info = MaybeUninit::<SystemInfo>::uninit();
    // SAFETY: GetSystemInfo initializes the entire SYSTEM_INFO structure.
    let info = unsafe {
        GetSystemInfo(info.as_mut_ptr());
        info.assume_init()
    };
    let page = info.page_size as usize;
    let granularity = info.allocation_granularity as usize;
    (page.is_power_of_two()
        && page >= align_of::<super::Map>()
        && granularity.is_power_of_two()
        && granularity >= page)
        .then_some(page)
}

// The OS selects a granularity-aligned base for a null address. Rounding the
// extent to the granularity instead would move the trailing guard away from the payload.
pub(super) fn allocate(total: usize, page: usize) -> *mut u8 {
    reserve_with(total, page, |interior, bytes| {
        // SAFETY: reserve_with lends exactly the page-aligned interior of its fresh reservation.
        unsafe { VirtualAlloc(interior, bytes, MEM_COMMIT, PAGE_READWRITE) == interior }
    })
}

fn reserve_with(total: usize, page: usize, commit: impl FnOnce(*mut u8, usize) -> bool) -> *mut u8 {
    let Some(interior) = total.checked_sub(page).and_then(|n| n.checked_sub(page)) else {
        return ptr::null_mut();
    };
    // SAFETY: null requests a new, non-overlapping reservation owned by this call.
    let base = unsafe { VirtualAlloc(ptr::null_mut(), total, MEM_RESERVE, PAGE_NOACCESS) };
    if base.is_null() {
        return base;
    }
    if !commit(base.wrapping_add(page), interior) {
        // SAFETY: no header has been published. This is the original base, still exclusively owned.
        unsafe { release(base) };
        return ptr::null_mut();
    }
    base
}

/// # Safety
/// The caller owns this whole live reservation and has unlinked all users.
pub(super) unsafe fn release(base: *mut u8) {
    // SAFETY: MEM_RELEASE requires the original base and zero size, including for
    // a reservation whose interior commit failed.
    if unsafe { VirtualFree(base, 0, MEM_RELEASE) } == 0 {
        crate::trout_rt_trap(106);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_commit_releases_the_reservation() {
        let page = page_size().unwrap();
        let mut reservation = ptr::null_mut();
        let result = reserve_with(3 * page, page, |addr, len| {
            assert_eq!(len, page);
            reservation = addr.wrapping_sub(page);
            false
        });
        assert!(result.is_null());
        assert!(!reservation.is_null());
        // SAFETY: requesting a fresh reservation at the former address cannot
        // overwrite a live mapping. Success proves the failed commit was unwound.
        let again = unsafe { VirtualAlloc(reservation, 3 * page, MEM_RESERVE, PAGE_NOACCESS) };
        assert_eq!(again, reservation);
        // SAFETY: again is the base returned by our successful reservation above.
        unsafe { release(again) };
    }
}
