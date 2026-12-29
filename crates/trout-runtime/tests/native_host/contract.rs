use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use std::{env, fs, io, thread};
use trout_runtime::standard_io::{FileTable, Op, io_error_code};

const ARGS: [&str; 5] = ["", "trout 🐟", "two words\\", "a\"b", "&|%<>"];
const PAYLOAD: usize = 512 * 1024;
const OWNER: usize = 120;

fn bytes(path: &Path) -> &[u8] {
    path.to_str().unwrap().as_bytes()
}

fn child(mode: &str) {
    match mode {
        "capture" => {
            assert!(env::args().skip(2).eq(ARGS));
            assert_eq!(env::var("TROUT_CHILD").unwrap(), "水");
            assert_eq!(fs::read("cwd.bin").unwrap(), b"ok");
            for i in 0..128u8 {
                io::stderr().write_all(&[255 - i; 4096]).unwrap();
                io::stdout().write_all(&[i; 4096]).unwrap();
            }
        }
        "echo" => {
            let mut buf = Vec::new();
            io::stdin().read_to_end(&mut buf).unwrap();
            io::stdout().write_all(&buf).unwrap();
        }
        "sleep" => thread::sleep(Duration::from_secs(60)),
        "exit" => std::process::exit(9),
        _ => panic!("unknown child mode"),
    }
}

struct Host(FileTable);
impl Host {
    fn input(&mut self, op: Op, data: &[u8], id: i64) -> i64 {
        self.0.input(op as i64, data, id, OWNER)
    }
    fn output(&mut self, op: Op, data: &mut [u8], id: i64) -> i64 {
        self.0.output(op as i64, data, id)
    }
    fn cleanup(&mut self) {
        self.0.release(OWNER, 1);
        assert_eq!(self.0.active(), 0);
    }
    fn spawn(&mut self, dir: &Path, mode: &str, flags: i64) -> i64 {
        assert_eq!(
            self.input(Op::ProcessBegin, bytes(&env::current_exe().unwrap()), flags),
            0
        );
        assert_eq!(self.input(Op::ProcessCwd, bytes(dir), 0), 0);
        assert_eq!(self.input(Op::ProcessArg, mode.as_bytes(), 0), 0);
        if mode == "capture" {
            for arg in ARGS {
                assert_eq!(self.input(Op::ProcessArg, arg.as_bytes(), 0), 0);
            }
            assert_eq!(self.input(Op::ProcessEnvKey, b"TROUT_CHILD", 0), 0);
            assert_eq!(self.input(Op::ProcessEnvValue, "水".as_bytes(), 0), 0);
        }
        let id = self.input(Op::ProcessSpawn, b"", 0);
        assert!(id > 0, "spawn status {id}");
        id
    }
    fn capture(&mut self, dir: &Path) {
        let id = self.spawn(dir, "capture", 64);
        let mut out = vec![0; PAYLOAD * 2];
        assert_eq!(
            self.output(Op::ProcessCapture, &mut out, id),
            out.len() as i64
        );
        assert_eq!(
            self.input(Op::ProcessCaptureStderrLen, b"", id),
            PAYLOAD as i64
        );
        assert_eq!(self.input(Op::ProcessWait, b"", id), 0);
        for (i, page) in out.as_chunks::<4096>().0.iter().enumerate() {
            let expected = if i < 128 {
                i as u8
            } else {
                255 - (i - 128) as u8
            };
            assert!(page.iter().all(|b| *b == expected));
        }
        self.cleanup();
    }
    fn processes(&mut self, dir: &Path) {
        self.capture(dir);
        let id = self.spawn(dir, "capture", 64);
        assert_eq!(self.output(Op::ProcessCapture, &mut [0; 8], id), -24);
        self.cleanup();
        let id = self.spawn(dir, "echo", 2 | (2 << 2));
        let stdin = self.input(Op::ProcessTakeStdin, b"", id);
        let stdout = self.input(Op::ProcessTakeStdout, b"", id);
        assert_eq!(self.input(Op::ProcessPipeWrite, b"\0\xff\n", stdin), 3);
        assert_eq!(self.input(Op::ProcessPipeClose, b"", stdin), 0);
        let mut data = [0; 3];
        assert_eq!(self.output(Op::ProcessPipeRead, &mut data, stdout), 3);
        assert_eq!(&data, b"\0\xff\n");
        assert_eq!(self.input(Op::ProcessWait, b"", id), 0);
        self.cleanup();
        let id = self.spawn(dir, "sleep", 0);
        let end = Instant::now() + Duration::from_millis(20);
        while Instant::now() < end {
            assert_eq!(self.input(Op::ProcessTryWait, b"", id), -2);
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(self.input(Op::ProcessKill, b"", id), 0);
        assert!(self.input(Op::ProcessWait, b"", id) > 0);
        self.cleanup();
        self.spawn(dir, "sleep", 0);
        self.cleanup();
        assert_eq!(
            self.input(Op::ProcessBegin, bytes(&dir.join("missing.exe")), 64),
            0
        );
        assert_eq!(self.input(Op::ProcessSpawn, b"", 0), -10);
        self.cleanup();
    }
    fn files(&mut self, dir: &Path) {
        let path = dir.join("鱼 file.bin");
        let tmp = dir.join("tmp.bin");
        assert_eq!(self.input(Op::FileOpen, bytes(&path), 0), -10);
        let id = self.input(Op::FileOpenWith, bytes(&path), 1 | 2 | 16);
        assert!(id > 0);
        assert_eq!(self.input(Op::FileWrite, b"old", id), 3);
        assert_eq!(self.input(Op::FileOffset, b"", 1), 0);
        assert_eq!(self.input(Op::FileWriteAt, b"\xff", id), 1);
        assert_eq!(self.input(Op::FileOffset, b"", 0), 0);
        let mut b = [0; 3];
        assert_eq!(self.output(Op::FileReadAt, &mut b, id), 3);
        assert_eq!(&b, b"o\xffd");
        let map = self.input(Op::MmapOpen, &32i64.to_le_bytes(), id);
        assert!(map > 0);
        let mut tell = [0; 16];
        tell[8] = 1;
        assert_eq!(self.input(Op::FileSeek, &tell, id), 3);
        assert_eq!(self.input(Op::FileSyncAll, b"", id), 0);
        let reader = self.input(Op::FileOpen, bytes(&path), 0);
        assert!(reader > 0);
        assert_eq!(self.output(Op::FileRead, &mut b, reader), 3);
        assert_eq!(&b, b"o\xffd");
        assert_eq!(self.input(Op::FileTryLock, b"x", id), 1);
        assert_eq!(self.input(Op::FileTryLock, b"s", reader), 0);
        assert_eq!(self.input(Op::FileUnlock, b"", id), 1);
        assert_eq!(self.input(Op::FileWrite, b"more", id), 4);
        assert_eq!(self.0.mapping_byte(map, 1), Some(255));
        assert_eq!(self.0.mapping_byte(map, 3), None);
        self.cleanup();

        let id = self.input(Op::TempCreate, bytes(&tmp), 0);
        assert!(id > 0);
        assert_eq!(self.input(Op::TempCreate, bytes(&tmp), 0), -12);
        assert_eq!(self.input(Op::FileWrite, b"new", id), 3);
        assert_eq!(self.input(Op::TempPersist, bytes(&path), id), 0);
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(!tmp.exists());
        let id = self.input(Op::TempCreate, bytes(&tmp), 0);
        assert_eq!(
            self.input(Op::TempPersist, bytes(&dir.join("absent/sub")), id),
            -10
        );
        assert!(!tmp.exists());
        let id = self.input(Op::TempCreate, bytes(&tmp), 0);
        fs::rename(&tmp, dir.join("saved")).unwrap();
        fs::write(&tmp, b"other").unwrap();
        assert_eq!(self.input(Op::TempPersist, bytes(&path), id), -10);
        assert_eq!(fs::read(&tmp).unwrap(), b"other");
        assert_eq!(fs::read(&path).unwrap(), b"new");
        fs::remove_file(&tmp).unwrap();
        assert!(self.input(Op::TempCreate, bytes(&tmp), 0) > 0);
        self.cleanup();
        assert!(!tmp.exists());
        assert_eq!(self.input(Op::FileTarget, bytes(dir), 0), 0);
        assert_eq!(self.output(Op::DirIdentity, &mut [0; 16], 0), 16);
        assert_eq!(self.input(Op::FileTarget, bytes(dir), 0), 0);
        assert!(self.output(Op::FileReadDir, &mut [0; 4096], 0) > 0);
        #[cfg(windows)]
        self.windows(&path, &tmp);
    }
    #[cfg(windows)]
    fn windows(&mut self, path: &Path, tmp: &Path) {
        use std::os::windows::fs::OpenOptionsExt;
        assert_eq!(self.input(Op::SignalListen, b"", 2), -4);
        assert_eq!(self.input(Op::SignalWait, b"", 2), -4);
        assert_eq!(self.input(Op::ProcessBegin, b"test.CMD", 0), -4);
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(path)
            .unwrap();
        assert_eq!(self.input(Op::FileOpenWith, bytes(path), 2), -13);
        let id = self.input(Op::TempCreate, bytes(tmp), 0);
        // A denied replace can surface ERROR_ACCESS_DENIED (5) or
        // ERROR_SHARING_VIOLATION (32) depending on the filesystem.
        assert!(matches!(
            self.input(Op::TempPersist, bytes(path), id),
            -11 | -13
        ));
        assert!(!tmp.exists());
        drop(reader);
        let link = path.with_extension("link");
        assert_eq!(self.input(Op::FileTarget, bytes(path), 0), 0);
        match self.input(Op::FileSymlink, bytes(&link), 0) {
            0 => {
                assert_eq!(self.input(Op::FileIsSymlink, bytes(&link), 0), 1);
                let id = self.input(Op::TempCreate, bytes(tmp), 0);
                assert_eq!(self.input(Op::TempPersist, bytes(&link), id), -4);
                assert!(!tmp.exists());
                assert!(link.is_symlink());
            }
            -11 => assert!(!link.exists()),
            status => panic!("unexpected symlink status {status}"),
        }
        let write_only = self.input(Op::FileCreate, bytes(tmp), 0);
        assert_eq!(
            self.input(Op::MmapOpen, &32i64.to_le_bytes(), write_only),
            -11
        );
        self.cleanup();
        fs::remove_file(tmp).unwrap();
        let original = fs::metadata(path).unwrap().permissions();
        let mut ro = original.clone();
        ro.set_readonly(true);
        fs::set_permissions(path, ro).unwrap();
        let id = self.input(Op::TempCreate, bytes(tmp), 0);
        assert_eq!(self.input(Op::FileTarget, bytes(path), 0), 0);
        let mut meta = [0; 40];
        assert_eq!(self.output(Op::FileMetadata, &mut meta, 0), 40);
        assert_eq!(&meta[16..24], &1i64.to_le_bytes());
        assert_eq!(&meta[24..32], &0i64.to_le_bytes());
        let status = self.input(Op::TempPersist, bytes(path), id);
        fs::set_permissions(path, original).unwrap();
        assert_eq!(status, -11);
        assert!(!tmp.exists());
        assert_eq!(fs::read(path).unwrap(), b"new");
    }
    fn measure(&mut self, dir: &Path) {
        let path = dir.join("sample.bin");
        let block: Vec<u8> = (0..4 * 1024 * 1024).map(|i| i as u8).collect();
        fs::write(&path, &block).unwrap();
        let mut data = vec![0; block.len()];
        let start = Instant::now();
        for _ in 0..1000 {
            let id = self.input(Op::FileOpen, bytes(&path), 0);
            assert_eq!(self.output(Op::FileRead, &mut data[..16], id), 16);
            assert!(self.0.close(id));
        }
        println!("1000 open/read/close cycles {:?}", start.elapsed());
        for positional in [false, true] {
            let id = self.input(Op::FileOpen, bytes(&path), 0);
            let start = Instant::now();
            for _ in 0..16 {
                let op = if positional {
                    assert_eq!(self.input(Op::FileOffset, b"", 0), 0);
                    Op::FileReadAt
                } else {
                    assert_eq!(self.input(Op::FileSeek, &[0; 16], id), 0);
                    Op::FileRead
                };
                assert_eq!(self.output(op, &mut data, id), data.len() as i64);
                assert_eq!(data, block);
            }
            println!("64 MiB positional={positional} {:?}", start.elapsed());
            self.cleanup();
        }
        let start = Instant::now();
        for _ in 0..16 {
            let id = self.spawn(dir, "exit", 0);
            assert_eq!(self.input(Op::ProcessWait, b"", id), 9);
            self.cleanup();
        }
        println!("16 spawn/wait/close cycles {:?}", start.elapsed());
        let start = Instant::now();
        for _ in 0..16 {
            self.capture(dir);
        }
        println!(
            "16 MiB dual-pipe capture including launch and byte checks {:?}",
            start.elapsed()
        );
    }

    fn services(&mut self) {
        assert_eq!(self.input(Op::EnvKey, b"TROUT_HOST_TEST", 0), 0);
        assert_eq!(self.input(Op::EnvSet, "鱼".as_bytes(), 0), 0);
        let key = if cfg!(windows) {
            b"trout_host_test"
        } else {
            b"TROUT_HOST_TEST"
        };
        let mut value = *key;
        assert_eq!(self.output(Op::Var, &mut value, key.len() as i64), 3);
        assert_eq!(&value[..3], "鱼".as_bytes());
        assert_eq!(self.input(Op::EnvRemove, key, 0), 0);
        assert_eq!(self.output(Op::ClockRealtime, &mut [0; 12], 0), 12);
        assert_eq!(self.output(Op::ClockInstant, &mut [0; 12], 0), 12);
        assert_eq!(self.output(Op::RandSecureFill, &mut [0; 32], 0), 32);
        let mut sim = Host(FileTable::simulated());
        assert_eq!(
            sim.input(Op::ProcessBegin, b"missing", 64),
            io_error_code(io::ErrorKind::Unsupported)
        );
        assert_eq!(sim.input(Op::EnvKey, b"NO_HOST_EDITS", 0), -4);
        assert_eq!(sim.output(Op::RandSecureFill, &mut [0; 32], 0), -1);
        let mut a = [0; 32];
        let mut b = [0; 32];
        assert_eq!(sim.output(Op::RandFill, &mut a, 0), 32);
        assert_eq!(
            Host(FileTable::simulated()).output(Op::RandFill, &mut b, 0),
            32
        );
        assert_eq!(a, b);
    }
}

pub fn run() {
    if let Some(mode) = env::args()
        .nth(1)
        .filter(|s| matches!(s.as_str(), "capture" | "sleep" | "echo" | "exit"))
    {
        return child(&mode);
    }
    let dir = tempfile::Builder::new()
        .prefix("Trout 水 ")
        .tempdir()
        .unwrap();
    fs::write(dir.path().join("cwd.bin"), b"ok").unwrap();
    let mut host = Host(FileTable::default());
    host.files(dir.path());
    host.services();
    host.processes(dir.path());
    host.cleanup();
    println!(
        "PASS native files, locks, mappings, temporary storage, environment, clocks, entropy, process teardown and 1048576 exact pipe bytes"
    );
    if env::var_os("TROUT_HOST_MEASURE").is_some() {
        report_resources();
        host.measure(dir.path());
        report_resources();
    }
    dir.close().unwrap();
}

fn report_resources() {
    #[cfg(windows)]
    {
        let query = format!(
            "Get-Process -Id {} | Select-Object HandleCount,PeakWorkingSet64 | ConvertTo-Json -Compress",
            std::process::id()
        );
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &query])
            .output()
            .unwrap();
        assert!(output.status.success());
        println!("{}", String::from_utf8(output.stdout).unwrap().trim());
    }
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        println!(
            "handles={} {}",
            fs::read_dir("/proc/self/fd").unwrap().count(),
            status.lines().find(|s| s.starts_with("VmHWM:")).unwrap()
        );
    }
}
