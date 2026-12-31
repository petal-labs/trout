//! Run the same host-op contract on native platforms. A standalone harness lets
//! the child validate its actual argv and write unframed binary bytes.
#[cfg(any(unix, windows))]
#[path = "native_host/contract.rs"]
mod contract;

fn main() {
    // `cargo nextest` asks for the test names, then for the ignored ones, before it runs anything.
    if std::env::args().any(|arg| arg == "--list") {
        if !std::env::args().any(|arg| arg == "--ignored") {
            println!("native_host: test");
        }
        return;
    }
    #[cfg(any(unix, windows))]
    contract::run();
}
