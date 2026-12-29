use std::{fs, path::Path, process::Command};
use trout_mir::{
    interp::{run_mir_fn, run_mir_fn_with_files},
    lower_to_mir,
};
use trout_runtime::SimRuntime;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "trout_std_specs_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn compile_and_run_bin(source: &Path, workdir: &Path, backend: &str) -> std::process::Output {
    let exe = workdir.join(format!("bin_{backend}"));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
    cmd.args(["build", "--bin", "--backend", backend]);
    if backend == "llvm" {
        cmd.arg("--release");
    }
    let build = cmd.arg("-o").arg(&exe).arg(source).output().unwrap();
    assert!(
        build.status.success(),
        "{backend} build failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    Command::new(&exe).current_dir(workdir).output().unwrap()
}

fn run_trout_test(source: &Path, backend: &str) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
    cmd.args(["test", "--backend", backend]);
    if backend == "llvm" {
        cmd.arg("--release");
    }
    let out = cmd.arg(source).output().unwrap();
    assert!(
        out.status.success(),
        "{backend} test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn buf_reader_and_writer_stream_file_larger_than_reader_pool_host_and_sim() {
    let code = r#"use std::fs
use std::io

fn stream_large_file() -> i64 ! FS {
    // Write 160 lines (~3,200 bytes) using a small 32-byte BufWriter buffer.
    pool wp = StackPool::fixed(1024)
    let wf = match fs::create(mut wp, "big_stream.txt") {
        Ok(f) => f,
        Err(_) => return 1,
    }
    let mut bw = match io::buf_writer[fs::File](mut wp, move wf, 32) {
        Ok(w) => w,
        Err(_) => return 2,
    }
    for i in 0..160 {
        let line = if i % 2 == 0 {
            "0123456789abcdefghij"
        } else {
            "ABCDEFGHIJ9876543210"
        }
        match bw.write_line(line) {
            Ok(n) => if n != 21 { return 3 },
            Err(_) => return 4,
        }
    }
    match bw.flush() {
        Ok(true) => {},
        _ => return 5,
    }
    let wf_done = bw.into_inner()
    if !fs::close(move wf_done) {
        return 6
    }

    // Read the 3,360-byte file line-by-line inside a 512-byte pool
    // (far smaller than the file) using zero-allocation read_line_into.
    pool rp = StackPool::fixed(512)
    let rf = match fs::open(mut rp, "big_stream.txt") {
        Ok(f) => f,
        Err(_) => return 7,
    }
    let mut br = match io::buf_reader[fs::File](mut rp, move rf, 64) {
        Ok(r) => r,
        Err(_) => return 8,
    }
    let mut line_buf = match Bytes::try_alloc(mut rp, 64, 0) {
        Ok(b) => b,
        Err(_) => return 80,
    }
    let mut count = 0
    while true {
        match br.read_line_into(mut line_buf) {
            Ok(Some(n)) => {
                if n != 20 {
                    return 9
                }
                let first_byte = if count % 2 == 0 { 48 } else { 65 }
                let last_byte = if count % 2 == 0 { 106 } else { 48 }
                if core::octet(line_buf, 0) != first_byte || core::octet(line_buf, 19) != last_byte {
                    return 10
                }
                count += 1
            },
            Ok(None) => break,
            Err(_) => return 11,
        }
    }
    if count != 160 {
        return 12
    }

    // Rewind with SeekFrom::End and verify both read_line (Str) and io::copy into BytesCursor.
    let mut rf2 = br.into_inner()
    let end_pos = match fs::seek(mut rf2, io::SeekFrom::End(-21)) {
        Ok(pos) => pos,
        Err(_) => return 13,
    }
    if end_pos != 3339 {
        return 14
    }
    let mut br_tail = match io::buf_reader[fs::File](mut rp, move rf2, 32) {
        Ok(r) => r,
        Err(_) => return 140,
    }
    match br_tail.read_line(mut rp, 32) {
        Ok(Some(s)) => if s != "ABCDEFGHIJ9876543210" { return 141 },
        _ => return 142,
    }
    let mut rf3 = br_tail.into_inner()
    let rewound = match fs::seek(mut rf3, io::SeekFrom::Start(3339)) {
        Ok(pos) => pos,
        Err(_) => return 143,
    }
    if rewound != 3339 {
        return 144
    }
    let out_buf = match Bytes::try_alloc(mut rp, 32, 0) {
        Ok(b) => b,
        Err(_) => return 15,
    }
    let mut dst = io::write_cursor(out_buf)
    let mut scratch = match Bytes::try_alloc(mut rp, 8, 0) {
        Ok(b) => b,
        Err(_) => return 16,
    }
    let copied = match io::copy[fs::File, io::BytesCursor](mut rf3, mut dst, mut scratch) {
        Ok(n) => n,
        Err(_) => return 17,
    }
    if !fs::close(move rf3) {
        return 18
    }
    if copied != 21 || dst.position() != 21 {
        return 19
    }
    if core::octet(dst.written(), 0) != 65 || core::octet(dst.written(), 20) != 10 {
        return 20
    }
    0
}
"#;
    let dir = temp_dir("stream_file");
    let main_src = dir.join("main.tr");
    fs::write(
        &main_src,
        format!("{code}\nfn main() -> i64 ! FS {{ stream_large_file() }}\n"),
    )
    .unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"stream_file\"\nentry = \"main.tr\"\n",
    )
    .unwrap();

    // MIR interpreter with SimRuntime virtual FS.
    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, file)| file).collect();
    let mir = lower_to_mir("stream_file", &files, &Default::default()).unwrap();
    let mut sim = SimRuntime::seeded(108);
    let mir_res =
        run_mir_fn_with_files(&mir, "trout_main", &[], 10_000_000, sim.files_mut()).unwrap();
    assert_eq!(mir_res.ret_i64, 0, "MIR returned {}", mir_res.ret_i64);
    assert_eq!(sim.files_mut().active(), 0);

    // Native host binaries (Cranelift and LLVM -O3).
    for backend in ["cranelift", "llvm"] {
        let sandbox = dir.join(backend);
        fs::create_dir_all(&sandbox).unwrap();
        let out = compile_and_run_bin(&main_src, &sandbox, backend);
        assert_eq!(out.status.code(), Some(0), "{backend}: {out:?}");
    }

    // @sim_test (uses only ! FS, proving BufReader[fs::File] does not require ! IO).
    let sim_src = dir.join("sim.tr");
    fs::write(
        &sim_src,
        format!(
            "{code}\n@sim_test\nfn sim_stream() ! FS {{ assert_eq(stream_large_file(), 0) }}\n"
        ),
    )
    .unwrap();
    for backend in ["cranelift", "llvm"] {
        run_trout_test(&sim_src, backend);
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn static_effects_enforce_generic_io_streams() {
    let dir = temp_dir("io_effects");

    // 1. Pure BytesCursor with BufReader and BufWriter needs neither ! IO nor ! FS.
    let pure_src = dir.join("pure_cursor.tr");
    fs::write(
        &pure_src,
        r#"use std::io

fn pure_round_trip() -> i64 {
    pool p = StackPool::fixed(1024)
    let raw = match Bytes::try_alloc(mut p, 32, 0) {
        Ok(b) => b,
        Err(_) => return 1,
    }
    let c = io::write_cursor(raw)
    let mut w = match io::buf_writer[io::BytesCursor](mut p, move c, 8) {
        Ok(w) => w,
        Err(_) => return 2,
    }
    let _ = w.write_line("pure")
    let _ = w.flush()
    let mut c2 = w.into_inner()
    let _ = c2.seek(io::SeekFrom::Start(0))
    let mut r = match io::buf_reader[io::BytesCursor](mut p, move c2, 8) {
        Ok(r) => r,
        Err(_) => return 3,
    }
    match r.read_line(mut p, 16) {
        Ok(Some(s)) => if s == "pure" { 0 } else { 4 },
        _ => 5,
    }
}

@test
fn pure_cursor_passes() {
    assert_eq(pure_round_trip(), 0)
}
"#,
    )
    .unwrap();
    run_trout_test(&pure_src, "cranelift");

    // 2. BufReader[io::Stdin] without ! IO must fail static effect checking.
    let bad_stdin = dir.join("bad_stdin.tr");
    fs::write(
        &bad_stdin,
        r#"use std::io

fn missing_io() -> i64 {
    pool p = StackPool::fixed(256)
    let s = io::stdin_stream()
    let mut r = match io::buf_reader[io::Stdin](mut p, move s, 16) {
        Ok(r) => r,
        Err(_) => return 1,
    }
    let _ = r.read_line(mut p, 16)
    0
}
"#,
    )
    .unwrap();
    let check_stdin = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["check"])
        .arg(&bad_stdin)
        .output()
        .unwrap();
    assert!(
        !check_stdin.status.success(),
        "expected BufReader[Stdin] without ! IO to fail check"
    );
    let stderr = String::from_utf8_lossy(&check_stdin.stderr);
    assert!(
        stderr.contains("! IO"),
        "expected ! IO diagnostic, got: {stderr}"
    );

    // 3. BufWriter[io::Stdout] calling flush() without ! IO must fail static effect checking.
    let bad_stdout = dir.join("bad_stdout.tr");
    fs::write(
        &bad_stdout,
        r#"use std::io

fn missing_io_out() -> i64 {
    pool p = StackPool::fixed(256)
    let s = io::stdout_stream()
    let mut w = match io::buf_writer[io::Stdout](mut p, move s, 16) {
        Ok(w) => w,
        Err(_) => return 1,
    }
    let _ = w.flush()
    0
}
"#,
    )
    .unwrap();
    let check_stdout = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["check"])
        .arg(&bad_stdout)
        .output()
        .unwrap();
    assert!(
        !check_stdout.status.success(),
        "expected BufWriter[Stdout] flush without ! IO to fail check"
    );
    let stderr_out = String::from_utf8_lossy(&check_stdout.stderr);
    assert!(
        stderr_out.contains("! IO"),
        "expected ! IO diagnostic, got: {stderr_out}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slice_sort_by_binary_search_by_and_ord_three_way_parity() {
    let dir = temp_dir("slice_ord");
    let src = dir.join("main.tr");
    fs::write(
        &src,
        r#"use std::slice

struct Record {
    priority: i64,
    id: i64,
}

impl slice::Ord for Record {
    fn cmp(self, other: Record) -> slice::Ordering {
        let p = self.priority.cmp(other.priority)
        if p.is_equal() {
            self.id.cmp(other.id)
        } else {
            p
        }
    }
}

fn main() -> i64 {
    pool p = StackPool::fixed(8192)
    // Large slice (> 24) exercises pdqsort partitioning in sort_by / sort_ord with zero allocation.
    let mut recs = match p.try_alloc_slice[Record](64, Record { priority: 0, id: 0 }) {
        Ok(s) => s,
        Err(_) => return 1,
    }
    for i in 0..64 {
        let prio = (i * 23 + 7) % 16
        let _ = core::set(mut recs, i, Record { priority: prio, id: 63 - i })
    }
    if slice::is_sorted_ord[Record](recs) {
        return 2
    }
    slice::sort_ord[Record](mut recs)
    if !slice::is_sorted_ord[Record](recs) {
        return 3
    }
    // Check lowest element has priority 0.
    let first = match core::get(recs, 0) {
        Some(r) => r,
        None => return 4,
    }
    if first.priority != 0 {
        return 5
    }
    let idx = slice::binary_search_ord[Record](recs, first)
    if idx != 0 {
        return 6
    }
    if slice::binary_search_ord[Record](recs, Record { priority: 99, id: 0 }) != -1 {
        return 7
    }

    // Reverse order via sort_by comparator closure.
    slice::sort_by[Record](mut recs, |a, b| {
        if a.priority != b.priority {
            b.priority - a.priority
        } else {
            b.id - a.id
        }
    })
    if !slice::is_sorted_by[Record](recs, |a, b| {
        if a.priority != b.priority {
            b.priority - a.priority
        } else {
            b.id - a.id
        }
    }) {
        return 8
    }
    let top = match core::get(recs, 0) {
        Some(r) => r,
        None => return 9,
    }
    if top.priority != 15 {
        return 10
    }
    let found = slice::binary_search_by[Record](recs, top, |a, b| {
        if a.priority != b.priority {
            b.priority - a.priority
        } else {
            b.id - a.id
        }
    })
    if found != 0 {
        return 11
    }

    // Small slice exercises insertion_sort_by directly.
    let mut small: Slice[Record] = [
        Record { priority: 3, id: 1 },
        Record { priority: 1, id: 2 },
        Record { priority: 2, id: 3 },
    ]
    slice::insertion_sort_by[Record](mut small, |a, b| a.priority - b.priority)
    if !slice::is_sorted_by[Record](small, |a, b| a.priority - b.priority) {
        return 12
    }

    // Lexicographic Str Ord sorting.
    let mut names: Slice[Str] = ["delta", "alpha", "charlie", "bravo"]
    slice::sort_ord[Str](mut names)
    if slice::binary_search_ord[Str](names, "charlie") != 2 {
        return 13
    }
    0
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"slice_ord\"\nentry = \"main.tr\"\n",
    )
    .unwrap();

    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, file)| file).collect();
    let mir = lower_to_mir("slice_ord", &files, &Default::default()).unwrap();
    let mir_res = run_mir_fn(&mir, "trout_main", &[], 10_000_000).unwrap();
    assert_eq!(mir_res.ret_i64, 0, "MIR returned {}", mir_res.ret_i64);

    for backend in ["cranelift", "llvm"] {
        let out = compile_and_run_bin(&src, &dir, backend);
        assert_eq!(out.status.code(), Some(0), "{backend}: {out:?}");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn custom_struct_and_enum_hash_eq_keys_three_way_parity_and_rejection() {
    let dir = temp_dir("custom_hash");
    let src = dir.join("main.tr");
    fs::write(
        &src,
        r#"use std::collections

struct Endpoint {
    bucket: i64,
    port: i64,
}

// Deliberately returns bucket as the hash to exercise collision chains and tombstones.
impl collections::Hash for Endpoint {
    fn hash(self) -> u64 {
        self.bucket.hash()
    }
}

impl collections::Eq for Endpoint {
    fn eq(self, other: Endpoint) -> bool {
        self.bucket == other.bucket && self.port == other.port
    }
}

enum Role {
    Reader,
    Writer,
    Admin,
}

impl collections::Hash for Role {
    fn hash(self) -> u64 {
        match self {
            Role::Reader => 11 as u64,
            Role::Writer => 22 as u64,
            Role::Admin => 33 as u64,
        }
    }
}

impl collections::Eq for Role {
    fn eq(self, other: Role) -> bool {
        self == other
    }
}

fn main() -> i64 {
    pool p = StackPool::fixed(4096)
    let mut m = match collections::hash_map[Endpoint, i64](mut p, 8) {
        Ok(m) => m,
        Err(_) => return 1,
    }
    let e1 = Endpoint { bucket: 7, port: 80 }
    let e2 = Endpoint { bucket: 7, port: 443 }
    let e3 = Endpoint { bucket: 7, port: 8080 }
    if !m.insert(e1, 10) || !m.insert(e2, 20) || !m.insert(e3, 30) {
        return 2
    }
    if m.len() != 3 {
        return 3
    }
    // Remove middle of collision chain and verify lookup of tail still succeeds.
    match m.remove(e2) {
        Some(v) => if v != 20 { return 4 },
        None => return 5,
    }
    match m.get(e3) {
        Some(v) => if v != 30 { return 6 },
        None => return 7,
    }
    // Overwrite existing key and reinsert into tombstone slot.
    if !m.insert(e3, 33) || !m.insert(e2, 22) {
        return 8
    }
    match m.get(e3) {
        Some(v) => if v != 33 { return 9 },
        None => return 10,
    }
    match m.get(e2) {
        Some(v) => if v != 22 { return 11 },
        None => return 12,
    }

    // Enum keys in HashSet.
    let mut roles = match collections::hash_set[Role](mut p, 4) {
        Ok(s) => s,
        Err(_) => return 13,
    }
    if !roles.add(Role::Reader) || !roles.add(Role::Admin) || !roles.add(Role::Reader) {
        return 14
    }
    if roles.len() != 2 || !roles.contains(Role::Admin) || roles.contains(Role::Writer) {
        return 15
    }
    if !roles.discard(Role::Reader) || roles.contains(Role::Reader) {
        return 16
    }
    0
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"custom_hash\"\nentry = \"main.tr\"\n",
    )
    .unwrap();

    let project = trout_check::resolve_project(&dir).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, file)| file).collect();
    let mir = lower_to_mir("custom_hash", &files, &Default::default()).unwrap();
    let mir_res = run_mir_fn(&mir, "trout_main", &[], 10_000_000).unwrap();
    assert_eq!(mir_res.ret_i64, 0, "MIR returned {}", mir_res.ret_i64);

    for backend in ["cranelift", "llvm"] {
        let out = compile_and_run_bin(&src, &dir, backend);
        assert_eq!(out.status.code(), Some(0), "{backend}: {out:?}");
    }

    // Negative test: struct missing Hash/Eq is rejected.
    let bad = dir.join("missing_hash.tr");
    fs::write(
        &bad,
        r#"use std::collections

struct Opaque {
    v: i64,
}

fn main() -> i64 {
    pool p = StackPool::fixed(1024)
    let _ = collections::hash_map[Opaque, i64](mut p, 4)
    0
}
"#,
    )
    .unwrap();
    let bad_check = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["check"])
        .arg(&bad)
        .output()
        .unwrap();
    assert!(
        !bad_check.status.success(),
        "expected struct without Hash+Eq to be rejected"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn structured_error_kinds_distinguished_on_host_and_sim() {
    let dir = temp_dir("error_kinds");

    // Shared FS + Net error-kind discrimination program for both host OS and @sim_test.
    let shared_code = r#"use std::fs
use std::io
use std::net

fn check_fs_error_kinds() -> i64 ! FS {
    pool p = StackPool::fixed(4096)
    // NotFound
    let ok_nf = match fs::open(mut p, "definitely_missing_108.txt") {
        Err(fs::NotFound) => true,
        _ => false,
    }
    if !ok_nf {
        return 1
    }
    let ok_nf_kind = match fs::open(mut p, "definitely_missing_108.txt") {
        Err(e) => e.kind() == io::ErrorKind::NotFound,
        Ok(f) => {
            let _ = fs::close(move f)
            false
        },
    }
    if !ok_nf_kind {
        return 2
    }

    // AlreadyExists
    match fs::create_dir("err_dir_108") {
        Ok(true) => {},
        _ => return 3,
    }
    let ok_ae = match fs::create_dir("err_dir_108") {
        Err(e) => match e {
            fs::AlreadyExists => e.kind() == io::ErrorKind::AlreadyExists,
            _ => false,
        },
        Ok(_) => false,
    }
    if !ok_ae {
        return 4
    }

    // NotEmpty
    match fs::write_str_file(mut p, "err_dir_108/child.txt", "hello") {
        Ok(5) => {},
        _ => return 5,
    }
    let ok_ne = match fs::remove_dir("err_dir_108") {
        Err(e) => match e {
            fs::NotEmpty => e.kind() == io::ErrorKind::NotEmpty,
            _ => false,
        },
        Ok(_) => false,
    }
    if !ok_ne {
        return 6
    }

    // NotADirectory
    let ok_nad = match fs::read_dir(mut p, "err_dir_108/child.txt", 32) {
        Err(e) => match e {
            fs::NotADirectory => e.kind() == io::ErrorKind::NotADirectory,
            _ => false,
        },
        Ok(_) => false,
    }
    if !ok_nad {
        return 7
    }

    // PoolFull
    pool tiny = StackPool::fixed(1)
    let ok_pf = match fs::read_dir(mut tiny, "err_dir_108", 64) {
        Err(e) => match e {
            fs::FsPoolFull => e.kind() == io::ErrorKind::PoolFull,
            _ => false,
        },
        Ok(_) => false,
    }
    if !ok_pf {
        return 8
    }

    let _ = fs::remove_file("err_dir_108/child.txt")
    let _ = fs::remove_dir("err_dir_108")
    0
}

fn check_net_error_kinds() -> i64 ! Async, Net {
    pool p = StackPool::fixed(4096)

    // Bind an ephemeral port, read back its bound address, and verify a second bind gets AddrInUse.
    let l1 = match net::listen(mut p, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => return 10,
    }
    let mut addr_buf = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => return 11,
    }
    let n = match l1.local_addr(mut addr_buf) {
        Ok(n) => n,
        Err(_) => return 12,
    }
    let bound_bytes = match core::view(addr_buf, 0, n) {
        Some(b) => b,
        None => return 13,
    }
    let bound_addr = match Str::from_bytes(mut p, bound_bytes) {
        Ok(s) => s,
        Err(_) => return 14,
    }
    let ok_in_use = match net::listen(mut p, bound_addr) {
        Err(e) => match e {
            net::AddrInUse => e.kind() == io::ErrorKind::AddrInUse,
            _ => false,
        },
        Ok(l2) => {
            let _ = l2.close()
            false
        },
    }
    if !ok_in_use {
        return 15
    }

    // Close the listener and verify connecting to that closed port yields ConnectionRefused.
    if !l1.close() {
        return 16
    }
    // Winsock can retry a refused loopback connection for several seconds.
    // Let it report the socket error before our own deadline expires.
    let ok_refused = match net::connect(mut p, bound_addr, 10000).await {
        Err(e) => match e {
            net::ConnectionRefused => e.kind() == io::ErrorKind::ConnectionRefused,
            _ => false,
        },
        Ok(s) => {
            let _ = s.close()
            false
        },
    }
    if !ok_refused {
        return 17
    }

    // Invalid address yields InvalidInput.
    let ok_invalid = match net::listen(mut p, "bad-socket-addr") {
        Err(e) => match e {
            net::InvalidInput => e.kind() == io::ErrorKind::InvalidInput,
            _ => false,
        },
        Ok(l3) => {
            let _ = l3.close()
            false
        },
    }
    if !ok_invalid {
        return 18
    }
    0
}
"#;

    // 1. Native host execution on both Cranelift and LLVM -O3.
    let host_src = dir.join("host_errors.tr");
    fs::write(
        &host_src,
        format!(
            "{shared_code}\nfn main() -> i64 ! FS, Net, Async {{\n    let a = check_fs_error_kinds()\n    if a != 0 {{ return a }}\n    check_net_error_kinds().await\n}}\n"
        ),
    )
    .unwrap();
    for backend in ["cranelift", "llvm"] {
        let sandbox = dir.join(backend);
        fs::create_dir_all(&sandbox).unwrap();
        let out = compile_and_run_bin(&host_src, &sandbox, backend);
        assert_eq!(out.status.code(), Some(0), "{backend}: {out:?}");
    }

    // 2. Deterministic @sim_test execution on both Cranelift and LLVM -O3.
    let sim_src = dir.join("sim_errors.tr");
    fs::write(
        &sim_src,
        format!(
            "{shared_code}\n@sim_test\nfn sim_error_kinds() ! FS, Net, Async {{\n    assert_eq(check_fs_error_kinds(), 0)\n    assert_eq(check_net_error_kinds().await, 0)\n}}\n"
        ),
    )
    .unwrap();
    for backend in ["cranelift", "llvm"] {
        run_trout_test(&sim_src, backend);
    }

    let _ = fs::remove_dir_all(&dir);
}
