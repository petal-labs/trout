//! Link an independent C test driver to the archive shipped with the compiler.
pub fn runtime_link_args() -> Vec<&'static str> {
    let mut args = vec![env!("TROUT_RUNTIME_ARCHIVE")];
    let libs = env!("TROUT_RUNTIME_LINK_LIBS").split_whitespace();
    if cfg!(target_env = "msvc") {
        // Rust links the DLL CRT. Pass its library names and /defaultlib
        // directives straight to lld-link so it searches the SDK's LIB paths.
        // Otherwise clang treats them as files in the working directory.
        args.extend([
            "-fuse-ld=lld",
            "-fms-runtime-lib=dll",
            "-Xlinker",
            "/nodefaultlib:libcmt",
        ]);
        for lib in libs {
            args.extend(["-Xlinker", lib]);
        }
    } else {
        args.extend(libs);
    }
    args
}
