//! Embed the standard sources so a cargo-installed compiler remains relocatable.
use std::{
    env, fs,
    path::{Path, PathBuf},
};
fn sources(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    for entry in fs::read_dir(dir).expect("read toolchain std directory") {
        let path = entry.expect("read std entry").path();
        if path.is_dir() {
            sources(root, &path, out)
        } else if path.extension().is_some_and(|e| e == "tr") {
            out.push((
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/"),
                path,
            ));
        }
    }
}
fn main() {
    println!("cargo:rerun-if-changed=../../std");
    let root = Path::new("../../std")
        .canonicalize()
        .expect("toolchain std root");
    let mut files = Vec::new();
    sources(&root, &root, &mut files);
    files.sort();
    let mut table = String::from("&[\n");
    for (name, path) in files {
        table.push_str(&format!("({name:?}, include_str!({path:?})),\n"));
    }
    table.push(']');
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("std.rs"),
        table,
    )
    .unwrap();
}
