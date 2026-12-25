use std::{fs, path::Path, process::Command};
use trout_kernel::JsonVal;

const CLIENT: &str = r#"
use std::net
use std::clock
use std::testing
use std::rand

fn framing() -> Result[bool, net::NetError] ! Net, Async {
    pool p = StackPool::fixed(140000)
    let addr = "127.0.0.1:4147"
    let mut server = net::listen(mut p, addr)?
    assert(net::fail_next(addr))
    assert(match net::connect(mut p, addr, 2).await { Err(net::ConnectionReset) => true, _ => false })
    let mut tx = net::connect(mut p, addr, 2).await?
    let mut rx = server.accept(mut p, 2).await?
    let delim = match Bytes::from_str(mut p, "\r\n") { Ok(v) => v, Err(_) => return Err(net::Failed) }
    let mut buf = match Bytes::try_alloc(mut p, 65537, 65) { Ok(v) => v, Err(_) => return Err(net::Failed) }
    // One byte beyond the virtual TCP window forces a partial send and retry.
    assert(match tx.send_all(buf, 2).await { Err(net::TimedOut) => true, _ => false })
    let mut window = match core::view(buf, 0, 65536) { Some(v) => v, None => return Err(net::Failed) }
    assert_eq(net::receive_exact(mut rx, mut window, 2).await?, 65536)
    pool tiny = StackPool::fixed(1)
    assert(match rx.read_until(mut tiny, delim, 8, 2).await { Err(net::NetPoolFull) => true, _ => false })
    assert_eq(net::send_text(mut tx, "no!abc\r\ndef", 2).await?, 11)
    assert(match rx.read_until(mut p, delim, 3, 2).await { Err(net::Failed) => true, _ => false })
    let frame = net::read_until(mut p, mut rx, delim, 5, 2).await?
    assert_eq(frame.len, 5)
    assert_eq(core::octet(frame, 2), 99)
    let mut rest = match core::view(buf, 0, 3) { Some(v) => v, None => return Err(net::Failed) }
    assert_eq(rx.receive_exact(mut rest, 2).await?, 3)
    assert_eq(core::octet(rest, 0), 100)
    assert_eq(core::octet(rest, 2), 102)
    assert(match rx.receive_exact(mut rest, 2).await { Err(net::TimedOut) => true, _ => false })
    assert(tx.close())
    assert(match rx.receive_exact(mut rest, 2).await { Err(net::Failed) => true, _ => false })
    Ok(rx.close() && server.close())
}

@sim_test
fn replay() ! Net, Async, Rand, Clock {
    assert(match framing().await { Ok(v) => v, Err(_) => false })
    let r = match testing::check_i64(128, 0, 220, |x| x < 100) { Ok(v) => v, Err(_) => { assert(false) return } }
    assert(!r.passed && r.shrunk_input == 100)
    // Record the original counterexample as an observable virtual-clock event.
    assert(clock::sleep_ms(r.failing_input).await)
    let pair = match testing::check_pair_i64(128, -30, -10, 10, 30, |a,b| a > -16 || b < 19) { Ok(v) => v, Err(_) => { assert(false) return } }
    assert(!pair.passed && pair.shrunk_a == -16 && pair.shrunk_b == 19)
    let mut xs: Slice[i64] = [1, 2, 3, 4, 5, 6]
    assert(match rand::shuffle(mut xs) { Ok(v) => v, Err(_) => false })
    assert(xs[0] >= 1 && xs[0] <= 6)
}
"#;

fn replay(dir: &Path, backend: &str, seed: &str) -> Vec<JsonVal> {
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args([
            "test",
            "--json",
            "--trace",
            "--backend",
            backend,
            "--seed",
            seed,
        ])
        .arg(dir.join("client.tr"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{backend}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let JsonVal::Object(report) =
        trout_lsp::json_rpc::parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap()
    else {
        panic!("missing report")
    };
    let JsonVal::Array(tests) = &report["tests"] else {
        panic!("missing tests")
    };
    let [JsonVal::Object(test)] = tests.as_slice() else {
        panic!("expected a single replay test: {tests:?}")
    };
    assert_eq!(test["deterministic"], JsonVal::Bool(true));
    let JsonVal::Array(trace) = &test["trace"] else {
        panic!("missing trace")
    };
    for op in [
        "net.NetFault",
        "net.NetSend",
        "net.recv",
        "rand.fill",
        "clock.sleep",
    ] {
        assert!(
            trace
                .iter()
                .any(|line| matches!(line, JsonVal::Str(s) if s.contains(op))),
            "missing {op}: {trace:?}"
        );
    }
    trace.clone()
}

#[test]
fn framed_network_and_shrinking_replay_across_backends() {
    let dir = std::env::temp_dir().join(format!("trout_std_net_testing_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("client.tr"), CLIENT).unwrap();
    let trace = replay(&dir, "cranelift", "73");
    assert_eq!(trace, replay(&dir, "cranelift", "73"));
    assert_eq!(trace, replay(&dir, "llvm", "73"));
    assert_ne!(trace, replay(&dir, "llvm", "74"));
    fs::remove_dir_all(dir).unwrap();
}
