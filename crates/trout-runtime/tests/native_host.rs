//! Run the same host-op contract on native platforms. A standalone harness lets
//! the child validate its actual argv and write unframed binary bytes.
#[cfg(any(unix, windows))]
#[path = "native_host/contract.rs"]
mod contract;

fn main() {
    #[cfg(any(unix, windows))]
    contract::run();
}
