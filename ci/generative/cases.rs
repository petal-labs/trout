//! A small fixed sample runs on PRs. Nightly CI supplies a fresh seed and a larger budget.
use std::env;
use std::panic::{RefUnwindSafe, catch_unwind};
use trout_runtime::SimRng;

pub fn cases(smoke: u64, test: impl Fn(&mut SimRng) + RefUnwindSafe) {
    let setting = |key, default| match env::var(key) {
        Ok(value) => value
            .parse::<u64>()
            .expect("fuzz settings must be unsigned integers"),
        Err(env::VarError::NotPresent) => default,
        Err(e) => panic!("{key}: {e}"),
    };
    let start = setting("TROUT_FUZZ_SEED", 41);
    let count = setting("TROUT_FUZZ_CASES", smoke);
    assert!(count > 0);
    for i in 0..count {
        let seed = start.wrapping_add(i);
        if let Err(failure) = catch_unwind(|| test(&mut SimRng::seeded(seed))) {
            eprintln!("Replay with TROUT_FUZZ_SEED={seed} TROUT_FUZZ_CASES=1");
            std::panic::resume_unwind(failure);
        }
    }
}
