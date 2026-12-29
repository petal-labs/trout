use crate::trout_rt_trap;

/// # Safety
/// Positive lengths must refer to a readable extent for the duration of the borrow.
pub(crate) unsafe fn byte_slice<'a>(data: *const u8, len: i64) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    if data.is_null() || !(0..=isize::MAX as i64).contains(&len) {
        trout_rt_trap(100);
    }
    // SAFETY: the caller guarantees len initialized bytes, and len fits isize on supported targets.
    unsafe { std::slice::from_raw_parts(data, len as usize) }
}
