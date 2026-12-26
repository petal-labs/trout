#![cfg(unix)]

use std::{
    fs, io,
    net::{IpAddr, Ipv6Addr, SocketAddrV6, UdpSocket},
    path::Path,
    process::{Command, Output},
};
use trout_check::TargetProfile;
use trout_llvm::NativeScratch;
use trout_mir::{interp::run_mir_fn_with_files, lower_to_mir};
use trout_runtime::SimRuntime;
mod wasm_support;

fn project(src: &str) -> NativeScratch {
    let dir = NativeScratch::create().unwrap();
    fs::write(dir.join("main.tr"), src).unwrap();
    fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"local_net\"\nentry = \"main.tr\"\n",
    )
    .unwrap();
    dir
}

fn trout(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

// Some CI hosts have ::1 and permit IPv6 group membership but have no ff02::/16
// loopback route. Probe the exact native route before requiring packet delivery.
fn loopback_v6_route() -> bool {
    let s = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let index = if_addrs::get_if_addrs()
        .unwrap()
        .into_iter()
        .find_map(|iface| {
            (iface.ip() == IpAddr::V6(Ipv6Addr::LOCALHOST))
                .then_some(iface.index)
                .flatten()
        })
        .expect("IPv6 loopback interface index");
    let group = "ff02::114".parse::<Ipv6Addr>().unwrap();
    let target = SocketAddrV6::new(group, s.local_addr().unwrap().port(), 0, index);
    match s.send_to(b"route probe", target) {
        Ok(_) => true,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::AddrNotAvailable
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkDown
            ) =>
        {
            false
        }
        Err(e) => panic!("probing IPv6 loopback multicast: {e}"),
    }
}

fn socket_fixture(native_v6_delivery: bool, vectors: bool, host_names: bool) -> NativeScratch {
    let entry = if host_names {
        "check_native_endpoints"
    } else {
        "check_endpoints"
    };
    let src = include_str!("fixtures/local_sockets.tr");
    project(&format!(
        r#"{src}
pub fn main() -> i64 ! Async, Net, FS {{ {entry}({native_v6_delivery}, {vectors}).await }}
@sim_test
fn local_endpoints_replay() ! Async, Net {{ assert_eq(check_endpoints(true, {vectors}).await, 0) }}"#
    ))
}

#[test]
fn native_and_virtual_local_sockets_multicast_and_interfaces() {
    let simdir = socket_fixture(true, true, false);
    let resolved = trout_check::resolve_project(&simdir).unwrap();
    let files = resolved
        .files
        .into_iter()
        .map(|(_, _, f)| f)
        .collect::<Vec<_>>();
    let mir = lower_to_mir("local_net", &files, &Default::default()).unwrap();
    let mut sim = SimRuntime::seeded(117);
    let run = run_mir_fn_with_files(&mir, "trout_main", &[], 10_000_000, sim.files_mut()).unwrap();
    assert_eq!(run.ret_i64, 0);
    assert_eq!(sim.files_mut().active(), 0);
    let native = socket_fixture(loopback_v6_route(), true, true);
    let mut traces = Vec::new();
    for backend in ["cranelift", "llvm"] {
        let mut build = vec!["build", "--bin", "--backend", backend, "-o", "app"];
        let mut replay = vec!["test", "--backend", backend, "--trace", "--seed", "117"];
        if backend == "llvm" {
            build.push("--release");
            replay.push("--release");
        }
        let built = trout(&native, &build);
        assert!(built.status.success(), "{backend}: {built:?}");
        let out = Command::new(native.join("app"))
            .current_dir(&*native)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{backend}: {out:?}");
        assert!(!native.join("channel.sock").exists());
        let result = trout(&simdir, &replay);
        assert!(result.status.success(), "{backend}: {result:?}");
        let lines: Vec<String> = String::from_utf8(result.stdout)
            .unwrap()
            .lines()
            .filter(|s| {
                s.trim_start()
                    .split_once(' ')
                    .is_some_and(|(time, _)| time.parse::<u64>().is_ok())
            })
            .map(str::to_owned)
            .collect();
        assert!(lines.iter().any(|s| s.contains("NetUnixListen")));
        assert!(lines.iter().any(|s| s.contains("NetJoinV6")));
        traces.push(lines);
    }
    assert_eq!(traces[0], traces[1]);
}

#[test]
fn unix_handles_are_linear_and_unforgeable() {
    for bad in [
        r#"fn bad() { let l = net::UnixListener { handle: 7 } }"#,
        r#"fn bad() -> Result[bool,net::NetError] ! Async,Net {
            pool p=StackPool::fixed(64)
            let s=net::unix_connect(mut p,"foo",1).await?
            let _=s.close()
            Ok(s.close())
        }"#,
    ] {
        let dir = project(&format!("use std::net\n{bad}"));
        let res = trout(&dir, &["check"]);
        assert!(
            !res.status.success() && String::from_utf8_lossy(&res.stderr).contains("E0320"),
            "{res:?}"
        );
    }
}

#[test]
fn live_wasm_reports_unsupported_and_wasi_replays_local_sockets() {
    let unsupported = project(
        r#"use std::net
pub fn main() -> i64 ! Async,Net {
    pool p=StackPool::fixed(256)
    match net::unix_listen(mut p,"a") { Err(net::Unsupported)=>{},_=>return 1 }
    match net::unix_connect(mut p,"a",1).await { Err(net::Unsupported)=>{},_=>return 2 }
    match net::interfaces(mut p) { Err(net::Unsupported)=>{},_=>return 3 }
    0
}"#,
    );
    for t in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
        if wasm_support::available(t) && wasm_support::runtime_available(t) {
            let out = trout(&unsupported, &["run", "--target", t.triple]);
            assert_eq!(out.status.code(), Some(0), "{}: {out:?}", t.triple);
            if t == TargetProfile::WASM32_WASIP1 {
                let sim = socket_fixture(true, false, false);
                let out = trout(&sim, &["test", "--target", t.triple]);
                assert!(out.status.success(), "{out:?}");
            }
        }
    }
}
