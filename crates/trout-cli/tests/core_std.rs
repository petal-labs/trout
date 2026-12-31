//! Exercise the shipped library through the public CLI, including relocated toolchains.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
struct Project(PathBuf);
impl Project {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "trout_std_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("trout.toml"),
            "[package]\nname = \"client\"\nentry = \"src/main.tr\"\n",
        )
        .unwrap();
        Self(dir)
    }
    fn write(&self, path: &str, src: &str) {
        let p = self.0.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, src).unwrap();
    }
    fn cmd(&self, args: &[&str], root: Option<&Path>) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_trout"));
        c.current_dir(&self.0)
            .args(args)
            .env_remove("TROUT_STD_PATH");
        if let Some(root) = root {
            c.env("TROUT_STD_PATH", root);
        }
        c.output().unwrap()
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn success(out: Output) -> String {
    assert!(
        out.status.success(),
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn std_imports_are_namespaced_resolved_and_locked_transitively() {
    let p = Project::new();
    let root = p.0.join("toolchain");
    p.write(
        "toolchain/a.tr",
        "use std::b as dep\npub fn same(x:i64)->i64 { dep::same(x) }",
    );
    p.write(
        "toolchain/b.tr",
        "pub fn same(x:i64)->i64 ens ret == x { x }",
    );
    p.write("src/std/b.tr", "pub fn same(x:i64)->i64 { 99 }");
    p.write("src/main.tr","use std::a as lib\nspec client.api {pub fn endpoint(x:i64)->i64}\nimpl client.api {pub fn endpoint(x:i64)->i64 { x }}\nfn same(x:i64)->i64 { 44 }\nfn main()->i64 ! IO { println(lib::same(7))\n println(same(1))\n 0 }");
    for args in [
        vec!["run", "--manifest", "trout.toml"],
        vec!["run", "--release", "src/main.tr"],
    ] {
        assert!(success(p.cmd(&args, Some(&root))).contains("7\n44"));
    }
    success(p.cmd(
        &[
            "spec",
            "lock",
            "--manifest",
            "trout.toml",
            "-o",
            "first.lock",
        ],
        Some(&root),
    ));
    let before = fs::read_to_string(p.0.join("first.lock")).unwrap();
    assert!(
        before.contains("std::a") && before.contains("std::b"),
        "{before}"
    );
    p.write(
        "toolchain/b.tr",
        "pub fn same(x:i64)->i64 req x >= 0 ens ret == x { x }",
    );
    success(p.cmd(
        &[
            "spec",
            "lock",
            "--manifest",
            "trout.toml",
            "-o",
            "second.lock",
        ],
        Some(&root),
    ));
    let after = fs::read_to_string(p.0.join("second.lock")).unwrap();
    for module in ["std::a", "std::b", "client.api"] {
        assert_ne!(
            before.lines().find(|l| l.contains(module)),
            after.lines().find(|l| l.contains(module))
        );
    }
    assert!(
        !p.cmd(
            &[
                "verify",
                "--strict",
                "--lock-baseline",
                "first.lock",
                "--manifest",
                "trout.toml"
            ],
            Some(&root)
        )
        .status
        .success()
    );
    p.write(
        "toolchain/b.tr",
        "use std::a\npub fn same(x:i64)->i64 { x }",
    );
    assert!(
        !p.cmd(&["check", "--manifest", "trout.toml"], Some(&root))
            .status
            .success()
    );
    p.write("src/main.tr", "use std::absent\nfn main() {}");
    assert!(
        !p.cmd(&["check", "src/main.tr"], Some(&root))
            .status
            .success()
    );
}

const APP: &str = if cfg!(windows) { "app.exe" } else { "app" };

fn parity(source: &str, expected: &str) {
    let p = Project::new();
    p.write("src/main.tr", source);
    for backend in ["cranelift", "llvm"] {
        let out = success(p.cmd(
            &[
                "build",
                "--bin",
                "--backend",
                backend,
                "-o",
                APP,
                "src/main.tr",
            ],
            None,
        ));
        let run = Command::new(p.0.join(APP))
            .current_dir(&p.0)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{out}: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(run.stdout, expected.as_bytes(), "{backend}");
    }
    let project = trout_check::resolve_project(&p.0).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = trout_mir::lower_to_mir("std", &files, &Default::default()).unwrap();
    let mut runtime = trout_runtime::SimRuntime::seeded(91);
    let output = trout_mir::interp::run_mir_fn_with_files(
        &mir,
        "trout_main",
        &[],
        10000000,
        runtime.files_mut(),
    )
    .unwrap();
    assert_eq!(output.ret_i64, 0);
    assert_eq!(runtime.files_mut().active(), 0);
    assert_eq!(output.stdout_bytes, expected.as_bytes(), "interp");
}

#[test]
fn environment_snapshots_and_terminal_detection_match_the_host() {
    let p = Project::new();
    let source = include_str!("fixtures/environment.tr");
    #[cfg(windows)]
    let source = &source
        .replace("/client", r"\\client.exe")
        .replace("/child", r"\\child")
        .replace("HOME", "USERPROFILE")
        .replace("TMPDIR", "TMP");
    p.write("src/main.tr", source);
    let client = if cfg!(windows) {
        "client.exe"
    } else {
        "client"
    };
    p.write("child/marker", "");
    for flags in [&["--backend", "cranelift"][..], &["--release"][..]] {
        let mut build = vec!["build", "--bin", "-o", client];
        build.extend_from_slice(flags);
        success(p.cmd(&build, None));
        let exe = p.0.join(client);
        let output = Command::new(&exe)
            .current_dir(&p.0)
            .env_clear()
            .env("TROUT_KEEP", "inherited")
            .env("TROUT_CHANGE", "old")
            .env("TROUT_DROP", "gone")
            .output()
            .unwrap();
        assert!(output.status.success(), "{flags:?}: {output:?}");

        #[cfg(windows)]
        success(Command::new(&exe).arg("tty").output().unwrap());

        #[cfg(unix)]
        {
            // Give each fd a tty independently. The guest returns one bit per fd.
            let tty = Command::new("python3")
                .args([
                    "-c",
                    r#"import os, pty, subprocess, sys
master, slave = pty.openpty()
try:
    for expected in (0, 1, 2, 4, 7):
        fds = [slave if expected & bit else subprocess.DEVNULL for bit in (1, 2, 4)]
        result = subprocess.run([sys.argv[1], "tty"], stdin=fds[0], stdout=fds[1], stderr=fds[2])
        if result.returncode != expected:
            sys.exit(f"tty mask {expected}, got {result.returncode}")
finally:
    os.close(master)
    os.close(slave)
"#,
                ])
                .arg(&exe)
                .output()
                .unwrap();
            success(tty);
        }
        let mut simulated = vec!["test", "--seed", "42"];
        simulated.extend_from_slice(flags);
        assert!(success(p.cmd(&simulated, None)).contains("1 passed"));
    }
}

#[test]
fn civil_time_converts_and_formats_through_the_public_api() {
    parity(
        r#"use std::time
fn main() -> i64 ! IO {
    let dt = match time::parse_rfc3339("1969-12-31T18:29:59.125-05:30") {
        Some(v) => v, None => return 1,
    }
    if dt.date.year != 1969 || dt.time.nanos != 125000000 || dt.offset_secs != -19800 {
        return 2
    }
    let timestamp = match time::to_unix(dt) { Some(v) => v, None => return 3 }
    println(timestamp.secs)
    let utc = match time::from_unix_utc(timestamp) { Some(v) => v, None => return 4 }
    if !match time::weekday(utc.date) { time::Wednesday => true, _ => false } {
        return 5
    }
    pool p = StackPool::fixed(64)
    println(match time::format_rfc3339(mut p, utc) { Ok(s) => s, Err(_) => return 6 })
    0
}"#,
        "-1\n1969-12-31T23:59:59.125Z\n",
    );
}

#[test]
fn text_and_formatting_are_bit_exact() {
    parity(
        "use std::str as text
    use std::bytes
    use std::fmt
    use std::math
    fn main()->i64 ! IO {
        pool p=StackPool::fixed(8192)
        let s:Str=\"  hé🐟  \"
        println(text::trim(s))
        println(text::find(s,\"🐟\"))
        println(text::ends_with(s,\"  \"))
        println(match text::slice(s,4,5) {Some(_) => 0, None => 1})
        let b=match Bytes::from_str(mut p,\"abcd\") {Ok(x)=>x,Err(_)=>return 1}
        println(bytes::find(b,b))
        let n=match fmt::parse_i64(\"-9223372036854775808\") {Some(v)=>v,None=>return 2}
        let v=match fmt::format_i64(mut p,n) {Ok(x)=>x,Err(_)=>return 3}
        println(v)
        println(match fmt::parse_i64(\"9223372036854775808\") {Some(_)=>0,None=>1})
        println(math::sqrt(9.0))
        println(math::mul_add(2.0,3.0,1.0))
        0
    }",
        "hé🐟\n5\n1\n1\n0\n-9223372036854775808\n1\n3\n7\n",
    );
}

#[test]
fn numbers_and_join_match_across_backends() {
    parity(
        r#"use std::fmt
fn main()->i64 ! IO {
    pool p=StackPool::fixed(8192)
    let n=match u64::parse("18446744073709551615"){Some(x)=>x,None=>return 1}
    let d=match fmt::format_u64(mut p,n){Ok(x)=>x,Err(_)=>return 2}
    let h=match fmt::format_hex(mut p,n){Ok(x)=>x,Err(_)=>return 3}
    let v=match f64::parse("-1.25e+2"){Some(x)=>x,None=>return 4}
    let f=match fmt::format_f64(mut p,v){Ok(x)=>x,Err(_)=>return 5}
    let mut parts=match p.try_alloc_slice[Str](4,""){Ok(x)=>x,Err(_)=>return 6}
    let _=core::set(mut parts,0,d)
    let _=core::set(mut parts,1,h)
    let _=core::set(mut parts,2,f)
    let _=core::set(mut parts,3,fmt::format_bool(false))
    println(match fmt::join(mut p,parts,"/"){Ok(x)=>x,Err(_)=>return 6})
    println(match u64::parse("18446744073709551616"){Some(_)=>0,None=>1})
    println(match f64::parse("1e+"){Some(_)=>0,None=>1})
    0
}"#,
        "18446744073709551615/ffffffffffffffff/-125/false\n1\n1\n",
    );
}

#[test]
fn slice_and_deterministic_collections() {
    parity(
        r#"use std::slice
use std::collections as c
fn main()->i64 ! IO {
    pool p=StackPool::fixed(8192)
    let mut a:Slice[i64]=[5,1,3,1]
    slice::sort[i64](mut a)
    println(slice::binary_search[i64](a,3))
    println(slice::swap[i64](mut a,-1,3))
    let halves=match slice::split_mut[i64](mut a,2){Some(x)=>x,None=>return 1}
    let (left,right)=halves
    println(left.len+right.len)
    let mapped=match slice::map_slice[i64,i64](a,mut p,|x|x*2){Ok(x)=>x,Err(_)=>return 2}
    let kept=match slice::filter_slice[i64](mapped,mut p,|x|x>2){Ok(x)=>x,Err(_)=>return 3}
    println(kept.len)
    let mut v=match c::vector[i64](mut p,1){Ok(x)=>x,Err(_)=>return 4}
    println(c::push[i64](mut v,19))
    println(c::push[i64](mut v,1))
    println(match c::pop[i64](mut v){Some(x)=>x,None=>return 5})
    let mut m=match c::hash_map[Str,i64](mut p,2){Ok(x)=>x,Err(_)=>return 6}
    println(c::insert[Str,i64](mut m,"abc",42))
    println(c::insert[Str,i64](mut m,"aba",14))
    println(c::insert[Str,i64](mut m,"abc",24))
    println(match c::lookup[Str,i64](m,"abc"){Some(x)=>x,None=>return 7})
    println(c::insert[Str,i64](mut m,"other",12))
    let mut set=match c::hash_set[i64](mut p,2){Ok(x)=>x,Err(_)=>return 8}
    println(c::add[i64](mut set,22))
    println(c::contains[i64](set,22))
    let mut ring=match c::ring_buf[i64](mut p,2){Ok(x)=>x,Err(_)=>return 9}
    let _=c::enqueue[i64](mut ring,31)
    println(match c::dequeue[i64](mut ring){Some(x)=>x,None=>return 10})
    0
}"#,
        "2\n0\n4\n2\n1\n0\n19\n1\n1\n1\n24\n0\n1\n1\n31\n",
    );
}

#[test]
fn json_checks_grammar_and_round_trips_in_pool() {
    parity(
        r#"use std::json
fn main()->i64 ! IO {
    pool p=StackPool::fixed(2048)
    let parsed=match json::parse(mut p," { \"a\" : [0, -12.5e+3, true, null, \"a b\"] } "){Ok(x)=>x,Err(_)=>return 1}
    println(match json::serialize(mut p,parsed){Ok(x)=>x,Err(_)=>return 2})
    println(match json::parse(mut p,"[01]"){Ok(_)=>0,Err(_)=>1})
    println(match json::parse(mut p,"{\"x\":true,}"){Ok(_)=>0,Err(_)=>1})
    println(match json::parse(mut p,"\"\\uD800\""){Ok(_)=>0,Err(_)=>1})
    println(match json::parse(mut p,"\"\\ud83d\\udc1f\""){Ok(_)=>1,Err(_)=>0})
    println(match json::parse(mut p,"0 false"){Ok(_)=>0,Err(_)=>1})
    pool tiny=StackPool::fixed(1)
    println(match json::parse(mut tiny,"null"){Ok(_)=>0,Err(_)=>1})
    0
}"#,
        "{\"a\":[0,-12.5e+3,true,null,\"a b\"]}\n1\n1\n1\n1\n1\n1\n",
    );
}

#[test]
fn native_files_streams_and_environment() {
    let p = Project::new();
    p.write(
        "src/main.tr",
        r#"use std::fs
use std::env
use std::io
fn main()->i64 ! FS,IO,Env {
    pool p=StackPool::fixed(8192)
    let args=match env::args(mut p,256){Ok(v)=>v,Err(_)=>return 1}
    let arg=match core::get(args,1){Some(v)=>v,None=>return 2}
    let name=match env::var(mut p,"TROUT_STD_TEST",128){Ok(v)=>v,Err(_)=>return 3}
    let input=match io::stdin(mut p,64){Ok(v)=>v,Err(_)=>return 4}
    let mut file=match fs::create(mut p,"file.txt"){Ok(v)=>v,Err(_)=>return 5}
    if fs::write(mut file,input)!=input.len{return 6}
    let _=fs::close(move file)
    let data=match fs::read_file(mut p,"file.txt"){Ok(v)=>v,Err(_)=>return 7}
    let _=io::stdout(data)
    let _=io::stderr_text(arg)
    let _=io::stderr_text(name)
    env::exit_code(0)
}"#,
    );
    for backend in ["cranelift", "llvm"] {
        success(p.cmd(
            &[
                "build",
                "--bin",
                "--backend",
                backend,
                "-o",
                APP,
                "src/main.tr",
            ],
            None,
        ));
        let mut child = Command::new(p.0.join(APP))
            .arg("arg")
            .env("TROUT_STD_TEST", "val")
            .current_dir(&p.0)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child.stdin.take().unwrap().write_all(b"a\0b\xff").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{:?} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, b"a\0b\xff");
        assert_eq!(out.stderr, b"argval");
        assert_eq!(fs::read(p.0.join("file.txt")).unwrap(), out.stdout);
    }
}

// A pipe can hand over its input in pieces (#403). The program takes a four-byte
// header, which must not wait for more input, and then reads the rest.
#[test]
fn stdin_reads_past_short_reads_to_the_end_or_limit() {
    use std::io::{Read, Write};
    use std::time::Duration;

    let p = Project::new();
    p.write(
        "src/main.tr",
        r#"use std::io
fn main()->i64 ! IO {
    pool p=StackPool::fixed(400000)
    let head=match io::stdin(mut p,4){Ok(v)=>v,Err(_)=>return 1}
    if io::stdout(head)!=4{return 2}
    let rest=match io::stdin(mut p,300000){Ok(v)=>v,Err(_)=>return 3}
    if io::stdout(rest)!=rest.len{return 4}
    0
}"#,
    );
    for backend in ["cranelift", "llvm"] {
        success(p.cmd(
            &[
                "build",
                "--bin",
                "--backend",
                backend,
                "-o",
                APP,
                "src/main.tr",
            ],
            None,
        ));
        // Larger than a pipe's buffer, so one read can't return it all.
        let large: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut child = Command::new(p.0.join(APP))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = child.stdout.take().unwrap();
        input.write_all(b"head").unwrap();
        let mut head = [0; 4];
        output.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"head", "{backend}");
        input.write_all(b"first").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        input.write_all(&large).unwrap();
        drop(input);
        let mut rest = Vec::new();
        output.read_to_end(&mut rest).unwrap();
        assert!(child.wait().unwrap().success(), "{backend}");
        assert_eq!(rest.len(), 5 + large.len(), "{backend}");
        assert!(rest == [b"first".as_slice(), &large].concat(), "{backend}");

        #[cfg(unix)]
        {
            use std::net::{TcpListener, TcpStream};
            use std::os::fd::OwnedFd;
            // Closing a socket that has unread data resets it, so the child's
            // read fails after it has already received some bytes.
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut stdin = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut peer, _) = listener.accept().unwrap();
            stdin.write_all(b"unread").unwrap();
            let mut child = Command::new(p.0.join(APP))
                .stdin(OwnedFd::from(stdin))
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            peer.write_all(b"head").unwrap();
            let mut output = child.stdout.take().unwrap();
            output.read_exact(&mut head).unwrap();
            peer.write_all(b"part").unwrap();
            std::thread::sleep(Duration::from_millis(300));
            drop(peer);
            let mut rest = Vec::new();
            output.read_to_end(&mut rest).unwrap();
            assert_eq!(child.wait().unwrap().code(), Some(3), "{backend}");
            assert!(rest.is_empty(), "{backend}: {rest:?}");
        }
    }
}

#[test]
fn simulation_executes_test_body_and_keeps_files_virtual() {
    let p = Project::new();
    let source = r#"use std::fs
@sim_test
fn virtual_file() ! FS {
    pool p=StackPool::fixed(2048)
    let mut f=match fs::create(mut p,"virtual.txt"){Ok(v)=>v,Err(_)=>{assert(false) return}}
    assert_eq(fs::write_text(mut f,"hello"),5)
    let bytes=match fs::read_file(mut p,"virtual.txt"){Ok(v)=>v,Err(_)=>{assert(false) return}}
    assert_eq(bytes.len,5)
}"#;
    p.write("test.tr", source);
    for backend in ["cranelift", "llvm"] {
        success(p.cmd(
            &["test", "--backend", backend, "--seed", "91", "test.tr"],
            None,
        ));
        assert!(!p.0.join("virtual.txt").exists());
    }
    p.write("test.tr", &source.replace("bytes.len,5", "bytes.len,4"));
    assert!(!p.cmd(&["test", "test.tr"], None).status.success());
    p.write("test.tr", "@sim_test\nfn failed_status() -> i64 { 256 }");
    let failure = p.cmd(&["test", "--json", "test.tr"], None);
    assert!(
        !failure.status.success(),
        "a nonzero Trout result must fail the replay"
    );
}

#[test]
fn effect_and_file_ownership_errors_are_static() {
    let p = Project::new();
    for (source, code) in [
        (
            "use std::slice\nfn later(x:i64)->i64 ! Async {x} fn main(){pool p=StackPool::fixed(64) let xs:Slice[i64]=[1] let f=|x|later(x) let _=slice::map_slice[i64,i64](xs,mut p,f)}",
            "Async",
        ),
        (
            "use std::fs\nfn main() {pool p=StackPool::fixed(100) let _=fs::open(mut p,\"x\")}",
            "FS",
        ),
        (
            "use std::env\n@sim_test\nfn bad() ! Env {let _=env::arg_count()}",
            "Env",
        ),
        (
            "use std::io\n@sim_test\nfn bad() ! IO {let _=io::is_tty_stdout() let _=io::stdout_text(\"live\")}",
            "explicit simulator mock",
        ),
        (
            "use std::io\nfn helper() ! IO {let _=io::stdout_text(\"bad\")} fn main(){helper()}",
            "IO",
        ),
        (
            "use std::fs\nfn main() ! FS {pool p=StackPool::fixed(80) let mut f=match fs::open(mut p,\"x\"){Ok(v)=>v,Err(_)=>return} let _=fs::close(move f) let _=fs::size(f)}",
            "move",
        ),
        (
            "use std::net\nfn bad() ! Async,Net {let mut tasks=TaskPool::fixed(2) let _=async scope(mut tasks) |s| {let _=core::net_close(\"\",1) let a=s.spawn(foo()) let b=s.spawn(foo()) s.try_join(a,b).await}}",
            "through std::net",
        ),
        (
            "use std::net\nfn bad(mut s:net::TcpStream) ! Net {let _=net::close_stream(move s)}",
            "borrowed",
        ),
        (
            "use std::net\nfn bad()->i64 {let x=net::TcpStream{handle:1} x.handle}",
            "opened",
        ),
        (
            "use std::clock\nfn bad() ! Clock {let _=clock::sleep(clock::Duration{millis:1})}",
            "Async",
        ),
    ] {
        p.write("test.tr", source);
        let out = p.cmd(&["check", "test.tr"], None);
        let report = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success() && report.contains(code), "{report}");
    }
}

#[test]
fn verifier_checks_each_swap_access_and_split_point() {
    let p = Project::new();
    p.write("src/main.tr", "use std::slice\nfn main(){}");
    let out = success(p.cmd(&["verify", "--strict", "--json", "src/main.tr"], None));
    assert!(
        out.matches("\"kind\": \"index_bounds\"").count() >= 4,
        "missing swap access proofs"
    );
    assert!(out.contains("std__slice__split_point"));
    // Unmutated std proves every bound it declares.
    assert!(
        !out.contains("runtime_checked"),
        "std must prove its bounds"
    );
    let mut bad = include_str!("../../../std/slice.tr").to_owned();
    bad = bad.replace("i >= xs.len", "i > xs.len");
    p.write("library/slice.tr", &bad);
    // `swap` has no contract, so the weakened guard is no longer proven: the verifier
    // reports its index as runtime-checked (trap 105) instead of proving it.
    let mutant = p.cmd(
        &["verify", "--strict", "src/main.tr"],
        Some(&p.0.join("library")),
    );
    let report = String::from_utf8_lossy(&mutant.stdout).into_owned();
    assert!(mutant.status.success(), "{report}");
    let swap = report
        .lines()
        .find(|l| l.starts_with("std__slice__swap ->"))
        .unwrap_or_else(|| panic!("no swap line: {report}"));
    assert!(swap.contains("runtime-checked"), "{swap}");
}

#[test]
fn callbacks_capture_caller_values_and_run_synchronous_effects_in_order() {
    parity(
        r#"use std::slice
fn main()->i64 ! IO {
    pool p=StackPool::fixed(1000)
    let xs:Slice[i64]=[2,4]
    let mut calls=0
    let i=30
    let cb=|x| { calls+=1 println(calls) x+i }
    let out=match slice::map_slice[i64,i64,!IO](xs,mut p,cb){Ok(x)=>x,Err(_)=>return 2}
    println(match core::get(out,1){Some(x)=>x,None=>return 3})
    println(calls)
    0
}"#,
        "1\n2\n34\n2\n",
    );
}

#[test]
fn standard_constants_variants_and_private_symbols_have_module_scope() {
    let p = Project::new();
    let root = p.0.join("lib");
    p.write("lib/a.tr","const STEP:i64=2\npub enum Choice {Missing,Found(i64)}\nfn hidden()->i64{5}\npub fn choose()->Choice {Found(STEP+hidden())}");
    p.write(
        "lib/b.tr",
        "const STEP:i64=99\npub enum Choice{Missing,Found(i64)}\npub fn choose()->Choice{Missing}",
    );
    p.write("src/main.tr","use std::a\nuse std::b\nfn main()->i64 ! IO {println(match a::choose(){a::Found(x)=>x,a::Missing=>0}) println(match b::choose(){b::Found(x)=>x,b::Missing=>3}) 0}");
    assert_eq!(
        success(p.cmd(&["run", "src/main.tr"], Some(&root))),
        "7\n3\n"
    );
    p.write("src/main.tr", "use std::a\nfn main()->i64{a::hidden()}");
    assert!(
        !p.cmd(&["check", "src/main.tr"], Some(&root))
            .status
            .success()
    );
}

#[test]
fn explicit_aliases_and_legacy_format_calls_can_coexist() {
    let p = Project::new();
    let tree = p.0.join("toolchain");
    p.write("toolchain/custom.tr", "pub fn concat(x:i64)->i64{x+1}");
    p.write(
        "toolchain/fmt.tr",
        "pub fn concat(x:i64)->i64{x+2} pub fn parse_i64(x:Str)->Option[i64]{Some(3)}",
    );
    p.write("src/main.tr","use std::custom as fmt\nfn main()->i64 ! IO {println(fmt::concat(4)) println(match i64::parse(\"3\"){Some(x)=>x,None=>0}) 0}");
    assert_eq!(
        success(p.cmd(&["run", "src/main.tr"], Some(&tree))),
        "5\n3\n"
    );
    p.write("src/main.tr","use std::fmt as strings\nfn main()->i64 ! IO {println(strings::concat(4)) println(fmt::concat(5)) 0}");
    assert_eq!(
        success(p.cmd(&["run", "src/main.tr"], Some(&tree))),
        "6\n7\n"
    );
}

#[test]
fn file_cleanup_runs_for_fixed_and_reserved_regions_on_early_return() {
    let p = Project::new();
    p.write(
        "test.tr",
        r#"use std::fs
fn early(mut p:@stack)->Result[i64,PoolFull] ! FS,Alloc(p){
    let _file=match fs::create(mut p,"out"){Ok(f)=>f,Err(_)=>return Err(PoolFull)}
    let _=Bytes::try_alloc(mut p,2000,0)?
    Ok(1)
}
@sim_test
fn cleanup() ! FS,Mem {
    pool fixed=StackPool::fixed(80)
    let _=early(mut fixed)
    let mut virtual_pool=match StackPool::try_reserve(80){Ok(v)=>v,Err(_)=>{assert(false) return}}
    let _=early(mut virtual_pool)
    let mut shared=SharedPool::fixed(400)
    let mut chunk=match shared.try_chunk(80){Ok(v)=>v,Err(_)=>{assert(false) return}}
    let _=early(mut chunk)
}"#,
    );
    for backend in ["llvm", "cranelift"] {
        success(p.cmd(&["test", "--backend", backend, "test.tr"], None));
    }
    assert!(!p.0.join("out").exists());
}

#[test]
fn stream_order_and_virtual_files_agree_with_the_interpreter() {
    parity(
        r#"use std::fs
use std::io
fn main()->i64 ! IO,FS {
    pool p=StackPool::fixed(512)
    let mut f=match fs::create(mut p,"data"){Ok(f)=>f,Err(_)=>return 1}
    let _=fs::write_text(mut f,"raw")
    let data=match fs::read_file(mut p,"data"){Ok(b)=>b,Err(_)=>return 2}
    let _=io::stdout(data)
    println(" line")
    0
}"#,
        "raw line\n",
    );
}
#[test]
fn json_selects_nested_values_by_decoded_key_or_index() {
    parity(
        r#"use std::json
fn main()->i64 ! IO {
    pool p=StackPool::fixed(2048)
    let doc=match json::parse(mut p,"{\"\\uD83D\\uDC1F\":[null,{\"x\\n\":true}]}"){Ok(x)=>x,Err(_)=>return 1}
    let arr=match json::field(doc,"🐟"){Some(x)=>x,None=>return 2}
    let obj=match json::child(arr,1){Some(x)=>x,None=>return 3}
    let value=match json::field(obj,"x\n"){Some(x)=>x,None=>return 4}
    println(match json::serialize(mut p,value){Ok(s)=>s,Err(_)=>return 5})
    0
}"#,
        "true\n",
    );
}

#[test]
fn pool_initializers_and_checked_stores_respect_layout_and_backing_lifetimes() {
    let p = Project::new();
    for src in [
        "use std::crypto\nfn bad(key:Bytes,nonce:Bytes,data:Bytes)->Result[Bytes,crypto::AeadError]{pool p=StackPool::fixed(128) crypto::chacha20_poly1305_seal(mut p,key,nonce,data,data)} fn main(){}",
        "use std::crypto\nfn bad(key:Bytes,nonce:Bytes,data:Bytes)->Result[Bytes,crypto::AeadError]{pool p=StackPool::fixed(128) crypto::chacha20_poly1305_open(mut p,key,nonce,data,data)} fn main(){}",
        "fn main(){pool p=StackPool::fixed(1000) let mut xs=match p.try_alloc_slice[i64](2,0){Ok(v)=>v,Err(_)=>return} let _=core::set(mut xs,0,(1,2))}",
        "fn bad(mut p:@stack)->Result[Slice[Str],PoolFull] ! Alloc(p){pool s=StackPool::fixed(100) let v=Str::from_lit(mut s,\"x\")? p.try_alloc_slice[Str](2,v)} fn main(){}",
        "fn bad(mut p:@stack)->Result[Slice[Str],PoolFull] ! Alloc(p){let mut out=p.try_alloc_slice[Str](1,\"\")? pool s=StackPool::fixed(100) let v=Str::from_lit(mut s,\"x\")? let _=core::set(mut out,0,v) Ok(out)} fn main(){}",
    ] {
        p.write("main.tr", src);
        assert!(
            !p.cmd(&["build", "-o", "test.o", "main.tr"], None)
                .status
                .success(),
            "{src}"
        );
    }
}

#[test]
fn unsigned_compatibility_format_and_ieee_special_values() {
    parity(
        r#"use std::fmt
use std::math
fn main()->i64 ! IO {
    pool p=StackPool::fixed(256)
    let u=match u64::parse("18446744073709551615"){Some(x)=>x,None=>return 1}
    println(match fmt::concat_u64(mut p,"=",u){Ok(s)=>s,Err(_)=>return 2})
    println(core::bits(math::min(-0.0,0.0)))
    println(core::bits(math::max(0.0,-0.0)))
    println(core::bits(math::abs(core::from_bits(-1))))
    println(core::bits(math::canonical(core::from_bits(9218868437227405313))))
    println(math::min(core::from_bits(-1),2.0))
    0
}"#,
        "=18446744073709551615\n-9223372036854775808\n0\n9221120237041090560\n9221120237041090560\n2\n",
    );
}

#[test]
fn hash_table_removal_preserves_wrapped_probe_chains_and_slot_order() {
    parity(
        r#"use std::collections as c
fn main()->i64 ! IO {
    pool p=StackPool::fixed(2048)
    let mut map=match c::hash_map[Str,i64](mut p,4){Ok(m)=>m,Err(_)=>return 1}
    let _=c::insert[Str,i64](mut map,"d",1)
    let _=c::insert[Str,i64](mut map,"h",2)
    let _=c::insert[Str,i64](mut map,"l",3)
    let _=c::insert[Str,i64](mut map,"p",4)
    println(match c::remove[Str,i64](mut map,"d"){Some(v)=>v,None=>return 2})
    println(match c::lookup[Str,i64](map,"p"){Some(v)=>v,None=>return 3})
    let _=c::insert[Str,i64](mut map,"t",5)
    for i in 0..4 {
        match c::entry[Str,i64](map,i){Some(pair)=>{let (key,value)=pair println(key)},None=>return 4}
    }
    0
}"#,
        "1\n4\nl\np\nt\nh\n",
    );
}

#[test]
fn hash_keys_have_stable_contents() {
    let p = Project::new();
    p.write(
        "src/main.tr",
        r#"use std::collections as c
fn main() {
    pool p = StackPool::fixed(256)
    let k = match Bytes::from_str(mut p,"x") {Ok(v)=>v,Err(_)=>return}
    let mut m = match c::hash_map[Bytes,i64](mut p,2){Ok(v)=>v,Err(_)=>return}
    let _ = c::insert[Bytes,i64](mut m,k,1)
}"#,
    );
    let out = p.cmd(&["build", "src/main.tr", "-o", "app.o"], None);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("hash keys"));
}

#[test]
fn option_and_result_forward_effects_only_when_the_callback_runs() {
    parity(
        r#"use std::option
use std::result
fn marked(x: i64) -> i64 ! IO { println(x) x + 1 }
fn next(x: i64) -> Option[i64] ! IO { Some(marked(x)) }
fn checked(x: i64) -> Result[i64, i64] ! IO { Ok(marked(x)) }
fn main() -> i64 ! IO {
    let absent: Option[i64] = None
    let bad: Result[i64, i64] = Err(7)
    let a = option::map[i64, i64](Some(1), marked)
    let b = option::and_then[i64, i64](a, next)
    let _ = option::and_then[i64, i64](absent, next)
    let _ = result::and_then[i64, i64, i64](bad, checked)
    let c = result::map_err[i64, i64, i64](bad, marked)
    let d = result::map[i64, i64, i64](Ok(3), marked)
    let f = result::and_then[i64, i64, i64](d, checked)
    if option::unwrap_or[i64](b, 0) != 3 || result::unwrap_or[i64, i64](f, 0) != 5 { return 1 }
    match c { Err(x) => x - 8, Ok(_) => 2 }
}"#,
        "1\n2\n7\n3\n4\n",
    );
    let p = Project::new();
    p.write(
        "src/main.tr",
        r#"use std::option
fn effect(x: i64) -> i64 ! IO { println(x) x }
fn main() -> i64 { option::unwrap_or[i64](option::map[i64, i64](Some(1), effect), 0) }
"#,
    );
    let denied = p.cmd(&["check"], None);
    assert!(!denied.status.success());
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("E0316"),
        "{denied:?}"
    );
}
