//! Runs in its own process because the hook is process-wide state.

use std::sync::atomic::{AtomicUsize, Ordering};
use trout_runtime::release_hook::{register, release};

static CALLS: AtomicUsize = AtomicUsize::new(0);
fn first(_: usize, _: usize) {
    CALLS.fetch_add(1, Ordering::SeqCst);
}
fn second(_: usize, _: usize) {
    CALLS.fetch_add(100, Ordering::SeqCst);
}

#[test]
fn first_registration_wins_and_release_forwards() {
    release(0, 0);
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
    register(first);
    register(second);
    release(8, 16);
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
}
