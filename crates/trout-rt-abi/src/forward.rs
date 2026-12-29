// Export a safe runtime function with its stable C symbol and signature.
macro_rules! forward {
    ($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty = $f:path) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn $name($($arg: $ty),*) -> $ret { $f($($arg),*) }
    };
}
