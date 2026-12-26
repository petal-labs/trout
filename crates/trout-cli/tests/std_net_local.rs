#![cfg(unix)]

use socket2::SockRef;
use std::{
    fs, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket},
    path::Path,
    process::{Command, Output},
    time::Duration,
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

struct LoopbackDelivery {
    v4: bool,
    v6: bool,
    v6_loop_disabled: bool,
}

impl LoopbackDelivery {
    const SIM: Self = Self {
        v4: true,
        v6: true,
        v6_loop_disabled: false,
    };

    fn trout_value(&self) -> String {
        format!(
            "LoopbackDelivery {{ v4: {}, v6: {}, v6_loop_disabled: {} }}",
            self.v4, self.v6, self.v6_loop_disabled
        )
    }
}

// A successful multicast send does not guarantee reflection on loopback. Use
// the same bind, group, outgoing interface and options as the Trout fixture.
fn host_reflects(socket: &UdpSocket, target: SocketAddr) -> bool {
    let packet = b"trout multicast probe";
    socket
        .set_read_timeout(Some(Duration::from_millis(250)))
        .unwrap();
    match socket.send_to(packet, target) {
        Ok(n) => assert_eq!(n, packet.len()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::AddrNotAvailable
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkDown
            ) =>
        {
            return false;
        }
        Err(e) => panic!("sending multicast probe to {target}: {e}"),
    }
    let mut received = [0; 64];
    match socket.recv_from(&mut received) {
        Ok((n, _)) => {
            assert_eq!(&received[..n], packet);
            true
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            false
        }
        Err(e) => panic!("receiving multicast probe for {target}: {e}"),
    }
}

fn host_loopback_delivery() -> LoopbackDelivery {
    let v4 = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("IPv4 probe bind");
    let group4 = Ipv4Addr::new(239, 255, 1, 5);
    v4.join_multicast_v4(&group4, &Ipv4Addr::LOCALHOST)
        .expect("IPv4 probe join");
    SockRef::from(&v4)
        .set_multicast_if_v4(&Ipv4Addr::LOCALHOST)
        .expect("IPv4 probe interface");
    v4.set_multicast_loop_v4(true)
        .expect("IPv4 probe multicast loop");
    v4.set_multicast_ttl_v4(1)
        .expect("IPv4 probe multicast TTL");
    let receive4 = host_reflects(&v4, (group4, v4.local_addr().unwrap().port()).into());

    let index = if_addrs::get_if_addrs()
        .unwrap()
        .into_iter()
        .find_map(|iface| {
            (iface.ip() == IpAddr::V6(Ipv6Addr::LOCALHOST))
                .then_some(iface.index)
                .flatten()
        })
        .expect("IPv6 loopback interface index");
    let v6 = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).expect("IPv6 probe bind");
    let group6: Ipv6Addr = "ff02::114".parse().unwrap();
    v6.join_multicast_v6(&group6, index)
        .expect("IPv6 probe join");
    SockRef::from(&v6)
        .set_multicast_if_v6(index)
        .expect("IPv6 probe interface");
    SockRef::from(&v6)
        .set_multicast_hops_v6(1)
        .expect("IPv6 probe multicast hop limit");
    v6.set_multicast_loop_v6(true)
        .expect("IPv6 probe multicast loop");
    let target = SocketAddrV6::new(group6, v6.local_addr().unwrap().port(), 0, index).into();
    let receive6 = host_reflects(&v6, target);
    v6.set_multicast_loop_v6(false)
        .expect("IPv6 probe disable multicast loop");
    LoopbackDelivery {
        v4: receive4,
        v6: receive6,
        v6_loop_disabled: receive6 && host_reflects(&v6, target),
    }
}

fn socket_fixture(delivery: LoopbackDelivery, vectors: bool, host_names: bool) -> NativeScratch {
    let native_delivery = delivery.trout_value();
    let sim_delivery = LoopbackDelivery::SIM.trout_value();
    let entry = if host_names {
        "check_native_endpoints"
    } else {
        "check_endpoints"
    };
    let src = include_str!("fixtures/local_sockets.tr");
    project(&format!(
        r#"{src}
pub fn main() -> i64 ! Async, Net, FS, IO {{ {entry}({native_delivery}, {vectors}).await }}
@sim_test
fn local_endpoints_replay() ! Async, Net {{ assert_eq(check_endpoints({sim_delivery}, {vectors}).await, 0) }}"#
    ))
}

#[test]
fn native_and_virtual_local_sockets_multicast_and_interfaces() {
    let simdir = socket_fixture(LoopbackDelivery::SIM, true, false);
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
    let native = socket_fixture(host_loopback_delivery(), true, true);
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
                let sim = socket_fixture(LoopbackDelivery::SIM, false, false);
                let out = trout(&sim, &["test", "--target", t.triple]);
                assert!(out.status.success(), "{out:?}");
            }
        }
    }
}
