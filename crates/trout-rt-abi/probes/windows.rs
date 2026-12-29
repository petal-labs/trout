//! Link the production pool and console modules without the CLI or host I/O
//! dependencies, so native ABI checks can run during the Windows port.
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

extern crate self as trout_runtime;

#[path = "../../trout-runtime/src/pool_table.rs"]
pub mod pool_table;
#[path = "../../trout-runtime/src/pools.rs"]
pub mod pools;
#[path = "../../trout-runtime/src/release_hook.rs"]
pub mod release_hook;
#[path = "../../trout-runtime/src/shared_pool.rs"]
pub mod shared_pool;
pub use pools::PoolFull;

#[macro_use]
#[path = "../src/forward.rs"]
mod forward;
#[path = "../src/bytes.rs"]
mod bytes;
#[path = "../src/console.rs"]
mod console;
#[path = "../src/memory.rs"]
mod memory;
#[path = "../src/pool_op.rs"]
mod pool_op;
use console::trout_rt_trap;

#[test]
fn nested_scopes_release_once_on_completion_and_cancellation() {
    use memory::{Map, trout_rt_vm_drop, trout_rt_vm_map};
    use std::{
        future::Future,
        sync::Mutex,
        task::{Context, Poll, Waker},
    };

    static RELEASES: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
    release_hook::register(|addr, size| RELEASES.lock().unwrap().push((addr, size)));

    #[derive(Default)]
    struct Scope(*mut Map);
    impl Drop for Scope {
        fn drop(&mut self) {
            // SAFETY: this scope exclusively owns its initialized mapping list.
            unsafe { trout_rt_vm_drop(&mut self.0) };
        }
    }
    for cancel in [false, true] {
        for _ in 0..128 {
            let mut expected = Vec::new();
            {
                let mut task = std::pin::pin!(async {
                    let mut outer = Scope::default();
                    let mut inner = Scope::default();
                    // SAFETY: both lists start empty and each scope outlives all access.
                    unsafe {
                        let a = trout_rt_vm_map(&mut outer.0, 80);
                        let b = trout_rt_vm_map(&mut outer.0, 90);
                        let c = trout_rt_vm_map(&mut inner.0, 100);
                        assert!(!a.is_null() && !b.is_null() && !c.is_null());
                        expected.extend([c.addr(), b.addr(), a.addr()]);
                    }
                    if cancel {
                        std::future::pending::<()>().await;
                    }
                });
                let result = task.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                assert_eq!(
                    result,
                    if cancel {
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                );
            }
            let mut calls = RELEASES.lock().unwrap();
            assert_eq!(calls.len(), expected.len());
            for ((base, size), payload) in calls.drain(..).zip(expected) {
                assert!((base..base + size).contains(&payload));
            }
        }
    }
}
