use std::env;
use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, oneshot};

fn step_work(seed: i64, lane: i64) -> i64 {
    let x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407)
        ^ lane.wrapping_mul(1013904223);
    (x & 1048575) + 1
}

async fn run_spawn(pairs: i64) {
    let mut acc: i64 = 0;
    for i in 0..pairs {
        let a = tokio::spawn(async move { step_work(i, 1) });
        let b = tokio::spawn(async move { step_work(i, 2) });
        let (ra, rb) = tokio::join!(a, b);
        acc = acc.wrapping_add(ra.unwrap()).wrapping_add(rb.unwrap());
    }
    println!("completions={} peak_slots=2 checksum={}", pairs * 2, acc);
}

fn pct(sorted: &[i64], num: usize, den: usize) -> i64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[((sorted.len() - 1) * num) / den]
}

async fn run_channel(mode: &str, rounds: i64) {
    let mut samples = Vec::with_capacity(rounds as usize);
    let mut acc: i64 = 0;
    match mode {
        "cap1" | "cap64" => {
            let cap = if mode == "cap64" { 64 } else { 1 };
            let (req_tx, mut req_rx) = mpsc::channel::<i64>(cap);
            let (resp_tx, mut resp_rx) = mpsc::channel::<i64>(cap);
            let pong = tokio::spawn(async move {
                let mut pong_acc: i64 = 0;
                for i in 0..rounds {
                    let expected = i + 1;
                    let got = req_rx.recv().await.expect("req open");
                    assert_eq!(got, expected);
                    resp_tx.send(got).await.expect("resp open");
                    pong_acc += got;
                }
                pong_acc
            });
            for i in 0..rounds {
                let v = i + 1;
                let t0 = Instant::now();
                req_tx.send(v).await.expect("req open");
                let reply = resp_rx.recv().await.expect("resp open");
                let dt = t0.elapsed().as_nanos() as i64;
                assert_eq!(reply, v);
                samples.push(dt);
                acc += reply;
            }
            drop(req_tx);
            let pong_acc = pong.await.unwrap();
            assert_eq!(acc, pong_acc);
        }
        "oneshot" => {
            for i in 0..rounds {
                let v = i + 1;
                let (tx, rx) = oneshot::channel::<i64>();
                let t0 = Instant::now();
                let s = tokio::spawn(async move {
                    tx.send(v).unwrap();
                    v
                });
                let r = tokio::spawn(async move { rx.await.unwrap() });
                let (sa, rb) = tokio::join!(s, r);
                let dt = t0.elapsed().as_nanos() as i64;
                assert_eq!(sa.unwrap(), v);
                assert_eq!(rb.unwrap(), v);
                samples.push(dt);
                acc += v;
            }
        }
        _ => std::process::exit(3),
    }
    samples.sort_unstable();
    println!(
        "mode={mode} rounds={rounds} checksum={acc} rtt_p50_ns={} rtt_p95_ns={} rtt_p99_ns={} rtt_max_ns={}",
        pct(&samples, 50, 100),
        pct(&samples, 95, 100),
        pct(&samples, 99, 100),
        samples.last().copied().unwrap_or(0),
    );
}

async fn handle_http_conn(stream: TcpStream, timeout: Duration) -> bool {
    let fut = async move {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        let mut stream = reader.into_inner();
        let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 15\r\nConnection: close\r\n\r\ntrout-bench-ok\n";
        stream.write_all(resp).await?;
        stream.shutdown().await?;
        Ok::<(), std::io::Error>(())
    };
    matches!(tokio::time::timeout(timeout, fut).await, Ok(Ok(())))
}

async fn run_http(max_conns: usize, read_timeout_ms: u64, concurrency: usize) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    println!("{}", listener.local_addr().unwrap());
    let _ = std::io::stdout().flush();

    let sem = Arc::new(Semaphore::new(concurrency.max(1)));
    let timeout = Duration::from_millis(read_timeout_ms);
    let mut handles = Vec::with_capacity(max_conns);

    for _ in 0..max_conns {
        let permit = sem.clone().acquire_owned().await.unwrap();
        match listener.accept().await {
            Ok((stream, _)) => {
                handles.push(tokio::spawn(async move {
                    let _permit = permit;
                    handle_http_conn(stream, timeout).await
                }));
            }
            Err(_) => {
                drop(permit);
                handles.push(tokio::spawn(async { false }));
            }
        }
    }
    let mut served = 0usize;
    let mut errors = 0usize;
    for h in handles {
        if h.await.unwrap_or(false) {
            served += 1;
        } else {
            errors += 1;
        }
    }
    println!("served={served} errors={errors}");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: trout-bench-tokio-ref <spawn|channel|http> ...");
        std::process::exit(2);
    }
    let workers: usize = env::var("TROUT_REF_WORKERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&w| w > 0)
        .unwrap_or(1);

    let rt = if workers == 1 {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    } else {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .enable_all()
            .build()
            .unwrap()
    };

    rt.block_on(async {
        match args[1].as_str() {
            "spawn" => {
                let pairs = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(50000);
                run_spawn(pairs).await;
            }
            "channel" => {
                let mode = args.get(2).map(String::as_str).unwrap_or("cap1");
                let rounds = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(2000);
                run_channel(mode, rounds).await;
            }
            "http" => {
                let max_conns = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(32);
                let timeout_ms = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(500);
                let concurrency = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(1);
                run_http(max_conns, timeout_ms, concurrency).await;
            }
            _ => std::process::exit(2),
        }
    });
}
